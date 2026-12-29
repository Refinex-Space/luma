use super::*;
use crate::code_quality::inspection_actions::tests::setup;
use editor::test::editor_lsp_test_context::EditorLspTestContext;
use gpui::TestAppContext;

const ORIGINAL: &str = "import java.util.List;\nclass A {}";

fn edit(range: [u32; 4], text: &str) -> Edit {
    Edit {
        range,
        text: text.into(),
    }
}

fn remove_import() -> Vec<Edit> {
    vec![edit([0, 0, 1, 0], "")]
}

fn report(buffer: &Entity<Buffer>, edits: Vec<Edit>, cx: &App) -> FileResult {
    FileResult {
        stamp: 42,
        buffer: Some((buffer.entity_id(), buffer.read(cx).version())),
        issues: vec![Issue {
            rule: "java:S1128".into(),
            name: "Unused import".into(),
            severity: "MINOR".into(),
            kind: "CODE_SMELL".into(),
            message: "Unused import".into(),
            description: String::new(),
            impacts: String::new(),
            range: [0, 7, 0, 21],
            fixes: vec![Fix {
                message: "Remove import".into(),
                edits,
            }],
            related: Vec::new(),
        }],
        ..FileResult::default()
    }
}

async fn action(
    cx: &mut EditorLspTestContext,
    service: &Entity<QualityService>,
    edits: Vec<Edit>,
) -> (Entity<Buffer>, CodeAction) {
    let buffer =
        cx.update_editor(|editor, _, cx| editor.buffer().read(cx).as_singleton().expect("source"));
    let actions = cx
        .update(|window, cx| {
            service.update(cx, |service, cx| {
                let path = buffer_path(buffer.read(cx), cx).expect("source path");
                let mut report = report(&buffer, edits, cx);
                report.source = scope::Source::capture(service, &path, cx);
                service.results.insert(path, report);
            });
            let anchor = buffer.read(cx).anchor_before(0usize);
            Provider(service.downgrade()).code_actions(&buffer, anchor..anchor, window, cx)
        })
        .await
        .expect("actions");
    (buffer, actions.into_iter().next().expect("quick fix"))
}

#[gpui::test]
async fn editor_quick_fix_waits_for_explicit_confirmation(cx: &mut TestAppContext) {
    let (mut cx, service) = setup(cx).await;
    let (buffer, action) = action(&mut cx, &service, remove_import()).await;
    let pending = cx.update(|window, cx| {
        Provider(service.downgrade()).apply_code_action(buffer.clone(), action, true, window, cx)
    });
    cx.run_until_parked();
    assert_eq!(cx.buffer_text(), ORIGINAL);
    let workspace = cx.workspace.clone();
    assert!(cx.update(|window, cx| {
        workspace.update(cx, |workspace, cx| workspace.has_active_modal(window, cx))
    }));
    cx.dispatch_action(menu::Confirm);
    let transaction = pending.await.expect("confirm");
    assert!(transaction.0.contains_key(&buffer));
    assert_eq!(cx.buffer_text(), "class A {}");
}

#[gpui::test]
async fn coincident_insertions_are_not_a_deterministic_fix(cx: &mut TestAppContext) {
    let (mut cx, service) = setup(cx).await;
    let (buffer, action) = action(
        &mut cx,
        &service,
        vec![edit([0, 0, 0, 0], "// A\n"), edit([0, 0, 0, 0], "// B\n")],
    )
    .await;
    let result = cx
        .update(|window, cx| {
            Provider(service.downgrade()).apply_code_action(buffer, action, true, window, cx)
        })
        .await;
    assert!(result.is_err());
    assert_eq!(cx.buffer_text(), ORIGINAL);
}

fn preview(
    cx: &mut EditorLspTestContext,
    service: &Entity<QualityService>,
    buffer: &Entity<Buffer>,
    action: &CodeAction,
) -> Task<Result<ProjectTransaction>> {
    let pending = cx.update(|window, cx| {
        Provider(service.downgrade()).apply_code_action(
            buffer.clone(),
            action.clone(),
            true,
            window,
            cx,
        )
    });
    cx.run_until_parked();
    pending
}

fn dialog(cx: &mut EditorLspTestContext) -> Option<Entity<preview::FixPreview>> {
    let workspace = cx.workspace.clone();
    cx.update(|_, cx| workspace.read(cx).active_modal::<preview::FixPreview>(cx))
}

#[gpui::test]
async fn cancelled_or_replaced_fix_never_writes(cx: &mut TestAppContext) {
    let (mut cx, service) = setup(cx).await;
    let (buffer, action) = action(&mut cx, &service, remove_import()).await;
    let workspace = cx.workspace.clone();
    let focus = cx.update(|window, cx| window.focused(cx).expect("editor focus"));
    let pending = preview(&mut cx, &service, &buffer, &action);
    let original = dialog(&mut cx).expect("preview");
    let duplicate = preview(&mut cx, &service, &buffer, &action);
    assert!(duplicate.await.expect("no nested dialog").0.is_empty());
    assert_eq!(dialog(&mut cx), Some(original));
    cx.dispatch_action(menu::Cancel);
    assert!(pending.await.expect("cancel").0.is_empty());
    assert!(dialog(&mut cx).is_none());
    assert!(cx.update(|window, _| focus.is_focused(window)));
    let pending = preview(&mut cx, &service, &buffer, &action);
    let _retained = dialog(&mut cx).expect("preview");
    cx.update(|window, cx| {
        workspace.update(cx, |workspace, cx| {
            assert!(workspace.hide_modal(window, cx))
        });
    });
    assert!(pending.await.expect("dismiss").0.is_empty());
    assert_eq!(cx.buffer_text(), ORIGINAL);
    let pending = preview(&mut cx, &service, &buffer, &action);
    cx.update(|_, cx| {
        service.update(cx, |service, cx| {
            let path = buffer_path(buffer.read(cx), cx).expect("source");
            let mut replacement = report(&buffer, vec![edit([1, 6, 1, 7], "B")], cx);
            replacement.source = scope::Source::capture(service, &path, cx);
            service.results.insert(path, replacement);
        });
    });
    cx.dispatch_action(menu::Confirm);
    assert!(pending.await.is_err());
    assert_eq!(cx.buffer_text(), ORIGINAL);
    cx.dispatch_action(menu::Cancel);
    assert!(preview(&mut cx, &service, &buffer, &action).await.is_err());
    assert!(dialog(&mut cx).is_none());
}

#[gpui::test]
async fn document_version_permissions_and_conflicts_are_rechecked(cx: &mut TestAppContext) {
    let (mut cx, service) = setup(cx).await;
    let (buffer, first) = action(&mut cx, &service, remove_import()).await;
    let pending = preview(&mut cx, &service, &buffer, &first);
    cx.update_buffer(|buffer, cx| {
        buffer.edit([(0..0, "// typed\n")], None, cx);
    });
    cx.dispatch_action(menu::Confirm);
    let error = pending.await.err().expect("edited after opening preview");
    assert!(error.is::<editor::PresentedCodeActionError>());
    assert_eq!(cx.buffer_text(), format!("// typed\n{ORIGINAL}"));
    cx.dispatch_action(menu::Cancel);
    cx.update_buffer(|buffer, cx| buffer.undo(cx).expect("undo typing"));
    cx.run_until_parked();
    assert!(preview(&mut cx, &service, &buffer, &first).await.is_err());

    let (buffer, fresh) = action(&mut cx, &service, remove_import()).await;
    let pending = preview(&mut cx, &service, &buffer, &fresh);
    cx.update_buffer(|buffer, cx| buffer.set_capability(language::Capability::ReadOnly, cx));
    cx.dispatch_action(menu::Confirm);
    assert!(pending.await.is_err());
    assert_eq!(cx.buffer_text(), ORIGINAL);
    cx.dispatch_action(menu::Cancel);
    cx.update_buffer(|buffer, cx| buffer.set_capability(language::Capability::ReadWrite, cx));
    let pending = preview(&mut cx, &service, &buffer, &fresh);
    cx.update_buffer(|buffer, _| buffer.set_conflict());
    cx.dispatch_action(menu::Confirm);
    assert!(pending.await.is_err());
    assert_eq!(cx.buffer_text(), ORIGINAL);
}

#[gpui::test]
async fn regranting_trust_cannot_revive_an_old_fix(cx: &mut TestAppContext) {
    use project::trusted_worktrees::PathTrust;
    let (mut cx, service) = setup(cx).await;
    let (buffer, action) = action(&mut cx, &service, remove_import()).await;
    let pending = preview(&mut cx, &service, &buffer, &action);
    cx.update(|_, cx| {
        let trust = TrustedWorktrees::try_get_global(cx).expect("trust");
        let project = service.read(cx).project.read(cx);
        let tree = project.worktrees(cx).next().expect("tree").read(cx).id();
        let store = project.worktree_store();
        trust.update(cx, |trust, cx| {
            let scope = || [PathTrust::Worktree(tree)].into_iter().collect();
            trust.restrict(store.downgrade(), scope(), cx);
            trust.trust(&store, scope(), cx);
        });
    });
    cx.run_until_parked();
    cx.dispatch_action(menu::Confirm);
    assert!(pending.await.is_err());
    assert_eq!(cx.buffer_text(), ORIGINAL);
}

#[gpui::test]
async fn switching_workspaces_cancels_the_old_preview(cx: &mut TestAppContext) {
    let (mut cx, service) = setup(cx).await;
    let second = cx.update(|_, cx| service.read(cx).project.clone());
    let (buffer, action) = action(&mut cx, &service, remove_import()).await;
    let pending = preview(&mut cx, &service, &buffer, &action);
    let original = cx.workspace.clone();
    let multi = cx.update(|window, _| {
        window
            .root::<workspace::MultiWorkspace>()
            .flatten()
            .expect("window")
    });
    cx.update(|window, cx| {
        let state = original.read(cx).app_state().clone();
        let other = cx.new(|cx| Workspace::new(None, second, state, window, cx));
        multi.update(cx, |multi, cx| multi.activate(other, None, window, cx));
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        multi.update(cx, |multi, cx| multi.activate(original, None, window, cx));
    });
    cx.run_until_parked();
    assert!(dialog(&mut cx).is_none());
    assert!(pending.await.expect("cancel").0.is_empty());
    assert_eq!(cx.buffer_text(), ORIGINAL);
}

#[gpui::test]
async fn closed_file_with_retained_buffer_requires_a_new_report(cx: &mut TestAppContext) {
    let (mut cx, service) = setup(cx).await;
    let path = EditorLspTestContext::root_path().join("dir/closed.java");
    let project = cx.update(|_, cx| service.read(cx).project.clone());
    let fs = cx.update(|_, cx| project.read(cx).fs().as_fake());
    fs.insert_file(&path, ORIGINAL.as_bytes().to_vec()).await;
    cx.run_until_parked();
    let buffer = cx
        .update(|_, cx| {
            project.update(cx, |project, cx| {
                let location = project.find_project_path(&path, cx).expect("file");
                project.open_buffer(location, cx)
            })
        })
        .await
        .expect("retained buffer");
    cx.update(|window, cx| {
        service.update(cx, |service, cx| {
            let mut old = report(&buffer, remove_import(), cx);
            old.source = scope::Source::capture(service, &path, cx);
            assert!(old.source.is_some());
            service.results.insert(path.clone(), old);
            service.preview_fix(path.clone(), 42, 0, 0, window, cx);
        });
    });
    cx.run_until_parked();
    assert!(dialog(&mut cx).is_none());
    cx.update(|window, cx| {
        service.update(cx, |service, cx| {
            assert!(service.tracked.values().any(|(open, _)| open == &path));
            assert!(!service.results.contains_key(&path));
            service.preview_fix(path.clone(), 42, 0, 0, window, cx);
        });
    });
    cx.run_until_parked();
    assert!(dialog(&mut cx).is_none());
    assert_eq!(cx.update(|_, cx| buffer.read(cx).text()), ORIGINAL);
}

#[test]
fn edits_use_exact_utf16_and_visible_normalized_replacements() {
    let buffer = text::Buffer::new(
        text::ReplicaId::LOCAL,
        text::BufferId::new(1).expect("id"),
        "😀abcd\n",
    );
    let check = |edits| {
        checked_edits(
            buffer.snapshot(),
            &Fix {
                message: "Fix".into(),
                edits,
            },
        )
    };
    let replace = edit([0, 2, 0, 4], "X");
    assert_eq!(
        check(vec![edit([0, 4, 0, 6], "Y\r\n"), replace.clone()]).expect("adjacent"),
        vec![(4..6, "X".to_owned()), (6..8, "Y\n".to_owned())]
    );
    for edits in [
        Vec::new(),
        vec![edit([0, 1, 0, 2], "bad")],
        vec![edit([0, 4, 0, 2], "bad")],
        vec![edit([0, 2, 0, 7], "bad")],
        vec![edit([0, 2, 2, 0], "bad")],
        vec![edit([0, 2, 0, 4], "ab")],
        vec![edit([0, 2, 0, 4], ""), edit([0, 4, 0, 4], "ab")],
        vec![replace.clone(), edit([0, 2, 0, 2], "bad")],
        vec![replace.clone(), edit([0, 3, 0, 3], "bad")],
        vec![replace, edit([0, 3, 0, 6], "bad")],
        vec![edit([0, 0, 0, 0], &"X".repeat(65537))],
    ] {
        assert!(check(edits).is_err());
    }
}

#[gpui::test]
async fn panel_confirmation_queues_one_recheck_and_one_undo(cx: &mut TestAppContext) {
    use gpui::{Modifiers, point, px, size};
    let (mut cx, service) = setup(cx).await;
    let (buffer, _) = action(
        &mut cx,
        &service,
        vec![edit([1, 6, 1, 7], "NewName"), edit([0, 0, 1, 0], "")],
    )
    .await;
    let path = cx.update(|_, cx| {
        cx.bind_keys([
            gpui::KeyBinding::new("escape", menu::Cancel, Some("QualityFixPreview")),
            gpui::KeyBinding::new("enter", menu::Confirm, Some("QualityFixPreview")),
        ]);
        service.update(cx, |service, _| service.running = true);
        buffer_path(buffer.read(cx), cx).expect("source")
    });
    let viewport = size(px(396.), px(490.));
    cx.simulate_resize(viewport);
    cx.simulate_accessibility_activation();
    let show = |cx: &mut EditorLspTestContext| {
        cx.update(|window, cx| {
            service.update(cx, |service, cx| {
                service.preview_fix(path.clone(), 42, 0, 0, window, cx)
            });
        });
        cx.run_until_parked();
        assert!(dialog(cx).is_some());
    };
    show(&mut cx);
    let bounds = crate::test_layout::bounds(&mut cx, "quality-fix-preview");
    assert!(bounds.left() >= px(0.) && bounds.right() <= viewport.width);
    assert!(bounds.top() >= px(0.) && bounds.bottom() <= viewport.height);
    let controls = cx.update(|window, _| window.debug_a11y_tree_json().expect("controls"));
    for label in ["Review Quick Fix", "Cancel", "Apply Quick Fix"] {
        assert!(controls.contains(label), "{label}");
    }
    cx.simulate_keystrokes("escape");
    assert!(dialog(&mut cx).is_none());
    assert_eq!(cx.buffer_text(), ORIGINAL);
    show(&mut cx);
    cx.simulate_click(point(px(4.), px(4.)), Modifiers::none());
    cx.run_until_parked();
    assert!(dialog(&mut cx).is_none());
    assert_eq!(cx.buffer_text(), ORIGINAL);
    show(&mut cx);
    cx.simulate_keystrokes("enter");
    assert!(dialog(&mut cx).is_none());
    assert_eq!(cx.buffer_text(), "class NewName {}");
    cx.update(|_, cx| {
        let service = service.read(cx);
        assert_eq!(service.pending.iter().collect::<Vec<_>>(), vec![&path]);
        assert!(!service.timers.contains_key(&path));
        assert!(!service.results.contains_key(&path));
    });
    cx.update_buffer(|buffer, cx| buffer.undo(cx).expect("one undo"));
    assert_eq!(cx.buffer_text(), ORIGINAL);
}

#[gpui::test]
async fn anonymous_reports_supply_no_fixes(cx: &mut TestAppContext) {
    let (mut cx, service) = setup(cx).await;
    let (buffer, old_action) = action(&mut cx, &service, remove_import()).await;
    let actions = cx
        .update(|window, cx| {
            let path = buffer_path(buffer.read(cx), cx).expect("path");
            service.update(cx, |service, cx| {
                service
                    .results
                    .insert(path, report(&buffer, remove_import(), cx));
            });
            let anchor = buffer.read(cx).anchor_before(0usize);
            Provider(service.downgrade()).code_actions(&buffer, anchor..anchor, window, cx)
        })
        .await
        .expect("actions");
    assert!(actions.is_empty());
    assert!(
        preview(&mut cx, &service, &buffer, &old_action)
            .await
            .is_err()
    );
    assert_eq!(cx.buffer_text(), ORIGINAL);
}

#[gpui::test]
async fn disabling_a_rule_or_marking_the_source_private_invalidates_the_preview(
    cx: &mut TestAppContext,
) {
    use gpui::UpdateGlobal as _;
    let (mut cx, service) = setup(cx).await;
    for settings in [
        r#"{"code_quality":{"rules":{"java:S1128":{"enabled":false}}}}"#,
        r#"{"read_only_files":["**/*.java"]}"#,
        r#"{"private_files":["**/*.java"]}"#,
    ] {
        let (buffer, action) = action(&mut cx, &service, remove_import()).await;
        let pending = preview(&mut cx, &service, &buffer, &action);
        assert!(dialog(&mut cx).is_some());
        let update_settings = |cx: &mut EditorLspTestContext, settings: &str| {
            cx.update(|_, cx| {
                SettingsStore::update_global(cx, |store, cx| {
                    store
                        .set_user_settings(settings, cx)
                        .result()
                        .expect("policy");
                });
            });
            cx.run_until_parked();
        };
        update_settings(&mut cx, settings);
        cx.dispatch_action(menu::Confirm);
        assert!(pending.await.is_err());
        assert_eq!(cx.buffer_text(), ORIGINAL);
        cx.dispatch_action(menu::Cancel);
        update_settings(&mut cx, "{}");
    }
}

#[gpui::test]
async fn changing_scope_or_cancelling_invalidates_an_open_preview(cx: &mut TestAppContext) {
    let (mut cx, service) = setup(cx).await;
    let (buffer, action) = action(&mut cx, &service, remove_import()).await;
    for cancel in [false, true] {
        let pending = preview(&mut cx, &service, &buffer, &action);
        assert!(dialog(&mut cx).is_some());
        cx.update(|_, cx| {
            service.update(cx, |service, cx| {
                if cancel {
                    service.cancel(cx);
                } else {
                    service.scan(
                        Scope::Directory(EditorLspTestContext::root_path().join("empty")),
                        cx,
                    );
                }
            })
        });
        cx.run_until_parked();
        cx.dispatch_action(menu::Confirm);
        assert!(pending.await.is_err());
        assert_eq!(cx.buffer_text(), ORIGINAL);
        cx.dispatch_action(menu::Cancel);
        cx.run_until_parked();
    }
}

#[gpui::test]
async fn preview_cycles_between_controls_and_enter_respects_focus(cx: &mut TestAppContext) {
    let (mut cx, service) = setup(cx).await;
    let (buffer, action) = action(&mut cx, &service, remove_import()).await;
    let pending = preview(&mut cx, &service, &buffer, &action);
    let focused = |cx: &mut EditorLspTestContext| {
        cx.update(|window, cx| window.focused(cx).expect("modal focus"))
    };
    let root = focused(&mut cx);
    cx.dispatch_action(menu::SelectNext);
    let cancel = focused(&mut cx);
    assert_ne!(cancel, root);
    cx.dispatch_action(menu::SelectPrevious);
    let confirm = focused(&mut cx);
    assert_ne!(confirm, root);
    assert_ne!(confirm, cancel);
    cx.dispatch_action(menu::SelectNext);
    assert_eq!(focused(&mut cx), cancel);
    cx.dispatch_action(menu::Confirm);
    assert!(pending.await.expect("cancel").0.is_empty());
    assert_eq!(cx.buffer_text(), ORIGINAL);
}
