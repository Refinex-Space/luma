use super::method_hierarchy::{Implementations, Members, SuperLinks};
use super::*;
use gpui::{TestAppContext, VisualTestContext};
use language::Point;
use util::{path, rel_path::rel_path};

const REPORT: &str = "ReportFormatter";
const LEAF: &str = "DetailFormatter";
const ABSTRACT: &str = "AbstractFormatter";
const THROUGH: &str = "TextFormatter";
const AUDIT: &str = "Audit";

fn file(name: &str) -> Uri {
    let module = if matches!(name, REPORT | LEAF) {
        "app"
    } else {
        "lib"
    };
    Uri::from_file_path(
        Path::new(path!("/test"))
            .join(module)
            .join(format!("{name}.java")),
    )
    .expect("file")
}

fn range(line: u32, column: u32, length: u32) -> lsp::Range {
    lsp::Range::new(
        lsp::Position::new(line, column),
        lsp::Position::new(line, column + length),
    )
}

fn method(name: &str) -> Value {
    let (kind, range) = match name {
        AUDIT => (11, range(15, 11, 6)),
        THROUGH => (21, range(7, 22, 13)),
        ABSTRACT => (5, range(22, 22, 6)),
        REPORT | LEAF => (5, range(22, 18, 6)),
        _ => panic!("Unexpected sample type"),
    };
    json!({
        "name":name,"uri":file(name),"kind":kind,"detail":"sample",
        "selectionRange":range,"range":range,"tags":[],
        "data":{"method_name":"format","method":"signature-1","element":name}
    })
}

fn link(name: &str) -> Value {
    json!({"uri":file(name),"range":method(name)["selectionRange"],"kind":"method"})
}

fn source_symbols() -> Vec<Value> {
    vec![json!({
        "kind":5,"name":REPORT, "range":{"start":{"line":2,"character":0},"end":{"line":55,"character":1}},
        "selectionRange":range(7,13,15),
        "children":[{"kind":6,"name":"format(String)","selectionRange":range(22,18,6),
            "range":{"start":{"line":15,"character":4},"end":{"line":24,"character":5}}},
            {"kind":6,"name":"format(int)","selectionRange":range(33,18,6),
             "range":{"start":{"line":26,"character":4},"end":{"line":35,"character":5}}}]
    })]
}

async fn fixture(
    cx: &mut TestAppContext,
) -> (
    Entity<Workspace>,
    Entity<Editor>,
    lsp::FakeLanguageServer,
    &mut VisualTestContext,
) {
    let (workspace, _, server, cx) = super::tests::setup("jdtls", cx).await;
    let tree = workspace.read_with(cx, |owner, cx| {
        owner
            .project()
            .read(cx)
            .visible_worktrees(cx)
            .next()
            .expect("root")
            .read(cx)
            .id()
    });
    let editor = workspace
        .update_in(cx, |owner, window, cx| {
            owner.open_path(
                (tree, rel_path("app/ReportFormatter.java")),
                None,
                true,
                window,
                cx,
            )
        })
        .await
        .expect("open report")
        .downcast::<Editor>()
        .expect("editor");
    editor.update_in(cx, |editor, window, cx| {
        let body = Point::new(23, 17);
        editor.change_selections(SelectionEffects::no_scroll(), window, cx, |selections| {
            selections.select_ranges([body..body])
        });
    });
    cx.executor().run_until_parked();
    server.set_request_handler::<Members, _, _>(|params, _| async move {
        if params["textDocument"]["uri"] == json!(file(REPORT)) {
            return Ok(Some(source_symbols()));
        }
        let Some(name) = [ABSTRACT, AUDIT, LEAF]
            .into_iter()
            .find(|name| params["textDocument"]["uri"] == json!(file(name)))
        else {
            return Ok(None);
        };
        let mut declaration = method(name);
        declaration["kind"] = json!(6);
        declaration["name"] = json!(if name == ABSTRACT {
            "format(T)"
        } else {
            "format(String)"
        });
        Ok(Some(vec![declaration]))
    });
    server.set_request_handler::<Prepare, _, _>(|params, _| async move {
        let found = [REPORT, LEAF, ABSTRACT, AUDIT]
            .into_iter()
            .map(method)
            .find(|item| {
                item["uri"] == params["textDocument"]["uri"]
                    && item["selectionRange"]["start"] == params["position"]
            });
        Ok(Some(found.into_iter().collect()))
    });
    server.set_request_handler::<SuperLinks, _, _>(|params, _| async move {
        assert_eq!(params["type"], "superImplementation");
        let uri = &params["position"]["textDocument"]["uri"];
        let items = if uri == &json!(file(REPORT)) {
            assert_eq!(
                params["position"]["position"],
                json!(lsp::Position::new(22, 18))
            );
            vec![link(ABSTRACT)]
        } else if uri == &json!(file(LEAF)) {
            vec![link(REPORT)]
        } else {
            vec![]
        };
        Ok(Some(items))
    });
    server.set_request_handler::<Supertypes, _, _>(|params, _| async move {
        let raw = &params["item"];
        let items = if raw == &method(REPORT) {
            vec![method(AUDIT), method(THROUGH)]
        } else if raw == &method(THROUGH) {
            let mut unresolved = method(ABSTRACT);
            unresolved["kind"] = json!(21);
            unresolved["selectionRange"] = json!(range(8, 22, 17));
            unresolved["range"] = unresolved["selectionRange"].clone();
            vec![unresolved]
        } else if raw == &method(LEAF) {
            vec![method(REPORT)]
        } else {
            vec![]
        };
        Ok(Some(items))
    });
    server.set_request_handler::<Subtypes, _, _>(|params, _| async move {
        let items = match params["item"]["name"].as_str() {
            Some(REPORT) => vec![method(LEAF)],
            Some(ABSTRACT) => vec![method(THROUGH)],
            _ => Vec::new(),
        };
        Ok(Some(items))
    });
    server.set_request_handler::<Implementations, _, _>(|params, _| async move {
        let items = if params["textDocument"]["uri"] == json!(file(ABSTRACT)) {
            vec![link(LEAF), link(REPORT)]
        } else {
            vec![link(LEAF)]
        };
        Ok(Some(items))
    });
    (workspace, editor, server, cx)
}

fn picker(
    workspace: &Entity<Workspace>,
    cx: &mut VisualTestContext,
) -> Entity<Picker<TypeHierarchyDelegate>> {
    cx.executor().run_until_parked();
    workspace.read_with(cx, |owner, cx| {
        owner
            .active_modal::<TypeHierarchyView>(cx)
            .expect("Java hierarchy popup")
            .read(cx)
            .picker
            .clone()
    })
}

#[gpui::test]
async fn go_to_super_uses_the_enclosing_declaration_and_keeps_independent_contracts(
    cx: &mut TestAppContext,
) {
    let (workspace, _, _server, cx) = fixture(cx).await;
    cx.dispatch_action(GoToSuper);
    let popup = picker(&workspace, cx);
    popup.read_with(cx, |picker, _| {
        let results = &picker.delegate;
        assert_eq!(results.state, State::Ready);
        assert!(!results.partial);
        assert_eq!(
            results
                .items
                .iter()
                .map(TypeItem::title)
                .collect::<Vec<_>>(),
            ["Audit.format", "AbstractFormatter.format"]
        );
    });
    cx.simulate_input("abstract");
    cx.executor().run_until_parked();
    cx.dispatch_action(menu::Confirm);
    cx.executor().run_until_parked();
    workspace.read_with(cx, |owner, cx| {
        assert!(owner.active_modal::<TypeHierarchyView>(cx).is_none());
        let editor = owner.active_item_as::<Editor>(cx).expect("target");
        let editor = editor.read(cx);
        let buffer = editor.buffer().read(cx).as_singleton().expect("source");
        assert_eq!(
            buffer.read(cx).file().expect("file").file_name(cx),
            "AbstractFormatter.java"
        );
        let selection = editor.selections.newest_anchor();
        let source = editor.buffer().read(cx);
        let (_, start) = source
            .text_anchor_for_position(selection.start, cx)
            .expect("start");
        let (_, end) = source
            .text_anchor_for_position(selection.end, cx)
            .expect("end");
        assert_eq!(
            buffer
                .read(cx)
                .text_for_range(start..end)
                .collect::<String>(),
            "format"
        );
    });
}

#[gpui::test]
async fn method_hierarchy_verifies_transitive_implementations_in_reverse(cx: &mut TestAppContext) {
    let (workspace, _, _server, cx) = fixture(cx).await;
    cx.dispatch_action(ShowMethodHierarchy);
    let popup = picker(&workspace, cx);
    popup.read_with(cx, |picker, _| {
        let results = &picker.delegate;
        assert_eq!(results.above, 2);
        assert_eq!(results.items.len(), 3);
        assert_eq!(results.separators_after_indices(), [1]);
    });
    cx.simulate_input("AbstractFormatter");
    cx.executor().run_until_parked();
    cx.dispatch_action(menu::SelectChild);
    cx.executor().run_until_parked();
    cx.dispatch_action(ShowSubtypes);
    cx.executor().run_until_parked();
    popup.read_with(cx, |picker, _| {
        let results = &picker.delegate;
        assert_eq!(results.state, State::Ready);
        assert_eq!(
            results
                .items
                .iter()
                .map(TypeItem::title)
                .collect::<Vec<_>>(),
            ["ReportFormatter.format"]
        );
    });
    cx.dispatch_action(menu::SelectParent);
    cx.executor().run_until_parked();
    popup.read_with(cx, |picker, _| {
        assert_eq!(picker.delegate.direction, Direction::Both);
        assert_eq!(picker.delegate.selected, 1);
    });
}

#[gpui::test]
async fn go_to_super_rejects_an_incomplete_result_instead_of_opening_the_only_visible_hit(
    cx: &mut TestAppContext,
) {
    let (workspace, editor, server, cx) = fixture(cx).await;
    server.set_request_handler::<SuperLinks, _, _>(|_, _| async {
        Ok(Some(vec![
            json!({"uri":"file://host/share/Outside.java","kind":"method","range":range(12,2,6)}),
        ]))
    });
    cx.dispatch_action(GoToSuper);
    let popup = picker(&workspace, cx);
    popup.read_with(cx, |picker, _| {
        assert!(picker.delegate.partial);
        assert_eq!(picker.delegate.match_count(), 1);
    });
    cx.dispatch_action(menu::Cancel);
    cx.executor().run_until_parked();
    workspace.read_with(cx, |owner, cx| {
        assert_eq!(owner.active_item_as::<Editor>(cx), Some(editor));
    });
}

#[gpui::test]
async fn method_hierarchy_applies_one_budget_across_inherited_and_verified_branches(
    cx: &mut TestAppContext,
) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let (workspace, _, server, cx) = fixture(cx).await;
    let calls = Arc::new(AtomicUsize::new(0));
    server.set_request_handler::<Supertypes, _, _>({
        let calls = calls.clone();
        move |params, _| {
            calls.fetch_add(1, Ordering::SeqCst);
            async move {
                let mut nodes = Vec::new();
                if params["item"] == method(REPORT) {
                    nodes.push(method(AUDIT));
                    for line in 0..96 {
                        let mut inherited = method(THROUGH);
                        inherited["selectionRange"] = json!(range(line, 1, 5));
                        inherited["range"] = inherited["selectionRange"].clone();
                        nodes.push(inherited);
                    }
                }
                Ok(Some(nodes))
            }
        }
    });
    for _ in 0..2 {
        calls.store(0, Ordering::SeqCst);
        cx.dispatch_action(ShowMethodHierarchy);
        let popup = picker(&workspace, cx);
        popup.read_with(cx, |picker, _| {
            assert!(picker.delegate.partial);
            assert_eq!(picker.delegate.match_count(), 1);
            assert_eq!(
                picker
                    .delegate
                    .item(0)
                    .expect("first verified candidate")
                    .title(),
                "Audit.format"
            );
        });
        let sent = calls.load(Ordering::SeqCst);
        assert!(
            (1..=46).contains(&sent),
            "Two requests already fetched the owner and prepared the method, {sent} more were sent"
        );
        cx.dispatch_action(menu::Cancel);
        cx.executor().run_until_parked();
    }
}

#[gpui::test]
async fn method_hierarchy_clears_a_disallowed_parent_and_the_breadcrumb(cx: &mut TestAppContext) {
    let (workspace, _, _server, cx) = fixture(cx).await;
    cx.dispatch_action(ShowMethodHierarchy);
    let popup = picker(&workspace, cx);
    cx.simulate_input("AbstractFormatter");
    cx.executor().run_until_parked();
    cx.dispatch_action(menu::SelectChild);
    cx.executor().run_until_parked();
    popup.read_with(cx, |picker, _| {
        assert_eq!(picker.delegate.parents.len(), 1);
        assert_eq!(
            picker
                .delegate
                .root
                .as_ref()
                .map(TypeItem::title)
                .as_deref(),
            Some("AbstractFormatter.format")
        );
    });
    cx.update(|_, cx| {
        cx.update_global::<settings::SettingsStore, _>(|settings, cx| {
            settings.update_user_settings(cx, |settings| {
                settings.project.worktree.private_files = Some(
                    serde_json::from_value(json!(["**/AbstractFormatter.java"]))
                        .expect("private file"),
                );
            });
        })
    });
    cx.executor().run_until_parked();
    popup.read_with(cx, |picker, _| {
        let delegate = &picker.delegate;
        assert_eq!(delegate.state, State::Stale);
        assert!(
            delegate.parents.is_empty()
                && delegate.root.is_none()
                && delegate.items.is_empty()
                && delegate.source.is_none()
        );
    });
}

#[gpui::test]
async fn go_to_super_cancels_a_late_response_after_escape(cx: &mut TestAppContext) {
    let (workspace, editor, server, cx) = fixture(cx).await;
    let delay = std::time::Duration::from_secs(1);
    server.set_request_handler::<Members, _, _>(move |_, app| async move {
        app.background_executor().timer(delay).await;
        Ok(Some(source_symbols()))
    });
    cx.dispatch_action(GoToSuper);
    cx.executor().run_until_parked();
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(200));
    cx.dispatch_action(editor::actions::Cancel);
    cx.executor().advance_clock(delay);
    cx.executor().run_until_parked();
    workspace.read_with(cx, |owner, cx| {
        assert!(owner.active_modal::<TypeHierarchyView>(cx).is_none());
        assert_eq!(owner.active_item_as::<Editor>(cx), Some(editor));
    });
}

#[gpui::test]
async fn method_hierarchy_matches_each_signature_in_the_same_document(cx: &mut TestAppContext) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let (workspace, editor, server, cx) = fixture(cx).await;
    let requests = Arc::new(AtomicUsize::new(0));
    server.set_request_handler::<Members, _, _>({
        let requests = requests.clone();
        move |params, _| {
            requests.fetch_add(1, Ordering::SeqCst);
            async move {
                assert_eq!(params["textDocument"]["uri"], json!(file(REPORT)));
                Ok(Some(source_symbols()))
            }
        }
    });
    let mut overload = method(REPORT);
    overload["selectionRange"] = json!(range(33, 18, 6));
    overload["range"] = overload["selectionRange"].clone();
    let mut page = Page {
        root: Some(TypeItem::parse(method(REPORT)).expect("string method")),
        items: vec![TypeItem::parse(overload).expect("integer method")],
        ..Page::default()
    };
    let source = editor.update_in(cx, |editor, _, cx| {
        Source::new(editor, workspace.read(cx).project().clone(), cx).expect("Java query")
    });
    let mut window = cx.update(|window, cx| window.to_async(cx));
    source
        .signatures(&mut page, &mut window)
        .await
        .expect("load signatures");
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    assert_eq!(
        page.root
            .as_ref()
            .and_then(|root| root.signature.as_deref()),
        Some("format(String)")
    );
    assert_eq!(
        page.items
            .first()
            .and_then(|item| item.signature.as_deref()),
        Some("format(int)")
    );
}

#[gpui::test]
async fn method_hierarchy_excludes_private_members_while_loading_the_grammar(
    cx: &mut TestAppContext,
) {
    let (workspace, editor, server, cx) = fixture(cx).await;
    server.set_request_handler::<Members, _, _>(|_, _| async {
        let mut symbols = source_symbols();
        symbols[0]["children"]
            .as_array_mut()
            .expect("members")
            .push(json!({
                "kind":6,"name":"normalize(String)","selectionRange":range(52,19,9),
                "range":{"start":{"line":46,"character":4},"end":{"line":54,"character":5}}
            }));
        Ok(Some(symbols))
    });
    let source = editor.update_in(cx, |editor, _, cx| {
        Source::new(editor, workspace.read(cx).project().clone(), cx).expect("Java query")
    });
    let mut window = cx.update(|window, cx| window.to_async(cx));
    let declaration = source
        .declaration_at(lsp::Position::new(53, 22), &mut window)
        .await
        .expect("service")
        .expect("enclosing method");
    assert_eq!(declaration.kind, declaration::Kind::Ineligible);
}
