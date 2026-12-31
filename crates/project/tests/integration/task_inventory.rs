use gpui::{AppContext, Entity, Task, TestAppContext};
use itertools::Itertools;
use paths::tasks_file;
use pretty_assertions::assert_eq;
use serde_json::json;
use settings::SettingsLocation;
use std::path::Path;
use std::sync::Arc;
use task::{ResolvedTask, TaskId};
use util::rel_path::rel_path;

use project::task_store::{TaskSettingsLocation, TaskStore};

use project::{WorktreeId, task_inventory::*};
use test_inventory::*;

mod test_inventory {
    use gpui::{AppContext as _, Entity, Task, TestAppContext};
    use itertools::Itertools;
    use task::TaskContext;
    use worktree::WorktreeId;

    use crate::Inventory;

    use super::TaskSourceKind;

    pub(super) fn task_template_names(
        inventory: &Entity<Inventory>,
        worktree: Option<WorktreeId>,
        cx: &mut TestAppContext,
    ) -> Task<Vec<String>> {
        let new_tasks = inventory.update(cx, |inventory, cx| {
            inventory.list_tasks(None, None, worktree, cx)
        });
        cx.background_spawn(async move {
            new_tasks
                .await
                .into_iter()
                .map(|(_, task)| task.label)
                .sorted()
                .collect()
        })
    }

    pub(super) fn register_task_used(
        inventory: &Entity<Inventory>,
        task_name: &str,
        cx: &mut TestAppContext,
    ) -> Task<()> {
        let tasks = inventory.update(cx, |inventory, cx| {
            inventory.list_tasks(None, None, None, cx)
        });

        let task_name = task_name.to_owned();
        let inventory = inventory.clone();
        cx.spawn(|mut cx| async move {
            let (task_source_kind, task) = tasks
                .await
                .into_iter()
                .find(|(_, task)| task.label == task_name)
                .unwrap_or_else(|| panic!("Failed to find task with name {task_name}"));

            let id_base = task_source_kind.to_id_base();
            inventory.update(&mut cx, |inventory, _| {
                inventory.task_scheduled(
                    task_source_kind.clone(),
                    task.resolve_task(&id_base, &TaskContext::default())
                        .unwrap_or_else(|| panic!("Failed to resolve task with name {task_name}")),
                )
            });
        })
    }

    pub(super) fn register_worktree_task_used(
        inventory: &Entity<Inventory>,
        worktree_id: WorktreeId,
        task_name: &str,
        cx: &mut TestAppContext,
    ) -> Task<()> {
        let tasks = inventory.update(cx, |inventory, cx| {
            inventory.list_tasks(None, None, Some(worktree_id), cx)
        });

        let inventory = inventory.clone();
        let task_name = task_name.to_owned();
        cx.spawn(|mut cx| async move {
            let (task_source_kind, task) = tasks
                .await
                .into_iter()
                .find(|(_, task)| task.label == task_name)
                .unwrap_or_else(|| panic!("Failed to find task with name {task_name}"));
            let id_base = task_source_kind.to_id_base();
            inventory.update(&mut cx, |inventory, _| {
                inventory.task_scheduled(
                    task_source_kind.clone(),
                    task.resolve_task(&id_base, &TaskContext::default())
                        .unwrap_or_else(|| panic!("Failed to resolve task with name {task_name}")),
                );
            });
        })
    }

    pub(super) async fn list_tasks(
        inventory: &Entity<Inventory>,
        worktree: Option<WorktreeId>,
        cx: &mut TestAppContext,
    ) -> Vec<(TaskSourceKind, String)> {
        let task_context = &TaskContext::default();
        inventory
            .update(cx, |inventory, cx| {
                inventory.list_tasks(None, None, worktree, cx)
            })
            .await
            .into_iter()
            .filter_map(|(source_kind, task)| {
                let id_base = source_kind.to_id_base();
                Some((source_kind, task.resolve_task(&id_base, task_context)?))
            })
            .map(|(source_kind, resolved_task)| (source_kind, resolved_task.resolved_label))
            .collect()
    }
}

#[gpui::test]
async fn test_task_list_sorting(cx: &mut TestAppContext) {
    init_test(cx);
    let inventory = cx.update(|cx| Inventory::new(cx));
    let initial_tasks = resolved_task_names(&inventory, None, cx).await;
    assert!(
        initial_tasks.is_empty(),
        "No tasks expected for empty inventory, but got {initial_tasks:?}"
    );
    let initial_tasks = task_template_names(&inventory, None, cx).await;
    assert!(
        initial_tasks.is_empty(),
        "No tasks expected for empty inventory, but got {initial_tasks:?}"
    );
    cx.run_until_parked();
    let expected_initial_state = [
        "1_a_task".to_string(),
        "1_task".to_string(),
        "2_task".to_string(),
        "3_task".to_string(),
    ];

    inventory.update(cx, |inventory, _| {
        inventory
            .update_file_based_tasks(
                TaskSettingsLocation::Global(tasks_file()),
                Some(&mock_tasks_from_names(
                    expected_initial_state.iter().map(|name| name.as_str()),
                )),
            )
            .unwrap();
    });
    assert_eq!(
        task_template_names(&inventory, None, cx).await,
        &expected_initial_state,
    );
    assert_eq!(
        resolved_task_names(&inventory, None, cx).await,
        &expected_initial_state,
        "Tasks with equal amount of usages should be sorted alphanumerically"
    );

    register_task_used(&inventory, "2_task", cx).await;
    assert_eq!(
        task_template_names(&inventory, None, cx).await,
        &expected_initial_state,
    );
    assert_eq!(
        resolved_task_names(&inventory, None, cx).await,
        vec![
            "2_task".to_string(),
            "1_a_task".to_string(),
            "1_task".to_string(),
            "3_task".to_string()
        ],
    );

    register_task_used(&inventory, "1_task", cx).await;
    register_task_used(&inventory, "1_task", cx).await;
    register_task_used(&inventory, "1_task", cx).await;
    register_task_used(&inventory, "3_task", cx).await;
    assert_eq!(
        task_template_names(&inventory, None, cx).await,
        &expected_initial_state,
    );
    assert_eq!(
        resolved_task_names(&inventory, None, cx).await,
        vec![
            "3_task".to_string(),
            "1_task".to_string(),
            "2_task".to_string(),
            "1_a_task".to_string(),
        ],
        "Most recently used task should be at the top"
    );

    let worktree_id = WorktreeId::from_usize(0);
    let local_worktree_location = SettingsLocation {
        worktree_id,
        path: rel_path("foo/.zed"),
    };
    inventory.update(cx, |inventory, _| {
        inventory
            .update_file_based_tasks(
                TaskSettingsLocation::Worktree(local_worktree_location),
                Some(&mock_tasks_from_names(["worktree_task_1"])),
            )
            .unwrap();
    });
    assert_eq!(
        resolved_task_names(&inventory, None, cx).await,
        vec![
            "3_task".to_string(),
            "1_task".to_string(),
            "2_task".to_string(),
            "1_a_task".to_string(),
        ],
        "Most recently used task should be at the top"
    );
    assert_eq!(
        resolved_task_names(&inventory, Some(worktree_id), cx).await,
        vec![
            "3_task".to_string(),
            "1_task".to_string(),
            "2_task".to_string(),
            "worktree_task_1".to_string(),
            "1_a_task".to_string(),
        ],
    );
    register_worktree_task_used(&inventory, worktree_id, "worktree_task_1", cx).await;
    assert_eq!(
        resolved_task_names(&inventory, Some(worktree_id), cx).await,
        vec![
            "worktree_task_1".to_string(),
            "3_task".to_string(),
            "1_task".to_string(),
            "2_task".to_string(),
            "1_a_task".to_string(),
        ],
        "Most recently used worktree task should be at the top"
    );

    inventory.update(cx, |inventory, _| {
        inventory
            .update_file_based_tasks(
                TaskSettingsLocation::Global(tasks_file()),
                Some(&mock_tasks_from_names(
                    ["10_hello", "11_hello"]
                        .into_iter()
                        .chain(expected_initial_state.iter().map(|name| name.as_str())),
                )),
            )
            .unwrap();
    });
    cx.run_until_parked();
    let expected_updated_state = [
        "10_hello".to_string(),
        "11_hello".to_string(),
        "1_a_task".to_string(),
        "1_task".to_string(),
        "2_task".to_string(),
        "3_task".to_string(),
    ];
    assert_eq!(
        task_template_names(&inventory, None, cx).await,
        &expected_updated_state,
    );
    assert_eq!(
        resolved_task_names(&inventory, None, cx).await,
        vec![
            "worktree_task_1".to_string(),
            "3_task".to_string(),
            "1_task".to_string(),
            "2_task".to_string(),
            "1_a_task".to_string(),
            "10_hello".to_string(),
            "11_hello".to_string(),
        ],
        "After global tasks update, usages of the tasks with unchanged definitions are kept"
    );

    register_task_used(&inventory, "11_hello", cx).await;
    assert_eq!(
        task_template_names(&inventory, None, cx).await,
        &expected_updated_state,
    );
    assert_eq!(
        resolved_task_names(&inventory, None, cx).await,
        vec![
            "11_hello".to_string(),
            "worktree_task_1".to_string(),
            "3_task".to_string(),
            "1_task".to_string(),
            "2_task".to_string(),
            "1_a_task".to_string(),
            "10_hello".to_string(),
        ],
    );
}

fn update_debug_entry(
    inventory: &Entity<Inventory>,
    tree: WorktreeId,
    directory: &str,
    program: Option<&str>,
    cx: &mut TestAppContext,
) {
    let json = program.map(|program| {
        json!([{
            "adapter": "CodeLLDB",
            "label": "Shop",
            "program": program,
            "request": "launch"
        }])
        .to_string()
    });
    inventory.update(cx, |inventory, _| {
        inventory
            .update_file_based_scenarios(
                TaskSettingsLocation::Worktree(SettingsLocation {
                    worktree_id: tree,
                    path: rel_path(directory),
                }),
                json.as_deref(),
            )
            .expect("debug definitions");
    });
}

#[gpui::test]
async fn debug_history_is_scoped_to_the_exact_configuration_file(cx: &mut TestAppContext) {
    init_test(cx);
    let inventory = cx.update(|cx| Inventory::new(cx));
    let first = WorktreeId::from_usize(1);
    let second = WorktreeId::from_usize(2);
    update_debug_entry(&inventory, first, ".zed", Some("first"), cx);
    update_debug_entry(&inventory, first, "nested/.zed", Some("nested"), cx);
    update_debug_entry(&inventory, second, ".zed", Some("second"), cx);
    let contexts = TaskContexts {
        active_worktree_context: Some((first, Default::default())),
        ..Default::default()
    };
    let (source, scenario) = inventory
        .update(cx, |inventory, cx| {
            inventory.list_debug_scenarios(&contexts, vec![], vec![], false, cx)
        })
        .await
        .1
        .into_iter()
        .find(|(_, scenario)| scenario.config["program"] == "first")
        .expect("top-level configuration");
    inventory.update(cx, |inventory, _| {
        inventory.scenario_scheduled(
            source.clone(),
            scenario.clone(),
            DebugScenarioContext {
                worktree_id: Some(first),
                ..Default::default()
            },
        );
    });
    for (tree, folder) in [(second, ".zed"), (first, "nested/.zed")] {
        for change in [Some("another module"), None] {
            update_debug_entry(&inventory, tree, folder, change, cx);
            inventory.read_with(cx, |inventory, _| {
                let last = inventory
                    .last_scheduled_scenario()
                    .expect("unrelated history");
                assert_eq!(last.source, source);
                assert_eq!(last.context.worktree_id, Some(first));
                assert_eq!(last.scenario, scenario, "{tree:?} {folder} {change:?}");
            });
        }
    }
}

#[gpui::test]
async fn debug_history_never_falls_back_to_a_different_module(cx: &mut TestAppContext) {
    init_test(cx);
    let inventory = cx.update(|cx| Inventory::new(cx));
    let first = WorktreeId::from_usize(1);
    let second = WorktreeId::from_usize(2);
    for tree in [first, second] {
        update_debug_entry(&inventory, tree, ".zed", Some("same relative path"), cx);
        let contexts = TaskContexts {
            active_worktree_context: Some((tree, Default::default())),
            ..Default::default()
        };
        let (source, scenario) = inventory
            .update(cx, |inventory, cx| {
                inventory.list_debug_scenarios(&contexts, vec![], vec![], false, cx)
            })
            .await
            .1
            .into_iter()
            .exactly_one()
            .expect("one configuration in the selected module");
        for _ in 0..2 {
            inventory.update(cx, |inventory, _| {
                inventory.scenario_scheduled(
                    source.clone(),
                    scenario.clone(),
                    DebugScenarioContext {
                        worktree_id: Some(tree),
                        ..Default::default()
                    },
                );
            });
        }
    }
    let recent = |cx: &mut TestAppContext| {
        inventory.update(cx, |inventory, cx| {
            inventory.list_debug_scenarios(&TaskContexts::default(), vec![], vec![], false, cx)
        })
    };
    let history = recent(cx).await.0;
    assert_eq!(
        history
            .iter()
            .map(|entry| entry.context.worktree_id)
            .collect::<Vec<_>>(),
        vec![Some(second), Some(first)]
    );
    update_debug_entry(&inventory, second, ".zed", Some("updated second"), cx);
    inventory.read_with(cx, |inventory, _| {
        let latest = inventory.last_scheduled_scenario().expect("updated");
        assert_eq!(latest.scenario.config["program"], "updated second");
        assert_eq!(latest.context.worktree_id, Some(second));
    });
    update_debug_entry(&inventory, second, ".zed", None, cx);
    assert!(inventory.read_with(cx, |inventory, _| {
        inventory.last_scheduled_scenario().is_none()
    }));
    let remaining = recent(cx)
        .await
        .0
        .into_iter()
        .exactly_one()
        .expect("only first remains");
    assert_eq!(remaining.context.worktree_id, Some(first));
    assert_eq!(remaining.scenario.config["program"], "same relative path");
    inventory.update(cx, |inventory, _| {
        inventory.scenario_scheduled(remaining.source, remaining.scenario, remaining.context);
        assert!(inventory.last_scheduled_scenario().is_some());
        inventory
            .update_file_based_scenarios(
                TaskSettingsLocation::Worktree(SettingsLocation {
                    worktree_id: first,
                    path: rel_path(".zed"),
                }),
                Some("[{"),
            )
            .expect_err("malformed configuration");
        assert!(inventory.last_scheduled_scenario().is_none());
    });
    assert!(recent(cx).await.0.is_empty());
    let contexts = TaskContexts {
        active_worktree_context: Some((first, Default::default())),
        ..Default::default()
    };
    assert!(
        inventory
            .update(cx, |inventory, cx| {
                inventory.list_debug_scenarios(&contexts, vec![], vec![], false, cx)
            })
            .await
            .1
            .is_empty()
    );
}

#[gpui::test]
async fn debug_history_does_not_retarget_a_removed_duplicate_label(cx: &mut TestAppContext) {
    init_test(cx);
    let inventory = cx.update(|cx| Inventory::new(cx));
    let tree = WorktreeId::from_usize(1);
    let contexts = TaskContexts {
        active_worktree_context: Some((tree, Default::default())),
        ..Default::default()
    };
    let update = |programs: &[&str], cx: &mut TestAppContext| {
        let definitions = programs.iter().map(|program| {
            json!({"label":"Shop","request":"launch","adapter":"CodeLLDB","program":program})
        }).collect::<Vec<_>>();
        inventory.update(cx, |inventory, _| {
            inventory
                .update_file_based_scenarios(
                    TaskSettingsLocation::Worktree(SettingsLocation {
                        worktree_id: tree,
                        path: rel_path(".zed"),
                    }),
                    Some(&json!(definitions).to_string()),
                )
                .expect("duplicate labels");
        });
    };
    update(&["one", "two"], cx);
    let (_, definitions) = inventory
        .update(cx, |inventory, cx| {
            inventory.list_debug_scenarios(&contexts, vec![], vec![], false, cx)
        })
        .await;
    assert_eq!(definitions.len(), 2);
    inventory.update(cx, |inventory, _| {
        for (source, scenario) in definitions {
            inventory.scenario_scheduled(
                source,
                scenario,
                DebugScenarioContext {
                    worktree_id: Some(tree),
                    ..Default::default()
                },
            );
        }
    });
    update(&["two", "one"], cx);
    inventory.read_with(cx, |inventory, _| {
        assert_eq!(
            inventory
                .last_scheduled_scenario()
                .expect("reordered")
                .scenario
                .config["program"],
            "two"
        );
    });
    update(&["one"], cx);
    assert!(inventory.read_with(cx, |inventory, _| {
        inventory.last_scheduled_scenario().is_none()
    }));
    let (recent, _) = inventory
        .update(cx, |inventory, cx| {
            inventory.list_debug_scenarios(&contexts, vec![], vec![], false, cx)
        })
        .await;
    assert_eq!(recent.len(), 1);
    assert_eq!(
        recent.first().expect("one").scenario.config["program"],
        "one"
    );
}

#[gpui::test]
async fn test_reloading_debug_scenarios(cx: &mut TestAppContext) {
    init_test(cx);
    let inventory = cx.update(|cx| Inventory::new(cx));
    inventory.update(cx, |inventory, _| {
        inventory
            .update_file_based_scenarios(
                TaskSettingsLocation::Global(Path::new("")),
                Some(
                    r#"
                        [{
                            "label": "test scenario",
                            "adapter": "CodeLLDB",
                            "request": "launch",
                            "program": "wowzer",
                        }]
                        "#,
                ),
            )
            .unwrap();
    });

    let (source, scenario) = inventory
        .update(cx, |this, cx| {
            this.list_debug_scenarios(&TaskContexts::default(), vec![], vec![], false, cx)
        })
        .await
        .1
        .first()
        .unwrap()
        .clone();

    inventory.update(cx, |this, _| {
        this.scenario_scheduled(source, scenario.clone(), DebugScenarioContext::default());
    });

    assert_eq!(
        inventory
            .update(cx, |this, cx| {
                this.list_debug_scenarios(&Default::default(), vec![], vec![], false, cx)
            })
            .await
            .0
            .first()
            .unwrap()
            .scenario,
        scenario
    );

    inventory.update(cx, |this, _| {
        this.update_file_based_scenarios(
            TaskSettingsLocation::Global(Path::new("")),
            Some(
                r#"
                        [{
                            "label": "test scenario",
                            "adapter": "Delve",
                            "request": "launch",
                            "program": "wowzer",
                        }]
                        "#,
            ),
        )
        .unwrap();
    });

    assert_eq!(
        inventory
            .update(cx, |this, cx| {
                this.list_debug_scenarios(&Default::default(), vec![], vec![], false, cx)
            })
            .await
            .0
            .first()
            .unwrap()
            .scenario
            .adapter,
        "Delve",
    );

    inventory.update(cx, |this, _| {
        this.update_file_based_scenarios(
            TaskSettingsLocation::Global(Path::new("")),
            Some(
                r#"
                        [{
                            "label": "testing scenario",
                            "adapter": "Delve",
                            "request": "launch",
                            "program": "wowzer",
                        }]
                        "#,
            ),
        )
        .unwrap();
    });

    assert!(
        inventory
            .update(cx, |this, cx| {
                this.list_debug_scenarios(&TaskContexts::default(), vec![], vec![], false, cx)
            })
            .await
            .0
            .is_empty(),
    );
}

#[gpui::test]
async fn test_inventory_static_task_filters(cx: &mut TestAppContext) {
    init_test(cx);
    let inventory = cx.update(|cx| Inventory::new(cx));
    let common_name = "common_task_name";
    let worktree_1 = WorktreeId::from_usize(1);
    let worktree_2 = WorktreeId::from_usize(2);

    cx.run_until_parked();
    let worktree_independent_tasks = vec![
        (
            TaskSourceKind::AbsPath {
                id_base: "global tasks.json".into(),
                abs_path: paths::tasks_file().clone(),
            },
            common_name.to_string(),
        ),
        (
            TaskSourceKind::AbsPath {
                id_base: "global tasks.json".into(),
                abs_path: paths::tasks_file().clone(),
            },
            "static_source_1".to_string(),
        ),
        (
            TaskSourceKind::AbsPath {
                id_base: "global tasks.json".into(),
                abs_path: paths::tasks_file().clone(),
            },
            "static_source_2".to_string(),
        ),
    ];
    let worktree_1_tasks = [
        (
            TaskSourceKind::Worktree {
                id: worktree_1,
                directory_in_worktree: rel_path(".zed").into(),
                id_base: "local worktree tasks from directory \".zed\"".into(),
            },
            common_name.to_string(),
        ),
        (
            TaskSourceKind::Worktree {
                id: worktree_1,
                directory_in_worktree: rel_path(".zed").into(),
                id_base: "local worktree tasks from directory \".zed\"".into(),
            },
            "worktree_1".to_string(),
        ),
    ];
    let worktree_2_tasks = [
        (
            TaskSourceKind::Worktree {
                id: worktree_2,
                directory_in_worktree: rel_path(".zed").into(),
                id_base: "local worktree tasks from directory \".zed\"".into(),
            },
            common_name.to_string(),
        ),
        (
            TaskSourceKind::Worktree {
                id: worktree_2,
                directory_in_worktree: rel_path(".zed").into(),
                id_base: "local worktree tasks from directory \".zed\"".into(),
            },
            "worktree_2".to_string(),
        ),
    ];

    inventory.update(cx, |inventory, _| {
        inventory
            .update_file_based_tasks(
                TaskSettingsLocation::Global(tasks_file()),
                Some(&mock_tasks_from_names(
                    worktree_independent_tasks
                        .iter()
                        .map(|(_, name)| name.as_str()),
                )),
            )
            .unwrap();
        inventory
            .update_file_based_tasks(
                TaskSettingsLocation::Worktree(SettingsLocation {
                    worktree_id: worktree_1,
                    path: rel_path(".zed"),
                }),
                Some(&mock_tasks_from_names(
                    worktree_1_tasks.iter().map(|(_, name)| name.as_str()),
                )),
            )
            .unwrap();
        inventory
            .update_file_based_tasks(
                TaskSettingsLocation::Worktree(SettingsLocation {
                    worktree_id: worktree_2,
                    path: rel_path(".zed"),
                }),
                Some(&mock_tasks_from_names(
                    worktree_2_tasks.iter().map(|(_, name)| name.as_str()),
                )),
            )
            .unwrap();
    });

    assert_eq!(
        list_tasks_sorted_by_last_used(&inventory, None, cx).await,
        worktree_independent_tasks,
        "Without a worktree, only worktree-independent tasks should be listed"
    );
    assert_eq!(
        list_tasks_sorted_by_last_used(&inventory, Some(worktree_1), cx).await,
        worktree_1_tasks
            .iter()
            .chain(worktree_independent_tasks.iter())
            .cloned()
            .sorted_by_key(|(kind, label)| (task_source_kind_preference(kind), label.clone()))
            .collect::<Vec<_>>(),
    );
    assert_eq!(
        list_tasks_sorted_by_last_used(&inventory, Some(worktree_2), cx).await,
        worktree_2_tasks
            .iter()
            .chain(worktree_independent_tasks.iter())
            .cloned()
            .sorted_by_key(|(kind, label)| (task_source_kind_preference(kind), label.clone()))
            .collect::<Vec<_>>(),
    );

    assert_eq!(
        list_tasks(&inventory, None, cx).await,
        worktree_independent_tasks,
        "Without a worktree, only worktree-independent tasks should be listed"
    );
    assert_eq!(
        list_tasks(&inventory, Some(worktree_1), cx).await,
        worktree_1_tasks
            .iter()
            .chain(worktree_independent_tasks.iter())
            .cloned()
            .collect::<Vec<_>>(),
    );
    assert_eq!(
        list_tasks(&inventory, Some(worktree_2), cx).await,
        worktree_2_tasks
            .iter()
            .chain(worktree_independent_tasks.iter())
            .cloned()
            .collect::<Vec<_>>(),
    );
}

#[gpui::test]
async fn native_inventory_only_accepts_native_worktree_directories(cx: &mut TestAppContext) {
    init_test(cx);
    let inventory = cx.update(|cx| Inventory::new(cx));
    let worktree_id = WorktreeId::from_usize(0);
    let update = |directory: &str, tasks: Option<&str>, cx: &mut TestAppContext| {
        inventory.update(cx, |inventory, _| {
            inventory
                .update_file_based_tasks(
                    TaskSettingsLocation::Worktree(SettingsLocation {
                        worktree_id,
                        path: rel_path(directory),
                    }),
                    tasks,
                )
                .expect("update tasks");
        });
    };
    let foreign = mock_tasks_from_names(["foreign"]);
    for directory in [
        ".vscode",
        "nested/.vscode",
        "other",
        "not.zed",
        ".zed/tasks.json",
    ] {
        update(directory, Some(&foreign), cx);
        assert!(
            task_template_names(&inventory, Some(worktree_id), cx)
                .await
                .is_empty(),
            "{directory}"
        );
    }
    update(".zed", Some(&mock_tasks_from_names(["root"])), cx);
    update("nested/.zed", Some(&mock_tasks_from_names(["module"])), cx);
    update(".vscode", Some(&foreign), cx);
    assert_eq!(
        task_template_names(&inventory, Some(worktree_id), cx).await,
        vec!["module", "root"],
    );
    register_worktree_task_used(&inventory, worktree_id, "root", cx).await;
    assert_eq!(
        resolved_task_names(&inventory, Some(worktree_id), cx).await,
        vec!["root", "module"]
    );
    update(".zed", None, cx);
    update("nested/.zed", None, cx);
    assert!(
        resolved_task_names(&inventory, Some(worktree_id), cx)
            .await
            .is_empty()
    );
    assert!(newest_task(&inventory, cx).is_none());
}

#[gpui::test]
async fn native_inventory_rejects_foreign_updates_before_parse_or_revision(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    let inventory = cx.update(Inventory::new);
    let tree = WorktreeId::from_usize(1);
    let contexts = TaskContexts {
        active_worktree_context: Some((tree, Default::default())),
        ..Default::default()
    };
    update_debug_entry(&inventory, tree, "module/.vscode", Some("foreign"), cx);
    let (recent, current) = inventory
        .update(cx, |inventory, cx| {
            inventory.list_debug_scenarios(&contexts, vec![], vec![], true, cx)
        })
        .await;
    assert!(recent.is_empty() && current.is_empty());
    update_debug_entry(&inventory, tree, "module/.zed", Some("native"), cx);
    inventory.update(cx, |inventory, _| {
        let revision = inventory.configuration_revision();
        for directory in [".vscode", "module/.vscode", ".zed/child", "other"] {
            let location = || {
                TaskSettingsLocation::Worktree(SettingsLocation {
                    worktree_id: tree,
                    path: rel_path(directory),
                })
            };
            for contents in [Some("{"), Some("[]"), None] {
                inventory
                    .update_file_based_tasks(location(), contents)
                    .expect("ignored task update");
                inventory
                    .update_file_based_scenarios(location(), contents)
                    .expect("ignored debug update");
                assert_eq!(inventory.configuration_revision(), revision, "{directory}");
            }
        }
        let native = TaskSettingsLocation::Worktree(SettingsLocation {
            worktree_id: tree,
            path: rel_path("module/.zed"),
        });
        assert!(
            inventory
                .update_file_based_scenarios(native, Some("{"))
                .is_err()
        );
        assert_ne!(inventory.configuration_revision(), revision);
    });
    assert!(
        inventory
            .update(cx, |inventory, cx| {
                inventory.list_debug_scenarios(&contexts, vec![], vec![], true, cx)
            })
            .await
            .1
            .is_empty()
    );
}

#[gpui::test]
async fn native_inventory_rejects_obsolete_sources_before_history_and_rerun(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    let inventory = cx.update(Inventory::new);
    let tree = WorktreeId::from_usize(1);
    let contexts = TaskContexts {
        active_worktree_context: Some((tree, Default::default())),
        ..Default::default()
    };
    update_debug_entry(&inventory, tree, "module/.zed", Some("native"), cx);
    let (debug_source, scenario) = inventory
        .update(cx, |inventory, cx| {
            inventory.list_debug_scenarios(&contexts, vec![], vec![], true, cx)
        })
        .await
        .1
        .into_iter()
        .next()
        .expect("native scenario");
    inventory.update(cx, |inventory, _| {
        inventory
            .update_file_based_tasks(
                TaskSettingsLocation::Worktree(SettingsLocation {
                    worktree_id: tree,
                    path: rel_path("module/.zed"),
                }),
                Some(&mock_tasks_from_names(["Shop"])),
            )
            .expect("native definitions");
    });
    register_worktree_task_used(&inventory, tree, "Shop", cx).await;
    let (task_source, native) = inventory.read_with(cx, |inventory, _| {
        inventory.last_scheduled_task(None).expect("native task")
    });
    let template = native.original_task();
    let stale = TaskSourceKind::Worktree {
        id: tree,
        directory_in_worktree: rel_path("module/.vscode").into(),
        id_base: "obsolete".into(),
    };
    let stale_task = template
        .resolve_task(&stale.to_id_base(), &Default::default())
        .expect("stale task");
    let stale_id = stale_task.id.clone();
    let context = DebugScenarioContext {
        worktree_id: Some(tree),
        ..Default::default()
    };
    inventory.update(cx, |inventory, _| {
        inventory.scenario_scheduled(debug_source.clone(), scenario.clone(), context.clone());
        inventory.task_scheduled(stale.clone(), stale_task);
        inventory.scenario_scheduled(stale.clone(), scenario, context);
        assert_eq!(
            inventory.last_scheduled_task(None).expect("native rerun").0,
            task_source
        );
        assert!(inventory.last_scheduled_task(Some(&stale_id)).is_none());
        assert_eq!(
            inventory
                .last_scheduled_scenario()
                .expect("native debug rerun")
                .source,
            debug_source
        );
    });
    assert!(contexts.context_for_task(&stale, template).is_none());
    assert!(contexts.resolve_task(&stale, template).is_none());
    let (recent, _) = inventory
        .update(cx, |inventory, cx| {
            inventory.list_debug_scenarios(&contexts, vec![], vec![], true, cx)
        })
        .await;
    assert_eq!(recent.len(), 1);
    assert_eq!(
        list_tasks_sorted_by_last_used(&inventory, Some(tree), cx).await,
        vec![(task_source, "Shop".to_string())]
    );
}

#[gpui::test]
async fn native_inventory_preserves_explicit_paths_and_programmatic_sources(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    let inventory = cx.update(Inventory::new);
    let tasks = Path::new(util::path!("/custom/profile.json"));
    let debug = Path::new(util::path!("/custom/adapter.json"));
    inventory.update(cx, |inventory, _| {
        inventory
            .update_file_based_tasks(
                TaskSettingsLocation::Global(tasks),
                Some(&mock_tasks_from_names(["Custom"])),
            )
            .expect("custom tasks");
        inventory
            .update_file_based_scenarios(
                TaskSettingsLocation::Global(debug),
                Some(r#"[{"adapter":"CodeLLDB","label":"Custom","request":"launch"}]"#),
            )
            .expect("custom debug");
    });
    let contexts = TaskContexts::default();
    let (task_source, template) = inventory
        .update(cx, |inventory, cx| {
            inventory.list_tasks(None, None, None, cx)
        })
        .await
        .into_iter()
        .next()
        .expect("custom task");
    let (debug_source, scenario) = inventory
        .update(cx, |inventory, cx| {
            inventory.list_debug_scenarios(&contexts, vec![], vec![], true, cx)
        })
        .await
        .1
        .into_iter()
        .next()
        .expect("custom scenario");
    assert!(matches!(&task_source, TaskSourceKind::AbsPath { abs_path, .. } if abs_path == tasks));
    assert!(matches!(&debug_source, TaskSourceKind::AbsPath { abs_path, .. } if abs_path == debug));
    for source in [
        task_source,
        debug_source,
        TaskSourceKind::UserInput,
        TaskSourceKind::Language {
            name: "Java".into(),
        },
        TaskSourceKind::Lsp {
            language_name: "Java".into(),
            server: lsp::LanguageServerId(3),
        },
    ] {
        let task = contexts
            .resolve_task(&source, &template)
            .expect("explicit source");
        inventory.update(cx, |inventory, _| {
            inventory.task_scheduled(source.clone(), task);
            inventory.scenario_scheduled(source.clone(), scenario.clone(), Default::default());
            assert_eq!(
                inventory.last_scheduled_task(None).expect("task history").0,
                source
            );
            assert_eq!(
                inventory
                    .last_scheduled_scenario()
                    .expect("debug history")
                    .source,
                source
            );
        })
    }
}

#[gpui::test]
async fn test_tasks_file_update_keeps_history_of_unchanged_tasks(cx: &mut TestAppContext) {
    init_test(cx);
    let inventory = cx.update(|cx| Inventory::new(cx));
    let update_tasks = |tasks: String, cx: &mut TestAppContext| {
        inventory.update(cx, |inventory, _| {
            inventory
                .update_file_based_tasks(TaskSettingsLocation::Global(tasks_file()), Some(&tasks))
                .unwrap();
        });
    };

    update_tasks(mock_tasks_from_names(["first", "second"]), cx);
    register_task_used(&inventory, "first", cx).await;
    let first_id = newest_task(&inventory, cx).unwrap().id;
    register_task_used(&inventory, "second", cx).await;
    let second_id = newest_task(&inventory, cx).unwrap().id;

    update_tasks(mock_tasks_from_names(["first", "second"]), cx);
    assert_eq!(
        newest_task(&inventory, cx).map(|task| task.id),
        Some(second_id.clone()),
        "Saving the file without changes should keep the newest task"
    );
    assert_eq!(
        resolved_task_names(&inventory, None, cx).await,
        vec!["second".to_string(), "first".to_string()],
    );

    let edited_second = serde_json::to_string(&json!([
        { "label": "first", "command": "echo", "args": ["first"] },
        { "label": "second", "command": "echo", "args": ["edited"] },
    ]))
    .unwrap();
    update_tasks(edited_second.clone(), cx);
    assert_eq!(
        newest_task(&inventory, cx).map(|task| task.id),
        None,
        "Editing the newest task should not make the older task the rerun target"
    );
    assert_eq!(
        task_by_id(&inventory, &second_id, cx).map(|task| task.id),
        None,
        "An edited task should not rerun with its old definition"
    );
    assert_eq!(
        task_by_id(&inventory, &first_id, cx).map(|task| task.id),
        Some(first_id.clone()),
        "An unchanged task should stay reachable by its id"
    );
    assert_eq!(
        resolved_task_names(&inventory, None, cx).await,
        vec!["first".to_string(), "second".to_string()],
    );

    register_task_used(&inventory, "first", cx).await;
    assert_eq!(
        newest_task(&inventory, cx).map(|task| task.id),
        Some(first_id.clone()),
        "Scheduling a task should restore the rerun target"
    );

    register_task_used(&inventory, "second", cx).await;
    let edited_second_id = newest_task(&inventory, cx).unwrap().id;
    let edited_first = serde_json::to_string(&json!([
        { "label": "first", "command": "echo", "args": ["edited"] },
        { "label": "second", "command": "echo", "args": ["edited"] },
    ]))
    .unwrap();
    update_tasks(edited_first, cx);
    assert_eq!(
        newest_task(&inventory, cx).map(|task| task.id),
        Some(edited_second_id),
        "Editing an older task should not affect the rerun target"
    );
}

#[gpui::test]
async fn test_deleting_tasks_from_history_updates_rerun_target(cx: &mut TestAppContext) {
    init_test(cx);
    let inventory = cx.update(|cx| Inventory::new(cx));
    let update_tasks = |tasks: String, cx: &mut TestAppContext| {
        inventory.update(cx, |inventory, _| {
            inventory
                .update_file_based_tasks(TaskSettingsLocation::Global(tasks_file()), Some(&tasks))
                .unwrap();
        });
    };
    let delete_task = |task_id: &TaskId, cx: &mut TestAppContext| {
        inventory.update(cx, |inventory, _| {
            inventory.delete_previously_used(task_id);
        });
    };

    update_tasks(mock_tasks_from_names(["first", "second", "third"]), cx);
    register_task_used(&inventory, "first", cx).await;
    let first_id = newest_task(&inventory, cx).unwrap().id;
    register_task_used(&inventory, "second", cx).await;
    let second_id = newest_task(&inventory, cx).unwrap().id;
    register_task_used(&inventory, "third", cx).await;
    let third_id = newest_task(&inventory, cx).unwrap().id;

    delete_task(&third_id, cx);
    assert_eq!(
        newest_task(&inventory, cx).map(|task| task.id),
        Some(second_id.clone()),
        "Deleting the newest task should make the previous one the rerun target"
    );

    delete_task(&first_id, cx);
    assert_eq!(
        newest_task(&inventory, cx).map(|task| task.id),
        Some(second_id.clone()),
        "Deleting an older task should not affect the rerun target"
    );

    delete_task(&second_id, cx);
    assert_eq!(newest_task(&inventory, cx).map(|task| task.id), None);

    register_task_used(&inventory, "first", cx).await;
    register_task_used(&inventory, "second", cx).await;
    register_task_used(&inventory, "third", cx).await;
    let edited_third = serde_json::to_string(&json!([
        { "label": "first", "command": "echo", "args": ["first"] },
        { "label": "second", "command": "echo", "args": ["second"] },
        { "label": "third", "command": "echo", "args": ["edited"] },
    ]))
    .unwrap();
    update_tasks(edited_third, cx);
    delete_task(&third_id, cx);
    assert_eq!(
        newest_task(&inventory, cx).map(|task| task.id),
        None,
        "Deleting an already invalidated task should not make an older task the rerun target"
    );
    delete_task(&second_id, cx);
    assert_eq!(
        newest_task(&inventory, cx).map(|task| task.id),
        None,
        "Deleting an older task should not restore the invalidated rerun target"
    );
}

#[gpui::test]
async fn test_worktree_tasks_file_update_keeps_history_of_unchanged_tasks(cx: &mut TestAppContext) {
    init_test(cx);
    let inventory = cx.update(|cx| Inventory::new(cx));
    let worktree_id = WorktreeId::from_usize(0);
    let update_tasks = |tasks: String, path: &str, cx: &mut TestAppContext| {
        inventory.update(cx, |inventory, _| {
            inventory
                .update_file_based_tasks(
                    TaskSettingsLocation::Worktree(SettingsLocation {
                        worktree_id,
                        path: rel_path(path),
                    }),
                    Some(&tasks),
                )
                .unwrap();
        });
    };

    update_tasks(mock_tasks_from_names(["task"]), ".zed", cx);
    register_worktree_task_used(&inventory, worktree_id, "task", cx).await;
    let task_id = newest_task(&inventory, cx).unwrap().id;

    update_tasks(mock_tasks_from_names(["other"]), "nested/.zed", cx);
    update_tasks(mock_tasks_from_names(["task", "new"]), ".zed", cx);
    assert_eq!(
        newest_task(&inventory, cx).map(|task| task.id),
        Some(task_id.clone()),
    );

    update_tasks("[]".to_string(), ".zed", cx);
    assert_eq!(newest_task(&inventory, cx).map(|task| task.id), None);
    assert_eq!(
        task_by_id(&inventory, &task_id, cx).map(|task| task.id),
        None,
    );
}

fn init_test(_cx: &mut TestAppContext) {
    zlog::init_test();
    TaskStore::init(None);
}

fn resolved_task_names(
    inventory: &Entity<Inventory>,
    worktree: Option<WorktreeId>,
    cx: &mut TestAppContext,
) -> Task<Vec<String>> {
    let tasks = inventory.update(cx, |inventory, cx| {
        let mut task_contexts = TaskContexts::default();
        task_contexts.active_worktree_context =
            worktree.map(|worktree| (worktree, Default::default()));

        inventory.used_and_current_resolved_tasks(Arc::new(task_contexts), cx)
    });

    cx.background_spawn(async move {
        let (used, current) = tasks.await;
        used.into_iter()
            .chain(current)
            .map(|(_, task)| task.original_task().label.clone())
            .collect()
    })
}

fn newest_task(inventory: &Entity<Inventory>, cx: &mut TestAppContext) -> Option<ResolvedTask> {
    inventory.read_with(cx, |inventory, _| {
        inventory.last_scheduled_task(None).map(|(_, task)| task)
    })
}

fn task_by_id(
    inventory: &Entity<Inventory>,
    task_id: &TaskId,
    cx: &mut TestAppContext,
) -> Option<ResolvedTask> {
    inventory.read_with(cx, |inventory, _| {
        inventory
            .last_scheduled_task(Some(task_id))
            .map(|(_, task)| task)
    })
}

fn mock_tasks_from_names<'a>(task_names: impl IntoIterator<Item = &'a str> + 'a) -> String {
    serde_json::to_string(&serde_json::Value::Array(
        task_names
            .into_iter()
            .map(|task_name| {
                json!({
                    "label": task_name,
                    "command": "echo",
                    "args": vec![task_name],
                })
            })
            .collect::<Vec<_>>(),
    ))
    .unwrap()
}

async fn list_tasks_sorted_by_last_used(
    inventory: &Entity<Inventory>,
    worktree: Option<WorktreeId>,
    cx: &mut TestAppContext,
) -> Vec<(TaskSourceKind, String)> {
    let (used, current) = inventory
        .update(cx, |inventory, cx| {
            let mut task_contexts = TaskContexts::default();
            task_contexts.active_worktree_context =
                worktree.map(|worktree| (worktree, Default::default()));

            inventory.used_and_current_resolved_tasks(Arc::new(task_contexts), cx)
        })
        .await;
    let mut all = used;
    all.extend(current);
    all.into_iter()
        .map(|(source_kind, task)| (source_kind, task.resolved_label))
        .sorted_by_key(|(kind, label)| (task_source_kind_preference(kind), label.clone()))
        .collect()
}
