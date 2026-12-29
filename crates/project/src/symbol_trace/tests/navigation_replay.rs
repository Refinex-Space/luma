use super::*;
use crate::navigation::{NavigationKind, NavigationQuery, NavigationScope};
use language::point_from_lsp;
use std::time::Instant;

fn coordinates(location: &Location, cx: &App) -> (String, lsp::Range) {
    let buffer = location.buffer.read(cx);
    let path = buffer.file().expect("file").path().as_unix_str();
    let range = lsp::Range::new(
        point_to_lsp(location.range.start.to_point_utf16(buffer)),
        point_to_lsp(location.range.end.to_point_utf16(buffer)),
    );
    (uri(path), range)
}

fn read(name: &str) -> Value {
    let path = std::env::var_os(name).expect("verified offline capture");
    let text = std::fs::read_to_string(path).expect("capture");
    let root = format!("{}/", uri("").trim_end_matches('/'));
    serde_json::from_str(&text.replace("file://<workspace>/", &root)).expect("JSON")
}

#[gpui::test]
#[ignore = "requires a matched local source snapshot and rust-analyzer or vtsls navigation capture"]
async fn benchmark_navigation_routes(cx: &mut TestAppContext) {
    let report = read("LUMA_NAVIGATION_CAPTURE");
    let capture = read("LUMA_NAVIGATION_SOURCES");
    for key in ["revision", "caller", "callee"] {
        assert_eq!(report[key], capture[key], "{key}");
    }
    assert_eq!(report["call"], capture["reference"]);
    assert_eq!(report["definition"], capture["declaration"]);
    assert_eq!(report["sourceUnchanged"], true);
    assert_eq!(report["exit"], 0);
    let caller = capture["caller"].as_str().expect("caller");
    let callee = capture["callee"].as_str().expect("callee");
    let files = capture["files"]
        .as_object()
        .expect("files")
        .iter()
        .map(|(path, content)| {
            assert!(util::rel_path::RelPath::from_unix_str(path).is_ok());
            (path.as_str(), content.as_str().expect("source"))
        })
        .collect::<Vec<_>>();
    let fixture = Fixture::configured(
        report["kind"] == "npm",
        true,
        &files,
        caller,
        true,
        capture.get("cargo").map(RustLaunch::new),
        cx,
    )
    .await;
    let project = &fixture.project;
    let source = &fixture.source;
    let server = &fixture.server;
    check_replay_corpus(project, cx);
    let reference: lsp::Range = serde_json::from_value(report["call"].clone()).expect("call");
    let declaration: lsp::Range =
        serde_json::from_value(report["definition"].clone()).expect("declaration");
    let definitions = report["definitions"].clone();
    let caller_uri = uri(caller);
    server.set_request_handler::<RawDefinition, _, _>(move |query, _| {
        assert_eq!(query["textDocument"]["uri"], caller_uri);
        assert_eq!(query["position"], json!(reference.start));
        let definitions = definitions.clone();
        async move { Ok(definitions) }
    });
    let references: Vec<lsp::Location> =
        serde_json::from_value(report["references"].clone()).expect("references");
    let expected = references.clone();
    let callee_uri = uri(callee);
    server.set_request_handler::<request::References, _, _>(move |query, _| {
        assert_eq!(
            query.text_document_position.text_document.uri.as_str(),
            callee_uri
        );
        assert_eq!(query.text_document_position.position, declaration.start);
        assert!(query.context.include_declaration);
        let references = references.clone();
        async move { Ok(Some(references)) }
    });
    let start = Instant::now();
    let origin = cx.read(|cx| NavigationQuery::capture(project, source, cx).expect("source query"));
    let definitions = cx
        .update(|cx| {
            origin.request(
                NavigationKind::Definition,
                source
                    .read(cx)
                    .anchor_after(point_from_lsp(reference.start).0),
                cx,
            )
        })
        .await
        .expect("definition query");
    assert_eq!(definitions.omitted, 0);
    let [definition] = definitions.links.as_slice() else {
        panic!("expected a unique definition")
    };
    let target = &definition.target;
    let proof = cx.read(|cx| {
        assert_eq!(coordinates(target, cx), (uri(callee), declaration));
        let results = origin
            .resolve([target.clone()], cx)
            .expect("source still current");
        assert_eq!(results.omitted(), 0);
        assert!(results.in_scope(target, NavigationScope::Worktree, cx));
        assert!(!results.in_scope(target, NavigationScope::File, cx));
        results
    });
    let definition_us = start.elapsed().as_micros();
    let (buffer, _registration) = project
        .update(cx, |owner, cx| {
            owner.open_local_buffer_with_lsp(Path::new(path!("/trace")).join(callee), cx)
        })
        .await
        .expect("target document");
    assert_eq!(target.buffer, buffer);
    cx.run_until_parked();

    let start = Instant::now();
    let reverse =
        cx.read(|cx| NavigationQuery::capture(project, &buffer, cx).expect("target query"));
    let references = cx
        .update(|cx| {
            reverse.request(
                NavigationKind::References,
                buffer
                    .read(cx)
                    .anchor_after(point_from_lsp(declaration.start).0),
                cx,
            )
        })
        .await
        .expect("reference query");
    assert_eq!(references.omitted, 0);
    let uses = references.links.into_iter().map(|link| link.target);
    let usages =
        cx.read(|cx| {
            let results = reverse.resolve(uses, cx).expect("references current");
            let matches = results.checked(cx).expect("valid usages");
            assert_eq!(results.omitted(), 0);
            assert_eq!(matches.len(), expected.len());
            for item in &expected {
                assert!(
                    matches.iter().any(|found| coordinates(found, cx)
                        == (item.uri.as_str().to_owned(), item.range))
                );
            }
            assert!(
                matches
                    .iter()
                    .any(|found| coordinates(found, cx) == (uri(caller), reference))
            );
            results
        });
    let references_us = start.elapsed().as_micros();

    let start = Instant::now();
    let mut retained = Vec::new();
    for (key, document, query, direction) in [
        ("from", source, &origin, "to"),
        ("to", &buffer, &reverse, "from"),
    ] {
        let position: lsp::Position =
            serde_json::from_value(report[key]["query"]["position"].clone())
                .expect("prepare position");
        let roots: Vec<lsp::CallHierarchyItem> =
            serde_json::from_value(report[key]["entries"].clone()).expect("roots");
        let [root] = roots.as_slice() else {
            panic!("expected a single root")
        };
        let item = root.clone();
        server.set_request_handler::<request::CallHierarchyPrepare, _, _>(move |params, _| {
            assert_eq!(params.text_document_position_params.position, position);
            assert_eq!(
                params.text_document_position_params.text_document.uri,
                item.uri
            );
            let item = item.clone();
            async move { Ok(Some(vec![item])) }
        });
        let prepared = project
            .update(cx, |owner, cx| {
                owner.prepare_call_hierarchy(document, point_from_lsp(position).0, cx)
            })
            .await
            .expect("prepare")
            .expect("prepared roots");
        let [prepared] = prepared.as_slice() else {
            panic!("missing root")
        };
        let edges = report[key]["edges"].clone();
        let route = root.clone();
        let calls = if key == "from" {
            server.set_request_handler::<request::CallHierarchyOutgoingCalls, _, _>(
                move |params, _| {
                    assert_eq!(params.item.uri, route.uri);
                    assert_eq!(params.item.selection_range, route.selection_range);
                    assert_eq!(params.item.data, route.data);
                    let edges = edges.clone();
                    async move { Ok(Some(serde_json::from_value(edges)?)) }
                },
            );
            project
                .update(cx, |owner, cx| owner.outgoing_calls(prepared.clone(), cx))
                .await
                .expect("outgoing")
                .expect("results")
                .into_iter()
                .map(|call| (call.to, call.from_ranges))
                .collect::<Vec<_>>()
        } else {
            server.set_request_handler::<request::CallHierarchyIncomingCalls, _, _>(
                move |params, _| {
                    assert_eq!(params.item.uri, route.uri);
                    assert_eq!(params.item.selection_range, route.selection_range);
                    assert_eq!(params.item.data, route.data);
                    let edges = edges.clone();
                    async move { Ok(Some(serde_json::from_value(edges)?)) }
                },
            );
            project
                .update(cx, |owner, cx| owner.incoming_calls(prepared.clone(), cx))
                .await
                .expect("incoming")
                .expect("results")
                .into_iter()
                .map(|call| (call.from, call.from_ranges))
                .collect::<Vec<_>>()
        };
        let raw = report[key]["edges"].as_array().expect("captured edges");
        assert_eq!(calls.len(), raw.len());
        assert!(!calls.is_empty());
        let mut verified = Vec::new();
        cx.read(|cx| {
            for (item, sites) in &calls {
                let location = Location {
                    buffer: item.buffer.clone(),
                    range: item.selection_range.clone(),
                };
                let (target_uri, range) = coordinates(&location, cx);
                let edge = raw
                    .iter()
                    .find(|edge| {
                        let symbol = &edge[direction];
                        symbol["uri"] == target_uri
                            && symbol["name"] == item.name
                            && symbol["selectionRange"] == json!(range)
                    })
                    .expect("exact declaration in the recorded file");
                let ranges: Vec<lsp::Range> =
                    serde_json::from_value(edge["fromRanges"].clone()).expect("sites");
                assert_eq!(sites.len(), ranges.len());
                for site in sites {
                    let (file, range) = coordinates(site, cx);
                    assert_eq!(
                        file,
                        if key == "from" {
                            uri(caller)
                        } else {
                            target_uri.clone()
                        }
                    );
                    assert!(ranges.contains(&range));
                }
                verified.push(location);
                verified.extend(sites.iter().cloned());
            }
            let results = query.resolve(verified, cx).expect("calls");
            assert_eq!(results.omitted(), 0);
            let visible = results.checked(cx).expect("current");
            assert!(!visible.is_empty());
            retained.push(results.select(visible.iter().cloned(), cx).expect("pinned"));
        });
    }
    let hierarchy_us = start.elapsed().as_micros();
    cx.read(|cx| {
        assert!(retained.iter().all(|results|results.current(cx)));
        eprintln!("NAVIGATION language={} references={} outgoing={} incoming={} definition_us={definition_us} references_us={references_us} hierarchy_us={hierarchy_us}",report["kind"],expected.len(),report["from"]["edges"].as_array().expect("outgoing").len(),report["to"]["edges"].as_array().expect("incoming").len());
    });
    source.update(cx, |buffer, cx| {
        buffer.edit([(0..0, "// edit\n")], None, cx)
    });
    cx.run_until_parked();
    cx.read(|cx| {
        assert!(!proof.current(cx));
        assert!(!usages.current(cx));
        assert!(retained.iter().all(|results| !results.current(cx)));
    });
}
