use crate::{
    actions::{Redo, Undo},
    editor_tests::init_test,
    test::{editor_lsp_test_context::java_test_language, editor_test_context::EditorTestContext},
};
use gpui::TestAppContext;
use std::{num::NonZeroU32, sync::Arc};

#[cfg(target_os = "macos")]
const UP: &str = "cmd-shift-up";
#[cfg(target_os = "macos")]
const DOWN: &str = "cmd-shift-down";
#[cfg(not(target_os = "macos"))]
const UP: &str = "ctrl-shift-up";
#[cfg(not(target_os = "macos"))]
const DOWN: &str = "ctrl-shift-down";

async fn java_editor(cx: &mut TestAppContext, grammar: bool) -> EditorTestContext {
    init_test(cx, |settings| {
        settings.defaults.tab_size = NonZeroU32::new(4)
    });
    cx.update(|cx| {
        let bindings = settings::KeymapFile::load_asset_allow_partial_failure(
            settings::DEFAULT_KEYMAP_PATH,
            cx,
        )
        .expect("platform keymap");
        cx.bind_keys(bindings);
    });
    let mut editor = EditorTestContext::new(cx).await;
    let language = Arc::new(java_test_language(grammar));
    editor.update_buffer(|buffer, cx| buffer.set_language(Some(language), cx));
    editor
}

#[track_caller]
fn check(editor: &mut EditorTestContext, before: &str, key: &str, after: &str) {
    editor.set_state(before);
    editor.run_until_parked();
    editor.update_editor(|editor, _, cx| editor.finalize_last_transaction(cx));
    editor.simulate_keystrokes(key);
    editor.assert_editor_state(after);
    if after != before {
        editor.dispatch_action(Undo);
        editor.assert_editor_state(before);
        editor.dispatch_action(Redo);
        editor.assert_editor_state(after);
    }
}

#[gpui::test]
async fn move_statement_swaps_whole_calls_and_restores_a_selection(cx: &mut TestAppContext) {
    if std::env::var_os("LUMA_JAVA_TEST_GRAMMAR").is_none() {
        return;
    }
    let mut editor = java_editor(cx, true).await;
    let before = "class A {\n    void run() {\n        log(\n            «ˇ正確»); // result\n        sync();\n    }\n}";
    let after = "class A {\n    void run() {\n        sync();\n        log(\n            «ˇ正確»); // result\n    }\n}";
    check(&mut editor, before, DOWN, after);
    check(&mut editor, after, UP, before);
}

#[gpui::test]
async fn move_statement_preserves_documentation_annotations_and_blank_lines(
    cx: &mut TestAppContext,
) {
    if std::env::var_os("LUMA_JAVA_TEST_GRAMMAR").is_none() {
        return;
    }
    let mut editor = java_editor(cx, true).await;
    let before = "class A {\n    int count;\n\n    /** Runs the task. */\n    @Deprecated\n    void rˇun() {\n        tick();\n    }\n}\n";
    let after = "class A {\n    /** Runs the task. */\n    @Deprecated\n    void rˇun() {\n        tick();\n    }\n\n    int count;\n}\n";
    check(&mut editor, before, UP, after);
    check(&mut editor, after, DOWN, before);
}

#[gpui::test]
async fn move_statement_moves_groups_and_independent_cursors_together(cx: &mut TestAppContext) {
    if std::env::var_os("LUMA_JAVA_TEST_GRAMMAR").is_none() {
        return;
    }
    let mut editor = java_editor(cx, true).await;
    let before = "class A {\n    void run() {\n        aˇ();\n        b();\n        «c();\n        dˇ»();\n        e();\n    }\n}";
    let after = "class A {\n    void run() {\n        b();\n        aˇ();\n        e();\n        «c();\n        dˇ»();\n    }\n}";
    check(&mut editor, before, DOWN, after);
    check(&mut editor, after, UP, before);
}

#[gpui::test]
async fn move_statement_respects_constructor_method_and_excerpt_boundaries(
    cx: &mut TestAppContext,
) {
    if std::env::var_os("LUMA_JAVA_TEST_GRAMMAR").is_none() {
        return;
    }
    let mut editor = java_editor(cx, true).await;
    for before in [
        "class A {\n    A() {\n        super();\n        ruˇn();\n    }\n}",
        "class A {\n    void one() {}\n    void two() {\n        ruˇn();\n    }\n}",
        "class A {\n    void run() {\n        brˇoken(;\n        after();\n    }\n}",
        "class A {\n    int iˇ; int j;\n    int k;\n}",
    ] {
        for key in [UP, DOWN] {
            check(&mut editor, before, key, before);
        }
    }
    let before = "class A {\n    int iˇ;\n    int j;\n}";
    editor.set_state(before);
    editor.run_until_parked();
    editor.update_editor(|editor, _, _| editor.set_read_only(true));
    editor.simulate_keystrokes(DOWN);
    editor.assert_editor_state(before);
}

#[gpui::test]
async fn move_statement_without_a_grammar_leaves_the_document_intact(cx: &mut TestAppContext) {
    let mut editor = java_editor(cx, false).await;
    let before = "class A {\n    int iˇ;\n    int j;\n}";
    check(&mut editor, before, DOWN, before);
    let after = "class A {\n    int j;\n    int iˇ;\n}";
    check(&mut editor, before, "alt-shift-down", after);
}

#[gpui::test]
async fn move_statement_follows_the_adjacent_branch_and_block_boundary(cx: &mut TestAppContext) {
    if std::env::var_os("LUMA_JAVA_TEST_GRAMMAR").is_none() {
        return;
    }
    let mut editor = java_editor(cx, true).await;
    let before = "class A {\n    void f() {\n        loˇg();\n        if (ready) {\n        } else {\n            skip();\n        }\n    }\n}";
    let entered = "class A {\n    void f() {\n        if (ready) {\n            loˇg();\n        } else {\n            skip();\n        }\n    }\n}";
    let alternative = "class A {\n    void f() {\n        if (ready) {\n        } else {\n            loˇg();\n            skip();\n        }\n    }\n}";
    check(&mut editor, before, DOWN, entered);
    check(&mut editor, entered, DOWN, alternative);
    check(&mut editor, alternative, UP, entered);
    check(&mut editor, entered, UP, before);
}

#[gpui::test]
async fn move_statement_keeps_enum_separators_and_catch_handlers_in_place(cx: &mut TestAppContext) {
    if std::env::var_os("LUMA_JAVA_TEST_GRAMMAR").is_none() {
        return;
    }
    let mut editor = java_editor(cx, true).await;
    for (before, after) in [
        (
            "enum Result {\n    /** Describes success. */\n    REAˇDY,\n    CLOSED;\n    int count;\n}",
            "enum Result {\n    CLOSED,\n    /** Describes success. */\n    REAˇDY;\n    int count;\n}",
        ),
        (
            "class A {\n    void run() {\n        try {\n            load();\n        } caˇtch (Failure f) {\n            report(f);\n        } catch (Other e) {\n            log(e);\n        } finally {\n            close();\n        }\n    }\n}",
            "class A {\n    void run() {\n        try {\n            load();\n        } catch (Other e) {\n            log(e);\n        } caˇtch (Failure f) {\n            report(f);\n        } finally {\n            close();\n        }\n    }\n}",
        ),
        (
            "class A {\n    void run(int i) {\n        switch(i) {\n            case 1:\n            caˇse 2:\n                first();\n                break;\n            case 3:\n                break;\n        }\n    }\n}",
            "class A {\n    void run(int i) {\n        switch(i) {\n            case 3:\n                break;\n            case 1:\n            caˇse 2:\n                first();\n                break;\n        }\n    }\n}",
        ),
    ] {
        check(&mut editor, before, DOWN, after);
        check(&mut editor, after, UP, before);
    }
}

#[gpui::test]
async fn move_statement_avoids_partial_edits_across_scopes_or_excerpts(cx: &mut TestAppContext) {
    if std::env::var_os("LUMA_JAVA_TEST_GRAMMAR").is_none() {
        return;
    }
    let mut editor = java_editor(cx, true).await;
    let boundary = "class A {\n    void one() {\n        aˇ();\n        b();\n    }\n    void two() {\n        oˇnly();\n    }\n}";
    check(&mut editor, boundary, DOWN, boundary);
    let mut excerpts = EditorTestContext::new_multibuffer(cx, ["«int a;\nint b;»", "«int c;»"]);
    excerpts.set_selections_state("int aˇ;\nint b;\nint c;");
    excerpts.dispatch_action(crate::actions::MoveStatementDown);
    excerpts.assert_editor_state("int aˇ;\nint b;\nint c;");
}

#[gpui::test]
async fn move_statement_surrounds_a_single_controlled_statement(cx: &mut TestAppContext) {
    if std::env::var_os("LUMA_JAVA_TEST_GRAMMAR").is_none() {
        return;
    }
    let mut editor = java_editor(cx, true).await;
    let before = "class A {\n    void run() {\n        if (ready)\n            start();\n        loˇg();\n        while (next())\n            step();\n    }\n}";
    check(
        &mut editor,
        before,
        UP,
        "class A {\n    void run() {\n        if (ready) {\n            start();\n            loˇg();\n        }\n        while (next())\n            step();\n    }\n}",
    );
    check(
        &mut editor,
        before,
        DOWN,
        "class A {\n    void run() {\n        if (ready)\n            start();\n        while (next()) {\n            loˇg();\n            step();\n        }\n    }\n}",
    );
}

#[gpui::test]
async fn move_statement_recognizes_a_delimited_anonymous_class_before_the_semicolon(
    cx: &mut TestAppContext,
) {
    if std::env::var_os("LUMA_JAVA_TEST_GRAMMAR").is_none() {
        return;
    }
    let mut editor = java_editor(cx, true).await;
    let before = "class A {\n    void run() {\n        new Task() {}\n        loˇg();\n    }\n}";
    let after = "class A {\n    void run() {\n        loˇg();\n        new Task() {}\n    }\n}";
    check(&mut editor, before, UP, after);
}

#[gpui::test]
async fn move_statement_handles_a_selected_line_ending_at_a_blank_row(cx: &mut TestAppContext) {
    if std::env::var_os("LUMA_JAVA_TEST_GRAMMAR").is_none() {
        return;
    }
    let mut editor = java_editor(cx, true).await;
    let before = "class A {\n    void f() {\n        first();\n«ˇ        next();\n\n»        last();\n    }\n}";
    let after = "class A {\n    void f() {\n«ˇ        next();\n\n»        first();\n        last();\n    }\n}";
    check(&mut editor, before, UP, after);
    check(&mut editor, after, DOWN, before);
}

#[gpui::test]
async fn move_statement_enum_comment_follows_its_constant_not_its_separator(
    cx: &mut TestAppContext,
) {
    if std::env::var_os("LUMA_JAVA_TEST_GRAMMAR").is_none() {
        return;
    }
    let mut editor = java_editor(cx, true).await;
    let before = "enum Color {\n    REˇD, // warm\n    BLUE; // cool\n    int channel;\n}";
    let after = "enum Color {\n    BLUE, // cool\n    REˇD; // warm\n    int channel;\n}";
    check(&mut editor, before, DOWN, after);
    check(&mut editor, after, UP, before);
    let before = "class A {\n    int leˇvel;\n    enum State {\n        ACTIVE, FINISHED\n    }\n}";
    let after =
        "class A {\n    enum State {\n        ACTIVE, FINISHED;\n        int leˇvel;\n    }\n}";
    check(&mut editor, before, DOWN, after);
}

#[gpui::test]
async fn move_statement_validates_the_complete_target_before_recovering_a_boundary(
    cx: &mut TestAppContext,
) {
    if std::env::var_os("LUMA_JAVA_TEST_GRAMMAR").is_none() {
        return;
    }
    let mut editor = java_editor(cx, true).await;
    let before = "class A {\n    void f() {\n        new Task() {}\n        ˇSystem.out.println();\n        new Task() {}\n    }\n}";
    check(
        &mut editor,
        before,
        UP,
        "class A {\n    void f() {\n        ˇSystem.out.println();\n        new Task() {}\n        new Task() {}\n    }\n}",
    );
    check(
        &mut editor,
        before,
        DOWN,
        "class A {\n    void f() {\n        new Task() {}\n        new Task() {}\n        ˇSystem.out.println();\n    }\n}",
    );
    let broken = "class A {\n    void f() {\n        new Task() {}\n        ˇSystem.out.println(;\n        new Task() {}\n    }\n}";
    check(&mut editor, broken, UP, broken);
}

#[gpui::test]
async fn move_statement_repositions_the_closing_brace_as_a_structural_boundary(
    cx: &mut TestAppContext,
) {
    if std::env::var_os("LUMA_JAVA_TEST_GRAMMAR").is_none() {
        return;
    }
    let mut editor = java_editor(cx, true).await;
    let before = "class A {\n    void f() {\n        if (ready) {\n            doWork();\n        ˇ}\n        log();\n    }\n}";
    let after = "class A {\n    void f() {\n        if (ready) {\n            doWork();\n            log();\n        ˇ}\n    }\n}";
    check(&mut editor, before, DOWN, after);
    check(&mut editor, after, UP, before);
}

#[gpui::test]
async fn move_statement_keeps_the_fold_attached_to_its_method(cx: &mut TestAppContext) {
    if std::env::var_os("LUMA_JAVA_TEST_GRAMMAR").is_none() {
        return;
    }
    let mut editor = java_editor(cx, true).await;
    let before = "class A {\n    void ruˇn() {\n        tick();\n    }\n    void stop() {}\n}";
    editor.set_state(before);
    editor.run_until_parked();
    editor.update_editor(|editor, window, cx| {
        let text = editor.text(cx);
        let start = text.find("{\n        tick").expect("method opening");
        let end = text.find("}\n    void stop").expect("method closing") + 1;
        editor.fold_creases(
            vec![crate::Crease::simple(
                multi_buffer::MultiBufferOffset(start)..multi_buffer::MultiBufferOffset(end),
                crate::FoldPlaceholder::test(),
            )],
            false,
            window,
            cx,
        );
    });
    editor.simulate_keystrokes(DOWN);
    editor.assert_editor_state(
        "class A {\n    void stop() {}\n    void ruˇn() {\n        tick();\n    }\n}",
    );
    editor.assert_display_state("class A {\n    void stop() {}\n    void ruˇn() ⋯\n}");
    editor.dispatch_action(Undo);
    editor.assert_editor_state(before);
}

#[gpui::test]
async fn move_statement_tracks_each_caret_after_inserting_an_earlier_block(
    cx: &mut TestAppContext,
) {
    if std::env::var_os("LUMA_JAVA_TEST_GRAMMAR").is_none() {
        return;
    }
    let mut editor = java_editor(cx, true).await;
    let before = "class A {\n    void f() {\n        firˇst();\n        if (valid)\n            start();\n        secoˇnd();\n        end();\n    }\n}";
    let after = "class A {\n    void f() {\n        if (valid) {\n            firˇst();\n            start();\n        }\n        end();\n        secoˇnd();\n    }\n}";
    check(&mut editor, before, DOWN, after);
}
fn apply_editorconfig(editor: &mut EditorTestContext, config: Option<&str>) {
    use gpui::BorrowAppContext as _;
    let tree = editor.buffer(|buffer, cx| buffer.file().expect("Java file").worktree_id(cx));
    editor.update(|_, cx| {
        cx.update_global::<settings::SettingsStore, _>(|store, cx| {
            store
                .set_local_settings(
                    tree,
                    settings::LocalSettingsPath::InWorktree(
                        util::rel_path::RelPath::empty().into(),
                    ),
                    settings::LocalSettingsKind::Editorconfig,
                    config,
                    cx,
                )
                .expect("project EditorConfig");
        });
    });
    editor.run_until_parked();
}

#[gpui::test]
async fn move_statement_uses_project_java_block_style_for_move_and_smart_enter(
    cx: &mut TestAppContext,
) {
    if std::env::var_os("LUMA_JAVA_TEST_GRAMMAR").is_none() {
        return;
    }
    let mut editor = java_editor(cx, true).await;
    let before = "class A {\n    void run() {\n        wriˇte();\n        if (ready)\n            read();\n    }\n}";
    let incomplete = "class A {\n    void run() {\n        if (readyˇ\n    }\n}";
    for (style, opening, body, closing) in [
        ("next_line", "\n        {", "            ", "        }"),
        ("end_of_line", " {", "            ", "        }"),
        (
            "whitesmiths",
            "\n            {",
            "            ",
            "            }",
        ),
        (
            "gnu",
            "\n            {",
            "                ",
            "            }",
        ),
        ("next_line_if_wrapped", " {", "            ", "        }"),
        ("unknown", " {", "            ", "        }"),
    ] {
        let config = format!("root = true\n[*]\nindent_size = 4\nij_java_brace_style = {style}\n");
        apply_editorconfig(&mut editor, Some(&config));
        check(
            &mut editor,
            before,
            DOWN,
            &format!(
                "class A {{\n    void run() {{\n        if (ready){opening}\n{body}wriˇte();\n{body}read();\n{closing}\n    }}\n}}"
            ),
        );
        let complete = if cfg!(target_os = "macos") {
            "cmd-shift-enter"
        } else {
            "ctrl-shift-enter"
        };
        check(
            &mut editor,
            incomplete,
            complete,
            &format!(
                "class A {{\n    void run() {{\n        if (ready){opening}\n{body}ˇ\n{closing}\n    }}\n}}"
            ),
        );
    }
    apply_editorconfig(
        &mut editor,
        Some("root = true\n[*]\nij_java_brace_style = next_line_if_wrapped\n"),
    );
    check(
        &mut editor,
        "class A {\n    void run() {\n        wriˇte();\n        if (ready &&\n            enabled)\n            read();\n    }\n}",
        DOWN,
        "class A {\n    void run() {\n        if (ready &&\n            enabled)\n        {\n            wriˇte();\n            read();\n        }\n    }\n}",
    );
}

#[gpui::test]
async fn move_statement_preserves_java_member_line_boundaries(cx: &mut TestAppContext) {
    if std::env::var_os("LUMA_JAVA_TEST_GRAMMAR").is_none() {
        return;
    }
    let mut editor = java_editor(cx, true).await;
    check(
        &mut editor,
        "enum Result {\n    OK;\n    ˇclass Note {}\n}",
        DOWN,
        "enum Result {\n    OK;\n}\nˇclass Note {}\n",
    );
    check(
        &mut editor,
        "enum Result {\n  RˇEADY,\n\n  OPEN,\n\n  CLOSED;\n}",
        DOWN,
        "enum Result {\n\n    RˇEADY,\n    OPEN,\n\n  CLOSED;\n}",
    );
    check(
        &mut editor,
        "class Preview {\n    int width;\n    int chˇannel;\n    enum Result {\n        OK, FAILED\n    }\n}",
        DOWN,
        "class Preview {\n    int width;\n\n    enum Result {\n        OK, FAILED;\n        int chˇannel;\n    }\n}",
    );
}

#[gpui::test]
#[ignore = "Use script/bench-java-statements.mjs with a pinned IntelliJ Community checkout"]
async fn move_statement_external_round_trip(cx: &mut TestAppContext) {
    assert!(std::env::var_os("LUMA_JAVA_TEST_GRAMMAR").is_some());
    #[derive(serde::Deserialize)]
    struct Outcome {
        text: String,
        range: Option<[usize; 2]>,
        caret: Option<usize>,
    }
    #[derive(serde::Deserialize)]
    struct Case {
        source: String,
        editorconfig: Option<String>,
        up: Outcome,
        down: Outcome,
    }
    let corpus = std::env::var_os("LUMA_TEST_JAVA_STATEMENTS").expect("Java movement cases");
    let input = std::fs::read(corpus).expect("read Java fixtures");
    let cases: std::collections::BTreeMap<String, Case> =
        serde_json::from_slice(&input).expect("parse Java fixtures");
    assert!(!cases.is_empty());
    let mut editor = java_editor(cx, true).await;
    let mut times = Vec::new();
    let mut edits = 0;
    let mut ranges = 0;
    let mut carets = 0;
    let mut interior = 0;
    for (name, case) in cases {
        apply_editorconfig(&mut editor, case.editorconfig.as_deref());
        for (key, expected) in [(UP, case.up), (DOWN, case.down)] {
            editor.set_state(&case.source);
            editor.run_until_parked();
            editor.update_editor(|editor, _, cx| editor.finalize_last_transaction(cx));
            let start = std::time::Instant::now();
            editor.simulate_keystrokes(key);
            times.push(start.elapsed().as_micros());
            let moved = editor.editor_state();
            let (actual, selections) = util::test::marked_text_ranges(&moved, true);
            assert!(actual == expected.text, "{name} {key}: document differs");
            let [selection] = selections.as_slice() else {
                panic!("{name} {key}: expected one caret")
            };
            if let Some([start, end]) = expected.range {
                assert_eq!(
                    [
                        selection.start.min(selection.end),
                        selection.start.max(selection.end)
                    ],
                    [start, end],
                    "{name} {key}: selection"
                );
                ranges += 1;
            } else if expected.caret.is_some() {
                assert_eq!(
                    selection.start, selection.end,
                    "{name} {key}: unexpected selection"
                );
            }
            if let Some(caret) = expected.caret {
                carets += 1;
                // The reference can keep a caret strictly inside the selection.
                // Count such positions separately from exact endpoint matches.
                if expected
                    .range
                    .is_some_and(|[start, end]| start < caret && caret < end)
                {
                    interior += 1;
                    println!("Interior caret: {name} {key}");
                } else {
                    assert_eq!(selection.end, caret, "{name} {key}: caret");
                }
            }
            if moved != case.source {
                edits += 1;
                editor.dispatch_action(Undo);
                assert!(editor.editor_state() == case.source, "{name} {key}: undo");
                editor.dispatch_action(Redo);
                assert!(editor.editor_state() == moved, "{name} {key}: redo");
            }
        }
    }
    times.sort_unstable();
    let total = times.len();
    println!(
        "Java statement directions: {total}, edits: {edits}, ranges: {ranges}, exact carets: {}/{carets}, interior carets: {interior}",
        carets - interior
    );
    println!(
        "GPUI input dispatch micros, p50: {}, p95: {}, max: {}",
        times[total / 2],
        times[(total * 95).div_ceil(100) - 1],
        times[total - 1]
    );
}

#[gpui::test]
async fn move_statement_never_puts_code_inside_an_open_comment(cx: &mut TestAppContext) {
    if std::env::var_os("LUMA_JAVA_TEST_GRAMMAR").is_none() {
        return;
    }
    let mut editor = java_editor(cx, true).await;
    for (before, after) in [
        (
            "class C {\n    void run() {\n        doˇWork();\n        if (ready) { /* note\n            still note */\n            next();\n        }\n    }\n}",
            "class C {\n    void run() {\n        if (ready) { /* note\n            still note */\n            doˇWork();\n            next();\n        }\n    }\n}",
        ),
        (
            "class C {\n    void run() {\n        if (a) {\n            doˇWork();\n        } else { /* note\n            still note */\n            next();\n        }\n    }\n}",
            "class C {\n    void run() {\n        if (a) {\n        } else { /* note\n            still note */\n            doˇWork();\n            next();\n        }\n    }\n}",
        ),
    ] {
        check(&mut editor, before, DOWN, after);
        check(&mut editor, after, UP, before);
    }
    let ambiguous = "class C {\n    void run() {\n        aˇ();\n        b();\n        doˇWork();\n        if (ready) { /* note\n            still note */ next();\n        }\n    }\n}";
    check(&mut editor, ambiguous, DOWN, ambiguous);
}

#[gpui::test]
async fn move_statement_blank_line_cannot_change_a_text_block_or_comment(cx: &mut TestAppContext) {
    if std::env::var_os("LUMA_JAVA_TEST_GRAMMAR").is_none() {
        return;
    }
    let mut editor = java_editor(cx, true).await;
    for content in [
        "        String s = \"\"\"\n            preserve\n            \"\"\";",
        "        /* note\n           more */",
    ] {
        for (key, body) in [
            (DOWN, format!("ˇ\n{content}")),
            (UP, format!("{content}\nˇ")),
        ] {
            let before = format!("class C {{\n    void run() {{\n{body}\n    }}\n}}");
            check(&mut editor, &before, key, &before);
        }
    }
}

#[gpui::test]
async fn move_statement_enters_enums_beyond_the_entire_constant_suffix(cx: &mut TestAppContext) {
    if std::env::var_os("LUMA_JAVA_TEST_GRAMMAR").is_none() {
        return;
    }
    let mut editor = java_editor(cx, true).await;
    for (input, output) in [
        (
            "A /* note\n            more */",
            "A; /* note\n            more */",
        ),
        ("A /* note */,", "A /* note */,;"),
        ("A, // trailing", "A,; // trailing"),
        (
            "A; /* note\n            more */",
            "A; /* note\n            more */",
        ),
    ] {
        let before = format!("class P {{\n    int ˇn;\n    enum E {{\n        {input}\n    }}\n}}");
        let after =
            format!("class P {{\n    enum E {{\n        {output}\n        int ˇn;\n    }}\n}}");
        check(&mut editor, &before, DOWN, &after);
    }
}

#[gpui::test]
async fn move_statement_never_hides_the_following_handler_in_a_line_comment(
    cx: &mut TestAppContext,
) {
    if std::env::var_os("LUMA_JAVA_TEST_GRAMMAR").is_none() {
        return;
    }
    let mut editor = java_editor(cx, true).await;
    for following in ["finally", "catch (C c)"] {
        let input = format!(
            "class C {{\n    void run() {{\n        try {{\n            work();\n        }} caˇtch (A a) {{\n            report(a);\n        }} // note\n        catch (B b) {{\n            report(b);\n        }} {following} {{\n            clean();\n        }}\n    }}\n}}"
        );
        check(&mut editor, &input, DOWN, &input);
    }
}

#[gpui::test]
async fn move_statement_validates_intervening_syntax_and_enum_blank_with_spaces(
    cx: &mut TestAppContext,
) {
    if std::env::var_os("LUMA_JAVA_TEST_GRAMMAR").is_none() {
        return;
    }
    let mut editor = java_editor(cx, true).await;
    let invalid = "class C {\n    void run() {\n        «first();\n        broken(;\n        second();ˇ»\n        third();\n    }\n}";
    check(&mut editor, invalid, DOWN, invalid);
    let before = "enum E {\n    Aˇ,\n    \n    B;\n}";
    let after = "enum E {\n    \n    Aˇ,\n    B;\n}";
    check(&mut editor, before, DOWN, after);
    check(&mut editor, after, UP, before);
}

#[gpui::test]
async fn move_statement_keeps_text_block_indentation_relative_to_its_closing_delimiter(
    cx: &mut TestAppContext,
) {
    if std::env::var_os("LUMA_JAVA_TEST_GRAMMAR").is_none() {
        return;
    }
    let mut editor = java_editor(cx, true).await;
    let before = "class C {\n    void run() {\n        String sˇ = prefix + \"\"\"\n        x\n            y\n        \"\"\";\n        if (ready) {\n            run();\n        }\n    }\n}";
    let after = "class C {\n    void run() {\n        if (ready) {\n            String sˇ = prefix + \"\"\"\n            x\n                y\n            \"\"\";\n            run();\n        }\n    }\n}";
    check(&mut editor, before, DOWN, after);
    check(&mut editor, after, UP, before);
}

#[gpui::test]
async fn move_statement_never_surrounds_an_unresolved_condition(cx: &mut TestAppContext) {
    if std::env::var_os("LUMA_JAVA_TEST_GRAMMAR").is_none() {
        return;
    }
    let mut editor = java_editor(cx, true).await;
    for condition in ["if (ready && )", "while (ready || )"] {
        let before = format!(
            "class C {{\n    void run() {{\n        firˇst();\n        second();\n        doˇWork();\n        {condition}\n            act();\n    }}\n}}"
        );
        check(&mut editor, &before, DOWN, &before);
    }
}
