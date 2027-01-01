use super::*;
use pretty_assertions::{assert_eq, assert_ne};

actions!(test_only, [ActionA, ActionB]);

fn platform_keymap(platform: &str, cx: &App) -> gpui::Keymap {
    let path = format!("keymaps/default-{platform}.json");
    let overrides = if platform == "macos" {
        "keymaps/specific-overrides-macos.json"
    } else {
        "keymaps/specific-overrides.json"
    };
    // Some actions (e.g. the macOS application menu) only register on their
    // host OS. Strictly parse both native assets in addition to cross-OS dispatch.
    let bindings = [path.as_str(), overrides]
        .into_iter()
        .flat_map(|path| {
            if path == DEFAULT_KEYMAP_PATH || path == SPECIFIC_OVERRIDES_KEYMAP_PATH {
                KeymapFile::load_asset(path, Some(KeybindSource::Default), cx).expect("host keymap")
            } else {
                let mut bindings = KeymapFile::load_asset_allow_partial_failure(path, cx)
                    .expect("other platform's keymap");
                for binding in &mut bindings {
                    binding.set_meta(KeybindSource::Default.meta());
                }
                bindings
            }
        })
        .collect();
    gpui::Keymap::new(bindings)
}

fn commands(keymap: &gpui::Keymap, key: &str, context: &str, cx: &App) -> Vec<String> {
    let contexts = context
        .split(" > ")
        .map(|part| gpui::KeyContext::parse(part).expect("context"))
        .collect::<Vec<_>>();
    let strokes = key
        .split(' ')
        .map(|stroke| {
            gpui::Keystroke::parse_with_os(stroke, cx.platform_info().os).expect("stroke")
        })
        .collect::<Vec<_>>();
    let (bindings, pending) = keymap.bindings_for_input(&strokes, &contexts);
    assert!(
        !pending,
        "{key} unexpectedly waits for a chord in {context}"
    );
    bindings
        .iter()
        .map(|binding| binding.action().name().to_owned())
        .collect()
}

const FULL_EDITOR: &str = "Workspace > Pane > Editor mode=full";

#[gpui::test]
fn native_keymap_paste_history_owns_source_editors_without_delaying_commit(
    cx: &mut TestAppContext,
) {
    let _app = init_keymap_test(cx);
    cx.update(|cx| {
        for platform in ["macos", "windows", "linux"] {
            let map = platform_keymap(platform, cx);
            let modifier = if platform == "macos" { "cmd" } else { "ctrl" };
            let first = |key: &str, context: &str| {
                commands(&map, &format!("{modifier}-{key}"), context, cx)
                    .into_iter()
                    .next()
            };
            for extension in ["md", "svg", "csv", "tsv", "jsonl", "java", "rs"] {
                let context = format!("{FULL_EDITOR} extension={extension}");
                for (key, action) in [
                    ("shift-v", "editor::PasteFromHistory"),
                    ("shift-insert", "editor::PasteFromHistory"),
                    ("alt-shift-v", "editor::PastePlainText"),
                    ("v", "editor::Paste"),
                    ("k", "git_panel::FocusEditor"),
                    ("alt-z", "git::Restore"),
                ] {
                    assert_eq!(
                        first(key, &context).as_deref(),
                        Some(action),
                        "{platform} {extension} {key}"
                    );
                }
            }
            for context in [
                "Workspace > Pane > Editor mode=single_line",
                "Workspace > Picker > Editor mode=single_line",
                "Workspace > AgentPanel > Editor mode=auto_height",
                "Workspace > Terminal",
                "Workspace > Pane > Editor mode=full read_only",
            ] {
                assert_ne!(
                    first("shift-v", context).as_deref(),
                    Some("editor::PasteFromHistory")
                );
                assert_ne!(
                    first("alt-shift-v", context).as_deref(),
                    Some("editor::PastePlainText")
                );
            }
            assert_eq!(
                first(
                    "shift-v",
                    "Workspace > AgentPanel > AcpThread > Editor mode=auto_height"
                )
                .as_deref(),
                Some("agent::PasteRaw")
            );
            if platform != "macos" {
                assert_eq!(
                    first("shift-v", "Workspace > Terminal").as_deref(),
                    Some("terminal::Paste")
                );
            }
            let mut personal = map;
            let history = if platform == "macos" {
                "cmd-shift-v"
            } else {
                "ctrl-shift-v"
            };
            personal.add_bindings([gpui::KeyBinding::new(history, menu::Cancel, Some("Editor"))]);
            assert_eq!(
                commands(&personal, history, FULL_EDITOR, cx)
                    .first()
                    .map(String::as_str),
                Some("menu::Cancel")
            );
        }
    });
}

#[gpui::test]
fn native_keymap_temporary_breakpoint_is_not_run_to_cursor(cx: &mut TestAppContext) {
    let _app = init_keymap_test(cx);
    cx.update(|cx| {
        for platform in ["macos", "windows", "linux"] {
            let keymap = platform_keymap(platform, cx);
            let modifier = if platform == "macos" { "cmd" } else { "ctrl" };
            let action = "editor::ToggleTemporaryBreakpoint";
            let key = format!("{modifier}-alt-shift-f8");
            for context in [
                FULL_EDITOR,
                "Workspace > Pane > Editor mode=full extension=java",
            ] {
                assert_eq!(
                    commands(&keymap, &key, context, cx)
                        .first()
                        .map(String::as_str),
                    Some(action),
                    "{platform} {context} {key}"
                );
                assert_eq!(
                    commands(&keymap, &format!("{modifier}-f8"), context, cx)
                        .first()
                        .map(String::as_str),
                    Some("editor::ToggleBreakpoint")
                );
            }
            for context in [
                "Workspace > Picker > Editor mode=single_line",
                "Workspace > Pane > Editor mode=auto_height",
                "Workspace > Terminal",
            ] {
                assert!(
                    !commands(&keymap, &key, context, cx)
                        .iter()
                        .any(|candidate| candidate == action),
                    "{platform} {context}"
                );
            }
        }
    })
}
#[gpui::test]
fn native_keymap_move_statement_preserves_line_and_excerpt_shortcuts(cx: &mut TestAppContext) {
    let _app = init_keymap_test(cx);
    cx.update(|cx| {
        for platform in ["macos", "windows", "linux"] {
            let keymap = platform_keymap(platform, cx);
            let modifier = if platform == "macos" { "cmd" } else { "ctrl" };
            let source = format!("{FULL_EDITOR} extension=java");
            for (arrow, suffix) in [("up", "Up"), ("down", "Down")] {
                let key = format!("{modifier}-shift-{arrow}");
                let action = format!("editor::MoveStatement{suffix}");
                assert_eq!(
                    commands(&keymap, &key, &source, cx).first(),
                    Some(&action),
                    "{platform} {key}"
                );
                for other in [
                    "Workspace > Picker > Editor mode=single_line",
                    "Workspace > Pane > Editor mode=full multibuffer",
                    "Workspace > ProjectSearchBar > Editor mode=single_line",
                ] {
                    assert!(!commands(&keymap, &key, other, cx).contains(&action));
                }
                assert_eq!(
                    commands(&keymap, &format!("alt-shift-{arrow}"), &source, cx).first(),
                    Some(&format!("editor::MoveLine{suffix}"))
                );
            }
        }
    });
}

#[gpui::test]
fn native_keymap_toggle_case_uses_the_platform_modifier_only_in_editors(cx: &mut TestAppContext) {
    let _app = init_keymap_test(cx);
    cx.update(|cx| {
        for platform in ["macos", "windows", "linux"] {
            let keymap = platform_keymap(platform, cx);
            let key = if platform == "macos" {
                "cmd-shift-u"
            } else {
                "ctrl-shift-u"
            };
            let action = "editor::ToggleCase";
            assert_eq!(
                commands(&keymap, key, FULL_EDITOR, cx)
                    .first()
                    .map(String::as_str),
                Some(action),
                "{platform} {key}"
            );
            if platform == "macos" {
                assert!(
                    !commands(&keymap, "ctrl-shift-u", FULL_EDITOR, cx)
                        .iter()
                        .any(|name| name == action)
                );
            }
            for context in [
                "Workspace > Picker > Editor mode=single_line",
                "Workspace > Editor mode=auto_height",
            ] {
                assert!(
                    !commands(&keymap, key, context, cx)
                        .iter()
                        .any(|name| name == action)
                );
            }
        }
    });
}

#[gpui::test]
fn native_keymap_java_parent_and_method_hierarchy_follow_the_platform(cx: &mut TestAppContext) {
    let _app = init_keymap_test(cx);
    cx.update(|cx| {
        for platform in ["macos", "windows", "linux"] {
            let keymap = platform_keymap(platform, cx);
            let modifier = if platform == "macos" { "cmd" } else { "ctrl" };
            let hierarchy = "Workspace > JavaHierarchyPicker > Picker > Editor mode=single_line";
            for (key, action) in [
                ("tab", "menu::SelectChild"),
                ("shift-tab", "menu::SelectParent"),
                ("f4", "menu::Confirm"),
            ] {
                assert_eq!(
                    commands(&keymap, key, hierarchy, cx)
                        .first()
                        .map(String::as_str),
                    Some(action),
                    "{platform} {key} hierarchy"
                );
            }
            assert_eq!(
                commands(
                    &keymap,
                    "tab",
                    "Workspace > Picker > Editor mode=single_line",
                    cx
                )
                .first()
                .map(String::as_str),
                Some("picker::ConfirmCompletion")
            );
            for (key, action) in [
                (format!("{modifier}-u"), "java::GoToSuper"),
                (format!("{modifier}-shift-h"), "java::ShowMethodHierarchy"),
                ("ctrl-h".into(), "java::ShowSupertypes"),
            ] {
                assert_eq!(
                    commands(&keymap, &key, &format!("{FULL_EDITOR} extension=java"), cx)
                        .first()
                        .map(String::as_str),
                    Some(action),
                    "{platform} {key}"
                );
                for other in [
                    "Workspace > Picker > Editor mode=single_line extension=java",
                    "Workspace > Pane > Editor mode=full extension=rs",
                    "Workspace > ProjectSearchBar > Editor mode=single_line",
                ] {
                    assert!(
                        !commands(&keymap, &key, other, cx)
                            .iter()
                            .any(|name| name == action)
                    );
                }
            }
        }
    });
}

#[gpui::test]
fn native_keymap_related_symbols_respect_the_document_and_focus(cx: &mut TestAppContext) {
    let _app = init_keymap_test(cx);
    cx.update(|cx| {
        for platform in ["macos", "windows", "linux"] {
            let keymap = platform_keymap(platform, cx);
            let key = if platform == "macos" {
                "ctrl-cmd-up"
            } else {
                "ctrl-alt-home"
            };
            for extension in ["java", "xml", "yml", "yaml", "properties"] {
                let context = format!("{FULL_EDITOR} extension={extension}");
                assert_eq!(
                    commands(&keymap, key, &context, cx)
                        .first()
                        .map(String::as_str),
                    Some("java::GoToRelated"),
                    "{platform} {context} {key}"
                );
            }
            for context in [
                "Workspace > Pane > Editor mode=full extension=rs",
                "Workspace > Pane > Editor mode=single_line extension=java",
                "Workspace > Picker > Editor mode=single_line",
                "Workspace > AgentPanel",
            ] {
                assert!(
                    !commands(&keymap, key, context, cx)
                        .iter()
                        .any(|action| action == "java::GoToRelated"),
                    "{platform} {context} {key}"
                );
            }
        }
    });
}

#[gpui::test]
fn native_keymap_git_timeline_keeps_text_input_separate_from_commit_actions(
    cx: &mut TestAppContext,
) {
    let _app = init_keymap_test(cx);
    cx.update(|cx| {
        let list = "Workspace > GitLogPanel GitTimeline";
        let search =
            "Workspace > GitLogPanel GitTimeline > GitTimelineSearch > Editor mode=single_line";
        for platform in ["macos", "windows", "linux"] {
            let keymap = platform_keymap(platform, cx);
            let modifier = if platform == "macos" { "cmd" } else { "ctrl" };
            for (key, action) in [
                ("d", "git_graph::OpenCommitView"),
                ("c", "git_graph::CopyCommitSha"),
                ("f", "git_graph::FocusSearch"),
            ] {
                let key = format!("{modifier}-{key}");
                let first = |context| commands(&keymap, &key, context, cx).into_iter().next();
                assert_eq!(first(list).as_deref(), Some(action), "{platform} {key}");
                for context in [search, FULL_EDITOR] {
                    assert_ne!(
                        first(context).as_deref(),
                        Some(action),
                        "{platform} {context} {key}"
                    );
                }
            }
            for (key, action) in [
                ("enter", "menu::Confirm"),
                ("escape", "menu::Cancel"),
                ("up", "menu::SelectPrevious"),
                ("down", "menu::SelectNext"),
                ("tab", "git_graph::FocusNextTabStop"),
                ("shift-tab", "git_graph::FocusPreviousTabStop"),
            ] {
                assert_eq!(
                    commands(&keymap, key, search, cx)
                        .first()
                        .map(String::as_str),
                    Some(action),
                    "{platform} {key}"
                );
            }
        }
    });
}

#[gpui::test]
fn native_keymap_java_results_repeat_the_test_selection_only(cx: &mut TestAppContext) {
    let _app = init_keymap_test(cx);
    cx.update(|cx| {
        for platform in ["macos", "windows", "linux"] {
            let keymap = platform_keymap(platform, cx);
            let tree = "Workspace debugger_session > Pane > JavaDebugTests";
            let results = "Workspace debugger_session > Pane > JavaDebugTests JavaTestResults";
            let strokes = if platform == "macos" {
                &["cmd-r", "cmd-ctrl-r", "alt-shift-r"][..]
            } else {
                &["ctrl-f5", "alt-shift-r"][..]
            };
            for stroke in strokes {
                assert_eq!(
                    commands(&keymap, stroke, results, cx),
                    ["java::RerunJavaTests"],
                    "{platform} {stroke}"
                );
                assert!(!commands(&keymap, stroke, tree, cx).iter().any(|name| {
                    matches!(
                        name.as_str(),
                        "java::RerunJavaTests" | "debugger::RerunSession"
                    )
                }));
                assert!(
                    !commands(&keymap, stroke, FULL_EDITOR, cx)
                        .iter()
                        .any(|name| {
                            matches!(
                                name.as_str(),
                                "java::RerunJavaTests" | "java::RerunFailedJavaTests"
                            )
                        })
                );
            }
        }
    });
}

#[gpui::test]
fn native_keymap_services_and_debugger_respect_the_focused_control(cx: &mut TestAppContext) {
    let _app = init_keymap_test(cx);
    cx.update(|cx| {
        for platform in ["macos", "windows", "linux"] {
            let keymap = platform_keymap(platform, cx);
            let mac = platform == "macos";
            let rerun = if mac { "cmd-r" } else { "ctrl-f5" };
            let list = "Workspace debugger_session > Dock > SpringBootDashboard ServiceList";
            let debugger = "Workspace debugger_session > Dock > DebugPanel > DebugSessionItem";
            let field =
                "Workspace debugger_session > Dock > SpringBootDashboard > Editor mode=single_line";
            for (context, stroke, action) in [
                (list, "f4", "spring::OpenServiceSource"),
                (list, rerun, "spring::RerunService"),
                (debugger, rerun, "debugger::RerunSession"),
                (
                    "Workspace debugger_session > Pane > Editor mode=full",
                    if mac { "cmd-r" } else { "ctrl-r" },
                    "buffer_search::DeployReplace",
                ),
            ] {
                assert_eq!(
                    commands(&keymap, stroke, context, cx)
                        .first()
                        .map(String::as_str),
                    Some(action),
                    "{platform} {context} {stroke}"
                );
            }
            assert_eq!(
                commands(&keymap, rerun, list, cx),
                ["spring::RerunService"],
                "Rerun must not fall back to a different session"
            );
            if mac {
                assert_eq!(
                    commands(&keymap, "cmd-down", list, cx),
                    ["spring::OpenServiceSource", "menu::SelectLast"]
                );
                assert_eq!(
                    commands(&keymap, "cmd-down", "Menu", cx),
                    ["menu::SelectLast"]
                );
            }
            for key in [rerun, "cmd-down", "f4"] {
                assert!(!commands(&keymap, key, field, cx).iter().any(|action| {
                    matches!(
                        action.as_str(),
                        "spring::OpenServiceSource"
                            | "spring::RerunService"
                            | "debugger::RerunSession"
                    )
                }));
            }
            let old = if mac { "cmd-shift-f5" } else { "ctrl-shift-f5" };
            assert!(
                !commands(&keymap, old, debugger, cx)
                    .iter()
                    .any(|name| name == "debugger::RerunSession")
            );
        }
    });
}

#[gpui::test]
fn native_keymap_platform_commands_outrank_old_editor_bindings(cx: &mut TestAppContext) {
    let _app = init_keymap_test(cx);
    cx.update(|cx| {
        let mut errors = Vec::new();
        for platform in ["macos", "windows", "linux"] {
            let keymap = platform_keymap(platform, cx);
            for (mac_key, pc_key, action) in [
                ("shift shift", "shift shift", "search::SearchEverywhere"),
                ("ctrl ctrl", "ctrl ctrl", "task::Spawn"),
                ("cmd-shift-a", "ctrl-shift-a", "search::FindAction"),
                ("cmd-o", "ctrl-n", "search::FindClass"),
                ("cmd-shift-o", "ctrl-shift-n", "search::FindFile"),
                ("cmd-alt-o", "ctrl-alt-shift-n", "search::FindSymbol"),
                ("cmd-e", "ctrl-e", "file_finder::RecentFiles"),
                (
                    "cmd-shift-e",
                    "ctrl-shift-e",
                    "file_finder::RecentLocations",
                ),
                ("cmd-b", "ctrl-b", "editor::GoToDefinition"),
                ("cmd-shift-b", "ctrl-shift-b", "editor::GoToTypeDefinition"),
                ("cmd-alt-b", "ctrl-alt-b", "editor::GoToImplementation"),
                ("cmd-p", "ctrl-p", "editor::ShowSignatureHelp"),
                ("f1", "ctrl-q", "editor::Hover"),
                ("cmd-d", "ctrl-d", "editor::DuplicateSelection"),
                ("alt-up", "ctrl-w", "editor::SelectLargerSyntaxNode"),
                (
                    "alt-down",
                    "ctrl-shift-w",
                    "editor::SelectSmallerSyntaxNode",
                ),
                ("alt-enter", "alt-enter", "editor::ToggleCodeActions"),
                ("ctrl-space", "ctrl-space", "editor::ShowCompletions"),
                ("cmd-alt-l", "ctrl-alt-l", "editor::Format"),
                ("ctrl-alt-o", "ctrl-alt-o", "editor::OrganizeImports"),
                ("shift-f6", "shift-f6", "editor::Rename"),
                ("ctrl-t", "ctrl-alt-shift-t", "editor::RefactorThis"),
                ("cmd-f8", "ctrl-f8", "editor::ToggleBreakpoint"),
                (
                    "cmd-shift-f8",
                    "ctrl-shift-f8",
                    "debugger::FocusBreakpointList",
                ),
                ("ctrl-r", "shift-f10", "debugger::RunSelectedConfiguration"),
                ("ctrl-d", "shift-f9", "debugger::DebugSelectedConfiguration"),
                (
                    "ctrl-alt-r",
                    "alt-shift-f10",
                    "debugger::ChooseRunConfiguration",
                ),
                (
                    "ctrl-alt-d",
                    "alt-shift-f9",
                    "debugger::ChooseDebugConfiguration",
                ),
                (
                    "ctrl-shift-r",
                    "ctrl-shift-f10",
                    "debugger::RunContextConfiguration",
                ),
                ("cmd-f2", "ctrl-f2", "debugger::StopActiveExecution"),
                ("cmd-1", "alt-1", "project_panel::ToggleFocus"),
                ("cmd-2", "alt-2", "project_bookmarks::Toggle"),
                ("cmd-3", "alt-3", "search::ToggleFindPanel"),
                ("cmd-4", "alt-4", "terminal_panel::ShowRun"),
                ("cmd-5", "alt-5", "debug_panel::ToggleFocus"),
                ("cmd-6", "alt-6", "diagnostics::ToggleProblems"),
                ("cmd-7", "alt-7", "outline_panel::ToggleFocus"),
                ("cmd-8", "alt-8", "spring::ShowBootDashboard"),
                ("cmd-9", "alt-9", "git_log::ToggleFocus"),
                ("cmd-0", "alt-0", "git_panel::ToggleFocus"),
                ("alt-f12", "alt-f12", "terminal_panel::Toggle"),
                ("cmd-,", "ctrl-alt-s", "zed::OpenSettings"),
                (
                    "cmd-;",
                    "ctrl-alt-shift-s",
                    "workspace::OpenProjectStructure",
                ),
                ("cmd-[", "ctrl-alt-left", "pane::GoBack"),
                ("cmd-]", "ctrl-alt-right", "pane::GoForward"),
                ("cmd-f12", "ctrl-f12", "outline::Toggle"),
                ("cmd-l", "ctrl-g", "go_to_line::Toggle"),
                ("f2", "f2", "editor::GoToDiagnostic"),
                ("shift-f2", "shift-f2", "editor::GoToPreviousDiagnostic"),
                ("cmd-f", "ctrl-f", "buffer_search::Deploy"),
                ("cmd-r", "ctrl-r", "buffer_search::DeployReplace"),
                ("cmd-shift-f", "ctrl-shift-f", "search::FindInFiles"),
                ("cmd-shift-r", "ctrl-shift-r", "search::ReplaceInFiles"),
                ("shift-enter", "shift-enter", "editor::NewlineBelow"),
                ("cmd-alt-enter", "ctrl-alt-enter", "editor::NewlineAbove"),
                ("cmd-s", "ctrl-s", "workspace::SaveAll"),
                (
                    "cmd-shift-f12",
                    "ctrl-shift-f12",
                    "workspace::ToggleAllDocks",
                ),
            ] {
                let key = if platform == "macos" { mac_key } else { pc_key };
                let names = commands(&keymap, key, FULL_EDITOR, cx);
                if names.first().map(String::as_str) != Some(action) {
                    errors.push(format!("{platform} {key} expected {action}, got {names:?}"));
                }
            }
        }
        assert!(errors.is_empty(), "{}", errors.join("\n"));
    });
}

#[gpui::test]
fn native_keymap_docks_and_completion_keep_keyboard_control(cx: &mut TestAppContext) {
    let _app = init_keymap_test(cx);
    cx.update(|cx| {
        for platform in ["macos", "linux", "windows"] {
            let keymap = platform_keymap(platform, cx);
            for context in [
                "Workspace > Dock > ProjectPanel",
                "Workspace > Dock > GitPanel",
                "Workspace > Dock > GitPanel CommitEditor > Editor",
                "Workspace > Dock > DebugPanel > DebugSessionItem > Pane > DebugConsole > Editor",
                "Workspace > Dock > DebugPanel > DebugSessionItem > Pane > VariableList",
            ] {
                assert_eq!(
                    commands(&keymap, "shift-escape", context, cx),
                    ["workspace::CloseActiveDock"],
                    "{platform} {context}"
                );
            }
            for (key, action) in [
                ("ctrl-n", "editor::ContextMenuNext"),
                ("ctrl-p", "editor::ContextMenuPrevious"),
                ("enter", "editor::ConfirmCompletion"),
                ("tab", "editor::ConfirmCompletionReplace"),
            ] {
                let actual = commands(
                    &keymap,
                    key,
                    "Workspace > Pane > Editor mode=full showing_completions",
                    cx,
                );
                assert_eq!(
                    actual.first().map(String::as_str),
                    Some(action),
                    "{platform} {key}: {actual:?}"
                );
            }
            for (key, action) in [
                ("f9", "debugger::Continue"),
                ("f7", "debugger::StepInto"),
                ("shift-f7", "debugger::SmartStepInto"),
                ("alt-f10", "debugger::ShowExecutionPoint"),
                ("f8", "debugger::StepOver"),
                ("shift-f8", "debugger::StepOut"),
            ] {
                let actual = commands(
                    &keymap,
                    key,
                    "Workspace debugger_stopped > Pane > Editor mode=full",
                    cx,
                );
                assert_eq!(
                    actual.first().map(String::as_str),
                    Some(action),
                    "{platform} {key}: {actual:?}"
                );
            }
            let (rerun, stop) = if platform == "macos" {
                ("cmd-r", "cmd-f2")
            } else {
                ("ctrl-f5", "ctrl-f2")
            };
            let run = "Workspace debugger_session > Dock > RunPanel";
            for (key, action) in [
                (rerun, "terminal_panel::RestartSelectedRun"),
                (stop, "terminal_panel::StopSelectedRun"),
            ] {
                assert_eq!(
                    commands(&keymap, key, run, cx).first().map(String::as_str),
                    Some(action),
                    "{platform} {key}"
                );
            }
            assert!(
                !commands(&keymap, "shift-f7", FULL_EDITOR, cx)
                    .iter()
                    .any(|name| name == "debugger::SmartStepInto")
            );
            let protected = if platform == "macos" {
                ["ctrl-d", "ctrl-r", "cmd-f2", "ctrl-alt-d"]
            } else {
                ["ctrl-q", "ctrl-shift-w", "ctrl-w", "ctrl-alt-s"]
            };
            for key in protected {
                let commands = commands(&keymap, key, FULL_EDITOR, cx);
                assert_eq!(commands.len(), 1, "{platform} {key}: {commands:?}");
            }
        }
    });
}

#[gpui::test]
async fn native_keymap_ignores_retired_presets_and_keeps_personal_bindings(
    cx: &mut gpui::TestAppContext,
) {
    let app = init_keymap_test(cx);
    let project = Project::test(app.fs.clone(), [], cx).await;
    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
    window
        .update(cx, |multi, _, cx| {
            multi.workspace().update(cx, |workspace, cx| {
                workspace.register_action(|_, _: &ActionA, _, _| {});
                workspace.register_action(|_, _: &ActionB, _, _| {});
                cx.notify();
            });
        })
        .expect("workspace");
    let executor = cx.executor();
    let user_path = PathBuf::from("/keymap.json");
    app.fs
        .save(
            paths::settings_file(),
            &r#"{"base_keymap":"None"}"#.into(),
            Default::default(),
        )
        .await
        .expect("old profile");
    app.fs
        .save(
            &user_path,
            &r#"[{"bindings":{"backspace":"test_only::ActionA"}}]"#.into(),
            Default::default(),
        )
        .await
        .expect("personal keymap");
    cx.update(|cx| {
        let (keymap_rx, keymap_watcher) =
            watch_config_file(&executor, app.fs.clone(), user_path.clone());
        watch_settings_files(app.fs.clone(), cx);
        handle_keymap_file_changes(keymap_rx, keymap_watcher, cx);
    });
    executor.run_until_parked();
    assert_key_bindings_for(window.into(), cx, vec![("backspace", &ActionA)], line!());
    let actual = |key: &str, cx: &TestAppContext| {
        cx.update(|cx| commands(&cx.key_bindings().borrow(), key, FULL_EDITOR, cx))
    };
    assert_eq!(actual("shift-f6", cx), ["editor::Rename"]);
    let custom = r#"[{"bindings":{"backspace":"test_only::ActionB","shift-f6":null,"ctrl-f19":"zed::OpenOnboarding"}}]"#;
    app.fs
        .save(&user_path, &custom.into(), Default::default())
        .await
        .expect("edit personal bindings");
    executor.run_until_parked();
    for preset in [
        "Atom",
        "VSCode",
        "JetBrains",
        "Cursor",
        "Zed",
        "Emacs",
        "None",
    ] {
        let raw = format!(r#"{{"base_keymap":"{preset}","tab_size":3}}"#);
        app.fs
            .save(
                paths::settings_file(),
                &raw.clone().into(),
                Default::default(),
            )
            .await
            .expect("old preference");
        executor.run_until_parked();
        assert_eq!(
            app.fs
                .load(paths::settings_file())
                .await
                .expect("user settings"),
            raw
        );
        assert_eq!(app.fs.load(&user_path).await.expect("user keymap"), custom);
        assert_key_bindings_for(window.into(), cx, vec![("backspace", &ActionB)], line!());
        assert_eq!(
            actual("backspace", cx).first().map(String::as_str),
            Some("test_only::ActionB")
        );
        assert!(
            actual("shift-f6", cx).is_empty(),
            "disabled key became active for {preset}"
        );
        assert_eq!(actual("alt-f12", cx), ["terminal_panel::Toggle"]);
    }
    app.fs
        .save(&user_path, &"[]".into(), Default::default())
        .await
        .expect("reset to defaults");
    executor.run_until_parked();
    assert_eq!(actual("shift-f6", cx), ["editor::Rename"]);
    assert_eq!(
        actual("backspace", cx).first().map(String::as_str),
        Some("editor::Backspace")
    );
}

#[gpui::test]
fn native_keymap_keeps_tree_and_report_commands_local(cx: &mut TestAppContext) {
    let _app = init_keymap_test(cx);
    cx.update(|cx| {
        for platform in ["macos", "linux", "windows"] {
            let keymap = platform_keymap(platform, cx);
            let primary =
                |context: &str, key: &str| commands(&keymap, key, context, cx).into_iter().next();
            let save = if platform == "macos" {
                "cmd-enter"
            } else {
                "ctrl-enter"
            };
            for context in [
                "Workspace > KeybindEditorModal > KeystrokeInput",
                "Workspace > KeybindEditorModal > Editor mode=single_line",
            ] {
                assert_eq!(
                    primary(context, save).as_deref(),
                    Some("menu::Confirm"),
                    "{platform} {context} {save}",
                );
            }
            for tree in [
                "Workspace > Dock > ProjectPanel menu not_editing project_views",
                "Workspace > Dock > ProjectPanel menu not_editing project_views project_structure",
            ] {
                for (key, expected) in [
                    ("space", "project_panel::Open"),
                    ("enter", "project_panel::OpenPermanent"),
                    ("shift-f6", "project_panel::Rename"),
                ] {
                    assert_eq!(
                        primary(tree, key).as_deref(),
                        Some(expected),
                        "{platform} {tree} {key}"
                    );
                }
            }
            for context in [
                "Workspace > Pane > Diagnostics",
                "Workspace > Pane > Diagnostics > Editor mode=full multibuffer",
            ] {
                assert_eq!(
                    primary(context, "ctrl-r").as_deref(),
                    Some("diagnostics::ToggleDiagnosticsRefresh"),
                    "{platform} {context}"
                );
            }
            let source = if platform == "macos" {
                "debugger::RunSelectedConfiguration"
            } else {
                "buffer_search::DeployReplace"
            };
            for context in [
                FULL_EDITOR,
                "Workspace > Pane > Editor mode=full multibuffer",
            ] {
                assert_eq!(
                    primary(context, "ctrl-r").as_deref(),
                    Some(source),
                    "{platform} {context}"
                );
            }
            let stopped = "Workspace debugger_stopped > Pane > Editor mode=full";
            let run_to_cursor = if platform == "linux" {
                "alt-shift-9"
            } else {
                "alt-f9"
            };
            assert_eq!(
                primary(stopped, run_to_cursor).as_deref(),
                Some("debugger::RunToCursor")
            );
            if platform == "linux" {
                assert_eq!(
                    primary(FULL_EDITOR, "ctrl-7").as_deref(),
                    Some("editor::FindUsagesInFile")
                );
                assert_eq!(
                    primary(stopped, "alt-shift-8").as_deref(),
                    Some("debugger::EvaluateSelectedText")
                );
                assert!(primary(FULL_EDITOR, "ctrl-alt-f7").is_none());
                assert!(primary(stopped, "alt-f9").is_none());
            }
        }
    });
}

fn menu_action<'a>(items: &'a [gpui::MenuItem], label: &str) -> Option<&'a dyn Action> {
    items.iter().find_map(|item| match item {
        gpui::MenuItem::Action { name, action, .. } if name.as_ref() == label => {
            Some(action.as_ref())
        }
        gpui::MenuItem::Submenu(menu) => menu_action(&menu.items, label),
        _ => None,
    })
}

#[gpui::test]
fn native_keymap_menus_and_shortcuts_use_the_same_action_and_arguments(cx: &mut TestAppContext) {
    let _app = init_keymap_test(cx);
    cx.update(assert_native_menu_bindings);
}

fn assert_native_menu_bindings(cx: &mut App) {
    let menus = app_menus(cx);
    let contexts = ["Workspace", "Pane", "Editor mode=full extension=java"]
        .map(|value| gpui::KeyContext::parse(value).expect("java source"));
    for platform in ["macos", "linux", "windows"] {
        let keymap = platform_keymap(platform, cx);
        for (menu, label, mac, other) in [
            ("File", "Save All", "cmd-s", "ctrl-s"),
            ("File", "Close Editor", "cmd-w", "ctrl-f4"),
            ("File", "Project Structure…", "cmd-;", "ctrl-alt-shift-s"),
            ("Edit", "Find", "cmd-f", "ctrl-f"),
            ("Edit", "Paste from History…", "cmd-shift-v", "ctrl-shift-v"),
            (
                "Edit",
                "Paste as Plain Text",
                "cmd-alt-shift-v",
                "ctrl-alt-shift-v",
            ),
            ("Edit", "Duplicate Selection", "cmd-d", "ctrl-d"),
            ("Edit", "Toggle Case", "cmd-shift-u", "ctrl-shift-u"),
            ("Edit", "Select Next Occurrence", "ctrl-g", "alt-j"),
            ("Navigate", "Go to Class", "cmd-o", "ctrl-n"),
            ("Navigate", "Go to File...", "cmd-shift-o", "ctrl-shift-n"),
            (
                "Navigate",
                "Go to Symbol in Project",
                "cmd-alt-o",
                "ctrl-alt-shift-n",
            ),
            ("Navigate", "Recent Files", "cmd-e", "ctrl-e"),
            (
                "Navigate",
                "Recent Locations",
                "cmd-shift-e",
                "ctrl-shift-e",
            ),
            ("Navigate", "Back", "cmd-[", "ctrl-alt-left"),
            ("Navigate", "Forward", "cmd-]", "ctrl-alt-right"),
            ("Navigate", "Go to Definition", "cmd-b", "ctrl-b"),
            (
                "Navigate",
                "Go to Implementation",
                "cmd-alt-b",
                "ctrl-alt-b",
            ),
            ("Navigate", "Next Problem", "f2", "f2"),
            ("Code", "Show Context Actions", "alt-enter", "alt-enter"),
            ("Code", "Move Statement Up", "cmd-shift-up", "ctrl-shift-up"),
            (
                "Code",
                "Move Statement Down",
                "cmd-shift-down",
                "ctrl-shift-down",
            ),
            ("Code", "Move Line Up", "alt-shift-up", "alt-shift-up"),
            ("Code", "Move Line Down", "alt-shift-down", "alt-shift-down"),
            ("Code", "Basic Completion", "ctrl-space", "ctrl-space"),
            (
                "Code",
                "Type-Matching Completion",
                "ctrl-shift-space",
                "ctrl-shift-space",
            ),
            (
                "Code",
                "Complete Current Statement",
                "cmd-shift-enter",
                "ctrl-shift-enter",
            ),
            ("Code", "Generate…", "cmd-n", "alt-insert"),
            ("Code", "Find Usages", "alt-f7", "alt-f7"),
            (
                "Code",
                "Show Usages",
                "cmd-alt-f7",
                if platform == "linux" {
                    "ctrl-alt-7"
                } else {
                    "ctrl-alt-f7"
                },
            ),
            ("Code", "Optimize Imports", "ctrl-alt-o", "ctrl-alt-o"),
            ("Code", "Toggle Line Comment", "cmd-/", "ctrl-/"),
            ("Refactor", "Rename", "shift-f6", "shift-f6"),
            ("Refactor", "Refactor This…", "ctrl-t", "ctrl-alt-shift-t"),
            ("Refactor", "Extract Method", "cmd-alt-m", "ctrl-alt-m"),
            ("Run", "Run", "ctrl-r", "shift-f10"),
            ("Run", "Debug", "ctrl-d", "shift-f9"),
            (
                "Run",
                "Choose Run Configuration",
                "ctrl-alt-r",
                "alt-shift-f10",
            ),
            (
                "Run",
                "Choose Debug Configuration",
                "ctrl-alt-d",
                "alt-shift-f9",
            ),
            ("Run", "Stop", "cmd-f2", "ctrl-f2"),
            ("Run", "View Breakpoints", "cmd-shift-f8", "ctrl-shift-f8"),
            (
                "Run",
                "Toggle Temporary Line Breakpoint",
                "cmd-alt-shift-f8",
                "ctrl-alt-shift-f8",
            ),
            ("View", "Run", "cmd-4", "alt-4"),
            ("View", "Problems", "cmd-6", "alt-6"),
            ("View", "Terminal", "alt-f12", "alt-f12"),
            ("Git", "Commit…", "cmd-k", "ctrl-k"),
            ("Help", "Find Action", "cmd-shift-a", "ctrl-shift-a"),
        ] {
            let current = menus
                .iter()
                .find(|entry| entry.name == menu)
                .unwrap_or_else(|| panic!("missing {menu}"));
            let expected = menu_action(&current.items, label)
                .unwrap_or_else(|| panic!("missing {menu}/{label}"));
            let key = if platform == "macos" { mac } else { other };
            let input =
                [gpui::Keystroke::parse_with_os(key, cx.platform_info().os).expect("keystroke")];
            let (actual, pending) = keymap.bindings_for_input(&input, &contexts);
            assert!(!pending, "{platform} {key} is an unfinished command");
            assert!(
                actual
                    .first()
                    .is_some_and(|binding| binding.action().partial_eq(expected)),
                "{platform} {key} disagrees with {menu}/{label}, expected {}, got {:?}",
                expected.name(),
                actual
                    .iter()
                    .map(|entry| (entry.action().name(), entry.action_input()))
                    .collect::<Vec<_>>()
            );
        }
    }
}

#[gpui::test]
async fn native_keymap_debug_and_run_leave_editor_text_and_history_intact(cx: &mut TestAppContext) {
    let app = init_test(cx);
    cx.update(load_default_keymap);
    let project = Project::test(app.fs.clone(), [], cx).await;
    let (multi, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let owner = multi.read_with(&*cx, |multi, _| multi.workspace().clone());
    let buffer = cx.new(|cx| language::Buffer::local("alpha", cx));
    let editor =
        cx.new_window_entity(|window, cx| Editor::for_buffer(buffer, Some(project), window, cx));
    owner.update_in(cx, |workspace, window, cx| {
        workspace.add_item_to_active_pane(Box::new(editor.clone()), None, true, window, cx);
    });
    cx.run_until_parked();
    let dispatched = Rc::new(RefCell::new(Vec::new()));
    let _events = cx.update(|window, cx| {
        assert!(editor.read(cx).is_focused(window));
        let dispatched = dispatched.clone();
        cx.observe_keystrokes(move |event, _, _| {
            if let Some(action) = &event.action {
                dispatched.borrow_mut().push(action.name().to_owned());
            }
        })
    });
    for (mac, other, action, mode) in [
        (
            "ctrl-d",
            "shift-f9",
            "debugger::DebugSelectedConfiguration",
            "run-mode-debug",
        ),
        (
            "ctrl-r",
            "shift-f10",
            "debugger::RunSelectedConfiguration",
            "run-mode-task",
        ),
    ] {
        cx.simulate_keystrokes(if cfg!(target_os = "macos") {
            mac
        } else {
            other
        });
        cx.run_until_parked();
        assert_eq!(dispatched.borrow().last().map(String::as_str), Some(action));
        assert!(
            cx.debug_bounds("run-configuration-modal").is_some(),
            "{action} chooser"
        );
        assert!(
            cx.debug_bounds(mode).is_some(),
            "unexpected chooser for {action}"
        );
        assert_eq!(
            editor.read_with(&*cx, |editor, cx| editor.text(cx)),
            "alpha"
        );
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert!(cx.debug_bounds("run-configuration-modal").is_none());
        cx.update(|window, cx| assert!(editor.read(cx).is_focused(window)));
    }
    cx.simulate_keystrokes(if cfg!(target_os = "macos") {
        "cmd-d"
    } else {
        "ctrl-d"
    });
    cx.run_until_parked();
    assert_eq!(
        editor.read_with(&*cx, |editor, cx| editor.text(cx)),
        "alpha\nalpha"
    );
    cx.simulate_keystrokes(if cfg!(target_os = "macos") {
        "cmd-z"
    } else {
        "ctrl-z"
    });
    cx.run_until_parked();
    assert_eq!(
        editor.read_with(&*cx, |editor, cx| editor.text(cx)),
        "alpha"
    );
}

#[gpui::test]
async fn native_keymap_modifier_taps_open_search_and_task_chooser_once(cx: &mut TestAppContext) {
    let app = init_test(cx);
    cx.update(|cx| {
        file_finder::init(cx);
        file_finder::init_search_everywhere(cx, command_palette::searchable_command_name);
        load_default_keymap(cx);
    });
    let project = Project::test(app.fs.clone(), [], cx).await;
    let (multi, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let owner = multi.read_with(&*cx, |multi, _| multi.workspace().clone());
    let editor = cx.new_window_entity(|window, cx| {
        let buffer = cx.new(|cx| language::Buffer::local("workspace", cx));
        Editor::for_buffer(buffer, Some(project), window, cx)
    });
    owner.update_in(cx, |workspace, window, cx| {
        workspace.add_item_to_active_pane(Box::new(editor.clone()), None, true, window, cx);
    });
    cx.run_until_parked();
    for (modifier, context) in [
        (
            Modifiers {
                shift: true,
                ..Modifiers::none()
            },
            "SearchEverywhere",
        ),
        (
            Modifiers {
                control: true,
                ..Modifiers::none()
            },
            "RunModal",
        ),
    ] {
        for second_tap in [false, true] {
            cx.simulate_modifiers_change(modifier);
            cx.simulate_modifiers_change(Modifiers::none());
            cx.run_until_parked();
            cx.update(|window, _| {
                let stack = window.context_stack();
                assert_eq!(
                    stack.iter().any(|element| element.contains(context)),
                    second_tap,
                    "{context}: {stack:?}"
                );
                assert_eq!(
                    window.has_pending_keystrokes(),
                    !second_tap,
                    "{context}: {stack:?}"
                );
            });
        }
        if context == "RunModal" {
            assert!(cx.debug_bounds("run-mode-task").is_some());
        }
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        cx.update(|window, cx| {
            assert!(editor.read(cx).is_focused(window));
            assert_eq!(editor.read(cx).text(cx), "workspace");
            assert!(owner.read(cx).running_task(cx).is_none());
        });
    }
}

#[gpui::test]
fn native_keymap_reloads_modes_even_with_an_unfinished_personal_edit(cx: &mut TestAppContext) {
    let _state = init_keymap_test(cx);
    let (sender, receiver) = futures::channel::mpsc::unbounded();
    cx.update(|cx| handle_keymap_file_changes(receiver, Task::ready(()), cx));
    sender
        .unbounded_send(
            r#"[{"bindings":{"shift-f6":null,"ctrl-alt-f10":"test_only::ActionA"}}]"#.into(),
        )
        .expect("install overrides");
    cx.run_until_parked();
    let verify = |expect_mode: bool, cx: &TestAppContext| {
        cx.update(|cx| {
            let store = cx.key_bindings();
            let keys = store.borrow();
            assert_eq!(
                keys.bindings()
                    .any(|binding| binding.meta() == Some(KeybindSource::Vim.meta())),
                expect_mode
            );
            assert!(commands(&keys, "shift-f6", FULL_EDITOR, cx).is_empty());
            assert_eq!(
                commands(&keys, "ctrl-alt-f10", FULL_EDITOR, cx),
                ["test_only::ActionA"]
            );
        })
    };
    verify(false, cx);
    sender
        .unbounded_send("[{".into())
        .expect("partially typed JSON");
    cx.run_until_parked();
    for (vim, helix) in [(true, false), (false, false), (false, true), (false, false)] {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.vim_mode = Some(vim);
                settings.helix_mode = Some(helix);
            });
        });
        cx.run_until_parked();
        verify(vim || helix, cx);
    }
    sender
        .unbounded_send("[]".into())
        .expect("reset personal bindings");
    cx.run_until_parked();
    cx.update(|cx| {
        assert_eq!(
            commands(&cx.key_bindings().borrow(), "shift-f6", FULL_EDITOR, cx),
            ["editor::Rename"]
        );
    });
}

#[gpui::test]
fn native_keymap_settings_keep_apply_accept_and_search_in_the_dialog(cx: &mut TestAppContext) {
    let _app = init_keymap_test(cx);
    cx.update(|cx| {
        for platform in ["macos", "windows", "linux"] {
            let keymap = platform_keymap(platform, cx);
            let mac = platform == "macos";
            for context in [
                "SettingsWindow",
                "SettingsWindow > NavigationMenu",
                "SettingsWindow > Editor mode=single_line",
                "SettingsWindow > SettingsChoice",
                "SettingsWindow > SettingsMap",
                "SettingsWindow > SettingsCollection",
                "SettingsWindow > SettingsChoice > Editor mode=single_line",
                "SettingsWindow > SettingsCollection > Editor mode=single_line",
                "SettingsWindow > SettingsMap > Editor mode=single_line",
            ] {
                for (mac_key, pc_key, action) in [
                    ("cmd-s", "ctrl-s", "settings_editor::ApplySettings"),
                    ("cmd-enter", "ctrl-enter", "settings_editor::AcceptSettings"),
                    ("cmd-,", "ctrl-alt-s", "search::FocusSearch"),
                    (
                        "cmd-alt-,",
                        "ctrl-alt-,",
                        "settings_editor::OpenCurrentFile",
                    ),
                ] {
                    let key = if mac { mac_key } else { pc_key };
                    let actual = commands(&keymap, key, context, cx);
                    assert_eq!(
                        actual.first().map(String::as_str),
                        Some(action),
                        "{platform} {key} in {context} {actual:?}"
                    );
                }
            }
        }
    });
}
