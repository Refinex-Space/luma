use super::*;

#[gpui::test]
async fn markdown_document_default_is_ready_before_language_load(cx: &mut TestAppContext) {
    let (project, workspace, window) =
        markdown_workspace(cx, json!({"guide.md": "# Getting started\n"}), true).await;
    open_project_file(cx, &project, &window, "guide.md", None, true).await;
    let preview = workspace.read_with(cx, |workspace, cx| {
        workspace
            .active_item_as::<MarkdownPreviewView>(cx)
            .expect("a fresh install opens the document view")
    });
    let visual = &mut VisualTestContext::from_window(window.into(), cx);
    visual.run_until_parked();
    for (mode, selector) in [
        ("preview", "markdown-mode-preview"),
        ("source", "markdown-mode-source"),
        ("write", "markdown-mode-write"),
        ("preview", "markdown-mode-preview"),
    ] {
        let control = visual.debug_bounds(selector).expect("mode button");
        if let Some(zoom) = visual.debug_bounds("ICON-Maximize") {
            assert!(
                zoom.bottom() <= control.top(),
                "duplicate zoom inside Markdown toolbar"
            );
        }
        visual.simulate_click(control.center(), Modifiers::default());
        visual.run_until_parked();
        workspace.read_with(visual, |workspace, cx| {
            let pane = workspace.active_pane().read(cx);
            assert_eq!(pane.items_len(), 1);
            assert_eq!(
                pane.active_item()
                    .and_then(|item| item.downcast::<MarkdownPreviewView>()),
                Some(preview.clone())
            );
            assert_eq!(
                preview.read(cx).writing.mode(),
                match mode {
                    "source" => MarkdownOpenMode::Source,
                    "write" => MarkdownOpenMode::Write,
                    _ => MarkdownOpenMode::Preview,
                }
            );
            assert!(!preview.read(cx).is_dirty(cx));
        });
    }
}

#[gpui::test]
async fn document_outline_action_opens_the_same_rail_in_all_modes(cx: &mut TestAppContext) {
    let (project, workspace, window) = markdown_workspace(
        cx,
        json!({
            "guide.md":"# Guide\n\n## Details\n\ntext",
            "plain.md":"No headings"
        }),
        false,
    )
    .await;
    for (name, has_headings) in [("guide.md", true), ("plain.md", false)] {
        open_project_file(cx, &project, &window, name, None, true).await;
        let view = workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_item_as::<MarkdownPreviewView>(cx)
                .expect("document")
        });
        let visual = &mut VisualTestContext::from_window(window.into(), cx);
        for mode in [
            MarkdownOpenMode::Preview,
            MarkdownOpenMode::Write,
            MarkdownOpenMode::Source,
        ] {
            view.update_in(visual, |view, window, cx| {
                view.set_document_mode(mode, window, cx)
            });
            visual.run_until_parked();
            assert_eq!(
                visual.debug_bounds("markdown-outline-marks").is_some(),
                has_headings
            );
            visual.dispatch_action(crate::ShowTableOfContents);
            visual.run_until_parked();
            assert_eq!(
                visual.debug_bounds("markdown-outline-row-1").is_some(),
                has_headings
            );
            visual.simulate_keystrokes("escape");
            visual.run_until_parked();
            assert!(visual.debug_bounds("markdown-outline-row-1").is_none());
        }
    }
}

#[gpui::test]
async fn markdown_document_reveals_the_active_file_without_owning_edits(cx: &mut TestAppContext) {
    let (project, workspace, window) =
        markdown_workspace(cx, json!({"docs":{"guide.md":"# Guide"}}), false).await;
    cx.update(|cx| set_auto_preview_enabled(cx, false));
    open_project_file(cx, &project, &window, "docs/guide.md", None, true).await;
    let preview = open_preview_for_active_editor(cx, &window);
    cx.run_until_parked();
    cx.update(|cx| {
        let path = test_project_path(&project, "docs/guide.md", cx);
        assert!(!preview.read(cx).writing.owns_edits);
        assert_eq!(
            workspace.read(cx).active_project_path(cx),
            Some(path.clone())
        );
        assert_eq!(
            project.read(cx).active_entry(),
            project
                .read(cx)
                .entry_for_path(&path, cx)
                .map(|entry| entry.id)
        );
        assert!(project.read(cx).active_entry().is_some());
    });
}

#[gpui::test]
async fn markdown_document_checkbox_protects_the_last_dirty_tab(cx: &mut TestAppContext) {
    let (project, workspace, window) =
        markdown_workspace(cx, json!({"todo.md":"- [ ] Task\n"}), false).await;
    cx.update(|cx| set_auto_preview_enabled(cx, true));
    open_project_file(cx, &project, &window, "todo.md", None, true).await;
    let preview = workspace.read_with(cx, |workspace, cx| {
        workspace
            .active_item_as::<MarkdownPreviewView>(cx)
            .expect("preview")
    });
    let visual = &mut VisualTestContext::from_window(window.into(), cx);
    visual.run_until_parked();
    let bounds = visual
        .debug_bounds("markdown-task-checkbox-2")
        .expect("checkbox");
    visual.simulate_click(bounds.center(), Modifiers::default());
    visual.run_until_parked();
    workspace.update(visual, |workspace, cx| {
        workspace.set_random_database_id();
        preview.update(cx, |view, cx| {
            let owner = &view.active_editor.as_ref().expect("owner").editor;
            assert_eq!(owner.read(cx).text(cx), "- [x] Task\n");
            assert!(view.is_dirty(cx));
            assert!(
                view.serialize(workspace, cx.entity_id().as_u64(), true, cx)
                    .is_none(),
                "a file path alone cannot restore unsaved edits"
            );
        });
    });
}

#[gpui::test]
async fn markdown_document_return_to_source_keeps_the_only_dirty_buffer(cx: &mut TestAppContext) {
    let (project, workspace, window) =
        markdown_workspace(cx, json!({"guide.md":"Body"}), false).await;
    cx.update(|cx| set_auto_preview_enabled(cx, true));
    open_project_file(cx, &project, &window, "guide.md", None, true).await;
    let preview = workspace.read_with(cx, |workspace, cx| {
        workspace
            .active_item_as::<MarkdownPreviewView>(cx)
            .expect("preview")
    });
    window
        .update(cx, |_, window, cx| {
            preview.update(cx, |view, cx| {
                view.set_document_mode(MarkdownOpenMode::Source, window, cx);
                view.writing
                    .source
                    .as_ref()
                    .expect("source")
                    .update(cx, |editor, cx| editor.insert("新", window, cx));
                view.set_document_mode(MarkdownOpenMode::Preview, window, cx);
                assert!(view.is_dirty(cx));
            })
        })
        .expect("window");
    cx.run_until_parked();
    dispatch_close_and_return_to_editor(cx, &window, &preview);
    cx.run_until_parked();
    workspace.read_with(cx, |workspace, cx| {
        let item = workspace.active_item(cx).expect("remaining source tab");
        let source = item.downcast::<Editor>().expect("native editor");
        assert!(source.read(cx).is_dirty(cx));
        assert_eq!(source.read(cx).text(cx), "新Body");
        assert_eq!(workspace.active_pane().read(cx).items_len(), 1);
    });
}

#[gpui::test]
async fn markdown_document_explicit_source_and_write_use_the_same_controls(
    cx: &mut TestAppContext,
) {
    for mode in [MarkdownOpenMode::Source, MarkdownOpenMode::Write] {
        let mut app = cx.new_app();
        let (project, workspace, window) =
            markdown_workspace(&mut app, json!({"note.md":"正文 text"}), false).await;
        app.update(|cx| {
            settings::SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings
                        .markdown_preview
                        .get_or_insert_default()
                        .default_mode = Some(mode)
                })
            })
        });
        open_project_file(&mut app, &project, &window, "note.md", None, true).await;
        let visual = &mut VisualTestContext::from_window(window.into(), &mut app);
        visual.run_until_parked();
        if mode == MarkdownOpenMode::Source {
            let button = visual
                .debug_bounds("markdown-mode-write")
                .expect("source has mode switcher");
            visual.simulate_click(button.center(), Modifiers::default());
            visual.run_until_parked();
        }
        let preview = workspace.read_with(visual, |workspace, cx| {
            assert_eq!(workspace.active_pane().read(cx).items_len(), 1);
            workspace
                .active_item_as::<MarkdownPreviewView>(cx)
                .expect("document")
        });
        preview.read_with(visual, |view, cx| {
            assert_eq!(view.writing.mode(), MarkdownOpenMode::Write);
            assert_eq!(
                view.writing
                    .active_editor()
                    .expect("active block")
                    .read(cx)
                    .text(cx),
                "正文 text"
            );
        });
        let button = visual
            .debug_bounds("markdown-mode-preview")
            .expect("write has mode switcher");
        visual.simulate_click(button.center(), Modifiers::default());
        visual.run_until_parked();
        preview.read_with(visual, |view, cx| {
            assert_eq!(view.writing.mode(), MarkdownOpenMode::Preview);
            assert_eq!(
                <crate::markdown_preview_settings::MarkdownPreviewSettings as settings::Settings>::get_global(cx)
                    .default_mode,
                mode
            );
        });
    }
}

#[gpui::test]
async fn markdown_document_selection_round_trip_retains_chinese_and_direction(
    cx: &mut TestAppContext,
) {
    let text = "Before\n\n第一段中的文字 after";
    let (window, _) = open_markdown_file(cx, "text.md", text).await;
    let preview = open_preview_for_active_editor(cx, &window);
    cx.run_until_parked();
    let start = text.find("段中").expect("selection");
    let end = start + "段中".len();
    window
        .update(cx, |_, window, cx| {
            preview.update(cx, |view, cx| {
                view.reader_selection = Some(markdown::MarkdownSelection {
                    text: "段中".into(),
                    markdown: "段中".into(),
                    range: start..end,
                    reversed: true,
                });
                view.set_document_mode(MarkdownOpenMode::Write, window, cx);
                let writer = view.writing.active_editor().expect("writer");
                let selection = writer.read(cx).selections.newest_anchor();
                assert!(selection.reversed);
                let snapshot = writer.read(cx).buffer().read(cx).snapshot(cx);
                assert_eq!(
                    snapshot
                        .text_for_range(selection.range())
                        .collect::<String>(),
                    "段中"
                );
                view.set_document_mode(MarkdownOpenMode::Source, window, cx);
                let source = view.writing.source.as_ref().expect("source");
                let selection = source.read(cx).selections.newest_anchor();
                assert!(selection.reversed);
                let snapshot = source.read(cx).buffer().read(cx).snapshot(cx);
                assert_eq!(
                    snapshot
                        .text_for_range(selection.range())
                        .collect::<String>(),
                    "段中"
                );
            })
        })
        .expect("window");
}

#[gpui::test]
async fn markdown_document_does_not_toggle_a_replaced_task(cx: &mut TestAppContext) {
    let (window, source) = open_markdown_file(cx, "todo.md", "- [ ] original").await;
    let preview = open_preview_for_active_editor(cx, &window);
    cx.run_until_parked();
    window
        .update(cx, |_, window, cx| {
            preview.update(cx, |view, cx| {
                let old = view.markdown.read(cx).parsed_markdown_snapshot();
                source.update(cx, |editor, cx| {
                    editor.set_text("- [ ] replacement", window, cx)
                });
                view.toggle_task(&old, 2..5, true, window, cx);
                assert_eq!(source.read(cx).text(cx), "- [ ] replacement");
                assert!(!view.writing.owns_edits);
            })
        })
        .expect("window");
}

#[gpui::test]
async fn markdown_document_closing_cancel_then_discard_reloads_the_buffer(cx: &mut TestAppContext) {
    let (project, workspace, window) =
        markdown_workspace(cx, json!({"todo.md":"- [ ] finish"}), false).await;
    open_project_file(cx, &project, &window, "todo.md", None, true).await;
    let (preview, pane, source) = workspace.read_with(cx, |workspace, cx| {
        let preview = workspace
            .active_item_as::<MarkdownPreviewView>(cx)
            .expect("document");
        let owner = preview
            .read(cx)
            .active_editor
            .as_ref()
            .expect("source")
            .editor
            .clone();
        (preview, workspace.active_pane().clone(), owner)
    });
    window
        .update(cx, |_, window, cx| {
            preview.update(cx, |view, cx| {
                let parsed = view.markdown.read(cx).parsed_markdown_snapshot();
                view.toggle_task(&parsed, 2..5, true, window, cx);
            })
        })
        .expect("window");
    cx.run_until_parked();
    for answer in ["Cancel", "Don't Save"] {
        let close = window
            .update(cx, |_, window, cx| {
                pane.update(cx, |pane, cx| {
                    pane.close_item_by_id(preview.entity_id(), SaveIntent::Close, window, cx)
                })
            })
            .expect("window");
        cx.run_until_parked();
        assert!(cx.has_pending_prompt());
        cx.simulate_prompt_answer(answer);
        close.await.expect("close");
        cx.run_until_parked();
        if answer == "Cancel" {
            assert_eq!(
                source.read_with(cx, |editor, cx| editor.text(cx)),
                "- [x] finish"
            );
            assert!(pane.read_with(cx, |pane, _| pane.index_for_item(&preview).is_some()));
        }
    }
    assert_eq!(
        source.read_with(cx, |editor, cx| editor.text(cx)),
        "- [ ] finish"
    );
    assert!(pane.read_with(cx, |pane, _| pane.index_for_item(&preview).is_none()));
}

#[gpui::test]
async fn markdown_document_images_follow_source_worktree_trust(cx: &mut TestAppContext) {
    use project::trusted_worktrees::{self, PathTrust, TrustedWorktrees};
    let (project, workspace, window) =
        markdown_workspace(cx, json!({"guide.md":"![diagram](chart.png)"}), false).await;
    cx.update(|cx| {
        if TrustedWorktrees::try_get_global(cx).is_none() {
            trusted_worktrees::init(Default::default(), cx);
        }
    });
    open_project_file(cx, &project, &window, "guide.md", None, true).await;
    let preview = workspace.read_with(cx, |workspace, cx| {
        workspace
            .active_item_as::<MarkdownPreviewView>(cx)
            .expect("document")
    });
    preview.update(cx, |view, cx| {
        let store = project.read(cx).worktree_store();
        let path = test_project_path(&project, "guide.md", cx);
        let trust = TrustedWorktrees::try_get_global(cx).expect("test trust");
        let paths = || {
            [PathTrust::Worktree(path.worktree_id)]
                .into_iter()
                .collect()
        };
        trust.update(cx, |trust, cx| {
            trust.restrict(store.downgrade(), paths(), cx)
        });
        assert!(!view.may_resolve_images(&project, &path, cx));
        trust.update(cx, |trust, cx| trust.trust(&store, paths(), cx));
        assert!(view.may_resolve_images(&project, &path, cx));
        trust.update(cx, |trust, cx| {
            trust.restrict(store.downgrade(), paths(), cx)
        });
        assert!(!view.may_resolve_images(&project, &path, cx));
    });
}

#[gpui::test]
async fn markdown_document_first_drag_selects_text_in_an_inactive_block(cx: &mut TestAppContext) {
    let (project, workspace, window) = markdown_workspace(
        cx,
        json!({"note.md":"First paragraph\n\nSecond paragraph to edit"}),
        false,
    )
    .await;
    open_project_file(cx, &project, &window, "note.md", None, true).await;
    let preview = workspace.read_with(cx, |workspace, cx| {
        workspace
            .active_item_as::<MarkdownPreviewView>(cx)
            .expect("document")
    });
    let visual = &mut VisualTestContext::from_window(window.into(), cx);
    visual.simulate_resize(gpui::size(px(980.), px(700.)));
    visual.run_until_parked();
    preview.update_in(visual, |view, window, cx| {
        view.set_document_mode(MarkdownOpenMode::Write, window, cx)
    });
    visual.run_until_parked();
    let page = visual
        .debug_bounds("markdown-document-content")
        .expect("page");
    let from = gpui::point(page.left() + px(8.), page.bottom() - px(9.));
    let to = from + gpui::point(px(72.), px(0.));
    visual.simulate_mouse_down(from, MouseButton::Left, Modifiers::default());
    visual.simulate_mouse_move(to, Some(MouseButton::Left), Modifiers::default());
    visual.simulate_mouse_up(to, MouseButton::Left, Modifiers::default());
    visual.run_until_parked();
    assert!(visual.debug_bounds("markdown-selection-toolbar").is_some());
    // Leaving the first block can change its height and the
    // second block's y position. Click the actual selection after reflow.
    let (writer, inside) = preview.read_with(visual, |view, cx| {
        let writer = view.writing.active_editor().expect("writer");
        assert_eq!(writer.read(cx).text(cx), "Second paragraph to edit");
        let selection = writer.read(cx).selections.newest_anchor();
        assert_ne!(selection.start, selection.end);
        let bounds = writer
            .read(cx)
            .last_bounds()
            .expect("mounted writing block");
        (
            writer.clone(),
            gpui::point(bounds.left() + px(32.), bounds.center().y),
        )
    });
    let range = writer
        .update(visual, |editor, cx| {
            editor.markdown_context_range(inside, cx)
        })
        .expect("writer target");
    assert!(
        !range.is_empty(),
        "right click at {inside:?} missed the selected text ({range:?})"
    );
    visual.simulate_mouse_move(inside, None, Modifiers::default());
    visual.simulate_mouse_down(inside, MouseButton::Right, Modifiers::default());
    visual.simulate_mouse_up(inside, MouseButton::Right, Modifiers::default());
    visual.run_until_parked();
    assert!(visual.debug_bounds("MENU_ITEM-Go to Definition").is_some());
    assert!(visual.debug_bounds("MENU_ITEM-Copy as Markdown").is_some());
    assert!(
        visual
            .debug_bounds("MENU_ITEM-Show Incoming Calls")
            .is_none()
    );
    assert!(visual.debug_bounds("markdown-selection-toolbar").is_none());
    let copy = visual
        .debug_bounds("MENU_ITEM-Copy as Markdown")
        .expect("copy");
    visual.simulate_click(copy.center(), Modifiers::default());
    visual.run_until_parked();
    let expected = preview.read_with(visual, |view, cx| {
        view.markdown
            .read(cx)
            .source()
            .get(range)
            .expect("valid selected text")
            .to_owned()
    });
    assert_eq!(
        visual.read_from_clipboard().and_then(|item| item.text()),
        Some(expected)
    );
}

#[gpui::test]
async fn source_switch_after_edits_keeps_one_tab_and_shared_undo(cx: &mut TestAppContext) {
    let (project, workspace, window) = markdown_workspace(cx, json!({"doc.md":"old"}), false).await;
    cx.update(|cx| set_auto_preview_enabled(cx, false));
    let editor = open_project_file(cx, &project, &window, "doc.md", None, true)
        .await
        .downcast::<Editor>()
        .expect("editor");
    let visual = &mut VisualTestContext::from_window(window.into(), cx);
    editor.update_in(visual, |editor, window, cx| {
        editor.insert("draft ", window, cx)
    });
    visual.run_until_parked();
    let button = visual
        .debug_bounds("markdown-mode-preview")
        .expect("preview");
    visual.simulate_click(button.center(), Modifiers::default());
    visual.run_until_parked();
    let document = workspace.read_with(visual, |workspace, cx| {
        assert_eq!(workspace.active_pane().read(cx).items_len(), 1);
        workspace
            .active_item_as::<MarkdownPreviewView>(cx)
            .expect("same document")
    });
    assert!(document.read_with(visual, |view, cx| view.is_dirty(cx)));
    document.update_in(visual, |view, window, cx| {
        view.set_document_mode(MarkdownOpenMode::Source, window, cx);
        let source = view.writing.source.as_ref().expect("visible source");
        source.update(cx, |source, cx| {
            assert_eq!(source.text(cx), "draft old");
            source.undo(&Default::default(), window, cx);
            assert_eq!(source.text(cx), "old");
        });
    });
}

#[gpui::test]
async fn reopening_a_position_targets_the_visible_markdown_document(cx: &mut TestAppContext) {
    let (project, workspace, window) =
        markdown_workspace(cx, json!({"doc.md":"A\nB\nC\n"}), false).await;
    open_project_file(cx, &project, &window, "doc.md", None, true).await;
    let open = window
        .update(cx, |_, window, cx| {
            workspace.update(cx, |_, cx| {
                cx.spawn_in(window, async move |workspace, cx| {
                    let target = OpenTarget::Path(
                        PathWithPosition {
                            path: PathBuf::from(path!("/project/doc.md")),
                            row: Some(3),
                            column: Some(1),
                        },
                        false,
                        OpenTargetFoundBy::BackgroundPathResolution,
                    );
                    open_resolved_target(&workspace, &target, cx).await
                })
            })
        })
        .expect("window");
    assert!(open.await.expect("navigation"));
    cx.run_until_parked();
    workspace.read_with(cx, |workspace, cx| {
        let view = workspace
            .active_item_as::<MarkdownPreviewView>(cx)
            .expect("document");
        assert_eq!(workspace.active_pane().read(cx).items_len(), 1);
        assert_eq!(view.read(cx).active_source_index, Some(4));
    });
}

#[gpui::test]
async fn split_and_session_restore_preserve_mode_without_stealing_focus(cx: &mut TestAppContext) {
    let (project, workspace, window) =
        markdown_workspace(cx, json!({"doc.md":"First paragraph"}), false).await;
    open_project_file(cx, &project, &window, "doc.md", None, true).await;
    let document = workspace.read_with(cx, |workspace, cx| {
        workspace
            .active_item_as::<MarkdownPreviewView>(cx)
            .expect("document")
    });
    workspace.update(cx, |workspace, _| workspace.set_random_database_id());
    let tasks = window
        .update(cx, |multi, window, cx| {
            multi.flush_all_serialization(window, cx)
        })
        .expect("window");
    for task in tasks {
        task.await;
    }
    for mode in [
        MarkdownOpenMode::Write,
        MarkdownOpenMode::Source,
        MarkdownOpenMode::Preview,
    ] {
        let (database, id, save, split) = window
            .update(cx, |_, window, cx| {
                workspace.update(cx, |workspace, cx| {
                    document.update(cx, |view, cx| {
                        view.set_document_mode(mode, window, cx);
                        let id = cx.entity_id().as_u64();
                        let database = workspace.database_id().expect("database");
                        let save = view.serialize(workspace, id, false, cx).expect("metadata");
                        let split = view.clone_on_split(Some(database), window, cx);
                        (database, id, save, split)
                    })
                })
            })
            .expect("window");
        save.await.expect("save metadata");
        let split = split.await.expect("split view");
        let restored = window
            .update(cx, |_, window, cx| {
                MarkdownPreviewView::deserialize(
                    project.clone(),
                    workspace.downgrade(),
                    database,
                    id,
                    window,
                    cx,
                )
            })
            .expect("window")
            .await
            .expect("restore");
        cx.run_until_parked();
        window
            .update(cx, |_, window, cx| {
                assert_eq!(split.read(cx).writing.mode(), mode);
                assert_eq!(restored.read(cx).writing.mode(), mode);
                assert!(document.focus_handle(cx).contains_focused(window, cx));
            })
            .expect("window");
    }
}
