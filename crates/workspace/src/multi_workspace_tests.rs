use std::path::PathBuf;

use super::*;
use crate::item::test::TestItem;
use agent_settings::AgentSettings;
use client::proto;
use fs::{FakeFs, Fs};
use gpui::{TestAppContext, VisualTestContext};
use project::DisableAiSettings;
use serde_json::json;
use settings::{Settings, SettingsStore};
use util::path;

fn init_test(cx: &mut TestAppContext) {
    cx.update(|cx| {
        let settings_store = SettingsStore::test(cx);
        cx.set_global(settings_store);
        theme_settings::init(theme::LoadThemes::JustBase, cx);
        DisableAiSettings::register(cx);
    });
}

fn setup_multi_workspace<'a>(
    projects: &[Entity<Project>],
    cx: &'a mut TestAppContext,
) -> (Entity<MultiWorkspace>, &'a mut VisualTestContext) {
    let mut iterator = projects.iter();
    let project = iterator
        .next()
        .expect("At least one project should be provided")
        .clone();

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));

    for project in iterator {
        multi_workspace.update_in(cx, |multi_workspace, window, cx| {
            multi_workspace.test_add_workspace(project.clone(), window, cx);
        })
    }

    // Opening the sidebar retains the workspaces and establishes their project groups.
    multi_workspace.update(cx, |multi_workspace, cx| multi_workspace.open_sidebar(cx));
    cx.run_until_parked();

    (multi_workspace, cx)
}

#[gpui::test]
async fn test_sidebar_disabled_when_disable_ai_is_enabled(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    let project = Project::test(fs, [], cx).await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));

    multi_workspace.read_with(cx, |mw, cx| {
        assert!(mw.multi_workspace_enabled(cx));
    });

    multi_workspace.update_in(cx, |mw, _window, cx| {
        mw.open_sidebar(cx);
        assert!(mw.sidebar_open());
    });

    cx.update(|_window, cx| {
        DisableAiSettings::override_global(DisableAiSettings { disable_ai: true }, cx);
    });
    cx.run_until_parked();

    multi_workspace.read_with(cx, |mw, cx| {
        assert!(
            !mw.sidebar_open(),
            "Sidebar should be closed when disable_ai is true"
        );
        assert!(
            !mw.multi_workspace_enabled(cx),
            "Multi-workspace should be disabled when disable_ai is true"
        );
    });

    multi_workspace.update_in(cx, |mw, window, cx| {
        mw.toggle_sidebar(window, cx);
    });
    multi_workspace.read_with(cx, |mw, _cx| {
        assert!(
            !mw.sidebar_open(),
            "Sidebar should remain closed when toggled with disable_ai true"
        );
    });

    cx.update(|_window, cx| {
        DisableAiSettings::override_global(DisableAiSettings { disable_ai: false }, cx);
    });
    cx.run_until_parked();

    multi_workspace.read_with(cx, |mw, cx| {
        assert!(
            mw.multi_workspace_enabled(cx),
            "Multi-workspace should be enabled after re-enabling AI"
        );
        assert!(
            !mw.sidebar_open(),
            "Sidebar should still be closed after re-enabling AI (not auto-opened)"
        );
    });

    multi_workspace.update_in(cx, |mw, window, cx| {
        mw.toggle_sidebar(window, cx);
    });
    multi_workspace.read_with(cx, |mw, _cx| {
        assert!(
            mw.sidebar_open(),
            "Sidebar should open when toggled after re-enabling AI"
        );
    });
}

#[gpui::test]
async fn test_multi_workspace_collapses_when_agent_is_disabled(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/root_a", json!({ "file.txt": "" })).await;
    fs.insert_tree("/root_b", json!({ "file.txt": "" })).await;
    let project_a = Project::test(fs.clone(), ["/root_a".as_ref()], cx).await;
    let project_b = Project::test(fs, ["/root_b".as_ref()], cx).await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a, window, cx));

    multi_workspace.update_in(cx, |multi_workspace, window, cx| {
        multi_workspace.test_add_workspace(project_b, window, cx);
    });
    cx.run_until_parked();

    multi_workspace.read_with(cx, |multi_workspace, cx| {
        assert!(multi_workspace.multi_workspace_enabled(cx));
        assert_eq!(multi_workspace.workspaces().count(), 2);
    });

    cx.update(|_window, cx| {
        let mut settings = AgentSettings::get_global(cx).clone();
        settings.enabled = false;
        AgentSettings::override_global(settings, cx);
    });
    cx.run_until_parked();

    multi_workspace.read_with(cx, |multi_workspace, cx| {
        assert!(!multi_workspace.multi_workspace_enabled(cx));
        assert!(!multi_workspace.sidebar_open());
        assert_eq!(multi_workspace.workspaces().count(), 1);
        assert!(multi_workspace.project_group_keys().is_empty());
    });
}

#[gpui::test]
async fn test_project_group_keys_initial(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/root_a", json!({ "file.txt": "" })).await;
    let project = Project::test(fs, ["/root_a".as_ref()], cx).await;

    let expected_key = project.read_with(cx, |project, cx| project.project_group_key(cx));

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));

    multi_workspace.update(cx, |mw, cx| {
        mw.open_sidebar(cx);
    });

    multi_workspace.read_with(cx, |mw, _cx| {
        let keys: Vec<ProjectGroupKey> = mw.project_group_keys();
        assert_eq!(keys.len(), 1, "should have exactly one key on creation");
        assert_eq!(keys[0], expected_key);
    });
}

#[gpui::test]
async fn test_project_group_keys_add_workspace(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/root_a", json!({ "file.txt": "" })).await;
    fs.insert_tree("/root_b", json!({ "file.txt": "" })).await;
    let project_a = Project::test(fs.clone(), ["/root_a".as_ref()], cx).await;
    let project_b = Project::test(fs.clone(), ["/root_b".as_ref()], cx).await;

    let key_a = project_a.read_with(cx, |p, cx| p.project_group_key(cx));
    let key_b = project_b.read_with(cx, |p, cx| p.project_group_key(cx));
    assert_ne!(
        key_a, key_b,
        "different roots should produce different keys"
    );

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a, window, cx));

    multi_workspace.update(cx, |mw, cx| {
        mw.open_sidebar(cx);
    });

    multi_workspace.read_with(cx, |mw, _cx| {
        assert_eq!(mw.project_group_keys().len(), 1);
    });

    // Adding a workspace with a different project root adds a new key.
    multi_workspace.update_in(cx, |mw, window, cx| {
        mw.test_add_workspace(project_b, window, cx);
    });

    multi_workspace.read_with(cx, |mw, _cx| {
        let keys: Vec<ProjectGroupKey> = mw.project_group_keys();
        assert_eq!(
            keys.len(),
            2,
            "should have two keys after adding a second workspace"
        );
        assert_eq!(keys[0], key_b);
        assert_eq!(keys[1], key_a);
    });
}

#[gpui::test]
async fn test_move_active_project_group_actions(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/root_a", json!({ "file.txt": "" })).await;
    fs.insert_tree("/root_b", json!({ "file.txt": "" })).await;
    let project_a = Project::test(fs.clone(), ["/root_a".as_ref()], cx).await;
    let project_b = Project::test(fs, ["/root_b".as_ref()], cx).await;

    let key_a = project_a.read_with(cx, |project, cx| project.project_group_key(cx));
    let key_b = project_b.read_with(cx, |project, cx| project.project_group_key(cx));

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a, window, cx));
    multi_workspace.update_in(cx, |multi_workspace, window, cx| {
        multi_workspace.test_add_workspace(project_b, window, cx);
    });

    assert_eq!(
        multi_workspace.read_with(cx, |multi_workspace, _| {
            multi_workspace.project_group_keys()
        }),
        vec![key_b.clone(), key_a.clone()]
    );

    cx.dispatch_action(MoveProjectDown);
    assert_eq!(
        multi_workspace.read_with(cx, |multi_workspace, _| {
            multi_workspace.project_group_keys()
        }),
        vec![key_a.clone(), key_b.clone()]
    );

    cx.dispatch_action(MoveProjectDown);
    assert_eq!(
        multi_workspace.read_with(cx, |multi_workspace, _| {
            multi_workspace.project_group_keys()
        }),
        vec![key_a.clone(), key_b.clone()]
    );

    cx.dispatch_action(MoveProjectUp);
    assert_eq!(
        multi_workspace.read_with(cx, |multi_workspace, _| {
            multi_workspace.project_group_keys()
        }),
        vec![key_b, key_a]
    );
}

#[gpui::test]
async fn test_open_new_window_does_not_open_sidebar_on_existing_window(cx: &mut TestAppContext) {
    init_test(cx);

    let app_state = cx.update(AppState::test);
    let fs = app_state.fs.as_fake();
    fs.insert_tree(path!("/project_a"), json!({ "file.txt": "" }))
        .await;
    fs.insert_tree(path!("/project_b"), json!({ "file.txt": "" }))
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/project_a").as_ref()], cx).await;

    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));

    window
        .read_with(cx, |mw, _cx| {
            assert!(!mw.sidebar_open(), "sidebar should start closed",);
        })
        .unwrap();

    cx.update(|cx| {
        open_paths(
            &[PathBuf::from(path!("/project_b"))],
            app_state,
            OpenOptions {
                open_mode: OpenMode::NewWindow,
                ..OpenOptions::default()
            },
            cx,
        )
    })
    .await
    .unwrap();

    window
        .read_with(cx, |mw, _cx| {
            assert!(
                !mw.sidebar_open(),
                "opening a project in a new window must not open the sidebar on the original window",
            );
        })
        .unwrap();
}

#[gpui::test]
async fn test_open_directory_in_existing_window_opens_sidebar(cx: &mut TestAppContext) {
    init_test(cx);

    let app_state = cx.update(AppState::test);
    let fs = app_state.fs.as_fake();
    fs.insert_tree(path!("/project_a"), json!({ "file.txt": "" }))
        .await;
    fs.insert_tree(path!("/project_b"), json!({ "file.txt": "" }))
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/project_a").as_ref()], cx).await;
    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
    cx.run_until_parked();

    cx.update(|cx| {
        open_paths(
            &[PathBuf::from(path!("/project_b"))],
            app_state,
            OpenOptions::default(),
            cx,
        )
    })
    .await
    .unwrap();

    window
        .read_with(cx, |mw, _cx| {
            assert!(
                mw.sidebar_open(),
                "adding a directory to an existing window opens the sidebar by default",
            );
            assert_eq!(mw.workspaces().count(), 2);
        })
        .unwrap();
}

#[gpui::test]
async fn test_open_directory_in_existing_window_respects_auto_open_setting(
    cx: &mut TestAppContext,
) {
    init_test(cx);

    let app_state = cx.update(AppState::test);
    let fs = app_state.fs.as_fake();
    fs.insert_tree(path!("/project_a"), json!({ "file.txt": "" }))
        .await;
    fs.insert_tree(path!("/project_b"), json!({ "file.txt": "" }))
        .await;

    cx.update(|cx| {
        let mut settings = AgentSettings::get_global(cx).clone();
        settings.threads_sidebar.auto_open = false;
        AgentSettings::override_global(settings, cx);
    });

    let project = Project::test(app_state.fs.clone(), [path!("/project_a").as_ref()], cx).await;
    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
    cx.run_until_parked();

    cx.update(|cx| {
        open_paths(
            &[PathBuf::from(path!("/project_b"))],
            app_state,
            OpenOptions::default(),
            cx,
        )
    })
    .await
    .unwrap();

    window
        .read_with(cx, |mw, _cx| {
            assert!(
                !mw.sidebar_open(),
                "the sidebar must stay closed when `threads_sidebar.auto_open` is disabled",
            );
            assert_eq!(
                mw.workspaces().count(),
                2,
                "the directory is still added to the existing window, and the workspace it \
                 replaces is retained",
            );
        })
        .unwrap();
}

#[gpui::test]
async fn test_open_directory_in_empty_workspace_does_not_open_sidebar(cx: &mut TestAppContext) {
    init_test(cx);

    let app_state = cx.update(AppState::test);
    let fs = app_state.fs.as_fake();
    fs.insert_tree(path!("/project"), json!({ "file.txt": "" }))
        .await;

    let project = Project::test(app_state.fs.clone(), [], cx).await;
    let window = cx.add_window(|window, cx| {
        let mw = MultiWorkspace::test_new(project, window, cx);
        // Simulate a blank project that has an untitled editor tab,
        // so that workspace_windows_for_location finds this window.
        mw.workspace().update(cx, |workspace, cx| {
            workspace.active_pane().update(cx, |pane, cx| {
                let item = cx.new(|cx| item::test::TestItem::new(cx));
                pane.add_item(Box::new(item), false, false, None, window, cx);
            });
        });
        mw
    });

    window
        .read_with(cx, |mw, _cx| {
            assert!(!mw.sidebar_open(), "sidebar should start closed");
        })
        .unwrap();

    // Simulate what open_workspace_for_paths does for an empty workspace:
    // it downgrades OpenMode::NewWindow to Activate and sets requesting_window.
    cx.update(|cx| {
        open_paths(
            &[PathBuf::from(path!("/project"))],
            app_state,
            OpenOptions {
                requesting_window: Some(window),
                open_mode: OpenMode::Activate,
                ..OpenOptions::default()
            },
            cx,
        )
    })
    .await
    .unwrap();

    window
        .read_with(cx, |mw, _cx| {
            assert!(
                !mw.sidebar_open(),
                "opening a directory in a blank project via the file picker must not open the sidebar",
            );
        })
        .unwrap();
}

#[gpui::test]
async fn test_local_files_reuse_local_workspace_when_non_local_workspace_is_active(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    let app_state = cx.update(AppState::test);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/"),
            json!({
                "local": { "inside.txt": "" },
                "outside": { "loose.txt": "" },
            }),
        )
        .await;
    cx.update(|cx| {
        cx.default_global::<ProjectItemRegistry>()
            .build_project_item_for_path_fns
            .push(|_, _, _, _| {
                let build_item: WorkspaceItemBuilder =
                    Box::new(|_, _, cx| cx.new(TestItem::new).boxed_clone());
                Some(Task::ready(Ok((None, build_item))))
            });
    });

    let remote_project = Project::test(FakeFs::new(cx.executor()), [], cx).await;
    remote_project.update(cx, |project, _| project.mark_as_collab_for_testing());
    let local_project = Project::test(app_state.fs.clone(), [path!("/local").as_ref()], cx).await;
    let window =
        cx.add_window(|window, cx| MultiWorkspace::test_new(remote_project.clone(), window, cx));
    let (remote_workspace, local_workspace) = window
        .update(cx, |multi_workspace, window, cx| {
            multi_workspace.open_sidebar(cx);
            let remote_workspace = multi_workspace.workspace().clone();
            let local_workspace = multi_workspace.test_add_workspace(local_project, window, cx);
            (remote_workspace, local_workspace)
        })
        .unwrap();

    for (path, wait) in [
        (path!("/outside/loose.txt"), false),
        (path!("/local/inside.txt"), true),
    ] {
        window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.activate(remote_workspace.clone(), None, window, cx);
                window.activate_window();
            })
            .unwrap();
        let result = cx
            .update(|cx| {
                open_paths(
                    &[PathBuf::from(path)],
                    app_state.clone(),
                    OpenOptions {
                        wait,
                        ..Default::default()
                    },
                    cx,
                )
            })
            .await
            .unwrap();

        assert_eq!(result.window, window, "{path}, wait: {wait}");
        assert_eq!(result.workspace, local_workspace, "{path}, wait: {wait}");
        assert_eq!(cx.windows().len(), 1);
        assert!(matches!(result.opened_items.as_slice(), [Some(Ok(_))]));
        window
            .read_with(cx, |multi_workspace, _| {
                assert_eq!(multi_workspace.workspace(), &local_workspace);
            })
            .unwrap();
    }
}

#[gpui::test]
async fn test_local_workspace_lookup_skips_collab_with_same_paths(cx: &mut TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/project"), json!({})).await;

    let collab_project = Project::test(fs.clone(), [path!("/project").as_ref()], cx).await;
    collab_project.update(cx, |project, _| project.mark_as_collab_for_testing());

    let local_project = Project::test(fs, [path!("/project").as_ref()], cx).await;
    let (multi_workspace, cx) = setup_multi_workspace(&[collab_project, local_project], cx);

    let paths = PathList::new(&[PathBuf::from(path!("/project"))]);

    let local_workspace =
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
    let workspace = multi_workspace
        .update_in(cx, |multi_workspace, window, cx| {
            multi_workspace.find_or_create_local_workspace(
                paths,
                None,
                None,
                OpenMode::Activate,
                None,
                window,
                cx,
            )
        })
        .await
        .unwrap();

    assert_eq!(workspace, local_workspace);
}

#[gpui::test]
async fn test_project_group_keys_duplicate_not_added(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/root_a", json!({ "file.txt": "" })).await;
    let project_a = Project::test(fs.clone(), ["/root_a".as_ref()], cx).await;
    // A second project entity pointing at the same path produces the same key.
    let project_a2 = Project::test(fs.clone(), ["/root_a".as_ref()], cx).await;

    let key_a = project_a.read_with(cx, |p, cx| p.project_group_key(cx));
    let key_a2 = project_a2.read_with(cx, |p, cx| p.project_group_key(cx));
    assert_eq!(key_a, key_a2, "same root path should produce the same key");

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a, window, cx));

    multi_workspace.update(cx, |mw, cx| {
        mw.open_sidebar(cx);
    });

    multi_workspace.update_in(cx, |mw, window, cx| {
        mw.test_add_workspace(project_a2, window, cx);
    });

    multi_workspace.read_with(cx, |mw, _cx| {
        let keys: Vec<ProjectGroupKey> = mw.project_group_keys();
        assert_eq!(
            keys.len(),
            1,
            "duplicate key should not be added when a workspace with the same root is inserted"
        );
    });
}

#[gpui::test]
async fn test_adding_worktree_updates_project_group_key(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/root_a", json!({ "file.txt": "" })).await;
    fs.insert_tree("/root_b", json!({ "other.txt": "" })).await;
    let project = Project::test(fs.clone(), ["/root_a".as_ref()], cx).await;

    let initial_key = project.read_with(cx, |p, cx| p.project_group_key(cx));

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

    // Open sidebar to retain the workspace and create the initial group.
    multi_workspace.update(cx, |mw, cx| {
        mw.open_sidebar(cx);
    });
    cx.run_until_parked();

    multi_workspace.read_with(cx, |mw, _cx| {
        let keys = mw.project_group_keys();
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0], initial_key);
    });

    // Add a second worktree to the project. This triggers WorktreeAdded →
    // handle_workspace_key_change, which should update the group key.
    project
        .update(cx, |project, cx| {
            project.find_or_create_worktree("/root_b", true, cx)
        })
        .await
        .expect("adding worktree should succeed");
    cx.run_until_parked();

    let updated_key = project.read_with(cx, |p, cx| p.project_group_key(cx));
    assert_ne!(
        initial_key, updated_key,
        "adding a worktree should change the project group key"
    );

    multi_workspace.read_with(cx, |mw, _cx| {
        let keys = mw.project_group_keys();
        assert!(
            keys.contains(&updated_key),
            "should contain the updated key; got {keys:?}"
        );
    });
}

#[gpui::test]
async fn test_find_or_create_local_workspace_reuses_active_workspace_when_sidebar_closed(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/root_a", json!({ "file.txt": "" })).await;
    let project = Project::test(fs, ["/root_a".as_ref()], cx).await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));

    let active_workspace = multi_workspace.read_with(cx, |mw, cx| {
        assert!(
            mw.project_groups(cx).is_empty(),
            "sidebar-closed setup should start with no retained project groups"
        );
        mw.workspace().clone()
    });
    let active_workspace_id = active_workspace.entity_id();

    let workspace = multi_workspace
        .update_in(cx, |mw, window, cx| {
            mw.find_or_create_local_workspace(
                PathList::new(&[PathBuf::from("/root_a")]),
                None,
                None,
                OpenMode::Activate,
                None,
                window,
                cx,
            )
        })
        .await
        .expect("reopening the same local workspace should succeed");

    assert_eq!(
        workspace.entity_id(),
        active_workspace_id,
        "should reuse the current active workspace when the sidebar is closed"
    );

    multi_workspace.read_with(cx, |mw, _cx| {
        assert_eq!(
            mw.workspace().entity_id(),
            active_workspace_id,
            "active workspace should remain unchanged after reopening the same path"
        );
        assert_eq!(
            mw.workspaces().count(),
            1,
            "reusing the active workspace should not create a second open workspace"
        );
    });
}

#[gpui::test]
async fn test_find_or_create_workspace_uses_project_group_key_when_paths_are_missing(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        "/project",
        json!({
            ".git": {},
            "src": {},
        }),
    )
    .await;
    cx.update(|cx| <dyn Fs>::set_global(fs.clone(), cx));
    let project = Project::test(fs.clone(), ["/project".as_ref()], cx).await;
    project
        .update(cx, |project, cx| project.git_scans_complete(cx))
        .await;

    let project_group_key = project.read_with(cx, |project, cx| project.project_group_key(cx));

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));

    let main_workspace = multi_workspace.read_with(cx, |mw, _cx| mw.workspace().clone());
    let main_workspace_id = main_workspace.entity_id();

    let workspace = multi_workspace
        .update_in(cx, |mw, window, cx| {
            mw.find_or_create_workspace(
                PathList::new(&[PathBuf::from("/wt-feature-a")]),
                None,
                Some(project_group_key.clone()),
                |_options, _window, _cx| Task::ready(Ok(None)),
                None,
                OpenMode::Activate,
                None,
                window,
                cx,
            )
        })
        .await
        .expect("opening a missing linked-worktree path should fall back to the project group key workspace");

    assert_eq!(
        workspace.entity_id(),
        main_workspace_id,
        "missing linked-worktree paths should reuse the main worktree workspace from the project group key"
    );

    multi_workspace.read_with(cx, |mw, cx| {
        assert_eq!(
            mw.workspace().entity_id(),
            main_workspace_id,
            "the active workspace should remain the main worktree workspace"
        );
        assert_eq!(
            PathList::new(&mw.workspace().read(cx).root_paths(cx)),
            project_group_key.path_list().clone(),
            "the activated workspace should use the project group key path list rather than the missing linked-worktree path"
        );
        assert_eq!(
            mw.workspaces().count(),
            1,
            "falling back to the project group key should not create a second workspace"
        );
    });
}

#[gpui::test]
async fn test_remove_fallback_via_find_or_create_skips_removed_workspaces(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/root_a", json!({ "file.txt": "" })).await;
    let project_a = Project::test(fs.clone(), ["/root_a".as_ref()], cx).await;
    let project_b = Project::test(fs, ["/root_a".as_ref()], cx).await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a, window, cx));

    let workspace_a = multi_workspace.read_with(cx, |mw, _cx| mw.workspace().clone());
    let workspace_b = multi_workspace.update_in(cx, |mw, window, cx| {
        mw.test_add_workspace(project_b, window, cx)
    });
    cx.run_until_parked();

    multi_workspace.update_in(cx, |mw, window, cx| {
        mw.activate(workspace_a.clone(), None, window, cx);
    });

    let removed = multi_workspace
        .update_in(cx, |mw, window, cx| {
            mw.remove(
                vec![workspace_a.clone()],
                RemovalIntent::CloseProject,
                window,
                cx,
            )
        })
        .await
        .expect("removing the active workspace should succeed");
    assert!(removed, "the workspace should have been removed");

    multi_workspace.read_with(cx, |mw, _cx| {
        assert_eq!(
            mw.workspace().entity_id(),
            workspace_b.entity_id(),
            "the non-excluded workspace should become active"
        );
        assert!(
            mw.workspaces()
                .all(|workspace| workspace.entity_id() != workspace_a.entity_id()),
            "the removed workspace should be gone"
        );
    });
}

#[gpui::test]
async fn test_remove_keeping_the_project_does_not_switch_projects(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/root_a", json!({ "file.txt": "" })).await;
    fs.insert_tree("/root_b", json!({ "file.txt": "" })).await;
    cx.update(|cx| <dyn Fs>::set_global(fs.clone(), cx));
    let project_a = Project::test(fs.clone(), ["/root_a".as_ref()], cx).await;
    let project_b = Project::test(fs, ["/root_b".as_ref()], cx).await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a, window, cx));

    let workspace_a = multi_workspace.read_with(cx, |mw, _cx| mw.workspace().clone());
    let _workspace_b = multi_workspace.update_in(cx, |mw, window, cx| {
        mw.test_add_workspace(project_b, window, cx)
    });
    cx.run_until_parked();

    multi_workspace.update_in(cx, |mw, window, cx| {
        mw.activate(workspace_a.clone(), None, window, cx);
    });
    cx.run_until_parked();

    multi_workspace
        .update_in(cx, |mw, window, cx| {
            mw.remove(
                vec![workspace_a.clone()],
                RemovalIntent::KeepProject,
                window,
                cx,
            )
        })
        .await
        .expect("removing the active workspace should succeed");
    cx.run_until_parked();

    multi_workspace.read_with(cx, |mw, cx| {
        assert_eq!(
            PathList::new(&mw.workspace().read(cx).root_paths(cx)),
            PathList::new(&[PathBuf::from("/root_a")]),
            "the replacement workspace should be in the removed workspace's project"
        );
    });
}

#[gpui::test]
async fn test_find_or_create_local_workspace_reuses_active_workspace_after_sidebar_open(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/root_a", json!({ "file.txt": "" })).await;
    let project = Project::test(fs, ["/root_a".as_ref()], cx).await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));

    multi_workspace.update(cx, |mw, cx| {
        mw.open_sidebar(cx);
    });
    cx.run_until_parked();

    let active_workspace = multi_workspace.read_with(cx, |mw, cx| {
        assert_eq!(
            mw.project_groups(cx).len(),
            1,
            "opening the sidebar should retain the active workspace in a project group"
        );
        mw.workspace().clone()
    });
    let active_workspace_id = active_workspace.entity_id();

    let workspace = multi_workspace
        .update_in(cx, |mw, window, cx| {
            mw.find_or_create_local_workspace(
                PathList::new(&[PathBuf::from("/root_a")]),
                None,
                None,
                OpenMode::Activate,
                None,
                window,
                cx,
            )
        })
        .await
        .expect("reopening the same retained local workspace should succeed");

    assert_eq!(
        workspace.entity_id(),
        active_workspace_id,
        "should reuse the retained active workspace after the sidebar is opened"
    );

    multi_workspace.read_with(cx, |mw, _cx| {
        assert_eq!(
            mw.workspaces().count(),
            1,
            "reopening the same retained workspace should not create another workspace"
        );
    });
}

#[gpui::test]
async fn test_close_workspace_prefers_already_loaded_neighboring_workspace(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/root_a", json!({ "file_a.txt": "" })).await;
    fs.insert_tree("/root_b", json!({ "file_b.txt": "" })).await;
    fs.insert_tree("/root_c", json!({ "file_c.txt": "" })).await;
    let project_a = Project::test(fs.clone(), ["/root_a".as_ref()], cx).await;
    let project_b = Project::test(fs.clone(), ["/root_b".as_ref()], cx).await;
    let project_b_key = project_b.read_with(cx, |project, cx| project.project_group_key(cx));
    let project_c = Project::test(fs, ["/root_c".as_ref()], cx).await;
    let project_c_key = project_c.read_with(cx, |project, cx| project.project_group_key(cx));

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a, window, cx));

    multi_workspace.update(cx, |multi_workspace, cx| {
        multi_workspace.open_sidebar(cx);
    });
    cx.run_until_parked();

    let workspace_a = multi_workspace.read_with(cx, |multi_workspace, _cx| {
        multi_workspace.workspace().clone()
    });
    let workspace_b = multi_workspace.update_in(cx, |multi_workspace, window, cx| {
        multi_workspace.test_add_workspace(project_b, window, cx)
    });

    multi_workspace.update_in(cx, |multi_workspace, window, cx| {
        multi_workspace.activate(workspace_a.clone(), None, window, cx);
        multi_workspace.test_add_project_group(ProjectGroup {
            key: project_c_key.clone(),
            workspaces: Vec::new(),
            expanded: true,
        });
    });

    multi_workspace.read_with(cx, |multi_workspace, _cx| {
        let keys = multi_workspace.project_group_keys();
        assert_eq!(
            keys.len(),
            3,
            "expected three project groups in the test setup"
        );
        assert_eq!(keys[0], project_b_key);
        assert_eq!(
            keys[1],
            workspace_a.read_with(cx, |workspace, cx| { workspace.project_group_key(cx) })
        );
        assert_eq!(keys[2], project_c_key);
        assert_eq!(
            multi_workspace.workspace().entity_id(),
            workspace_a.entity_id(),
            "workspace A should be active before closing"
        );
    });

    let closed = multi_workspace
        .update_in(cx, |multi_workspace, window, cx| {
            multi_workspace.remove(
                [workspace_a.clone()],
                RemovalIntent::CloseProject,
                window,
                cx,
            )
        })
        .await
        .expect("closing the active workspace should succeed");

    assert!(
        closed,
        "close_workspace should report that it removed a workspace"
    );

    multi_workspace.read_with(cx, |multi_workspace, cx| {
        assert_eq!(
            multi_workspace.workspace().entity_id(),
            workspace_b.entity_id(),
            "closing workspace A should activate the already-loaded workspace B instead of opening group C"
        );
        assert_eq!(
            multi_workspace.workspaces().count(),
            1,
            "only workspace B should remain loaded after closing workspace A"
        );
        assert!(
            multi_workspace
                .workspaces_for_project_group(&project_c_key, cx)
                .next()
                .is_none(),
            "the unloaded neighboring group C should remain unopened"
        );
    });
}

#[gpui::test]
async fn test_close_workspace_prefers_workspace_in_same_project_group(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/project-a", json!({})).await;
    fs.insert_tree("/project-b", json!({})).await;

    let project_a_1 = Project::test(fs.clone(), ["/project-a".as_ref()], cx).await;
    let project_a_2 = Project::test(fs.clone(), ["/project-a".as_ref()], cx).await;
    let project_b = Project::test(fs, ["/project-b".as_ref()], cx).await;
    let key_a = project_a_1.read_with(cx, |project, cx| project.project_group_key(cx));
    let key_b = project_b.read_with(cx, |project, cx| project.project_group_key(cx));
    let (multi_workspace, cx) = setup_multi_workspace(&[project_a_1, project_a_2, project_b], cx);

    let (workspace_a_1, workspace_a_2) = multi_workspace.read_with(cx, |multi_workspace, cx| {
        let mut workspaces = multi_workspace.workspaces_for_project_group(&key_a, cx);
        let first = workspaces
            .next()
            .cloned()
            .expect("project group A should have a first workspace");
        let second = workspaces
            .next()
            .cloned()
            .expect("project group A should have a second workspace");

        assert!(
            workspaces.next().is_none(),
            "project group A should have exactly two workspaces"
        );

        (first, second)
    });

    multi_workspace.update_in(cx, |multi_workspace, window, cx| {
        multi_workspace.activate(workspace_a_1.clone(), None, window, cx);
    });

    let closed = multi_workspace
        .update_in(cx, |multi_workspace, window, cx| {
            multi_workspace.remove(
                [workspace_a_1.clone()],
                RemovalIntent::CloseProject,
                window,
                cx,
            )
        })
        .await
        .expect("closing the active workspace should succeed");

    assert!(closed, "close_workspace should remove the active workspace");
    multi_workspace.read_with(cx, |multi_workspace, cx| {
        assert_eq!(
            multi_workspace.workspace(),
            &workspace_a_2,
            "the second workspace for project group a should be preferred"
        );

        assert_eq!(
            multi_workspace
                .workspaces_for_project_group(&key_a, cx)
                .cloned()
                .collect::<Vec<_>>(),
            vec![workspace_a_2],
            "only the fallback workspace should remain in project group A"
        );
        assert_eq!(multi_workspace.project_group_keys(), vec![key_b, key_a]);
    });
}

#[gpui::test]
async fn test_close_workspace_opens_unloaded_local_neighbor(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/project-a", json!({})).await;
    fs.insert_tree("/project-b", json!({})).await;
    cx.update(|cx| <dyn Fs>::set_global(fs.clone(), cx));

    let project_a = Project::test(fs.clone(), ["/project-a".as_ref()], cx).await;
    let project_b = Project::test(fs, ["/project-b".as_ref()], cx).await;
    let key_b = project_b.read_with(cx, |project, cx| project.project_group_key(cx));
    let (multi_workspace, cx) = setup_multi_workspace(&[project_a], cx);
    let workspace_a = multi_workspace.read_with(cx, |multi_workspace, _cx| {
        multi_workspace.workspace().clone()
    });

    multi_workspace.update(cx, |multi_workspace, _cx| {
        multi_workspace.test_add_project_group(ProjectGroup {
            key: key_b.clone(),
            workspaces: Vec::new(),
            expanded: true,
        });
    });

    let closed = multi_workspace
        .update_in(cx, |multi_workspace, window, cx| {
            multi_workspace.remove(
                [workspace_a.clone()],
                RemovalIntent::CloseProject,
                window,
                cx,
            )
        })
        .await
        .expect("closing the active workspace should succeed");

    assert!(closed, "close_workspace should remove the active workspace");
    multi_workspace.read_with(cx, |multi_workspace, cx| {
        assert_eq!(
            multi_workspace.workspace().read(cx).project_group_key(cx),
            key_b,
            "the unloaded local neighboring group should be opened"
        );
    });
}

#[gpui::test]
async fn test_remove_unloaded_project_group_removes_its_row(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/project-a", json!({})).await;

    let project_a = Project::test(fs, ["/project-a".as_ref()], cx).await;
    let key_a = project_a.read_with(cx, |project, cx| project.project_group_key(cx));
    let key_b = ProjectGroupKey::new(None, PathList::new(&[PathBuf::from("/project-b")]));
    let (multi_workspace, cx) = setup_multi_workspace(&[project_a], cx);

    multi_workspace.update(cx, |multi_workspace, _cx| {
        multi_workspace.test_add_project_group(ProjectGroup {
            key: key_b.clone(),
            workspaces: Vec::new(),
            expanded: true,
        });
    });

    let removed = multi_workspace
        .update_in(cx, |multi_workspace, window, cx| {
            multi_workspace.remove_project_group(&key_b, window, cx)
        })
        .await
        .expect("removing an unloaded project group should succeed");

    assert!(removed, "the unloaded project group row should be removed");
    multi_workspace.read_with(cx, |multi_workspace, _cx| {
        assert_eq!(multi_workspace.project_group_keys(), vec![key_a]);
    });
}

#[gpui::test]
async fn test_remove_project_group_opens_unloaded_local_neighbor(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/project-a", json!({})).await;
    fs.insert_tree("/project-b", json!({})).await;
    cx.update(|cx| <dyn Fs>::set_global(fs.clone(), cx));

    let project_a = Project::test(fs.clone(), ["/project-a".as_ref()], cx).await;
    let project_b = Project::test(fs, ["/project-b".as_ref()], cx).await;
    let key_a = project_a.read_with(cx, |project, cx| project.project_group_key(cx));
    let key_b = project_b.read_with(cx, |project, cx| project.project_group_key(cx));
    let (multi_workspace, cx) = setup_multi_workspace(&[project_a], cx);

    multi_workspace.update(cx, |multi_workspace, _cx| {
        multi_workspace.test_add_project_group(ProjectGroup {
            key: key_b.clone(),
            workspaces: Vec::new(),
            expanded: true,
        });
    });

    let removed = multi_workspace
        .update_in(cx, |multi_workspace, window, cx| {
            multi_workspace.remove_project_group(&key_a, window, cx)
        })
        .await
        .expect("removing the active project group should succeed");

    assert!(
        removed,
        "remove_project_group should remove the active group"
    );

    multi_workspace.read_with(cx, |multi_workspace, cx| {
        assert_eq!(
            multi_workspace.workspace().read(cx).project_group_key(cx),
            key_b,
            "the unloaded local neighboring group should be opened"
        );
    });
}

#[gpui::test]
async fn test_remove_project_group_replaces_unretained_active_workspace(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/project-a", json!({})).await;

    let project_a = Project::test(fs, ["/project-a".as_ref()], cx).await;
    let key_a = project_a.read_with(cx, |project, cx| project.project_group_key(cx));
    let remote_key = ProjectGroupKey::new(
        Some(RemoteConnectionOptions::Mock(
            remote::MockConnectionOptions { id: 1 },
        )),
        PathList::new(&[PathBuf::from("/remote/project")]),
    );
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a, window, cx));
    let workspace_a = multi_workspace.read_with(cx, |multi_workspace, _cx| {
        multi_workspace.workspace().clone()
    });

    multi_workspace.update(cx, |multi_workspace, cx| {
        multi_workspace.restore_project_groups(
            vec![
                SerializedProjectGroupState {
                    key: key_a.clone(),
                    expanded: true,
                },
                SerializedProjectGroupState {
                    key: remote_key.clone(),
                    expanded: true,
                },
            ],
            cx,
        );

        assert!(
            !multi_workspace.active_workspace_is_retained(),
            "the active workspace should remain provisional"
        );
        assert_eq!(
            multi_workspace.project_group_keys(),
            vec![key_a.clone(), remote_key.clone()],
            "the remote project group should immediately follow the active local group"
        );
    });

    multi_workspace
        .update_in(cx, |multi_workspace, window, cx| {
            multi_workspace.remove_project_group(&key_a, window, cx)
        })
        .await
        .expect("removing the active project group should succeed");

    multi_workspace.read_with(cx, |multi_workspace, cx| {
        assert_ne!(
            multi_workspace.workspace(),
            &workspace_a,
            "removing the active project group should replace its provisional workspace"
        );
        assert!(
            multi_workspace
                .workspace()
                .read(cx)
                .root_paths(cx)
                .is_empty(),
            "an unloaded remote neighbor should fall back to an empty workspace"
        );
        assert_eq!(
            multi_workspace.project_group_keys(),
            vec![remote_key],
            "only the remote project group should remain"
        );
    });
}

#[gpui::test]
async fn test_switching_projects_with_sidebar_closed_retains_old_active_workspace(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/root_a", json!({ "file_a.txt": "" })).await;
    fs.insert_tree("/root_b", json!({ "file_b.txt": "" })).await;
    let project_a = Project::test(fs.clone(), ["/root_a".as_ref()], cx).await;
    let project_b = Project::test(fs, ["/root_b".as_ref()], cx).await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a, window, cx));

    let workspace_a = multi_workspace.read_with(cx, |mw, cx| {
        assert!(
            mw.project_groups(cx).is_empty(),
            "sidebar-closed setup should start with no retained project groups"
        );
        mw.workspace().clone()
    });
    assert!(
        workspace_a.read_with(cx, |workspace, _cx| workspace.session_id().is_some()),
        "initial active workspace should start attached to the session"
    );

    let workspace_b = multi_workspace.update_in(cx, |mw, window, cx| {
        mw.test_add_workspace(project_b, window, cx)
    });
    cx.run_until_parked();

    multi_workspace.read_with(cx, |mw, cx| {
        assert_eq!(
            mw.workspace().entity_id(),
            workspace_b.entity_id(),
            "the new workspace should become active"
        );
        assert_eq!(
            mw.workspaces().count(),
            2,
            "the previous active workspace should remain open after switching with the sidebar closed"
        );
        assert_eq!(mw.project_groups(cx).len(), 2);
    });

    assert!(
        workspace_a.read_with(cx, |workspace, _cx| workspace.session_id().is_some()),
        "the previous active workspace should remain attached when switching away with the sidebar closed"
    );
}

#[gpui::test]
async fn test_remote_project_root_dir_changes_update_groups(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/root_a", json!({ "file.txt": "" })).await;
    fs.insert_tree("/local_b", json!({ "file.txt": "" })).await;
    let project_a = Project::test(fs.clone(), ["/root_a".as_ref()], cx).await;
    let project_b = Project::test(fs.clone(), ["/local_b".as_ref()], cx).await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a, window, cx));

    multi_workspace.update(cx, |mw, cx| {
        mw.open_sidebar(cx);
    });
    cx.run_until_parked();

    let workspace_b = multi_workspace.update_in(cx, |mw, window, cx| {
        let workspace = cx.new(|cx| Workspace::test_new(project_b.clone(), window, cx));
        let key = workspace.read(cx).project_group_key(cx);
        mw.activate_provisional_workspace(workspace.clone(), key, window, cx);
        workspace
    });
    cx.run_until_parked();

    multi_workspace.read_with(cx, |mw, _cx| {
        assert_eq!(
            mw.workspace().entity_id(),
            workspace_b.entity_id(),
            "registered workspace should become active"
        );
    });

    let initial_key = project_b.read_with(cx, |p, cx| p.project_group_key(cx));
    multi_workspace.read_with(cx, |mw, _cx| {
        let keys = mw.project_group_keys();
        assert!(
            keys.contains(&initial_key),
            "project groups should contain the initial key for the registered workspace"
        );
    });

    let remote_worktree = project_b.update(cx, |project, cx| {
        project.add_test_remote_worktree("/remote/project", cx)
    });
    cx.run_until_parked();

    let worktree_id = remote_worktree.read_with(cx, |wt, _| wt.id().to_proto());
    remote_worktree.update(cx, |worktree, _cx| {
        worktree
            .as_remote()
            .unwrap()
            .update_from_remote(proto::UpdateWorktree {
                project_id: 0,
                worktree_id,
                abs_path: "/remote/project".to_string(),
                root_name: "project".to_string(),
                updated_entries: vec![proto::Entry {
                    id: 1,
                    is_dir: true,
                    path: "".to_string(),
                    inode: 1,
                    mtime: Some(proto::Timestamp {
                        seconds: 0,
                        nanos: 0,
                    }),
                    is_ignored: false,
                    is_hidden: false,
                    is_external: false,
                    is_fifo: false,
                    size: None,
                    canonical_path: None,
                    is_unloaded: false,
                }],
                removed_entries: vec![],
                scan_id: 1,
                is_last_update: true,
                updated_repositories: vec![],
                removed_repositories: vec![],
                root_repo_common_dir: None,
                root_repo_is_linked_worktree: false,
            });
    });
    cx.run_until_parked();

    let updated_key = project_b.read_with(cx, |p, cx| p.project_group_key(cx));
    assert_ne!(
        initial_key, updated_key,
        "remote worktree update should change the project group key"
    );

    multi_workspace.read_with(cx, |mw, _cx| {
        let keys = mw.project_group_keys();
        assert!(
            keys.contains(&updated_key),
            "project groups should contain the updated key after remote change; got {keys:?}"
        );
        assert!(
            !keys.contains(&initial_key),
            "project groups should no longer contain the stale initial key; got {keys:?}"
        );
    });
}

#[gpui::test]
async fn test_open_project_closes_empty_workspace_but_not_non_empty_ones(cx: &mut TestAppContext) {
    init_test(cx);
    let app_state = cx.update(AppState::test);
    let fs = app_state.fs.as_fake();
    fs.insert_tree(path!("/project_a"), json!({ "file_a.txt": "" }))
        .await;
    fs.insert_tree(path!("/project_b"), json!({ "file_b.txt": "" }))
        .await;

    // Start with an empty (no-worktrees) workspace.
    let project = Project::test(app_state.fs.clone(), [], cx).await;
    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
    cx.run_until_parked();

    window
        .update(cx, |mw, _window, cx| mw.open_sidebar(cx))
        .unwrap();
    cx.run_until_parked();

    let empty_workspace = window
        .read_with(cx, |mw, _| mw.workspace().clone())
        .unwrap();
    let cx = &mut VisualTestContext::from_window(window.into(), cx);

    // Add a dirty untitled item to the empty workspace.
    let dirty_item = cx.new(|cx| TestItem::new(cx).with_dirty(true));
    empty_workspace.update_in(cx, |workspace, window, cx| {
        workspace.add_item_to_active_pane(Box::new(dirty_item.clone()), None, true, window, cx);
    });

    // Opening a project while the lone empty workspace has unsaved
    // changes prompts the user.
    let open_task = window
        .update(cx, |mw, window, cx| {
            mw.open_project(
                vec![PathBuf::from(path!("/project_a"))],
                OpenMode::Activate,
                window,
                cx,
            )
        })
        .unwrap();
    cx.run_until_parked();

    // Cancelling keeps the empty workspace.
    assert!(cx.has_pending_prompt(),);
    cx.simulate_prompt_answer("Cancel");
    cx.run_until_parked();
    assert_eq!(open_task.await.unwrap(), empty_workspace);
    window
        .read_with(cx, |mw, _cx| {
            assert_eq!(mw.workspaces().count(), 1);
            assert_eq!(mw.workspace(), &empty_workspace);
            assert_eq!(mw.project_group_keys(), vec![]);
        })
        .unwrap();

    // Discarding the unsaved changes closes the empty workspace
    // and opens the new project in its place.
    let open_task = window
        .update(cx, |mw, window, cx| {
            mw.open_project(
                vec![PathBuf::from(path!("/project_a"))],
                OpenMode::Activate,
                window,
                cx,
            )
        })
        .unwrap();
    cx.run_until_parked();

    assert!(cx.has_pending_prompt(),);
    cx.simulate_prompt_answer("Don't Save");
    cx.run_until_parked();

    let workspace_a = open_task.await.unwrap();
    assert_ne!(workspace_a, empty_workspace);

    window
        .read_with(cx, |mw, _cx| {
            assert_eq!(mw.workspaces().count(), 1);
            assert_eq!(mw.workspace(), &workspace_a);
            assert_eq!(
                mw.project_group_keys(),
                vec![ProjectGroupKey::new(
                    None,
                    PathList::new(&[path!("/project_a")])
                )]
            );
        })
        .unwrap();
    assert!(
        empty_workspace.read_with(cx, |workspace, _cx| workspace.session_id().is_none()),
        "the detached empty workspace should no longer be attached to the session",
    );

    let dirty_item = cx.new(|cx| TestItem::new(cx).with_dirty(true));
    workspace_a.update_in(cx, |workspace, window, cx| {
        workspace.add_item_to_active_pane(Box::new(dirty_item.clone()), None, true, window, cx);
    });

    // Opening another project does not close the existing project or prompt.
    let workspace_b = window
        .update(cx, |mw, window, cx| {
            mw.open_project(
                vec![PathBuf::from(path!("/project_b"))],
                OpenMode::Activate,
                window,
                cx,
            )
        })
        .unwrap()
        .await
        .unwrap();
    cx.run_until_parked();

    assert!(!cx.has_pending_prompt());
    assert_ne!(workspace_b, workspace_a);
    window
        .read_with(cx, |mw, _cx| {
            assert_eq!(mw.workspaces().count(), 2);
            assert_eq!(mw.workspace(), &workspace_b);
            assert_eq!(
                mw.project_group_keys(),
                vec![
                    ProjectGroupKey::new(None, PathList::new(&[path!("/project_b")])),
                    ProjectGroupKey::new(None, PathList::new(&[path!("/project_a")]))
                ]
            );
        })
        .unwrap();
    assert!(workspace_a.read_with(cx, |workspace, _cx| workspace.session_id().is_some()),);
}

#[gpui::test]
async fn test_close_workspace_with_remote_neighbor_does_not_create_local_workspace(
    cx: &mut TestAppContext,
) {
    // Regression test: closing a workspace whose neighboring group is
    // remote with no existing workspace should not create a local
    // workspace with the remote paths.
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/root_a", json!({ "file.txt": "" })).await;
    let project_a = Project::test(fs, ["/root_a".as_ref()], cx).await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a, window, cx));

    multi_workspace.update(cx, |mw, cx| {
        mw.open_sidebar(cx);
    });
    cx.run_until_parked();

    // Add a mock-remote group with no workspace as the second group.
    let remote_key = ProjectGroupKey::new(
        Some(RemoteConnectionOptions::Mock(
            remote::MockConnectionOptions { id: 1 },
        )),
        PathList::new(&[PathBuf::from("/remote/project")]),
    );
    multi_workspace.update(cx, |mw, _cx| {
        mw.test_add_project_group(ProjectGroup {
            key: remote_key.clone(),
            workspaces: Vec::new(),
            expanded: true,
        });
    });

    let workspace_a = multi_workspace.read_with(cx, |mw, _cx| mw.workspace().clone());

    // Close workspace A. The neighbor is the remote group with no workspace.
    // The fix should skip find_or_create_local_workspace and fall through
    // to creating an empty workspace instead.
    multi_workspace
        .update_in(cx, |mw, window, cx| {
            mw.remove(
                [workspace_a.clone()],
                RemovalIntent::CloseProject,
                window,
                cx,
            )
        })
        .await
        .expect("close_workspace should succeed");

    cx.run_until_parked();

    multi_workspace.update(cx, |mw, cx| {
        // The active workspace should NOT be a local workspace with the
        // remote paths. It should be an empty workspace (no worktrees).
        let workspaces: Vec<_> = mw.workspaces().cloned().collect();
        for ws in &workspaces {
            let key = ws.read(cx).project_group_key(cx);
            assert!(
                key.host().is_some()
                    || key.path_list().paths() != [PathBuf::from("/remote/project")],
                "remote neighbor should not have created a local workspace"
            );
        }
    });
}

#[gpui::test]
async fn test_remove_project_group_with_remote_neighbor_does_not_create_local_workspace(
    cx: &mut TestAppContext,
) {
    // Regression test: removing a project group whose neighboring group is
    // remote with no workspace should not create a local workspace with
    // the remote paths.
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/root_a", json!({ "file.txt": "" })).await;
    let project_a = Project::test(fs, ["/root_a".as_ref()], cx).await;

    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project_a.clone(), window, cx));

    multi_workspace.update(cx, |mw, cx| {
        mw.open_sidebar(cx);
    });
    cx.run_until_parked();

    let key_a = project_a.read_with(cx, |p, cx| p.project_group_key(cx));

    // Add a mock-remote group with no workspace.
    let remote_key = ProjectGroupKey::new(
        Some(RemoteConnectionOptions::Mock(
            remote::MockConnectionOptions { id: 1 },
        )),
        PathList::new(&[PathBuf::from("/remote/project")]),
    );
    multi_workspace.update(cx, |mw, _cx| {
        mw.test_add_project_group(ProjectGroup {
            key: remote_key.clone(),
            workspaces: Vec::new(),
            expanded: true,
        });
    });

    // Remove the local group A. The neighbor is the remote group with no
    // workspace. The fix should skip find_or_create_local_workspace and
    // fall through to creating an empty workspace.
    multi_workspace
        .update_in(cx, |mw, window, cx| {
            mw.remove_project_group(&key_a, window, cx)
        })
        .await
        .expect("remove_project_group should succeed");

    cx.run_until_parked();

    multi_workspace.update(cx, |mw, cx| {
        let workspaces: Vec<_> = mw.workspaces().cloned().collect();
        for ws in &workspaces {
            let key = ws.read(cx).project_group_key(cx);
            assert!(
                key.host().is_some() || key.path_list().paths() != [PathBuf::from("/remote/project")],
                "remote neighbor should not have created a local workspace after remove_project_group"
            );
        }
    });
}

#[gpui::test]
async fn test_nearest_retained_workspace(cx: &mut TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/project-a", json!({})).await;
    fs.insert_tree("/project-b", json!({})).await;
    fs.insert_tree("/project-c", json!({})).await;
    fs.insert_tree("/project-d", json!({})).await;

    // These two projects create separate workspaces in the same project group. The second
    // workspace is activated after the first, making it the group's last active workspace.
    let project_a_1 = Project::test(fs.clone(), ["/project-a".as_ref()], cx).await;
    let project_a_2 = Project::test(fs.clone(), ["/project-a".as_ref()], cx).await;
    let project_b = Project::test(fs.clone(), ["/project-b".as_ref()], cx).await;
    let project_c = Project::test(fs.clone(), ["/project-c".as_ref()], cx).await;
    let project_d = Project::test(fs, ["/project-d".as_ref()], cx).await;
    let key_a = project_a_1.read_with(cx, |project, cx| project.project_group_key(cx));
    let key_b = project_b.read_with(cx, |project, cx| project.project_group_key(cx));
    let key_c = project_c.read_with(cx, |project, cx| project.project_group_key(cx));
    let key_d = project_d.read_with(cx, |project, cx| project.project_group_key(cx));

    let (multi_workspace, cx) = setup_multi_workspace(
        &[project_a_1, project_a_2, project_b, project_c, project_d],
        cx,
    );

    multi_workspace.update(cx, |multi_workspace, cx| {
        assert_eq!(
            multi_workspace.project_group_keys(),
            vec![key_d.clone(), key_c.clone(), key_b.clone(), key_a.clone()],
            "new project groups should be inserted before existing groups"
        );

        let group_c_index = multi_workspace
            .project_groups(cx)
            .iter()
            .position(|project_group| project_group.key == key_c)
            .expect("project group for project-c should exist");
        let workspace_b = multi_workspace
            .workspaces_for_project_group(&key_b, cx)
            .next()
            .cloned()
            .expect("workspace for project-b should exist");
        let workspace_d = multi_workspace
            .workspaces_for_project_group(&key_d, cx)
            .next()
            .cloned()
            .expect("workspace for project-d should exist");
        let retained_workspaces_a = multi_workspace
            .workspaces_for_project_group(&key_a, cx)
            .collect::<Vec<_>>();
        assert_eq!(
            retained_workspaces_a.len(),
            2,
            "project group A should retain both workspaces"
        );
        let workspace_a_1 = retained_workspaces_a
            .into_iter()
            .next()
            .cloned()
            .expect("project group A should have a retained workspace");
        let workspace_a_2 = multi_workspace
            .last_active_workspace_for_group(&key_a, cx)
            .expect("project group A should have a last active workspace");
        assert_ne!(
            workspace_a_1, workspace_a_2,
            "project group A's last active workspace should differ from its first retained workspace"
        );

        // Since Project Group B is the one after C, it is preferred over
        // Project Group D, even if they're at the same distance.
        assert_eq!(
            multi_workspace.nearest_retained_workspace(group_c_index, &[], cx),
            Some(workspace_b.clone()),
            "the following project group should be preferred at equal distance"
        );

        // With Project Group B being excluded, Project Group D is picked as it
        // is the one with the smallest distance.
        assert_eq!(
            multi_workspace.nearest_retained_workspace(
                group_c_index,
                std::slice::from_ref(&workspace_b),
                cx,
            ),
            Some(workspace_d.clone()),
            "the preceding project group should be used when the following workspace is excluded"
        );

        // With both adjacent Project Groups excluded, the search expands and
        // reaches Project A at distance 2 and prefers its last active workspace (A2)
        // over its first retained workspace (A1).
        assert_eq!(
            multi_workspace.nearest_retained_workspace(
                group_c_index,
                &[workspace_b.clone(), workspace_d.clone()],
                cx
            ),
            Some(workspace_a_2.clone()),
            "the farther group's last active workspace should be preferred"
        );

        // With the group's most recently activated workspace excluded, the
        // search falls back to the member activated before it.
        assert_eq!(
            multi_workspace.nearest_retained_workspace(
                group_c_index,
                &[
                    workspace_b.clone(),
                    workspace_d.clone(),
                    workspace_a_2.clone()
                ],
                cx
            ),
            Some(workspace_a_1.clone()),
            "the previously activated workspace should be used when the last active one is excluded"
        );

        // Excluding every neighboring workspace exhausts the search.
        assert_eq!(
            multi_workspace.nearest_retained_workspace(
                group_c_index,
                &[
                    workspace_b,
                    workspace_d,
                    workspace_a_1,
                    workspace_a_2,
                ],
                cx
            ),
            None,
            "no workspace should be returned when every candidate is excluded"
        );
    });
}

#[gpui::test]
async fn test_nearest_retained_workspace_skips_disconnected_workspace(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree("/project-a", json!({})).await;
    fs.insert_tree("/project-b", json!({})).await;

    let project_a = Project::test(fs.clone(), ["/project-a".as_ref()], cx).await;
    let project_b = Project::test(fs, ["/project-b".as_ref()], cx).await;
    let key_a = project_a.read_with(cx, |project, cx| project.project_group_key(cx));
    let (multi_workspace, cx) = setup_multi_workspace(&[project_a.clone(), project_b.clone()], cx);

    project_b.update(cx, |project, cx| {
        project.mark_as_collab_for_testing();
        project.disconnected_from_host(cx);
    });
    cx.run_until_parked();

    multi_workspace.update(cx, |multi_workspace, cx| {
        let group_a_index = multi_workspace
            .project_groups(cx)
            .iter()
            .position(|group| group.key == key_a)
            .expect("project group A should exist");

        assert_eq!(
            multi_workspace.nearest_retained_workspace(group_a_index, &[], cx),
            None,
            "a disconnected workspace should not be selected as a fallback"
        );
    });
}

#[gpui::test]
async fn move_project_keeps_every_linked_root_and_pinned_draft(cx: &mut TestAppContext) {
    init_test(cx);
    cx.update(|cx| {
        cx.set_global(db::AppDatabase::test_new());
        register_serializable_item::<TestItem>(cx);
    });
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/other"), json!({"keep": ""})).await;
    fs.insert_tree(path!("/checkout"), json!({
        ".git":{"worktrees":{"feature":{"commondir":"../../","HEAD":"ref: refs/heads/feature"}}},
        "main.rs":"base"
    })).await;
    fs.insert_tree(
        path!("/feature"),
        json!({
            ".git": format!("gitdir: {}",path!("/checkout/.git/worktrees/feature")),
            "main.rs":"base"
        }),
    )
    .await;
    fs.add_linked_worktree_for_repo(
        Path::new(path!("/checkout/.git")),
        false,
        git::repository::Worktree {
            path: PathBuf::from(path!("/feature")),
            ref_name: Some("refs/heads/feature".into()),
            sha: "fixture".into(),
            is_main: false,
            is_bare: false,
        },
    )
    .await;
    let other = Project::test(fs.clone(), [Path::new(path!("/other"))], cx).await;
    let main = Project::test(fs.clone(), [Path::new(path!("/checkout"))], cx).await;
    let feature = Project::test(fs, [Path::new(path!("/feature"))], cx).await;
    for project in [&main, &feature] {
        project
            .update(cx, |project, cx| project.git_scans_complete(cx))
            .await;
    }
    let key = main.read_with(cx, |project, cx| project.project_group_key(cx));
    assert_eq!(
        key,
        feature.read_with(cx, |project, cx| project.project_group_key(cx))
    );
    let (source, cx) = setup_multi_workspace(&[other.clone(), main, feature], cx);
    let original = source.read_with(cx, |multi, cx| {
        assert_eq!(multi.project_group_keys().len(), 2);
        multi
            .workspaces_for_project_group(&key, cx)
            .cloned()
            .collect::<Vec<_>>()
    });
    assert_eq!(original.len(), 2);
    for (index, workspace) in original.iter().enumerate() {
        workspace.update_in(cx, |workspace, window, cx| {
            let item = cx.new(|cx| {
                let mut item = TestItem::new(cx)
                    .with_label("main.rs")
                    .with_dirty(true)
                    .with_serialize(|| Some(Task::ready(Ok(()))));
                item.state = format!("draft {index}");
                item
            });
            workspace.add_item_to_active_pane(Box::new(item), None, false, window, cx);
            workspace
                .active_pane()
                .update(cx, |pane, _| pane.set_pinned_count(1));
        });
    }
    cx.run_until_parked();
    let source_window = cx.update(|window, _| window.window_handle());
    let moved = source.update_in(cx, |multi, window, cx| {
        multi.open_project_group_in_new_window(&key, window, cx)
    });
    cx.run_until_parked();
    assert!(!cx.has_pending_prompt());
    moved.await.expect("transfer");
    cx.run_until_parked();
    let target = cx
        .windows()
        .into_iter()
        .find(|handle| *handle != source_window)
        .and_then(|window| window.downcast::<MultiWorkspace>())
        .expect("second window");
    target
        .read_with(&*cx, |multi, cx| {
            assert_eq!(multi.workspaces().count(), 2, "lost a linked workspace");
            assert_eq!(multi.workspaces_for_project_group(&key, cx).count(), 2);
            for (index, source) in original.iter().enumerate() {
                let roots = source.read(cx).root_paths(cx);
                let workspace = multi
                    .workspaces()
                    .find(|workspace| workspace.read(cx).root_paths(cx) == roots)
                    .expect("same physical roots");
                assert_ne!(workspace, source);
                let workspace = workspace.read(cx);
                let item = workspace.active_item_as::<TestItem>(cx).expect("draft");
                assert_eq!(item.read(cx).state, format!("draft {index}"));
                assert!(item.read(cx).is_dirty);
                assert_eq!(workspace.active_pane().read(cx).pinned_count(), 1);
            }
        })
        .expect("read new window");
    source.read_with(cx, |multi, cx| {
        assert_eq!(multi.workspaces().count(), 1);
        assert_eq!(multi.workspace().read(cx).project(), &other);
        assert!(!multi.project_group_keys().contains(&key));
    });
}

#[gpui::test]
async fn move_project_rejects_failed_item_serialization_before_removing_source(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    cx.update(|cx| {
        cx.set_global(db::AppDatabase::test_new());
        register_serializable_item::<TestItem>(cx);
    });
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/stay"), json!({})).await;
    fs.insert_tree(path!("/move"), json!({"a":""})).await;
    let stay = Project::test(fs.clone(), [Path::new(path!("/stay"))], cx).await;
    let moving = Project::test(fs, [Path::new(path!("/move"))], cx).await;
    let key = moving.read_with(cx, |project, cx| project.project_group_key(cx));
    let (source, cx) = setup_multi_workspace(&[stay, moving], cx);
    let workspace = source.read_with(cx, |multi, _| multi.workspace().clone());
    let item = cx.new(|cx| {
        TestItem::new(cx)
            .with_label("a")
            .with_serialize(|| Some(Task::ready(Err(anyhow::anyhow!("test write failed")))))
    });
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.add_item_to_active_pane(Box::new(item.clone()), None, true, window, cx);
    });
    cx.run_until_parked();
    let result = source
        .update_in(cx, |multi, window, cx| {
            multi.open_project_group_in_new_window(&key, window, cx)
        })
        .await;
    assert!(result.is_err(), "a failed snapshot cannot be moved");
    cx.run_until_parked();
    assert_eq!(cx.windows().len(), 1);
    source.read_with(cx, |multi, cx| {
        assert_eq!(multi.workspace(), &workspace);
        assert_eq!(multi.workspaces_for_project_group(&key, cx).count(), 1);
        assert_eq!(
            workspace.read(cx).active_item_as::<TestItem>(cx),
            Some(item)
        );
    });
}

struct PendingMove<'a> {
    source: Entity<MultiWorkspace>,
    original: Entity<Workspace>,
    item: Entity<TestItem>,
    key: ProjectGroupKey,
    task: Task<Result<()>>,
    release: futures::channel::oneshot::Sender<Result<()>>,
    cx: &'a mut VisualTestContext,
}

async fn pending_move(cx: &mut TestAppContext) -> PendingMove<'_> {
    init_test(cx);
    cx.update(|cx| cx.set_global(db::AppDatabase::test_new()));
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/stay"), json!({"other":""})).await;
    fs.insert_tree(path!("/move"), json!({"a":""})).await;
    let stay = Project::test(fs.clone(), [Path::new(path!("/stay"))], cx).await;
    let moving = Project::test(fs, [Path::new(path!("/move"))], cx).await;
    let key = moving.read_with(cx, |project, cx| project.project_group_key(cx));
    let (source, cx) = setup_multi_workspace(&[stay, moving], cx);
    let original = source.read_with(cx, |multi, _| multi.workspace().clone());
    let item = cx.new(|cx| TestItem::new(cx).with_dirty(true).with_label("a"));
    original.update_in(cx, |workspace, window, cx| {
        workspace.add_item_to_active_pane(Box::new(item.clone()), None, true, window, cx);
    });
    let (release, wait) = futures::channel::oneshot::channel::<Result<()>>();
    let wait = std::cell::Cell::new(Some(wait));
    let observer = cx.update(|_, cx| {
        cx.observe_new(move |workspace: &mut Workspace, _, cx| {
            if workspace.persistence_suspended() {
                assert_eq!(workspace.database_id(), None);
                let wait = wait.take().expect("only one provisional workspace");
                workspace.set_panels_task(cx.spawn(async move |_, _| wait.await?));
            }
        })
    });
    let task = source.update_in(cx, |multi, window, cx| {
        multi.open_project_group_in_new_window(&key, window, cx)
    });
    cx.run_until_parked();
    assert_eq!(cx.windows().len(), 2);
    assert!(!task.is_ready());
    source.read_with(cx, |multi, cx| {
        assert_eq!(multi.workspace(), &original);
        assert!(multi.is_workspace_retained(&original));
        assert_eq!(
            original.read(cx).active_item_as::<TestItem>(cx),
            Some(item.clone())
        );
    });
    drop(observer);
    PendingMove {
        source,
        original,
        item,
        key,
        task,
        release,
        cx,
    }
}

#[gpui::test]
async fn move_project_rolls_back_panel_failure_and_allows_retry(cx: &mut TestAppContext) {
    let PendingMove {
        source,
        original,
        item,
        key,
        task,
        release,
        cx,
    } = pending_move(cx).await;
    let duplicate = source.update_in(cx, |multi, window, cx| {
        multi.open_project_group_in_new_window(&key, window, cx)
    });
    assert!(duplicate.await.is_err());
    release
        .send(Err(anyhow::anyhow!("injected panel error")))
        .expect("notify");
    assert!(task.await.is_err());
    cx.run_until_parked();
    assert_eq!(cx.windows().len(), 1);
    source.read_with(cx, |multi, cx| {
        assert_eq!(multi.workspace(), &original);
        assert!(multi.is_workspace_retained(&original));
        assert_eq!(original.read(cx).active_item_as::<TestItem>(cx), Some(item));
    });
    source
        .update_in(cx, |multi, window, cx| {
            multi.open_project_group_in_new_window(&key, window, cx)
        })
        .await
        .expect("retry");
    cx.run_until_parked();
    assert_eq!(cx.windows().len(), 2);
}

#[gpui::test]
async fn move_project_preserves_a_later_edit(cx: &mut TestAppContext) {
    let PendingMove {
        source,
        original,
        item,
        task,
        release,
        cx,
        ..
    } = pending_move(cx).await;
    item.update(cx, |item, cx| item.set_state("later text".into(), cx));
    release.send(Ok(())).expect("notify");
    assert!(task.await.is_err());
    cx.run_until_parked();
    assert_eq!(cx.windows().len(), 1);
    source.read_with(cx, |multi, cx| {
        assert_eq!(multi.workspace(), &original);
        assert_eq!(item.read(cx).state, "later text");
        assert!(item.read(cx).is_dirty);
    });
}

#[gpui::test]
async fn move_project_cancellation_releases_hidden_window_during_loading(cx: &mut TestAppContext) {
    let PendingMove {
        source,
        original,
        task,
        release,
        cx,
        ..
    } = pending_move(cx).await;
    drop(task);
    cx.run_until_parked();
    assert_eq!(cx.windows().len(), 1);
    assert!(release.is_canceled());
    source.read_with(cx, |multi, _| assert_eq!(multi.workspace(), &original));
}

#[gpui::test]
async fn move_project_keeps_provisional_windows_out_of_lookups(cx: &mut TestAppContext) {
    let PendingMove {
        source,
        original,
        task,
        release,
        cx,
        ..
    } = pending_move(cx).await;
    let store = original.read_with(&*cx, |workspace, _| {
        workspace.app_state.workspace_store.clone()
    });
    let source_id = cx.update(|window, _| window.window_handle().window_id());
    source.read_with(&*cx, |_, cx| {
        let windows = workspace_windows_for_location(&SerializedWorkspaceLocation::Local, cx)
            .collect::<Vec<_>>();
        assert_eq!(
            windows.len(),
            1,
            "a hidden window must not accept open requests"
        );
        assert_eq!(
            windows.first().map(|handle| handle.window_id()),
            Some(source_id)
        );
        assert_eq!(store.read(cx).workspaces().count(), 1);
    });
    release.send(Ok(())).expect("complete");
    task.await.expect("move");
    cx.run_until_parked();
    let new_owner = store.read_with(&*cx, |store, _| {
        let mut owners = store.workspaces().filter_map(|weak| weak.upgrade());
        let moved = owners.next().expect("replacement registered");
        assert!(owners.next().is_none());
        moved
    });
    assert_ne!(new_owner, original);
    source.read_with(&*cx, |multi, _| {
        assert!(!multi.is_workspace_retained(&original))
    });
}

#[gpui::test]
async fn move_project_handles_source_window_closing_during_preparation(cx: &mut TestAppContext) {
    let PendingMove {
        task, release, cx, ..
    } = pending_move(cx).await;
    cx.update(|window, _| window.remove_window());
    cx.run_until_parked();
    assert!(task.is_ready());
    assert!(task.await.is_err());
    assert!(release.is_canceled());
    assert!(cx.windows().is_empty());
}

#[gpui::test]
async fn move_project_opens_an_unloaded_local_group_before_removing_the_row(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    cx.update(|cx| cx.set_global(db::AppDatabase::test_new()));
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/stay"), json!({})).await;
    fs.insert_tree(path!("/unloaded"), json!({"file":""})).await;
    let stay = Project::test(fs, [Path::new(path!("/stay"))], cx).await;
    let (source, cx) = setup_multi_workspace(std::slice::from_ref(&stay), cx);
    for (path, exists) in [(path!("/missing"), false), (path!("/unloaded"), true)] {
        let key = ProjectGroupKey::new(None, PathList::new(&[PathBuf::from(path)]));
        let task = source.update_in(cx, |multi, window, cx| {
            multi.test_add_project_group(ProjectGroup {
                key: key.clone(),
                workspaces: Vec::new(),
                expanded: false,
            });
            multi.open_project_group_in_new_window(&key, window, cx)
        });
        let result = task.await;
        cx.run_until_parked();
        assert_eq!(result.is_ok(), exists, "{result:?}");
        assert_eq!(cx.windows().len(), if exists { 2 } else { 1 });
        source.read_with(&*cx, |multi, cx| {
            assert_eq!(multi.workspace().read(cx).project(), &stay);
            assert_eq!(multi.project_group_keys().contains(&key), !exists);
        });
    }
}

#[gpui::test]
async fn move_project_hands_off_one_durable_owner_and_the_split_layout(cx: &mut TestAppContext) {
    init_test(cx);
    let db = cx.update(|cx| {
        cx.set_global(db::AppDatabase::test_new());
        register_serializable_item::<TestItem>(cx);
        WorkspaceDb::global(cx)
    });
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/main"), json!({"file":""})).await;
    let project = Project::test(fs, [Path::new(path!("/main"))], cx).await;
    let key = project.read_with(cx, |project, cx| project.project_group_key(cx));
    let id = db.next_id().await.expect("allocate workspace");
    let (source, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let old = source.read_with(&*cx, |multi, _| multi.workspace().clone());
    let tab = old.update_in(cx, |workspace, window, cx| {
        workspace.database_id = Some(id);
        let first = workspace.active_pane().clone();
        let tab = cx.new(|cx| {
            TestItem::new_deserialized(id, cx)
                .with_label("draft")
                .with_project_items(&[crate::item::test::TestProjectItem::new(1, "file", cx)])
                .with_dirty(true)
        });
        workspace.add_item_to_active_pane(Box::new(tab.clone()), None, true, window, cx);
        let preview = cx.new(|cx| TestItem::new_deserialized(id, cx).with_label("preview"));
        workspace.add_item_to_active_pane(Box::new(preview.clone()), None, true, window, cx);
        first.update(cx, |pane, cx| {
            pane.set_pinned_count(1);
            pane.set_preview_item_id(Some(preview.entity_id()), cx);
        });
        workspace.split_pane_without_focus(first, SplitDirection::Right, window, cx);
        tab
    });
    cx.run_until_parked();
    let source_id = cx.update(|window, _| window.window_handle().window_id());
    source
        .update_in(cx, |multi, window, cx| {
            assert!(!multi.is_workspace_retained(&old));
            multi.open_project_group_in_new_window(&key, window, cx)
        })
        .await
        .expect("move unpinned project");
    cx.run_until_parked();
    let destination = cx
        .windows()
        .into_iter()
        .find(|handle| handle.window_id() != source_id)
        .and_then(|handle| handle.downcast::<MultiWorkspace>())
        .expect("destination");
    let target = destination
        .read_with(&*cx, |multi, _| multi.workspace().clone())
        .expect("active project");
    let target_tab_id = target.read_with(&*cx, |workspace, cx| {
        assert_eq!(workspace.database_id(), Some(id));
        assert_eq!(workspace.center.panes().len(), 2);
        let pane = workspace.active_pane.read(cx);
        assert_eq!(pane.pinned_count(), 1);
        assert_eq!(pane.preview_item_idx(), Some(1));
        let restored = pane
            .items()
            .next()
            .and_then(|item| item.downcast::<TestItem>())
            .expect("draft");
        assert_eq!(restored.read(cx).workspace_id, Some(id));
        assert!(restored.read(cx).is_dirty);
        restored.entity_id().as_u64()
    });
    old.update_in(cx, |workspace, window, cx| {
        assert!(workspace.persistence_suspended());
        assert!(workspace.database_id().is_none());
        assert!(tab.read(cx).workspace_id.is_none());
        workspace.flush_serialization(window, cx)
    })
    .await;
    cx.run_until_parked();
    let saved = db.workspace_for_id(id).expect("new owner saved");
    assert_eq!(saved.window_id, Some(destination.window_id().as_u64()));
    let SerializedPaneGroup::Group { children, .. } = saved.center_group else {
        panic!("expected a saved split");
    };
    let Some(SerializedPaneGroup::Pane(first)) = children.first() else {
        panic!("expected first pane");
    };
    assert_eq!(
        first.children.first().map(|item| item.item_id),
        Some(target_tab_id)
    );
    assert_eq!(first.pinned_count, 1);
    assert!(first.children.get(1).is_some_and(|item| item.preview));
    old.update_in(cx, |workspace, window, cx| {
        assert!(tab.can_autosave(cx));
        workspace.deferred_save_items.push(tab.downgrade_item());
        workspace.flush_deferred_saves(window, cx);
        assert_eq!(
            tab.read(cx).save_count,
            0,
            "a retired editor cannot autosave"
        );
    });
    old.update(cx, |_, cx| cx.emit(Event::Activate));
    cx.run_until_parked();
    source.read_with(&*cx, |multi, cx| {
        assert_ne!(multi.workspace(), &old);
        assert!(multi.workspace().read(cx).root_paths(cx).is_empty());
        assert!(!multi.project_group_keys().contains(&key));
    });
}

#[gpui::test]
async fn move_project_refuses_to_overwrite_another_persisted_owner(cx: &mut TestAppContext) {
    init_test(cx);
    let db = cx.update(|cx| {
        cx.set_global(db::AppDatabase::test_new());
        WorkspaceDb::global(cx)
    });
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/conflict"), json!({})).await;
    let project = Project::test(fs, [Path::new(path!("/conflict"))], cx).await;
    let key = project.read_with(cx, |project, cx| project.project_group_key(cx));
    let (source, cx) = setup_multi_workspace(&[project], cx);
    let original = source.read_with(&*cx, |multi, _| multi.workspace().clone());
    let other_id = db.next_id().await.expect("other");
    let original_id = db.next_id().await.expect("source");
    let snapshot = original.update_in(cx, |workspace, window, cx| {
        workspace.database_id = Some(original_id);
        let mut snapshot = workspace.workspace_snapshot(window, cx).expect("snapshot");
        snapshot.id = other_id;
        snapshot.window_id = Some(42);
        snapshot
    });
    db.save_workspace(snapshot).await;
    let before = db.workspace_for_id(other_id).expect("other session");
    let result = source
        .update_in(cx, |multi, window, cx| {
            multi.open_project_group_in_new_window(&key, window, cx)
        })
        .await;
    cx.run_until_parked();
    assert!(result.is_err());
    assert_eq!(cx.windows().len(), 1);
    assert_eq!(db.workspace_for_id(other_id), Some(before));
    source.read_with(&*cx, |multi, cx| {
        assert_eq!(multi.workspace(), &original);
        assert_eq!(original.read(cx).database_id(), Some(original_id));
    });
}

#[gpui::test]
async fn move_project_aborts_partial_saved_tabs_without_losing_the_saved_record(
    cx: &mut TestAppContext,
) {
    use crate::persistence::model::{SerializedItem, SerializedPane, SerializedPaneGroup};
    init_test(cx);
    let db = cx.update(|cx| {
        cx.set_global(db::AppDatabase::test_new());
        register_serializable_item::<TestItem>(cx);
        WorkspaceDb::global(cx)
    });
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/stay"), json!({})).await;
    fs.insert_tree(path!("/saved"), json!({"test":""})).await;
    let stay = Project::test(fs, [Path::new(path!("/stay"))], cx).await;
    let (source, cx) = setup_multi_workspace(&[stay], cx);
    let key = ProjectGroupKey::new(None, PathList::new(&[PathBuf::from(path!("/saved"))]));
    let id = db.next_id().await.expect("allocated");
    let mut saved = source.update_in(cx, |multi, window, cx| {
        multi.test_add_project_group(ProjectGroup {
            key: key.clone(),
            workspaces: Vec::new(),
            expanded: false,
        });
        multi.workspace().update(cx, |workspace, cx| {
            workspace.database_id = Some(id);
            let mut snapshot = workspace.workspace_snapshot(window, cx).expect("template");
            workspace.database_id = None;
            snapshot.paths = key.path_list().clone();
            snapshot.identity_paths = Some(snapshot.paths.clone());
            snapshot
        })
    });
    for (kind, complete) in [("Missing", false), ("TestItem", true)] {
        saved.center_group = SerializedPaneGroup::Pane(SerializedPane::new(
            vec![
                SerializedItem::new("TestItem", 1, true, false),
                SerializedItem::new(kind, 2, false, true),
            ],
            true,
            1,
        ));
        db.save_workspace(saved.clone()).await;
        let before = db.workspace_for_id(id).expect("prepared saved state");
        let result = source
            .update_in(cx, |multi, window, cx| {
                multi.open_project_group_in_new_window(&key, window, cx)
            })
            .await;
        cx.run_until_parked();
        assert_eq!(result.is_ok(), complete, "{result:?}");
        assert_eq!(cx.windows().len(), if complete { 2 } else { 1 });
        source.read_with(&*cx, |multi, _| {
            assert_eq!(multi.project_group_keys().contains(&key), !complete)
        });
        if !complete {
            assert_eq!(db.workspace_for_id(id), Some(before));
        }
    }
}

#[gpui::test]
async fn move_project_quit_cancels_loading_without_prompting_on_a_hidden_window(
    cx: &mut TestAppContext,
) {
    let PendingMove {
        source,
        original,
        item,
        task,
        release,
        cx,
        ..
    } = pending_move(cx).await;
    item.update(cx, |item, _| item.is_dirty = false);
    let source_window = cx.update(|window, _| {
        window
            .window_handle()
            .downcast::<MultiWorkspace>()
            .expect("root")
    });
    assert!(prepare_windows_to_quit(&[source_window], &mut cx.to_async()).await);
    cx.run_until_parked();
    assert!(
        task.is_ready(),
        "quit left a transferable project in flight"
    );
    assert!(task.await.is_err());
    assert!(release.is_canceled());
    assert_eq!(cx.windows().len(), 1);
    source.read_with(&*cx, |multi, _| assert_eq!(multi.workspace(), &original));
}

#[gpui::test]
async fn move_project_does_not_steal_a_session_rebound_during_loading(cx: &mut TestAppContext) {
    let PendingMove {
        source,
        original,
        key,
        task,
        release,
        cx,
        ..
    } = pending_move(cx).await;
    drop(task);
    cx.run_until_parked();
    assert!(release.is_canceled());
    let db = source.read_with(&*cx, |_, cx| WorkspaceDb::global(cx));
    let id = db.next_id().await.expect("workspace id");
    original.update(cx, |workspace, _| workspace.database_id = Some(id));
    let (finish, wait) = futures::channel::oneshot::channel::<Result<()>>();
    let wait = std::cell::Cell::new(Some(wait));
    let _observer = cx.update(|_, cx| {
        cx.observe_new(move |workspace: &mut Workspace, _, cx| {
            if workspace.persistence_suspended() {
                let wait = wait.take().expect("one provisional window");
                workspace.set_panels_task(cx.spawn(async move |_, _| wait.await?));
            }
        })
    });
    let task = source.update_in(cx, |multi, window, cx| {
        multi.open_project_group_in_new_window(&key, window, cx)
    });
    cx.run_until_parked();
    assert_eq!(cx.windows().len(), 2);
    db.set_session_binding(id, Some("fixture".into()), Some(99))
        .await
        .expect("new binding");
    finish.send(Ok(())).expect("signal");
    assert!(task.await.is_err());
    cx.run_until_parked();
    assert_eq!(cx.windows().len(), 1);
    assert_eq!(
        db.workspace_for_id(id).expect("session").window_id,
        Some(99)
    );
    source.read_with(&*cx, |multi, _| assert_eq!(multi.workspace(), &original));
}

#[gpui::test]
async fn move_project_window_creation_failure_is_retryable(cx: &mut TestAppContext) {
    init_test(cx);
    cx.update(|cx| cx.set_global(db::AppDatabase::test_new()));
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/open"), json!({"draft":""})).await;
    let project = Project::test(fs, [Path::new(path!("/open"))], cx).await;
    let key = project.read_with(cx, |project, cx| project.project_group_key(cx));
    let (source, cx) = setup_multi_workspace(&[project], cx);
    let original = source.read_with(&*cx, |multi, _| multi.workspace().clone());
    let item = original.update_in(cx, |workspace, window, cx| {
        let item = cx.new(|cx| TestItem::new(cx).with_dirty(true).with_label("draft"));
        workspace.add_item_to_active_pane(Box::new(item.clone()), None, true, window, cx);
        item
    });
    let result = source
        .update_in(cx, |multi, window, cx| {
            multi.move_project_group_with(
                &key,
                |_, options, _| {
                    assert!(!options.focus && !options.show);
                    Task::ready(Err(anyhow::anyhow!("injected native allocation failure")))
                },
                true,
                window,
                cx,
            )
        })
        .await;
    assert_eq!(
        result.expect_err("create failed").to_string(),
        "Could not create the destination window"
    );
    cx.run_until_parked();
    assert_eq!(cx.windows().len(), 1);
    source.read_with(&*cx, |multi, cx| {
        assert_eq!(multi.workspace(), &original);
        assert_eq!(original.read(cx).active_item_as::<TestItem>(cx), Some(item));
    });
    source
        .update_in(cx, |multi, window, cx| {
            multi.open_project_group_in_new_window(&key, window, cx)
        })
        .await
        .expect("retry after failed open");
}

#[gpui::test]
async fn move_project_binding_claim_is_atomic_and_rollback_respects_a_newer_writer(
    cx: &mut TestAppContext,
) {
    use crate::persistence::WindowBinding;
    init_test(cx);
    let db = cx.update(|cx| {
        cx.set_global(db::AppDatabase::test_new());
        WorkspaceDb::global(cx)
    });
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/checkout"), json!({})).await;
    let project = Project::test(fs, [Path::new(path!("/checkout"))], cx).await;
    let (source, cx) = setup_multi_workspace(&[project], cx);
    let mut records = Vec::new();
    for path in [path!("/checkout"), path!("/feature")] {
        let id = db.next_id().await.expect("allocated");
        let saved = source.update_in(cx, |multi, window, cx| {
            multi.workspace().update(cx, |workspace, cx| {
                workspace.database_id = Some(id);
                let mut snapshot = workspace.workspace_snapshot(window, cx).expect("snapshot");
                workspace.database_id = None;
                snapshot.paths = PathList::new(&[PathBuf::from(path)]);
                snapshot.session_id = Some("local".into());
                snapshot.window_id = Some(1);
                snapshot
            })
        });
        db.save_workspace(saved.clone()).await;
        records.push(WindowBinding {
            workspace: id,
            session: saved.session_id,
            paths: saved.paths,
        });
    }
    let first = records.first().expect("main").workspace;
    let second = records.last().expect("linked").workspace;
    db.set_session_binding(second, Some("local".into()), Some(3))
        .await
        .expect("race");
    assert!(
        db.move_window_bindings(records.clone(), Some(1), Some(2), false)
            .await
            .is_err()
    );
    assert_eq!(db.workspace_for_id(first).expect("main").window_id, Some(1));
    assert_eq!(
        db.workspace_for_id(second).expect("linked").window_id,
        Some(3)
    );
    db.set_session_binding(second, Some("local".into()), Some(1))
        .await
        .expect("back");
    db.move_window_bindings(records.clone(), Some(1), Some(2), false)
        .await
        .expect("both");
    assert_eq!(db.workspace_for_id(first).expect("main").window_id, Some(2));
    assert_eq!(
        db.workspace_for_id(second).expect("linked").window_id,
        Some(2)
    );
    db.set_session_binding(second, Some("another".into()), Some(4))
        .await
        .expect("newer owner");
    db.move_window_bindings(records, Some(2), Some(1), true)
        .await
        .expect("cancelled");
    assert_eq!(db.workspace_for_id(first).expect("main").window_id, Some(1));
    assert_eq!(
        db.workspace_for_id(second).expect("linked").window_id,
        Some(4)
    );
}

#[gpui::test]
async fn move_project_cannot_acquire_a_different_live_session_before_loading(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    let db = cx.update(|cx| {
        cx.set_global(db::AppDatabase::test_new());
        register_serializable_item::<TestItem>(cx);
        WorkspaceDb::global(cx)
    });
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/occupied"), json!({})).await;
    let project = Project::test(fs, [Path::new(path!("/occupied"))], cx).await;
    let key = project.read_with(cx, |project, cx| project.project_group_key(cx));
    let (source, cx) = setup_multi_workspace(&[project], cx);
    let id = db.next_id().await.expect("id");
    let original = source.read_with(&*cx, |multi, _| multi.workspace().clone());
    let body = std::rc::Rc::new(std::cell::Cell::new("not saved"));
    let mut snapshot = original.update_in(cx, |workspace, window, cx| {
        workspace.database_id = Some(id);
        let bytes = body.clone();
        let item = cx.new(|cx| {
            TestItem::new_deserialized(id, cx)
                .with_dirty(true)
                .with_serialize(move || {
                    bytes.set("source draft");
                    Some(Task::ready(Ok(())))
                })
        });
        workspace.add_item_to_active_pane(Box::new(item), None, true, window, cx);
        workspace.workspace_snapshot(window, cx).expect("snapshot")
    });
    snapshot.window_id = Some(92);
    snapshot.session_id = Some("another".into());
    cx.run_until_parked();
    db.save_workspace(snapshot).await;
    body.set("other session");
    let result = source
        .update_in(cx, |multi, window, cx| {
            multi.open_project_group_in_new_window(&key, window, cx)
        })
        .await;
    assert!(result.is_err());
    cx.run_until_parked();
    assert_eq!(body.get(), "other session");
    assert_eq!(db.workspace_for_id(id).expect("keep").window_id, Some(92));
    assert_eq!(cx.windows().len(), 1);
}

#[gpui::test]
async fn move_project_checks_rebuilt_tab_writes_before_committing(cx: &mut TestAppContext) {
    init_test(cx);
    let db = cx.update(|cx| {
        cx.set_global(db::AppDatabase::test_new());
        register_serializable_item::<TestItem>(cx);
        WorkspaceDb::global(cx)
    });
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/saved"), json!({})).await;
    let project = Project::test(fs, [Path::new(path!("/saved"))], cx).await;
    let key = project.read_with(cx, |project, cx| project.project_group_key(cx));
    let (source, cx) = setup_multi_workspace(&[project], cx);
    let id = db.next_id().await.expect("allocate");
    let old = source.read_with(&*cx, |multi, _| multi.workspace().clone());
    let tab = old.update_in(cx, |workspace, window, cx| {
        workspace.database_id = Some(id);
        let item = cx.new(|cx| {
            TestItem::new_deserialized(id, cx)
                .with_label("memo")
                .with_dirty(true)
                .with_serialize(|| Some(Task::ready(Ok(()))))
        });
        workspace.add_item_to_active_pane(Box::new(item.clone()), None, true, window, cx);
        item
    });
    cx.run_until_parked();
    let source_id = cx.update(|window, _| window.window_handle().window_id().as_u64());
    let _observer = cx.update(|_, cx| {
        cx.observe_new(|item: &mut TestItem, _, cx| {
            let replica = std::mem::replace(item, TestItem::new(cx));
            *item = replica.with_serialize(|| {
                Some(Task::ready(Err(anyhow::anyhow!(
                    "injected destination serialization failure"
                ))))
            });
        })
    });
    let result = source
        .update_in(cx, |multi, window, cx| {
            multi.open_project_group_in_new_window(&key, window, cx)
        })
        .await;
    cx.run_until_parked();
    assert!(result.is_err());
    let saved = db.workspace_for_id(id).expect("preserved");
    assert_eq!(saved.window_id, Some(source_id));
    let SerializedPaneGroup::Pane(pane) = saved.center_group else {
        panic!("single pane")
    };
    assert_eq!(
        pane.children.first().map(|entry| entry.item_id),
        Some(tab.entity_id().as_u64())
    );
    assert_eq!(cx.windows().len(), 1);
    assert!(tab.read_with(&*cx, |tab, _| tab.is_dirty));
}

#[gpui::test]
async fn move_project_preparation_cannot_publish_another_active_entry(cx: &mut TestAppContext) {
    init_test(cx);
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/active"), json!({"selected":"","other":""}))
        .await;
    let project = Project::test(fs, [Path::new(path!("/active"))], cx).await;
    let (source, cx) = setup_multi_workspace(std::slice::from_ref(&project), cx);
    let app = source.read_with(&*cx, |multi, cx| {
        multi.workspace().read(cx).app_state.clone()
    });
    let selected = project.read_with(&*cx, |project, cx| {
        project
            .find_project_path(Path::new(path!("/active/selected")), cx)
            .expect("selected")
    });
    let provisional = cx.update(|window, cx| {
        cx.new(|cx| Workspace::new_for_window(None, project.clone(), app, true, window, cx))
    });
    project.update(cx, |project, cx| {
        project.set_active_path(Some(selected), cx)
    });
    let before = project.read_with(&*cx, |project, _| project.active_entry());
    assert!(before.is_some());
    provisional.update_in(cx, |workspace, window, cx| {
        workspace.active_item_path_changed(true, window, cx)
    });
    assert_eq!(
        project.read_with(&*cx, |project, _| project.active_entry()),
        before
    );
}

#[gpui::test]
async fn move_project_finishing_during_quit_confirmation_still_prompts_for_the_draft(
    cx: &mut TestAppContext,
) {
    let PendingMove {
        task, release, cx, ..
    } = pending_move(cx).await;
    let before = cx.cx.update(workspace_windows_for_quit);
    assert_eq!(before.len(), 1);
    release.send(Ok(())).expect("finish");
    task.await.expect("move during prompt");
    cx.run_until_parked();
    let current = cx.cx.update(workspace_windows_for_quit);
    assert_eq!(current.len(), 2);
    let target = current
        .into_iter()
        .find(|handle| !before.contains(handle))
        .expect("new owner");
    target
        .update(&mut *cx, |_, window, _| window.activate_window())
        .expect("active");
    let quit = cx
        .cx
        .update(|cx| cx.spawn(async move |cx| prepare_windows_to_quit(&before, cx).await));
    cx.run_until_parked();
    assert!(
        cx.has_pending_prompt(),
        "new draft skipped by stale window list"
    );
    cx.simulate_prompt_answer("Cancel");
    assert!(!quit.await);
    target
        .read_with(&*cx, |multi, cx| {
            let draft = multi
                .workspace()
                .read(cx)
                .active_item_as::<TestItem>(cx)
                .expect("draft");
            assert!(draft.read(cx).is_dirty);
        })
        .expect("owner after cancellation");
}

#[gpui::test]
async fn move_project_cancellation_only_releases_its_own_unused_reservation(
    cx: &mut TestAppContext,
) {
    let db = cx.update(|cx| {
        cx.set_global(db::AppDatabase::test_new());
        WorkspaceDb::global(cx)
    });
    let id = db.reserve_transfer_window(12).await.expect("reserve");
    let exists = || {
        db.select_row_bound::<_, WorkspaceId>(db::sqlez_macros::sql!(
            SELECT workspace_id FROM workspaces WHERE workspace_id = ?1
        ))
        .expect("query")(id)
        .expect("read reservation")
        .is_some()
    };
    db.release_transfer_reservation(id, 13)
        .await
        .expect("another move cancelled");
    assert!(exists());
    db.release_transfer_reservation(id, 12)
        .await
        .expect("cancelled");
    assert!(!exists());
    let reused = db.reserve_transfer_window(14).await.expect("reserve");
    db.set_session_binding(reused, Some("owned".into()), Some(14))
        .await
        .expect("claim");
    db.release_transfer_reservation(reused, 14)
        .await
        .expect("stale cleanup");
    assert!(db.workspace_for_id(reused).is_some());
}

#[gpui::test]
async fn move_project_rejects_a_missing_panel_even_if_window_creation_succeeded(
    cx: &mut TestAppContext,
) {
    use crate::dock::test::TestPanel;
    init_test(cx);
    cx.update(|cx| cx.set_global(db::AppDatabase::test_new()));
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(path!("/panels"), json!({})).await;
    let project = Project::test(fs, [Path::new(path!("/panels"))], cx).await;
    let key = project.read_with(cx, |project, cx| project.project_group_key(cx));
    let (source, cx) = setup_multi_workspace(&[project], cx);
    let old = source.read_with(&*cx, |multi, _| multi.workspace().clone());
    let original = old.update_in(cx, |workspace, window, cx| {
        let panel = cx.new(|cx| TestPanel::new(DockPosition::Left, 0, cx));
        workspace.add_panel(panel.clone(), window, cx);
        workspace.open_panel::<TestPanel>(window, cx);
        panel
    });
    cx.run_until_parked();
    let result = source
        .update_in(cx, |multi, window, cx| {
            multi.open_project_group_in_new_window(&key, window, cx)
        })
        .await;
    assert!(
        result.is_err(),
        "target silently dropped an open source panel"
    );
    cx.run_until_parked();
    assert_eq!(cx.windows().len(), 1);
    source.read_with(&*cx, |multi, cx| {
        assert_eq!(multi.workspace(), &old);
        assert_eq!(old.read(cx).panel::<TestPanel>(cx), Some(original));
    });
}
