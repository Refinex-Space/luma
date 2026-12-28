use crate::code_context_menus::CompletionsMenu;
use fuzzy::{StringMatch, StringMatchCandidate};
use gpui::TestAppContext;
use language::CodeLabel;
use lsp::{CompletionItem, CompletionItemKind, LanguageServerId};
use project::{Completion, CompletionSource};
use settings::SnippetSortOrder;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use text::{Anchor, BufferId};

#[gpui::test]
async fn test_sort_kind(cx: &mut TestAppContext) {
    let completions = vec![
        CompletionBuilder::function("floorf128", None, "80000000"),
        CompletionBuilder::constant("foo_bar_baz", None, "80000000"),
        CompletionBuilder::variable("foo_bar_qux", None, "80000000"),
    ];
    let matches =
        filter_and_sort_matches("foo", &completions, SnippetSortOrder::default(), cx).await;

    // variable takes precedence over constant
    // constant take precedence over function
    assert_eq!(
        matches
            .iter()
            .map(|m| m.string.as_str())
            .collect::<Vec<_>>(),
        vec!["foo_bar_qux", "foo_bar_baz", "floorf128"]
    );

    // fuzzy score should match for first two items as query is common prefix
    assert_eq!(matches[0].score, matches[1].score);
}

#[gpui::test]
async fn test_fuzzy_score(cx: &mut TestAppContext) {
    // first character sensitive over sort_text and sort_kind
    {
        let completions = vec![
            CompletionBuilder::variable("element_type", None, "7ffffffe"),
            CompletionBuilder::constant("ElementType", None, "7fffffff"),
        ];
        let matches =
            filter_and_sort_matches("Elem", &completions, SnippetSortOrder::default(), cx).await;
        assert_eq!(
            matches
                .iter()
                .map(|m| m.string.as_str())
                .collect::<Vec<_>>(),
            vec!["ElementType", "element_type"]
        );
        assert!(matches[0].score > matches[1].score);
    }

    // fuzzy takes over sort_text and sort_kind
    {
        let completions = vec![
            CompletionBuilder::function("onAbort?", None, "12"),
            CompletionBuilder::function("onAuxClick?", None, "12"),
            CompletionBuilder::variable("onPlay?", None, "12"),
            CompletionBuilder::variable("onLoad?", None, "12"),
            CompletionBuilder::variable("onDrag?", None, "12"),
            CompletionBuilder::function("onPause?", None, "10"),
            CompletionBuilder::function("onPaste?", None, "10"),
            CompletionBuilder::function("onAnimationEnd?", None, "12"),
            CompletionBuilder::function("onAbortCapture?", None, "12"),
            CompletionBuilder::constant("onChange?", None, "12"),
            CompletionBuilder::constant("onWaiting?", None, "12"),
            CompletionBuilder::function("onCanPlay?", None, "12"),
        ];
        let matches =
            filter_and_sort_matches("ona", &completions, SnippetSortOrder::default(), cx).await;
        for i in 0..4 {
            assert!(matches[i].string.to_lowercase().starts_with("ona"));
        }
    }

    // plain fuzzy prefix match
    {
        let completions = vec![
            CompletionBuilder::function("set_text", None, "7fffffff"),
            CompletionBuilder::function("set_placeholder_text", None, "7fffffff"),
            CompletionBuilder::function("set_text_style_refinement", None, "7fffffff"),
            CompletionBuilder::function("set_context_menu_options", None, "7fffffff"),
            CompletionBuilder::function("select_to_next_word_end", None, "7fffffff"),
            CompletionBuilder::function("select_to_next_subword_end", None, "7fffffff"),
            CompletionBuilder::function("set_custom_context_menu", None, "7fffffff"),
            CompletionBuilder::function("select_to_end_of_excerpt", None, "7fffffff"),
            CompletionBuilder::function("select_to_start_of_excerpt", None, "7fffffff"),
            CompletionBuilder::function("select_to_start_of_next_excerpt", None, "7fffffff"),
            CompletionBuilder::function("select_to_end_of_previous_excerpt", None, "7fffffff"),
        ];
        let matches =
            filter_and_sort_matches("set_text", &completions, SnippetSortOrder::Top, cx).await;
        assert_eq!(matches[0].string, "set_text");
        assert_eq!(matches[1].string, "set_text_style_refinement");
        assert_eq!(matches[2].string, "set_placeholder_text");
    }

    // fuzzy filter text over label, sort_text and sort_kind
    {
        // Case 1: "awa"
        let completions = vec![
            CompletionBuilder::method("await", Some("await"), "7fffffff"),
            CompletionBuilder::method("await.ne", Some("ne"), "80000010"),
            CompletionBuilder::method("await.eq", Some("eq"), "80000010"),
            CompletionBuilder::method("await.or", Some("or"), "7ffffff8"),
            CompletionBuilder::method("await.zip", Some("zip"), "80000006"),
            CompletionBuilder::method("await.xor", Some("xor"), "7ffffff8"),
            CompletionBuilder::method("await.and", Some("and"), "80000006"),
            CompletionBuilder::method("await.map", Some("map"), "80000006"),
        ];

        test_for_each_prefix("await", &completions, cx, |matches| {
            // for each prefix, first item should always be one with lower sort_text
            assert_eq!(matches[0].string, "await");
        })
        .await;
    }
}

#[gpui::test]
async fn test_sort_text(cx: &mut TestAppContext) {
    // sort text takes precedance over sort_kind, when fuzzy is same
    {
        let completions = vec![
            CompletionBuilder::variable("unreachable", None, "80000000"),
            CompletionBuilder::function("unreachable!(…)", None, "7fffffff"),
            CompletionBuilder::function("unchecked_rem", None, "80000010"),
            CompletionBuilder::function("unreachable_unchecked", None, "80000020"),
        ];

        test_for_each_prefix("unreachabl", &completions, cx, |matches| {
            // for each prefix, first item should always be one with lower sort_text
            assert_eq!(matches[0].string, "unreachable!(…)");
            assert_eq!(matches[1].string, "unreachable");

            // fuzzy score should match for first two items as query is common prefix
            assert_eq!(matches[0].score, matches[1].score);
        })
        .await;

        let matches =
            filter_and_sort_matches("unreachable", &completions, SnippetSortOrder::Top, cx).await;
        // exact match comes first
        assert_eq!(matches[0].string, "unreachable");
        assert_eq!(matches[1].string, "unreachable!(…)");

        // fuzzy score should match for first two items as query is common prefix
        assert_eq!(matches[0].score, matches[1].score);
    }
}

#[gpui::test]
async fn test_sort_snippet(cx: &mut TestAppContext) {
    let completions = vec![
        CompletionBuilder::constant("println", None, "7fffffff"),
        CompletionBuilder::snippet("println!(…)", None, "80000000"),
    ];
    let matches = filter_and_sort_matches("prin", &completions, SnippetSortOrder::Top, cx).await;

    // snippet take precedence over sort_text and sort_kind
    assert_eq!(matches[0].string, "println!(…)");
}

#[gpui::test]
async fn test_sort_exact(cx: &mut TestAppContext) {
    // sort_text takes over if no exact match
    let completions = vec![
        CompletionBuilder::function("into", None, "80000004"),
        CompletionBuilder::function("try_into", None, "80000004"),
        CompletionBuilder::snippet("println", None, "80000004"),
        CompletionBuilder::function("clone_into", None, "80000004"),
        CompletionBuilder::function("into_searcher", None, "80000000"),
        CompletionBuilder::snippet("eprintln", None, "80000004"),
    ];
    let matches =
        filter_and_sort_matches("int", &completions, SnippetSortOrder::default(), cx).await;
    assert_eq!(matches[0].string, "into_searcher");

    // exact match takes over sort_text
    let completions = vec![
        CompletionBuilder::function("into", None, "80000004"),
        CompletionBuilder::function("try_into", None, "80000004"),
        CompletionBuilder::function("clone_into", None, "80000004"),
        CompletionBuilder::function("into_searcher", None, "80000000"),
        CompletionBuilder::function("split_terminator", None, "7fffffff"),
        CompletionBuilder::function("rsplit_terminator", None, "7fffffff"),
    ];
    let matches =
        filter_and_sort_matches("into", &completions, SnippetSortOrder::default(), cx).await;
    assert_eq!(matches[0].string, "into");
}

#[gpui::test]
async fn test_sort_positions(cx: &mut TestAppContext) {
    // positions take precedence over fuzzy score and sort_text
    let completions = vec![
        CompletionBuilder::function("rounded-full", None, "15788"),
        CompletionBuilder::variable("rounded-t-full", None, "15846"),
        CompletionBuilder::variable("rounded-b-full", None, "15731"),
        CompletionBuilder::function("rounded-tr-full", None, "15866"),
    ];

    let matches = filter_and_sort_matches(
        "rounded-full",
        &completions,
        SnippetSortOrder::default(),
        cx,
    )
    .await;
    assert_eq!(matches[0].string, "rounded-full");

    let matches =
        filter_and_sort_matches("roundedfull", &completions, SnippetSortOrder::default(), cx).await;
    assert_eq!(matches[0].string, "rounded-full");
}

#[gpui::test]
async fn test_case_sensitive_match_tie_breaker(cx: &mut TestAppContext) {
    let completions = vec![
        CompletionBuilder::variable("abc", None, "11"),
        CompletionBuilder::variable("ABC", None, "11"),
    ];

    let matches = filter_and_sort_matches("a", &completions, SnippetSortOrder::default(), cx).await;
    assert_eq!(
        matches
            .iter()
            .map(|m| m.string.as_str())
            .collect::<Vec<_>>(),
        vec!["abc", "ABC"]
    );

    let matches = filter_and_sort_matches("A", &completions, SnippetSortOrder::default(), cx).await;
    assert_eq!(
        matches
            .iter()
            .map(|m| m.string.as_str())
            .collect::<Vec<_>>(),
        vec!["ABC", "abc"]
    );

    let matches =
        filter_and_sort_matches("ab", &completions, SnippetSortOrder::default(), cx).await;
    assert_eq!(
        matches
            .iter()
            .map(|m| m.string.as_str())
            .collect::<Vec<_>>(),
        vec!["abc", "ABC"]
    );

    let matches =
        filter_and_sort_matches("AB", &completions, SnippetSortOrder::default(), cx).await;
    assert_eq!(
        matches
            .iter()
            .map(|m| m.string.as_str())
            .collect::<Vec<_>>(),
        vec!["ABC", "abc"]
    );

    let completions = vec![
        CompletionBuilder::variable("aBc", None, "11"),
        CompletionBuilder::variable("Abc", None, "11"),
    ];

    let matches =
        filter_and_sort_matches("Ab", &completions, SnippetSortOrder::default(), cx).await;
    assert_eq!(
        matches
            .iter()
            .map(|m| m.string.as_str())
            .collect::<Vec<_>>(),
        vec!["Abc", "aBc"]
    );

    let matches =
        filter_and_sort_matches("aB", &completions, SnippetSortOrder::default(), cx).await;
    assert_eq!(
        matches
            .iter()
            .map(|m| m.string.as_str())
            .collect::<Vec<_>>(),
        vec!["aBc", "Abc"]
    );
}

#[gpui::test]
async fn test_fuzzy_over_sort_positions(cx: &mut TestAppContext) {
    let completions = vec![
        CompletionBuilder::variable("lsp_document_colors", None, "7fffffff"), // 0.29 fuzzy score
        CompletionBuilder::function(
            "language_servers_running_disk_based_diagnostics",
            None,
            "7fffffff",
        ), // 0.168 fuzzy score
        CompletionBuilder::function("code_lens", None, "7fffffff"),           // 3.2 fuzzy score
        CompletionBuilder::variable("lsp_code_lens", None, "7fffffff"),       // 3.2 fuzzy score
        CompletionBuilder::function("fetch_code_lens", None, "7fffffff"),     // 3.2 fuzzy score
    ];

    let matches =
        filter_and_sort_matches("lens", &completions, SnippetSortOrder::default(), cx).await;

    assert_eq!(matches[0].string, "code_lens");
    assert_eq!(matches[1].string, "lsp_code_lens");
    assert_eq!(matches[2].string, "fetch_code_lens");
}

#[gpui::test]
async fn test_semver_label_sort_by_latest_version(cx: &mut TestAppContext) {
    let mut versions = [
        "10.4.112",
        "10.4.22",
        "10.4.2",
        "10.4.20",
        "10.4.21",
        "10.4.12",
        // Pre-release versions
        "10.4.22-alpha",
        "10.4.22-beta.1",
        "10.4.22-rc.1",
        // Build metadata versions
        "10.4.21+build.123",
        "10.4.20+20210327",
    ];
    versions.sort_by(|a, b| {
        match (
            semver::Version::parse(a).ok(),
            semver::Version::parse(b).ok(),
        ) {
            (Some(a_ver), Some(b_ver)) => b_ver.cmp(&a_ver),
            _ => std::cmp::Ordering::Equal,
        }
    });
    let completions: Vec<_> = versions
        .iter()
        .enumerate()
        .map(|(i, version)| {
            // This sort text would come from the LSP
            let sort_text = format!("{:08}", i);
            CompletionBuilder::new(version, None, &sort_text, None)
        })
        .collect();

    // Case 1: User types just the major and minor version
    let matches =
        filter_and_sort_matches("10.4.", &completions, SnippetSortOrder::default(), cx).await;
    // Versions are ordered by recency (latest first)
    let expected_versions = [
        "10.4.112",
        "10.4.22",
        "10.4.22-rc.1",
        "10.4.22-beta.1",
        "10.4.22-alpha",
        "10.4.21+build.123",
        "10.4.21",
        "10.4.20+20210327",
        "10.4.20",
        "10.4.12",
        "10.4.2",
    ];
    for (match_item, expected) in matches.iter().zip(expected_versions.iter()) {
        assert_eq!(match_item.string.as_ref() as &str, *expected);
    }

    // Case 2: User types the major, minor, and patch version
    let matches =
        filter_and_sort_matches("10.4.2", &completions, SnippetSortOrder::default(), cx).await;
    let expected_versions = [
        // Exact match comes first
        "10.4.2",
        // Ordered by recency with exact major, minor, and patch versions
        "10.4.22",
        "10.4.22-rc.1",
        "10.4.22-beta.1",
        "10.4.22-alpha",
        "10.4.21+build.123",
        "10.4.21",
        "10.4.20+20210327",
        "10.4.20",
        // Versions with non-exact patch versions are ordered by fuzzy score
        // Higher fuzzy score than 112 patch version since "2" appears before "1"
        // in "12", making it rank higher than "112"
        "10.4.12",
        "10.4.112",
    ];
    for (match_item, expected) in matches.iter().zip(expected_versions.iter()) {
        assert_eq!(match_item.string.as_ref() as &str, *expected);
    }
}

#[gpui::test]
async fn test_sort_keeps_order_of_equal_keys(cx: &mut TestAppContext) {
    // Overloads share filter text, sort text and kind, so their sort keys are equal.
    // An unstable sort only reorders equal elements in longer slices,
    // hence the number of overloads.
    let functions = ["eprint", "println", "print"];
    let completions = (0..16)
        .flat_map(|arity| {
            functions.map(|function| {
                CompletionBuilder::function(
                    &format!("{function}/{arity}"),
                    Some(function),
                    "80000000",
                )
            })
        })
        .collect::<Vec<_>>();

    let query = "print";
    let mut matches = filter_matches(query, &completions, cx).await;
    assert_eq!(matches.len(), completions.len());
    // The matcher returns its results ordered by score, which is close to the sorted order.
    // Interleave the functions instead, to spread each group of equal keys over the input.
    matches.sort_by_key(|string_match| string_match.candidate_id);
    let unsorted_matches = matches.clone();

    let sorted_matches = CompletionsMenu::sort_string_matches(
        matches,
        |_| query,
        SnippetSortOrder::default(),
        &completions,
    );

    // The exact match goes first, the match that does not start a word goes last.
    let mut expected_candidate_ids = Vec::new();
    for function in ["print", "println", "eprint"] {
        expected_candidate_ids.extend(
            unsorted_matches
                .iter()
                .filter(|string_match| string_match.string == function)
                .map(|string_match| string_match.candidate_id),
        );
    }
    assert_eq!(
        sorted_matches
            .iter()
            .map(|string_match| string_match.candidate_id)
            .collect::<Vec<_>>(),
        expected_candidate_ids
    );
}

async fn test_for_each_prefix<F>(
    target: &str,
    completions: &Vec<Completion>,
    cx: &mut TestAppContext,
    mut test_fn: F,
) where
    F: FnMut(Vec<StringMatch>),
{
    for i in 1..=target.len() {
        let prefix = &target[..i];
        let matches =
            filter_and_sort_matches(prefix, completions, SnippetSortOrder::default(), cx).await;
        test_fn(matches);
    }
}

struct CompletionBuilder;

impl CompletionBuilder {
    fn constant(label: &str, filter_text: Option<&str>, sort_text: &str) -> Completion {
        Self::new(
            label,
            filter_text,
            sort_text,
            Some(CompletionItemKind::CONSTANT),
        )
    }

    fn function(label: &str, filter_text: Option<&str>, sort_text: &str) -> Completion {
        Self::new(
            label,
            filter_text,
            sort_text,
            Some(CompletionItemKind::FUNCTION),
        )
    }

    fn method(label: &str, filter_text: Option<&str>, sort_text: &str) -> Completion {
        Self::new(
            label,
            filter_text,
            sort_text,
            Some(CompletionItemKind::METHOD),
        )
    }

    fn variable(label: &str, filter_text: Option<&str>, sort_text: &str) -> Completion {
        Self::new(
            label,
            filter_text,
            sort_text,
            Some(CompletionItemKind::VARIABLE),
        )
    }

    fn snippet(label: &str, filter_text: Option<&str>, sort_text: &str) -> Completion {
        Self::new(
            label,
            filter_text,
            sort_text,
            Some(CompletionItemKind::SNIPPET),
        )
    }

    fn new(
        label: &str,
        filter_text: Option<&str>,
        sort_text: &str,
        kind: Option<CompletionItemKind>,
    ) -> Completion {
        Completion {
            replace_range: Anchor::min_max_range_for_buffer(BufferId::new(1).unwrap()),
            new_text: label.to_string(),
            label: CodeLabel::plain(label.to_string(), filter_text),
            documentation: None,
            source: CompletionSource::Lsp {
                insert_range: None,
                server_id: LanguageServerId(0),
                lsp_completion: Box::new(CompletionItem {
                    label: label.to_string(),
                    kind: kind,
                    sort_text: Some(sort_text.to_string()),
                    filter_text: filter_text.map(|text| text.to_string()),
                    ..Default::default()
                }),
                lsp_defaults: None,
                resolved: false,
            },
            icon_path: None,
            icon_color: None,
            insert_text_mode: None,
            confirm: None,
            match_start: None,
            snippet_deduplication_key: None,
            group: None,
        }
    }
}

async fn filter_and_sort_matches(
    query: &str,
    completions: &Vec<Completion>,
    snippet_sort_order: SnippetSortOrder,
    cx: &mut TestAppContext,
) -> Vec<StringMatch> {
    let matches = filter_matches(query, completions, cx).await;
    CompletionsMenu::sort_string_matches(matches, |_| query, snippet_sort_order, completions)
}

async fn filter_matches(
    query: &str,
    completions: &Vec<Completion>,
    cx: &mut TestAppContext,
) -> Vec<StringMatch> {
    let candidates: Arc<[StringMatchCandidate]> = completions
        .iter()
        .enumerate()
        .map(|(id, completion)| StringMatchCandidate::new(id, completion.filter_text()))
        .collect();
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let background_executor = cx.executor();
    fuzzy::match_strings(
        &candidates,
        query,
        query.chars().any(|c| c.is_uppercase()),
        false,
        100,
        &cancel_flag,
        background_executor,
    )
    .await
}

async fn java_completion_editor(
    cx: &mut TestAppContext,
) -> crate::test::editor_lsp_test_context::EditorLspTestContext {
    use language::{FakeLspAdapter, Language, LanguageConfig, LanguageMatcher};
    crate::test::editor_lsp_test_context::EditorLspTestContext::new_with_adapter(
        Language::new(
            LanguageConfig {
                name: "Java".into(),
                matcher: Arc::new(LanguageMatcher {
                    path_suffixes: vec!["java".into()],
                    ..Default::default()
                }),
                ..Default::default()
            },
            None,
        ),
        FakeLspAdapter {
            name: "jdtls",
            capabilities: lsp::ServerCapabilities {
                completion_provider: Some(lsp::CompletionOptions {
                    resolve_provider: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            },
            initializer: Some(Box::new(|server| {
                server.set_request_handler::<lsp::request::ExecuteCommand, _, _>(|_, _| async {
                    Ok(None)
                });
            })),
            ..Default::default()
        },
        cx,
    )
    .await
}

fn displayed_java_completions(
    cx: &mut crate::test::editor_lsp_test_context::EditorLspTestContext,
) -> Vec<CompletionItem> {
    cx.update_editor(|editor, _, _| {
        let menu = editor.context_menu.borrow();
        let Some(crate::code_context_menus::CodeContextMenu::Completions(menu)) = menu.as_ref()
        else {
            return Vec::new();
        };
        let completions = menu.completions.borrow();
        menu.entries
            .borrow()
            .iter()
            .filter_map(|entry| {
                completions
                    .get(entry.as_match()?.candidate_id)?
                    .source
                    .lsp_completion(true)
                    .map(|item| item.into_owned())
            })
            .collect()
    })
}

#[gpui::test]
async fn java_completion_resolved_import_is_undone_with_the_insertion(cx: &mut TestAppContext) {
    use crate::actions::{ConfirmCompletion, ShowCompletions, Undo};
    let mut cx = java_completion_editor(cx).await;
    cx.set_state("package shop;\n\nclass Order {\n    BigDecˇ amount;\n}\n");
    cx.lsp
        .set_request_handler::<lsp::request::Completion, _, _>(|_, _| async {
            let item = CompletionItem {
                kind: Some(CompletionItemKind::CLASS),
                label: "BigDecimal".into(),
                detail: Some("java.math.BigDecimal".into()),
                sort_text: Some("999999180".into()),
                text_edit: Some(lsp::CompletionTextEdit::Edit(lsp::TextEdit::new(
                    lsp::Range::new(lsp::Position::new(3, 4), lsp::Position::new(3, 10)),
                    "BigDecimal".into(),
                ))),
                ..Default::default()
            };
            Ok(Some(lsp::CompletionResponse::Array(vec![item])))
        });
    cx.lsp
        .set_request_handler::<lsp::request::ResolveCompletionItem, _, _>(
            |mut item, _| async move {
                item.additional_text_edits = Some(vec![lsp::TextEdit::new(
                    lsp::Range::new(lsp::Position::new(0, 13), lsp::Position::new(2, 0)),
                    "\n\nimport java.math.BigDecimal;\n\n".into(),
                )]);
                Ok(item)
            },
        );
    cx.update_editor(|editor, window, cx| {
        editor.disable_word_completions();
        editor
            .buffer()
            .update(cx, |buffer, cx| buffer.finalize_last_transaction(cx));
        editor.show_completions(&ShowCompletions, window, cx);
    });
    cx.run_until_parked();
    cx.update_editor(|editor, window, cx| {
        editor.confirm_completion(&ConfirmCompletion::default(), window, cx)
    })
    .expect("BigDecimal completion")
    .await
    .expect("additional import");
    cx.run_until_parked();
    cx.assert_editor_state("package shop;\n\nimport java.math.BigDecimal;\n\nclass Order {\n    BigDecimalˇ amount;\n}\n");
    cx.dispatch_action(Undo);
    cx.assert_editor_state("package shop;\n\nclass Order {\n    BigDecˇ amount;\n}\n");
}

#[gpui::test]
async fn java_completion_existing_list_arguments_rank_the_matching_overload(
    cx: &mut TestAppContext,
) {
    use crate::actions::{ConfirmCompletionReplace, ShowCompletions, Undo};
    let mut cx = java_completion_editor(cx).await;
    let initial = "class Order { Object names() { return List.oˇ(\"Jan\", \"Feb\", \"Mar\", \"Apr\", \"May\", \"Jun\", \"Jul\", \"Aug\", \"Sep\"); } }";
    cx.set_state(initial);
    let start = initial.find("oˇ").expect("prefix") as u32;
    cx.lsp
        .set_request_handler::<lsp::request::Completion, _, _>(move |_, _| async move {
            let mut items = Vec::new();
            for signature in [
                "()",
                "(E... elements)",
                "(E e1)",
                "(E e1, E e2)",
                "(E e1, E e2, E e3)",
                "(E e1, E e2, E e3, E e4)",
                "(E e1, E e2, E e3, E e4, E e5)",
                "(E e1, E e2, E e3, E e4, E e5, E e6)",
                "(E e1, E e2, E e3, E e4, E e5, E e6, E e7)",
                "(E e1, E e2, E e3, E e4, E e5, E e6, E e7, E e8)",
                "(E e1, E e2, E e3, E e4, E e5, E e6, E e7, E e8, E e9)",
                "(E e1, E e2, E e3, E e4, E e5, E e6, E e7, E e8, E e9, E e10)",
            ] {
                items.push(CompletionItem {
                    label: "of".into(),
                    kind: Some(CompletionItemKind::METHOD),
                    detail: Some(format!("List.of{signature} : List<E>")),
                    filter_text: Some(format!("of{signature} : List<E>")),
                    sort_text: Some("999998699".into()),
                    label_details: Some(lsp::CompletionItemLabelDetails {
                        detail: Some(signature.into()),
                        description: Some("List<E>".into()),
                    }),
                    text_edit: Some(lsp::CompletionTextEdit::Edit(lsp::TextEdit::new(
                        lsp::Range::new(
                            lsp::Position::new(0, start),
                            lsp::Position::new(0, start + 1),
                        ),
                        "of".into(),
                    ))),
                    ..Default::default()
                });
            }
            Ok(Some(lsp::CompletionResponse::Array(items)))
        });
    cx.lsp
        .set_request_handler::<lsp::request::ResolveCompletionItem, _, _>(|item, _| async move {
            Ok(item)
        });
    cx.update_editor(|editor, window, cx| {
        editor.disable_word_completions();
        editor
            .buffer()
            .update(cx, |buffer, cx| buffer.finalize_last_transaction(cx));
        editor.show_completions(&ShowCompletions, window, cx);
    });
    cx.run_until_parked();
    let ranked = displayed_java_completions(&mut cx);
    assert_eq!(ranked.len(), 12, "all overloads remain selectable");
    assert_eq!(
        ranked.first().and_then(|item| item.detail.as_deref()),
        Some("List.of(E e1, E e2, E e3, E e4, E e5, E e6, E e7, E e8, E e9) : List<E>")
    );
    cx.update_editor(|editor, window, cx| {
        editor.confirm_completion_replace(&ConfirmCompletionReplace, window, cx)
    })
    .expect("completion")
    .await
    .expect("apply");
    cx.assert_editor_state(&initial.replace("oˇ(", "ofˇ("));
    cx.dispatch_action(Undo);
    cx.assert_editor_state(initial);
    if let Some(path) = std::env::var_os("LUMA_JDT_COMPLETION_REPLAY") {
        replay_java_completions(&mut cx, &std::path::PathBuf::from(path)).await;
    }
}

// Optional local captures add full protocol and compiler checks without shipping
// private workspaces or requiring an installed JDK on every editor test host.
async fn replay_java_completions(
    cx: &mut crate::test::editor_lsp_test_context::EditorLspTestContext,
    path: &std::path::Path,
) {
    use crate::actions::{ConfirmCompletionReplace, ShowCompletions, Undo};
    #[derive(serde::Deserialize)]
    struct Capture {
        name: String,
        initial: String,
        target: String,
        expected: String,
        response: lsp::CompletionResponse,
        resolved: Vec<CompletionItem>,
    }
    let cases: Vec<Capture> =
        serde_json::from_slice(&std::fs::read(path).expect("completion fixture"))
            .expect("JDT capture");
    let mut top_five = 0;
    let mut first = 0;
    for case in &cases {
        cx.set_state(&case.initial);
        let response = case.response.clone();
        let resolved = case.resolved.clone();
        cx.lsp
            .set_request_handler::<lsp::request::Completion, _, _>(move |_, _| {
                let response = response.clone();
                async move { Ok(Some(response)) }
            });
        cx.lsp
            .set_request_handler::<lsp::request::ResolveCompletionItem, _, _>(move |item, _| {
                let resolution = resolved
                    .iter()
                    .find(|reply| reply.command == item.command)
                    .cloned()
                    .unwrap_or(item);
                async move { Ok(resolution) }
            });
        cx.update_editor(|editor, window, cx| {
            editor
                .buffer()
                .update(cx, |buffer, cx| buffer.finalize_last_transaction(cx));
            editor.show_completions(&ShowCompletions, window, cx);
        });
        cx.run_until_parked();
        let ranked = displayed_java_completions(cx);
        let index = ranked
            .iter()
            .position(|item| item.detail.as_ref() == Some(&case.target))
            .unwrap_or_else(|| panic!("missing JDT signature: {}", case.target));
        first += usize::from(index == 0);
        top_five += usize::from(index < 5);
        println!("JDT {} rank {} {}", case.name, index + 1, case.target);
        cx.dispatch_action(menu::SelectFirst);
        for _ in 0..index {
            cx.dispatch_action(menu::SelectNext);
        }
        cx.update_editor(|editor, window, cx| {
            editor.confirm_completion_replace(&ConfirmCompletionReplace, window, cx)
        })
        .expect("completion")
        .await
        .expect("apply JDT edit");
        cx.run_until_parked();
        assert_eq!(
            cx.buffer_text(),
            case.expected,
            "JDT edit for {}",
            case.name
        );
        cx.dispatch_action(Undo);
        cx.assert_editor_state(&case.initial);
    }
    println!(
        "JDT first {first}, top five {top_five}, insert and undo {}",
        cases.len()
    );
    assert!(!cases.is_empty() && top_five == cases.len());
}
