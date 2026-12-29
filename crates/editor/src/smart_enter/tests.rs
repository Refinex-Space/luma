use crate::{
    actions::Undo,
    editor_tests::init_test,
    test::{editor_lsp_test_context::java_test_language, editor_test_context::EditorTestContext},
};
use gpui::TestAppContext;
use language::Language;
use std::{num::NonZeroU32, sync::Arc};

#[cfg(target_os = "macos")]
const SHORTCUT: &str = "cmd-shift-enter";
#[cfg(not(target_os = "macos"))]
const SHORTCUT: &str = "ctrl-shift-enter";

async fn editor(cx: &mut TestAppContext, language: Arc<Language>) -> EditorTestContext {
    init_test(cx, |settings| {
        settings.defaults.tab_size = NonZeroU32::new(4);
    });
    cx.update(|cx| {
        let bindings = settings::KeymapFile::load_asset_allow_partial_failure(
            settings::DEFAULT_KEYMAP_PATH,
            cx,
        )
        .expect("platform shortcuts");
        cx.bind_keys(bindings);
    });
    let mut editor = EditorTestContext::new(cx).await;
    editor.update_buffer(|buffer, cx| buffer.set_language(Some(language), cx));
    editor
}

#[track_caller]
fn check(editor: &mut EditorTestContext, before: &str, after: &str) {
    editor.set_state(before);
    editor.run_until_parked();
    editor.update_editor(|editor, _, cx| editor.finalize_last_transaction(cx));
    editor.simulate_keystrokes(SHORTCUT);
    editor.assert_editor_state(after);
    editor.update_editor(|editor, window, cx| editor.undo(&Undo, window, cx));
    editor.assert_editor_state(before);
}

#[gpui::test]
async fn java_call_missing_parenthesis_and_terminator(cx: &mut TestAppContext) {
    if std::env::var_os("LUMA_JAVA_TEST_GRAMMAR").is_none() {
        return;
    }
    let mut editor = editor(cx, Arc::new(java_test_language(true))).await;
    check(
        &mut editor,
        "class A {\n    void run() {\n        print(42ˇ\n    }\n}",
        "class A {\n    void run() {\n        print(42);ˇ\n    }\n}",
    );
    check(
        &mut editor,
        "class A {\n    void run() {\n        print(\n            value()ˇ\n    }\n}",
        "class A {\n    void run() {\n        print(\n            value());ˇ\n    }\n}",
    );
    check(
        &mut editor,
        "class A {\n    String run() {\n        return String.valueOf(\n            1ˇ\n        )\n    }\n}",
        "class A {\n    String run() {\n        return String.valueOf(\n            1\n        );ˇ\n    }\n}",
    );
}

#[gpui::test]
async fn java_condition_enters_an_indented_block(cx: &mut TestAppContext) {
    if std::env::var_os("LUMA_JAVA_TEST_GRAMMAR").is_none() {
        return;
    }
    let mut editor = editor(cx, Arc::new(java_test_language(true))).await;
    check(
        &mut editor,
        "class A {\n    void run() {\n        if (readyˇ\n    }\n}",
        "class A {\n    void run() {\n        if (ready) {\n            ˇ\n        }\n    }\n}",
    );
    for (before, after) in [
        ("ifˇ", "if (ˇ)"),
        ("while (ˇ", "while (ˇ)"),
        ("if (ˇ)", "if (ˇ)"),
    ] {
        check(
            &mut editor,
            &format!("class A {{\n    void run() {{\n        {before}\n    }}\n}}"),
            &format!("class A {{\n    void run() {{\n        {after} {{\n        }}\n    }}\n}}"),
        );
    }
    crate::editor_tests::update_test_language_settings(cx, &|settings| {
        settings.defaults.hard_tabs = Some(true);
    });
    check(
        &mut editor,
        "class A {\n\tvoid run() {\n\t\tif (ready)ˇ\n\t}\n}",
        "class A {\n\tvoid run() {\n\t\tif (ready) {\n\t\t\tˇ\n\t\t}\n\t}\n}",
    );
}

#[gpui::test]
async fn java_repairs_tokens_without_consuming_comments_or_existing_delimiters(
    cx: &mut TestAppContext,
) {
    if std::env::var_os("LUMA_JAVA_TEST_GRAMMAR").is_none() {
        return;
    }
    let mut editor = editor(cx, Arc::new(java_test_language(true))).await;
    for (before, after) in [
        ("int total = 42ˇ", "int total = 42;ˇ"),
        ("log(42ˇ)", "log(42);ˇ"),
        ("log(42ˇ;", "log(42);ˇ"),
        ("log(read(data[0ˇ", "log(read(data[0]));ˇ"),
        ("log(\"中文 ) ( ;\"ˇ", "log(\"中文 ) ( ;\");ˇ"),
        ("log(value)ˇ // check", "log(value);ˇ // check"),
        ("log(value);ˇ", "log(value);\n        ˇ"),
        ("log(«valueˇ»)", "log(value)\n        ˇ"),
        ("log(\"innerˇ\")", "log(\"inner\")\n        ˇ"),
        (
            "while (ready) {ˇ}",
            "while (ready) {\n            ˇ\n        }",
        ),
    ] {
        check(
            &mut editor,
            &format!("class A {{\n    void run() {{\n        {before}\n    }}\n}}"),
            &format!("class A {{\n    void run() {{\n        {after}\n    }}\n}}"),
        );
    }
}

#[gpui::test]
async fn java_unsupported_input_uses_native_newline_without_changing_source(
    cx: &mut TestAppContext,
) {
    let mut editor = editor(cx, Arc::new(java_test_language(true))).await;
    for line in [
        "// log(1",
        "String text = \"not finished(",
        "int count = left +",
        "class Nested",
        "interface Foo",
        "void run()",
    ] {
        check(&mut editor, &format!("{line}ˇ"), &format!("{line}\nˇ"));
    }
    check(
        &mut editor,
        "class A {\n    A(ˇ\n}",
        "class A {\n    A(\n    ˇ\n}",
    );
    check(
        &mut editor,
        "class A {\n    int run() {\n        returnˇ\n    }\n}",
        "class A {\n    int run() {\n        return\n        ˇ\n    }\n}",
    );
    check(
        &mut editor,
        "class A {\n    void run() {\n        if (ready)ˇ\n            run();\n    }\n}",
        "class A {\n    void run() {\n        if (ready)\n        ˇ\n            run();\n    }\n}",
    );
    check(
        &mut editor,
        "class A {\n    void run() {\n        stream()ˇ\n            .map(x);\n    }\n}",
        "class A {\n    void run() {\n        stream()\n        ˇ\n            .map(x);\n    }\n}",
    );
}

#[gpui::test]
async fn smart_enter_preserves_selections_read_only_and_missing_grammar(cx: &mut TestAppContext) {
    let mut editor = editor(cx, Arc::new(java_test_language(false))).await;
    check(&mut editor, "print(42ˇ", "print(42\nˇ");
    check(&mut editor, "print(«42ˇ»)", "print(42)\nˇ");
    check(&mut editor, "oneˇ\ntwoˇ", "one\nˇ\ntwo\nˇ");
    editor.set_state("print(42ˇ");
    editor.update_editor(|editor, _, _| editor.set_read_only(true));
    editor.simulate_keystrokes(SHORTCUT);
    editor.assert_editor_state("print(42ˇ");
}

#[gpui::test]
async fn a_pending_parse_cannot_justify_a_syntax_edit(cx: &mut TestAppContext) {
    let mut editor = editor(cx, language::rust_lang()).await;
    editor.update_buffer(|buffer, _| buffer.set_sync_parse_timeout(None));
    editor.set_state("let x = 1ˇ");
    assert!(editor.buffer(|buffer, _| buffer.is_parsing()));
    editor.simulate_keystroke(SHORTCUT);
    editor.run_until_parked();
    editor.assert_editor_state("let x = 1\nˇ");
}

#[gpui::test]
async fn rust_let_declaration_has_a_terminator(cx: &mut TestAppContext) {
    let mut editor = editor(cx, language::rust_lang()).await;
    check(
        &mut editor,
        "fn run() {\n    let count = 42ˇ\n}",
        "fn run() {\n    let count = 42;ˇ\n}",
    );
    check(
        &mut editor,
        "fn run() -> u32 {\n    value()ˇ\n}",
        "fn run() -> u32 {\n    value()\n    ˇ\n}",
    );
}

#[gpui::test]
async fn typescript_condition_enters_an_indented_block(cx: &mut TestAppContext) {
    let language = languages::language(
        "typescript",
        tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
    );
    let mut editor = editor(cx, language).await;
    check(&mut editor, "if (readyˇ", "if (ready) {\n    ˇ\n}");
    check(&mut editor, "const data = load(1ˇ", "const data = load(1)ˇ");
    check(&mut editor, "const data = 1ˇ", "const data = 1\nˇ");
}
