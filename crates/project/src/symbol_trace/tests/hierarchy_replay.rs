#![cfg(unix)]

use super::{Fixture, OpenLspBufferHandle, check_replay_corpus, jdt_fixture, start_jdt};
use crate::java_project::source::checked_offset;
use gpui::{App, Entity, TestAppContext};
use language::{
    Buffer, ToPointUtf16 as _, point_to_lsp,
    value_flow::{Direction, IncompleteReason, Kind, Trace},
};
use lsp::request::{self, Request as _};
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::BTreeSet, marker::PhantomData, ops::Range, path::Path, sync::Arc, time::Instant,
};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
struct Site {
    document: usize,
    range: lsp::Range,
}

#[derive(Deserialize)]
struct Call {
    selector: Site,
    argument: Site,
    #[serde(rename = "receiverType")]
    receiver_type: Site,
}

#[derive(Deserialize)]
struct Method {
    selector: Site,
    parameter: Site,
}

#[derive(Deserialize)]
struct Sites {
    calls: Vec<Call>,
    methods: Vec<Method>,
}

#[derive(Deserialize)]
struct Sample {
    files: Vec<String>,
    sites: Sites,
    implementations: Vec<Site>,
}

impl Sample {
    fn check_branches(
        &self,
        direction: Direction,
        expected: &[(&Call, &Method)],
        flow: &Trace,
        docs: &[Entity<Buffer>],
        cx: &App,
    ) {
        let declaration = self
            .sites
            .methods
            .first()
            .expect("interface method")
            .selector;
        // Runtime document numbers depend on which direction opened a file first.
        let site = |document: usize, range: &Range<usize>| {
            let source = docs.get(document).expect("trace document").read(cx);
            let relative = source.file().expect("local file").path().as_unix_str();
            let document = self
                .files
                .iter()
                .position(|file| file == relative)
                .expect("sample file");
            let position = |offset: usize| point_to_lsp(offset.to_point_utf16(source));
            Site {
                document,
                range: lsp::Range::new(position(range.start), position(range.end)),
            }
        };
        let mut matched = BTreeSet::new();
        for step in &flow.steps {
            let Some(edge) = &step.dispatch else {
                assert_eq!(step.document, 0, "unexpected non-dispatch edge {step:?}");
                continue;
            };
            let binding = &edge.definition;
            let reference = site(binding.caller, &binding.reference);
            let implementation = site(edge.implementation, &edge.method);
            assert_eq!(site(binding.callee, &binding.declaration), declaration);
            assert!(step.is_possible() && step.dispatch_owners.is_some());
            assert!(
                step.document == binding.caller || step.document == edge.implementation,
                "type proof entered value flow {step:?}"
            );
            let (index, (call, method)) = expected
                .iter()
                .enumerate()
                .find(|(_, (call, method))| {
                    call.selector == reference && method.selector == implementation
                })
                .unwrap_or_else(|| {
                    panic!("unexpected dispatch {reference:?} -> {implementation:?}")
                });
            let at_endpoint = match direction {
                Direction::Sinks => {
                    if step.kind != Kind::Parameter || step.document != edge.implementation {
                        continue;
                    }
                    assert_eq!(step.owner.as_ref(), Some(&edge.method));
                    assert_eq!(site(step.document, &step.range), method.parameter);
                    true
                }
                Direction::Sources => {
                    step.kind == Kind::Read
                        && step.document == binding.caller
                        && site(step.document, &step.range) == call.argument
                }
            };
            if at_endpoint {
                assert!(matched.insert(index), "duplicate dispatch {edge:?}");
            }
        }
        assert_eq!(matched.len(), expected.len(), "{flow:?}");
    }
}

// JDT references can include the argument list. Replay the unmodified JSON
// so the project has to validate and narrow the range against the syntax tree.
struct Recorded<R>(PhantomData<R>);

impl<R: request::Request> request::Request for Recorded<R> {
    type Params = Value;
    type Result = Value;
    const METHOD: &'static str = R::METHOD;
}

fn replay<R: request::Request + 'static>(
    server: &lsp::FakeLanguageServer,
    queries: &[Value],
    requested: &Arc<Mutex<Vec<usize>>>,
) {
    let replies = queries
        .iter()
        .enumerate()
        .filter(|(_, row)| row["method"] == R::METHOD)
        .map(|(index, row)| {
            let result = row.get("result").expect("recorded JDT response");
            (index, row["params"].clone(), result.clone())
        })
        .collect::<Vec<_>>();
    let requested = requested.clone();
    server.set_request_handler::<Recorded<R>, _, _>(move |params, _| {
        let (index, _, response) = replies
            .iter()
            .find(|(_, recorded, _)| *recorded == params)
            .unwrap_or_else(|| panic!("unrecorded JDT request {} {params}", R::METHOD));
        requested.lock().push(*index);
        let response = response.clone();
        async move { Ok(response) }
    });
}

async fn replay_origin(
    fixture: &Fixture,
    urls: &[String],
    document: usize,
    cx: &mut TestAppContext,
) -> (Entity<Buffer>, Option<OpenLspBufferHandle>) {
    if document == 0 {
        return (fixture.source.clone(), None);
    }
    let uri = urls.get(document).expect("implementation URI");
    let path = url::Url::parse(uri)
        .expect("local URI")
        .to_file_path()
        .expect("file");
    let (buffer, registration) = fixture
        .project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(path, cx)
        })
        .await
        .expect("open implementation");
    (buffer, Some(registration))
}

#[gpui::test]
#[ignore = "requires IntelliJ sources, captured JDT type and method queries and a Java grammar"]
async fn benchmark_jdt_hierarchy_value_flow(cx: &mut TestAppContext) {
    let path = std::env::var_os("LUMA_JDT_HIERARCHY").expect("JDT hierarchy replay");
    let capture: Value =
        serde_json::from_slice(&std::fs::read(path).expect("read capture")).expect("JDT capture");
    let (mut fixture, tree, urls) = jdt_fixture(&capture, cx).await;
    let queries = capture["queries"].as_array().expect("JDT requests");
    let requested = Arc::new(Mutex::new(Vec::new()));
    replay::<request::GotoDefinition>(&fixture.server, queries, &requested);
    replay::<request::GotoImplementation>(&fixture.server, queries, &requested);
    replay::<request::References>(&fixture.server, queries, &requested);
    start_jdt(&mut fixture, tree, cx).await;
    check_replay_corpus(&fixture.project, cx);

    let sample = Sample::deserialize(&capture).expect("hierarchy sites");
    let filename = |document: usize| {
        Path::new(sample.files.get(document).expect("captured file"))
            .file_name()
            .and_then(|name| name.to_str())
            .expect("Java file")
    };
    let caller = filename(0);
    let (lines, interface, names) = match caller {
        "ScratchLanguageUtil.java" => (
            &[106u32][..],
            "PerFileMappings.java",
            [
                "PerFileMappingsBase.java",
                "TemplateDataLanguageMappings.java",
            ],
        ),
        "PersistentMapsBenchmark.java" => (
            &[148u32, 159][..],
            "KeyValueStore.java",
            ["DurableMapOverBlocks.java", "EmptyForwardIndex.java"],
        ),
        _ => panic!("unsupported JDT sample {caller}"),
    };
    let calls = &sample.sites.calls;
    let [declaration, first, second, ..] = sample.sites.methods.as_slice() else {
        panic!("missing captured methods")
    };
    let candidates = [first, second];
    assert_eq!(filename(declaration.selector.document), interface);
    assert_eq!(sample.implementations.len(), candidates.len());
    for (method, name) in candidates.iter().zip(names) {
        assert_eq!(filename(method.selector.document), name);
        assert!(sample.implementations.contains(&method.selector));
    }
    assert_eq!(
        calls
            .iter()
            .map(|call| call.selector.range.start.line)
            .collect::<Vec<_>>(),
        lines
    );

    // Open each implementation independently for reverse lookup, including
    // the incompatible candidate that must never appear in a forward trace.
    let selections = calls
        .iter()
        .map(|call| (Direction::Sinks, call.argument, call.selector))
        .chain(
            candidates
                .iter()
                .map(|method| (Direction::Sources, method.parameter, method.selector)),
        );
    for (direction, selection, selector) in selections {
        let (origin, _registration) = replay_origin(&fixture, &urls, selection.document, cx).await;
        cx.run_until_parked();
        requested.lock().clear();
        let start = Instant::now();
        let result = fixture
            .project
            .update(cx, |project, cx| {
                let source = origin.read(cx);
                let offset = checked_offset(source.as_rope(), selection.range.start)
                    .expect("valid selection");
                project.trace_values(origin.clone(), source.anchor_after(offset), direction, cx)
            })
            .await
            .expect("hierarchy trace");
        let elapsed = start.elapsed().as_micros();
        let requests = requested
            .lock()
            .iter()
            .map(|index| queries.get(*index).expect("recorded request"))
            .collect::<Vec<_>>();
        let ids = requests
            .iter()
            .map(|row| row["id"].as_u64().expect("JDT id"))
            .collect::<Vec<_>>();
        eprintln!(
            "JDT_HIERARCHY_REQUESTS sample={caller} direction={direction:?} selection={selection:?} ids={ids:?}"
        );
        let queried = |method: &str, site: Site| {
            requests.iter().any(|row| {
                row["method"] == method
                    && row["document"] == site.document
                    && row["position"] == serde_json::json!(site.range.start)
            })
        };
        let mut expected = Vec::new();
        for call in calls {
            if direction == Direction::Sinks && call.selector != selector {
                continue;
            }
            assert!(
                queried(request::GotoDefinition::METHOD, call.selector),
                "missing definition for {:?}",
                call.selector
            );
            for method in candidates {
                // ForwardIndex fixes K to Integer, but both calls require String.
                if filename(method.selector.document) == "EmptyForwardIndex.java" {
                    continue;
                }
                if direction == Direction::Sinks || method.selector == selector {
                    expected.push((call, method));
                }
            }
        }
        if direction == Direction::Sources {
            assert!(
                queried(request::References::METHOD, selector),
                "missing references for {selector:?}"
            );
        }
        assert!(queried(
            request::GotoImplementation::METHOD,
            declaration.selector
        ));
        assert!(requests.len() <= 24);
        for (call, _) in &expected {
            assert!(
                queried(request::GotoDefinition::METHOD, call.receiver_type),
                "missing receiver definition for {:?}",
                call.receiver_type
            );
        }
        let require_parent = |child: &str, parent: &str| {
            assert!(
                requests.iter().any(|row| {
                    row["role"] == "parent"
                        && row["identifier"] == parent
                        && filename(row["document"].as_u64().expect("source") as usize) == child
                }),
                "missing parent definition {child} -> {parent}"
            );
        };
        if caller == "ScratchLanguageUtil.java" {
            require_parent("PerFileMappingsBase.java", "PerFileMappingsEx");
            require_parent("PerFileMappingsEx.java", "PerFileMappings");
            if direction == Direction::Sinks || selector == second.selector {
                // Both paths must have been considered before a single branch
                // for TemplateDataLanguageMappings counts as deduplication.
                require_parent(
                    "TemplateDataLanguageMappings.java",
                    "LanguagePerFileMappings",
                );
                require_parent("LanguagePerFileMappings.java", "PerFileMappingsBase");
                require_parent("LanguagePerFileMappings.java", "PerFileMappings");
            }
        } else if !expected.is_empty() {
            require_parent("DurableMapOverBlocks.java", "DurableMap");
            require_parent("DurableMap.java", "KeyValueStore");
        }
        cx.read(|cx| {
            let (flow, docs) = result.checked(&fixture.project, cx).expect("current snapshots");
            assert!(docs.len() <= 12);
            sample.check_branches(direction, &expected, flow, docs, cx);
            eprintln!(
                "JDT_HIERARCHY sample={caller} direction={direction:?} selection={selection:?} docs={} requests={} steps={} branches={} incomplete={} elapsed_us={elapsed}",
                docs.len(), requests.len(), flow.steps.len(), expected.len(), flow.incomplete
            );
        });
    }
}

#[gpui::test]
#[ignore = "requires the ScratchLanguageUtil hierarchy capture"]
async fn hierarchy_rechecks_the_child_module_even_when_the_caller_loaded_the_parent(
    cx: &mut TestAppContext,
) {
    // The caller can still resolve PerFileMappings.getMapping and both
    // implementations. The child now lacks its own edge to the interface.
    remove_edge_and_replay("/analysis-impl/", "/analysis-api", cx).await;
}

#[gpui::test]
#[ignore = "requires the ScratchLanguageUtil hierarchy capture"]
async fn hierarchy_does_not_open_a_type_visible_only_to_the_intermediate_module(
    cx: &mut TestAppContext,
) {
    remove_edge_and_replay("/lang-impl/", "/projectModel-api", cx).await;
}

async fn remove_edge_and_replay(from: &str, to: &str, cx: &mut TestAppContext) {
    let path = std::env::var_os("LUMA_JDT_HIERARCHY").expect("JDT hierarchy replay");
    let mut capture: Value =
        serde_json::from_slice(&std::fs::read(path).expect("read capture")).expect("capture");
    let entries = capture["model"]
        .as_array_mut()
        .expect("modules")
        .iter_mut()
        .find(|module| module["project"] == from)
        .expect("module")["settings"]["org.eclipse.jdt.ls.core.classpathEntries"]
        .as_array_mut()
        .expect("class path");
    let before = entries.len();
    entries.retain(|entry| entry["path"] != to);
    assert_eq!(entries.len() + 1, before);
    let (mut fixture, tree, urls) = jdt_fixture(&capture, cx).await;
    let queries = capture["queries"].as_array().expect("JDT requests");
    let requested = Arc::new(Mutex::new(Vec::new()));
    replay::<request::GotoDefinition>(&fixture.server, queries, &requested);
    replay::<request::GotoImplementation>(&fixture.server, queries, &requested);
    replay::<request::References>(&fixture.server, queries, &requested);
    start_jdt(&mut fixture, tree, cx).await;
    let sample = Sample::deserialize(&capture).expect("sample");
    let call = sample.sites.calls.first().expect("call");
    let [_, first, second] = sample.sites.methods.as_slice() else {
        panic!("expected the declaration and two implementations")
    };
    for (direction, selection, selector) in [
        (Direction::Sinks, call.argument, call.selector),
        (Direction::Sources, first.parameter, first.selector),
        (Direction::Sources, second.parameter, second.selector),
    ] {
        let (origin, _registration) = replay_origin(&fixture, &urls, selection.document, cx).await;
        cx.run_until_parked();
        requested.lock().clear();
        let result = fixture
            .project
            .update(cx, |project, cx| {
                let source = origin.read(cx);
                let offset = checked_offset(source.as_rope(), selection.range.start)
                    .expect("original selection");
                project.trace_values(origin.clone(), source.anchor_after(offset), direction, cx)
            })
            .await
            .expect("checked result");
        let requests = requested.lock();
        assert!(requests.iter().any(|index| {
            queries
                .get(*index)
                .is_some_and(|row| row["role"] == "parent")
        }));
        if direction == Direction::Sources {
            assert!(requests.iter().any(|index| {
                queries.get(*index).is_some_and(|row| {
                    row["method"] == request::References::METHOD
                        && row["document"] == selector.document
                        && row["position"] == serde_json::json!(selector.range.start)
                })
            }));
        }
        cx.read(|cx| {
            let (flow, docs) = result.checked(&fixture.project, cx).expect("current");
            assert!(flow.incomplete);
            assert!(
                flow.reasons()
                    .contains(&IncompleteReason::InaccessibleDeclaration),
                "{direction:?} {selector:?} {flow:?}"
            );
            assert!(
                !flow.steps.iter().any(|step| step.dispatch.is_some()),
                "{flow:?}"
            );
            if from == "/lang-impl/" {
                assert!(docs.iter().all(|buffer| {
                    !buffer
                        .read(cx)
                        .file()
                        .expect("file")
                        .path()
                        .as_unix_str()
                        .starts_with("projectModel-api/")
                }));
            }
        });
    }
}

#[gpui::test]
#[ignore = "requires the TextCompletionCharFilter JDT capture"]
async fn direct_dispatch_requires_the_implementation_to_see_the_declaration(
    cx: &mut TestAppContext,
) {
    use super::RawDefinition;
    use serde_json::json;
    let path = std::env::var_os("LUMA_DISPATCH_FIXTURE").expect("JDT dispatch");
    let mut capture: Value =
        serde_json::from_slice(&std::fs::read(path).expect("fixture")).expect("capture");
    // Relocate an original implementation without changing the method or
    // answer. The caller sees both modules but the child has no edge to its API.
    let relocated = capture["files"][2]
        .as_str()
        .expect("implementation")
        .replacen("lang-impl/", "isolated/", 1);
    capture["files"][2] = json!(relocated);
    capture["roots"]["data"].as_array_mut().expect("roots").push(json!({
        "path":"/fixture/isolated/src","classpathEntry":"/isolated/src","projectName":"isolated",
        "displayPath":"workspace/isolated/src","projectType":"ECLIPSE"
    }));
    let key = "org.eclipse.jdt.ls.core.classpathEntries";
    let modules = capture["model"].as_array_mut().expect("model");
    let caller = modules
        .iter_mut()
        .find(|item| item["project"] == "/lang-impl/")
        .expect("caller");
    caller["settings"][key]
        .as_array_mut()
        .expect("entries")
        .push(json!({"kind":2,"path":"/isolated","attributes":{}}));
    modules.push(json!({"project":"/isolated/","settings":{
        "org.eclipse.jdt.ls.core.classpathEntries":[{"kind":3,"path":"/fixture/isolated/src","attributes":{}}],
        "org.eclipse.jdt.ls.core.natureIds":["org.eclipse.jdt.core.javanature"],
        "org.eclipse.jdt.ls.core.outputPath":"/fixture/isolated/bin"
    }}));
    let (mut fixture, tree, urls) = jdt_fixture(&capture, cx).await;
    let location = |site: &Value| {
        let document = site["document"].as_u64().expect("document") as usize;
        lsp::Location::new(
            urls.get(document).expect("URL").parse().expect("URI"),
            serde_json::from_value(site["range"].clone()).expect("range"),
        )
    };
    let declaration = location(&capture["definition"][0]);
    let position = capture["position"].clone();
    let target = location(&capture["implementations"][0]);
    assert!(target.uri.as_str().contains("/isolated/"));
    let reverse = capture["reverse"][0]
        .as_array()
        .expect("recorded references")
        .iter()
        .map(location)
        .collect::<Vec<_>>();
    assert!(!reverse.is_empty());
    fixture
        .server
        .set_request_handler::<request::References, _, _>({
            let target = target.clone();
            move |params, _| {
                let origin = params.text_document_position;
                let rows = if origin.text_document.uri == target.uri
                    && origin.position == target.range.start
                {
                    reverse.clone()
                } else {
                    Vec::new()
                };
                async move { Ok(Some(rows)) }
            }
        });
    fixture
        .server
        .set_request_handler::<RawDefinition, _, _>(move |params, _| {
            let answer = (params["position"] == position).then(|| json!(declaration));
            async move { Ok(answer.unwrap_or(Value::Null)) }
        });
    let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    fixture
        .server
        .set_request_handler::<request::GotoImplementation, _, _>({
            let count = count.clone();
            let target = target.clone();
            move |_, _| {
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let answer = lsp::GotoDefinitionResponse::Array(vec![target.clone()]);
                async move { Ok(Some(answer)) }
            }
        });
    start_jdt(&mut fixture, tree, cx).await;
    for (direction, document) in [(Direction::Sinks, 0), (Direction::Sources, 2)] {
        let (origin, _registration) = replay_origin(&fixture, &urls, document, cx).await;
        cx.run_until_parked();
        let result = fixture
            .project
            .update(cx, |project, cx| {
                let buffer = origin.read(cx);
                let offset = if direction == Direction::Sinks {
                    buffer.text().find("char c,").expect("parameter") + 5
                } else {
                    let end = checked_offset(buffer.as_rope(), target.range.end)
                        .expect("recorded selector");
                    assert_eq!(buffer.text().get(end..end + 8), Some("(char c)"));
                    end + "(char ".len()
                };
                project.trace_values(origin.clone(), buffer.anchor_after(offset), direction, cx)
            })
            .await
            .expect("partial");
        assert_eq!(count.swap(0, std::sync::atomic::Ordering::SeqCst), 1);
        cx.read(|cx| {
            let (flow, docs) = result.checked(&fixture.project, cx).expect("current");
            assert!(docs.iter().any(|document| {
                document
                    .read(cx)
                    .file()
                    .expect("local")
                    .path()
                    .as_unix_str()
                    == relocated
            }));
            assert!(docs.contains(&fixture.source));
            assert!(
                flow.steps.iter().all(|step| step.dispatch.is_none()),
                "{flow:?}"
            );
            assert!(flow.incomplete);
            assert!(
                flow.reasons()
                    .contains(&IncompleteReason::InaccessibleDeclaration),
                "{direction:?} {flow:?}"
            );
        });
    }
}
