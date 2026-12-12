use super::*;

fn settle(visual: &mut VisualTestContext) {
    visual.executor().advance_clock(Duration::from_millis(320));
    visual.run_until_parked();
}

#[gpui::test]
async fn task_items_arrows_and_blank_row_exit(cx: &mut TestAppContext) {
    let original = "- [x] done\n- [ ] \n";
    let (window, source) = open_markdown_file(cx, "tasks.md", original).await;
    let preview = open_preview_for_active_editor(cx, &window);
    cx.run_until_parked();
    window
        .update(cx, |_, window, cx| {
            preview.update(cx, |view, cx| {
                view.toggle_writing_mode(window, cx);
                let parsed = view.markdown.read(cx).parsed_markdown_snapshot();
                view.edit_block(10, &parsed, window, cx);
            })
        })
        .unwrap();
    let visual = &mut VisualTestContext::from_window(window.into(), cx);
    settle(visual);
    visual.dispatch_action(editor::actions::MoveRight);
    settle(visual);
    let writer = preview.read_with(visual, |view, _| {
        view.writing.editor.clone().expect("input")
    });
    assert_eq!(writer.read_with(visual, |editor, cx| editor.text(cx)), "");
    visual.dispatch_action(editor::actions::Newline);
    settle(visual);
    assert_eq!(
        source.read_with(visual, |source, cx| source.text(cx)),
        "- [x] done\n\n"
    );
    visual.simulate_keystrokes("a");
    settle(visual);
    assert_eq!(
        source.read_with(visual, |source, cx| source.text(cx)),
        "- [x] done\na\n"
    );
}

#[gpui::test]
async fn task_items_toggle_and_edit_in_place(cx: &mut TestAppContext) {
    let original = "- [x] done\n- [ ] next\n";
    let (window, source) = open_markdown_file(cx, "tasks.md", original).await;
    let preview = open_preview_for_active_editor(cx, &window);
    cx.run_until_parked();
    window
        .update(cx, |_, window, cx| {
            preview.update(cx, |view, cx| view.toggle_writing_mode(window, cx))
        })
        .unwrap();
    let visual = &mut VisualTestContext::from_window(window.into(), cx);
    settle(visual);
    let first = visual
        .debug_bounds("markdown-task-checkbox-2")
        .expect("checked");
    let second = visual
        .debug_bounds("markdown-task-checkbox-13")
        .expect("unchecked");
    visual.simulate_click(second.center(), Modifiers::default());
    settle(visual);
    assert_eq!(
        source.read_with(visual, |source, cx| source.text(cx)),
        "- [x] done\n- [x] next\n"
    );
    visual.simulate_click(
        gpui::point(second.right() + px(10.), second.center().y),
        Modifiers::default(),
    );
    settle(visual);
    assert_eq!(
        preview.read_with(visual, |view, cx| view
            .writing
            .editor
            .as_ref()
            .unwrap()
            .read(cx)
            .text(cx)),
        "next"
    );
    assert_eq!(visual.debug_bounds("markdown-task-checkbox-2"), Some(first));
    let checkbox = visual
        .debug_bounds("markdown-task-checkbox-13")
        .expect("active checkbox");
    visual.simulate_click(checkbox.center(), Modifiers::default());
    settle(visual);
    assert_eq!(
        source.read_with(visual, |source, cx| source.text(cx)),
        original
    );
    source.update(visual, |source, cx| {
        source.set_read_only(true);
        cx.notify();
    });
    visual.simulate_click(first.center(), Modifiers::default());
    settle(visual);
    assert_eq!(
        source.read_with(visual, |source, cx| source.text(cx)),
        original
    );
}

#[gpui::test]
async fn task_items_continue_nested_task_and_undo(cx: &mut TestAppContext) {
    let original = "* [ ] top\n  * [x] child\n* [ ] bottom\n";
    let (window, source) = open_markdown_file(cx, "tasks.md", original).await;
    let preview = open_preview_for_active_editor(cx, &window);
    cx.run_until_parked();
    window
        .update(cx, |_, window, cx| {
            preview.update(cx, |view, cx| {
                view.toggle_writing_mode(window, cx);
                let parsed = view.markdown.read(cx).parsed_markdown_snapshot();
                view.edit_block(original.find("child").unwrap() + 5, &parsed, window, cx);
            });
        })
        .unwrap();
    let visual = &mut VisualTestContext::from_window(window.into(), cx);
    settle(visual);
    visual.dispatch_action(editor::actions::Newline);
    settle(visual);
    let next = original.replace("child", "child\n  * [ ] ");
    assert_eq!(source.read_with(visual, |source, cx| source.text(cx)), next);
    let writer = preview.read_with(visual, |view, _| {
        view.writing.editor.clone().expect("input")
    });
    assert_eq!(writer.read_with(visual, |editor, cx| editor.text(cx)), "");
    visual.update(|window, cx| {
        writer.update(cx, |writer, cx| {
            writer.undo(&Default::default(), window, cx)
        })
    });
    settle(visual);
    assert_eq!(
        source.read_with(visual, |source, cx| source.text(cx)),
        original
    );
}

#[gpui::test]
async fn task_items_only_edit_the_clicked_body(cx: &mut TestAppContext) {
    let original = "- [x] 第一项\n- [ ] 第二项\n  - [x] 子项\n";
    let (window, source) = open_markdown_file(cx, "tasks.md", original).await;
    let preview = open_preview_for_active_editor(cx, &window);
    cx.run_until_parked();
    window
        .update(cx, |_, window, cx| {
            preview.update(cx, |view, cx| {
                view.toggle_writing_mode(window, cx);
                for body in ["第一项", "第二项", "子项"] {
                    let parsed = view.markdown.read(cx).parsed_markdown_snapshot();
                    view.edit_block(original.find(body).unwrap(), &parsed, window, cx);
                    let input = view.writing.editor.as_ref().expect("task body");
                    assert_eq!(input.read(cx).text(cx), body);
                }
                let input = view.writing.editor.as_ref().expect("task body");
                input.update(cx, |input, cx| input.insert("新", window, cx));
                assert_eq!(source.read(cx).text(cx), original.replace("子项", "新子项"));
                input.update(cx, |input, cx| input.undo(&Default::default(), window, cx));
                assert_eq!(source.read(cx).text(cx), original);
            });
        })
        .unwrap();
}
