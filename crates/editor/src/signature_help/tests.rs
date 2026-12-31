use super::*;
use crate::{
    SignatureHelpNext,
    editor_tests::{handle_signature_help_request, init_test, update_test_editor_settings},
    test::editor_lsp_test_context::EditorLspTestContext,
};
use futures::channel::oneshot;
use gpui::TestAppContext;
use settings::DelayMs;

fn init(cx: &mut TestAppContext) {
    init_test(cx, |_| {});
    update_test_editor_settings(cx, &|settings| {
        settings.auto_signature_help = Some(false);
        settings.show_signature_help_after_edits = Some(false);
        settings.hover_popover_delay = Some(DelayMs(0));
    });
}

async fn editor(cx: &mut TestAppContext, text: &str) -> EditorLspTestContext {
    init(cx);
    let mut cx = EditorLspTestContext::new_rust(
        lsp::ServerCapabilities {
            signature_help_provider: Some(lsp::SignatureHelpOptions::default()),
            ..Default::default()
        },
        cx,
    )
    .await;
    cx.set_state(text);
    cx.run_until_parked();
    cx
}

fn overloads() -> lsp::SignatureHelp {
    lsp::SignatureHelp {
        signatures: ["i32", "String"]
            .map(|ty| lsp::SignatureInformation {
                label: format!("fn f(a: {ty}, b: {ty})"),
                documentation: Some(lsp::Documentation::String(format!("docs for {ty}"))),
                parameters: Some(
                    ["a", "b"]
                        .map(|name| lsp::ParameterInformation {
                            label: lsp::ParameterLabel::Simple(format!("{name}: {ty}")),
                            documentation: Some(lsp::Documentation::String(format!("{ty} {name}"))),
                        })
                        .to_vec(),
                ),
                active_parameter: None,
            })
            .to_vec(),
        active_signature: Some(0),
        active_parameter: Some(0),
    }
}

fn request(cx: &mut EditorLspTestContext) {
    cx.update_editor(|editor, window, cx| {
        editor.show_signature_help(&ShowSignatureHelp, window, cx);
    });
}

async fn show(cx: &mut EditorLspTestContext, response: lsp::SignatureHelp) {
    let received = handle_signature_help_request(cx, response);
    request(cx);
    received.await;
    cx.run_until_parked();
    assert!(cx.editor(|editor, _, _| editor.signature_help_state.is_shown()));
}

async fn defer_response(cx: &mut EditorLspTestContext) -> oneshot::Sender<lsp::SignatureHelp> {
    let (started, received) = oneshot::channel();
    let (release, response) = oneshot::channel();
    let mut pending = Some((started, response));
    cx.set_request_handler::<lsp::request::SignatureHelpRequest, _, _>(move |_, _, _| {
        let pending = pending.take();
        async move {
            let Some((started, response)) = pending else {
                return Ok(None);
            };
            started.send(()).expect("waiting for the first request");
            Ok(Some(response.await?))
        }
    });
    request(cx);
    received.await.expect("request started");
    release
}

#[gpui::test]
async fn user_chosen_overload_tracks_reordering_and_fresh_parameter_docs(cx: &mut TestAppContext) {
    let mut cx = editor(cx, "fn main() { f(ˇ1, 2); }").await;
    show(&mut cx, overloads()).await;
    cx.update_editor(|editor, window, cx| {
        editor.signature_help_next(&SignatureHelpNext, window, cx);
    });

    let mut refreshed = overloads();
    refreshed.signatures.reverse();
    refreshed.active_signature = Some(1);
    refreshed.signatures[0].active_parameter = Some(1);
    let received = handle_signature_help_request(&mut cx, refreshed);
    cx.set_selections_state("fn main() { f(1, ˇ2); }");
    received.await;
    cx.run_until_parked();
    cx.editor(|editor, _, cx| {
        let popover = editor.signature_help_state.popover().expect("refreshed");
        let selected = &popover.signatures[popover.current_signature];
        assert_eq!(selected.label, "fn f(a: String, b: String)");
        assert_eq!(selected.active_parameter, Some(1));
        assert_eq!(
            selected
                .documentation
                .as_ref()
                .expect("method")
                .read(cx)
                .source()
                .as_str(),
            "docs for String"
        );
        assert_eq!(
            selected
                .parameter_documentation
                .as_ref()
                .expect("argument")
                .read(cx)
                .source()
                .as_str(),
            "String b"
        );
    });

    let mut ambiguous = overloads();
    ambiguous.signatures.push(ambiguous.signatures[1].clone());
    show(&mut cx, ambiguous).await;
    cx.editor(|editor, _, _| {
        let popover = editor.signature_help_state.popover().expect("updated");
        assert_eq!(popover.current_signature, 0);
        assert_eq!(popover.signatures[0].label, "fn f(a: i32, b: i32)");
    });
}

#[gpui::test]
async fn unselected_overloads_follow_server_and_empty_response_closes(cx: &mut TestAppContext) {
    let mut cx = editor(cx, "fn main() { f(ˇ1, 2); }").await;
    let mut response = overloads();
    response.active_signature = Some(u32::MAX);
    show(&mut cx, response.clone()).await;
    cx.editor(|editor, _, _| {
        assert_eq!(
            editor
                .signature_help_state
                .popover()
                .expect("fallback")
                .current_signature,
            0
        );
    });
    response.active_signature = Some(1);
    show(&mut cx, response.clone()).await;
    cx.editor(|editor, _, _| {
        assert_eq!(
            editor
                .signature_help_state
                .popover()
                .expect("updated")
                .current_signature,
            1
        );
    });
    response.signatures.clear();
    let received = handle_signature_help_request(&mut cx, response);
    request(&mut cx);
    received.await;
    cx.run_until_parked();
    assert!(!cx.editor(|editor, _, _| editor.signature_help_state.is_shown()));
}

#[gpui::test]
async fn nested_call_does_not_reuse_parent_selection_or_pending_help(cx: &mut TestAppContext) {
    let mut cx = editor(cx, "fn main() { f(ˇf(1, 2), 3); }").await;
    show(&mut cx, overloads()).await;
    cx.update_editor(|editor, window, cx| {
        editor.signature_help_next(&SignatureHelpNext, window, cx);
    });
    let received = handle_signature_help_request(&mut cx, overloads());
    cx.set_selections_state("fn main() { f(f(ˇ1, 2), 3); }");
    assert!(!cx.editor(|editor, _, _| editor.signature_help_state.is_shown()));
    received.await;
    cx.run_until_parked();
    cx.editor(|editor, _, _| {
        assert_eq!(
            editor
                .signature_help_state
                .popover()
                .expect("child")
                .current_signature,
            0
        );
    });
    cx.set_selections_state("fn main() { f(f(1, 2), 3); }ˇ");
    cx.run_until_parked();
    assert!(!cx.editor(|editor, _, _| editor.signature_help_state.is_shown()));
}

#[gpui::test]
async fn long_label_reveals_active_argument_and_switching_resets_scroll(cx: &mut TestAppContext) {
    let mut cx = editor(cx, "fn main() { f(1, ˇ2); }").await;
    let mut response = overloads();
    response.signatures[0].label = format!("fn f(a: i32,{}b: i32)", "\n".repeat(30));
    response.signatures[0].active_parameter = Some(1);
    show(&mut cx, response).await;
    let draw = |cx: &mut EditorLspTestContext| {
        cx.update(|window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
        });
        cx.editor(|editor, _, _| {
            editor
                .signature_help_state
                .popover()
                .expect("popover")
                .scroll_handle
                .clone()
        })
    };
    let handle = draw(&mut cx);
    assert!(handle.max_offset().y > Pixels::ZERO);
    assert!(handle.offset().y < Pixels::ZERO);
    cx.update_editor(|editor, window, cx| {
        editor.signature_help_next(&SignatureHelpNext, window, cx);
    });
    assert_eq!(draw(&mut cx).offset().y, Pixels::ZERO);
}

#[gpui::test]
async fn escape_before_response_and_manual_reopen(cx: &mut TestAppContext) {
    let mut cx = editor(cx, "f(ˇ)").await;
    let release = defer_response(&mut cx).await;
    cx.update_editor(|editor, window, cx| editor.cancel(&crate::Cancel, window, cx));
    release.send(overloads()).expect("release late result");
    cx.run_until_parked();
    assert!(!cx.editor(|editor, _, _| editor.signature_help_state.is_shown()));
    show(&mut cx, overloads()).await;
}

#[gpui::test]
async fn ignore_late_result_after_cursor_leaves_call(cx: &mut TestAppContext) {
    let mut cx = editor(cx, "f(ˇ)").await;
    let release = defer_response(&mut cx).await;
    cx.set_selections_state("f()ˇ");
    release.send(overloads()).expect("release late result");
    cx.run_until_parked();
    assert!(!cx.editor(|editor, _, _| editor.signature_help_state.is_shown()));
}

#[gpui::test]
async fn late_outer_response_cannot_overwrite_inner_call(cx: &mut TestAppContext) {
    let mut cx = editor(cx, "fn main() { f(ˇf(1, 2), 3); }").await;
    let release = defer_response(&mut cx).await;
    cx.set_selections_state("fn main() { f(f(ˇ1, 2), 3); }");
    let mut inner = overloads();
    inner.active_signature = Some(1);
    let received = handle_signature_help_request(&mut cx, inner);
    request(&mut cx);
    release.send(overloads()).expect("release outer result");
    received.await;
    cx.run_until_parked();
    cx.editor(|editor, _, _| {
        assert_eq!(
            editor
                .signature_help_state
                .popover()
                .expect("inner call")
                .current_signature,
            1
        );
    });
}

#[gpui::test]
async fn ignore_late_result_after_edit_with_unchanged_cursor(cx: &mut TestAppContext) {
    let mut cx = editor(cx, "f(ˇ1)").await;
    let release = defer_response(&mut cx).await;
    cx.update_multibuffer(|buffer, cx| {
        buffer.edit(
            [(MultiBufferOffset(3)..MultiBufferOffset(3), ", 2")],
            None,
            cx,
        );
    });
    cx.assert_editor_state("f(ˇ1, 2)");
    release.send(overloads()).expect("release late result");
    cx.run_until_parked();
    assert!(!cx.editor(|editor, _, _| editor.signature_help_state.is_shown()));
}

#[gpui::test]
async fn switching_documents_invalidates_pending_help_even_after_return(cx: &mut TestAppContext) {
    let mut cx = editor(cx, "f(ˇ)").await;
    let release = defer_response(&mut cx).await;
    let original = cx.editor.clone();
    cx.update_workspace(Editor::new_in_workspace)
        .await
        .expect("second editor");
    cx.run_until_parked();
    assert!(!cx.editor(|editor, window, _| editor.is_focused(window)));
    cx.update_workspace(|workspace, window, cx| {
        assert!(workspace.activate_item(&original, true, true, window, cx));
    });
    cx.run_until_parked();
    assert!(cx.editor(|editor, window, _| editor.is_focused(window)));
    if release.is_canceled() {
        assert!(cx.editor(|editor, _, _| editor.signature_help_state.task().is_none()));
    } else {
        release.send(overloads()).expect("release late result");
    }
    cx.run_until_parked();
    assert!(!cx.editor(|editor, _, _| editor.signature_help_state.is_shown()));
}

async fn java_editor(cx: &mut TestAppContext) -> EditorLspTestContext {
    use language::FakeLspAdapter;
    init(cx);
    EditorLspTestContext::new_with_adapter(
        crate::test::editor_lsp_test_context::java_test_language(true),
        FakeLspAdapter {
            name: "jdtls",
            capabilities: lsp::ServerCapabilities {
                signature_help_provider: Some(lsp::SignatureHelpOptions::default()),
                ..Default::default()
            },
            ..Default::default()
        },
        cx,
    )
    .await
}

fn list_of(active_signature: u32, active_parameter: u32) -> lsp::SignatureHelp {
    let signatures = [
        "",
        "E... elements",
        "E e1",
        "E e1, E e2",
        "E e1, E e2, E e3",
    ]
    .map(|parameters| lsp::SignatureInformation {
        label: format!("of({parameters}) : List<E>"),
        parameters: Some(
            parameters
                .split(", ")
                .filter(|text| !text.is_empty())
                .map(|text| lsp::ParameterInformation {
                    label: lsp::ParameterLabel::Simple(text.into()),
                    documentation: None,
                })
                .collect(),
        ),
        active_parameter: None,
        documentation: None,
    });
    lsp::SignatureHelp {
        signatures: signatures.to_vec(),
        active_signature: Some(active_signature),
        active_parameter: Some(active_parameter),
    }
}

#[gpui::test]
async fn java_signature_help_uses_completed_argument_nodes_for_jdt_comments(
    cx: &mut TestAppContext,
) {
    let mut cx = java_editor(cx).await;
    let has_grammar = std::env::var_os("LUMA_JAVA_TEST_GRAMMAR").is_some();
    let mut ambiguous = list_of(4, 2);
    ambiguous.signatures.push(ambiguous.signatures[3].clone());
    let mut explicit = list_of(4, 2);
    explicit.signatures[4].active_parameter = Some(1);
    let mut conflicting = list_of(4, 2);
    conflicting.signatures[1] = lsp::SignatureInformation {
        label: "of(String... elements) : List<String>".into(),
        parameters: Some(vec![lsp::ParameterInformation {
            label: lsp::ParameterLabel::Simple("String... elements".into()),
            documentation: None,
        }]),
        active_parameter: None,
        documentation: None,
    };
    let mut failures = Vec::new();
    for (call, response, expected) in [
        (
            r#"List.of("a,b", /* selected, */ "second"ˇ)"#,
            list_of(4, 2),
            (3, Some(1)),
        ),
        ("List.of(/*😀*/ˇ)", list_of(1, 0), (0, None)),
        (
            "List.of(Map.<K, V>of(1, 2), /* , */ List.of(3, 4)ˇ)",
            list_of(4, 2),
            (3, Some(1)),
        ),
        ("List.of(1, /* , */ 2ˇ)", ambiguous, (4, Some(2))),
        ("List.of(1, /* , */ 2ˇ)", explicit, (4, Some(1))),
        ("List.of(1, /* , */ 2ˇ)", conflicting, (4, Some(2))),
        ("List.of(namesˇ)", list_of(1, 0), (1, Some(0))),
        ("List.of(1, /* , */ ˇ)", list_of(4, 2), (4, Some(2))),
        ("Other.f(1, /* , */ 2ˇ)", list_of(4, 2), (4, Some(2))),
    ] {
        cx.update_editor(|editor, _, cx| {
            editor.hide_signature_help(cx, SignatureHelpHiddenBy::AutoClose);
        });
        cx.set_state(&format!("class C {{ Object get() {{ return {call}; }} }}"));
        cx.run_until_parked();
        let expected = if has_grammar {
            expected
        } else {
            let index = response.active_signature.expect("signature") as usize;
            let active = response.signatures[index]
                .active_parameter
                .or(response.active_parameter);
            (index, active.map(|index| index as usize))
        };
        show(&mut cx, response).await;
        let actual = cx.editor(|editor, _, _| {
            let popover = editor.signature_help_state.popover().expect("Java help");
            let current = popover.current_signature;
            (current, popover.signatures[current].active_parameter)
        });
        if actual != expected {
            failures.push(format!("{call}: expected {expected:?}, got {actual:?}"));
        }
    }
    if let Some(path) = std::env::var_os("LUMA_JAVA_SIGNATURE_CAPTURE") {
        assert!(has_grammar, "JDT replay needs the Java grammar");
        replay_jdt_signatures(&mut cx, std::path::Path::new(&path)).await;
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

async fn replay_jdt_signatures(cx: &mut EditorLspTestContext, path: &std::path::Path) {
    #[derive(serde::Deserialize)]
    struct Capture {
        records: Vec<Case>,
    }
    #[derive(serde::Deserialize)]
    struct Case {
        name: String,
        text: String,
        target: String,
        signature: Option<Request>,
        edited: Option<Box<Case>>,
    }
    #[derive(serde::Deserialize)]
    struct Request {
        params: lsp::SignatureHelpParams,
        result: lsp::SignatureHelp,
    }
    let capture: Capture = serde_json::from_slice(&std::fs::read(path).expect("JDT capture"))
        .expect("JDT signature responses");
    let mut replayed = 0;
    let mut corrected = 0;
    for mut case in capture.records {
        if case.signature.is_none() {
            assert!(case.edited.is_none(), "only type imports have no signature");
            continue;
        }
        let edited = *case.edited.take().expect("edited call");
        for case in [case, edited] {
            let request = case.signature.expect("signature");
            let position =
                language::point_from_lsp(request.params.text_document_position_params.position).0;
            let text = text::Rope::from(&case.text);
            let offset = text.point_utf16_to_offset(position);
            assert_eq!(
                text.offset_to_point_utf16(offset),
                position,
                "{}",
                case.name
            );
            let mut marked = case.text;
            marked.insert(offset, 'ˇ');
            cx.update_editor(|editor, _, cx| {
                editor.hide_signature_help(cx, SignatureHelpHiddenBy::AutoClose);
            });
            cx.set_state(&marked);
            cx.run_until_parked();
            let suggested = request.result.active_signature.unwrap_or(0) as usize;
            let response = request.result;
            show(cx, response.clone()).await;
            cx.editor(|editor, _, _| {
                let popover = editor.signature_help_state.popover().expect("JDT help");
                let selected = &popover.signatures[popover.current_signature];
                // JDT completions use synthetic parameter names for these two JDK methods.
                let expected = case
                    .target
                    .split_once('.')
                    .expect("owner")
                    .1
                    .replace("int arg0)", "int index)")
                    .replace("Object arg0)", "Object o)");
                assert_eq!(selected.label.as_str(), expected, "{}", case.name);
                let parameters = response.signatures[popover.current_signature]
                    .parameters
                    .as_ref()
                    .expect("parameters");
                assert_eq!(
                    selected.active_parameter,
                    parameters.len().checked_sub(1),
                    "{}",
                    case.name
                );
                let highlighted = selected
                    .highlights
                    .iter()
                    .filter(|(_, style)| style.font_weight == Some(gpui::FontWeight::EXTRA_BOLD))
                    .map(|(range, _)| selected.label.get(range.clone()).expect("UTF-8 range"))
                    .collect::<String>();
                let expected_parameter = match parameters.last().map(|parameter| &parameter.label) {
                    Some(lsp::ParameterLabel::Simple(label)) => label.as_str(),
                    Some(lsp::ParameterLabel::LabelOffsets(_)) => panic!("unexpected JDT offsets"),
                    None => "",
                };
                assert_eq!(highlighted, expected_parameter, "{}", case.name);
                corrected += usize::from(suggested != popover.current_signature);
            });
            replayed += 1;
        }
    }
    println!("JDT signatureHelp replayed {replayed}, corrected {corrected}");
    assert_eq!(replayed, 84);
}
