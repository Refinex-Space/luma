use super::*;
use serde_json::json;

#[test]
fn keybinding_macro_reads_all_three_platforms_and_leaves_manual_keys_alone() {
    let mut book = Book::new();
    book.push_item(Chapter::new(
        "Shortcuts",
        concat!(
            "<kbd>literal|text</kbd> {#kb editor::ToggleInlayHints} ",
            "{#kb zed::OpenSettings} {#kb search::SearchEverywhere}"
        )
        .to_owned(),
        "shortcuts.md",
        Vec::new(),
    ));
    let mut errors = HashSet::new();
    template_and_validate_keybindings(&mut book, &mut errors);
    assert!(errors.is_empty(), "{errors:?}");
    let Some(BookItem::Chapter(chapter)) = book.sections.first() else {
        panic!("missing shortcuts chapter");
    };
    assert_eq!(
        chapter.content,
        concat!(
            r#"<kbd>literal|text</kbd> "#,
            r#"<kbd class="keybinding" data-macos="Ctrl+:" data-windows="Ctrl+Shift+;" data-linux="Ctrl+:">"#,
            "macOS Ctrl+: · Windows Ctrl+Shift+; · Linux Ctrl+:</kbd> ",
            r#"<kbd class="keybinding" data-macos="Cmd+," data-windows="Ctrl+Alt+S" data-linux="Ctrl+Alt+S">"#,
            "macOS Cmd+, · Windows Ctrl+Alt+S · Linux Ctrl+Alt+S</kbd> ",
            r#"<kbd class="keybinding">Shift Shift</kbd>"#
        )
    );
}

#[test]
fn keybinding_markup_does_not_borrow_another_platforms_shortcut() {
    assert_eq!(
        keybinding_markup(None, Some(" "), None),
        "No default binding"
    );
    assert_eq!(
        keybinding_markup(None, Some("ctrl--"), Some("")),
        concat!(
            r#"<kbd class="keybinding" data-macos="" data-windows="Ctrl+-" data-linux="">"#,
            "macOS No default binding · Windows Ctrl+- · Linux No default binding</kbd>"
        )
    );
}

#[test]
fn keybinding_markup_escapes_html_and_markdown_in_text_and_attributes() {
    let markup = keybinding_markup(Some("cmd-|"), Some(r#"ctrl-\"#), Some("alt-< & \" ' > `"));
    assert!(markup.contains(r#"data-macos="Cmd+&#124;""#));
    assert!(markup.contains(r#"data-windows="Ctrl+&#92;""#));
    assert!(markup.contains(r#"data-linux="Alt+&#60; &#38; &#34; &#39; &#62; &#96;""#));
    assert!(markup.contains("macOS Cmd+&#124; · Windows Ctrl+&#92; · Linux Alt+&#60;"));
    assert!(!markup.contains('|'));
}

#[test]
fn test_find_binding_prefers_exact_match_over_parameterized() {
    let keymap: KeymapFile = serde_json::from_value(json!([
        {
            "bindings": {
                "ctrl-tab": "agents_sidebar::ToggleThreadSwitcher",
                "ctrl-shift-tab": ["agents_sidebar::ToggleThreadSwitcher", { "select_last": true }]
            }
        }
    ]))
    .unwrap();

    let binding = find_binding_in_keymap(&keymap, "agents_sidebar::ToggleThreadSwitcher");
    assert_eq!(binding.as_deref(), Some("ctrl-tab"));
}

#[test]
fn test_find_binding_falls_back_to_parameterized_match() {
    let keymap: KeymapFile = serde_json::from_value(json!([
        {
            "bindings": {
                "ctrl-shift-tab": ["agents_sidebar::ToggleThreadSwitcher", { "select_last": true }]
            }
        }
    ]))
    .unwrap();

    let binding = find_binding_in_keymap(&keymap, "agents_sidebar::ToggleThreadSwitcher");
    assert_eq!(binding.as_deref(), Some("ctrl-shift-tab"));
}

#[test]
fn test_find_binding_prefers_exact_match_regardless_of_order() {
    let keymap: KeymapFile = serde_json::from_value(json!([
        {
            "bindings": {
                "ctrl-shift-tab": ["agents_sidebar::ToggleThreadSwitcher", { "select_last": true }],
                "ctrl-tab": "agents_sidebar::ToggleThreadSwitcher"
            }
        }
    ]))
    .unwrap();

    let binding = find_binding_in_keymap(&keymap, "agents_sidebar::ToggleThreadSwitcher");
    assert_eq!(binding.as_deref(), Some("ctrl-tab"));
}

#[test]
fn test_find_binding_later_section_overrides_earlier() {
    let keymap: KeymapFile = serde_json::from_value(json!([
        { "bindings": { "ctrl-a": "some::Action" } },
        { "bindings": { "ctrl-b": "some::Action" } }
    ]))
    .unwrap();

    let binding = find_binding_in_keymap(&keymap, "some::Action");
    assert_eq!(binding.as_deref(), Some("ctrl-b"));
}
