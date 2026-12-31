use super::*;
use language::value_flow::{Direction, IncompleteReason, Kind};

const ORIGIN: &str = "fn quote(amount: i32) { calc::price(amount); }";
const TARGET: &str = "pub fn price(input: i32) -> i32 { input + 1 }";

fn start(
    fixture: &Fixture,
    direction: Direction,
    cx: &mut TestAppContext,
) -> Task<Result<value_flow::ValueTrace>> {
    let parameter = if direction == Direction::Sources {
        "input:"
    } else {
        "amount:"
    };
    fixture.project.update(cx, |project, cx| {
        let document = fixture.source.read(cx);
        let offset = document.text().find(parameter).expect("selected parameter");
        project.trace_values(
            fixture.source.clone(),
            document.anchor_after(offset),
            direction,
            cx,
        )
    })
}

#[gpui::test]
async fn value_flow_deadline_does_not_publish_late_service_replies(cx: &mut TestAppContext) {
    for direction in [Direction::Sources, Direction::Sinks] {
        for delay in [2999, 3000, 3001] {
            let origin = if direction == Direction::Sources {
                "calc.rs"
            } else {
                "lib.rs"
            };
            let fixture = Fixture::at(
                false,
                true,
                &[("lib.rs", ORIGIN), ("calc.rs", TARGET)],
                origin,
                false,
                cx,
            )
            .await;
            mock_module_call(
                &fixture, "lib.rs", ORIGIN, "price", "calc.rs", TARGET, "price",
            );
            let (release, gate) = async_channel::bounded(1);
            let requested = Arc::new(AtomicUsize::new(0));
            let count = requested.clone();
            fixture
                .server
                .set_request_handler::<RawDefinition, _, _>(move |_, _| {
                    let gate = gate.clone();
                    count.fetch_add(1, Ordering::SeqCst);
                    async move {
                        gate.recv().await.expect("release reply");
                        Ok(json!(function_location("calc.rs", TARGET, "price")))
                    }
                });
            let trace = start(&fixture, direction, cx);
            cx.run_until_parked();
            assert_eq!(requested.load(Ordering::SeqCst), 1);
            cx.executor().advance_clock(Duration::from_millis(delay));
            cx.run_until_parked();
            release.try_send(()).expect("release service");
            cx.run_until_parked();
            let trace = trace.await.expect("checked trace");
            cx.read(|cx| {
                let (flow, _) = trace.checked(&fixture.project, cx).expect("live result");
                assert_eq!(
                    flow.reasons().contains(&IncompleteReason::Timeout),
                    delay >= 3000,
                    "{direction:?} {delay} {flow:?}"
                );
                assert_eq!(
                    flow.steps
                        .iter()
                        .any(|step| step.kind == Kind::Parameter && step.document != 0),
                    delay < 3000,
                    "{direction:?} {delay} {flow:?}"
                );
            });
        }
    }
}

#[gpui::test]
async fn value_flow_exact_request_budget_does_not_discard_a_valid_edge(cx: &mut TestAppContext) {
    for direction in [Direction::Sinks, Direction::Sources] {
        for extra in [0, 1] {
            // Each incoming call must be checked against its definition, in addition
            // to the initial references request. Keep document count constant.
            let reverse = direction == Direction::Sources;
            let total = 24 + extra - usize::from(reverse);
            // A local constant ends reverse traversal here. A parameter would
            // add a separate references request for callers of quote.
            let caller = if reverse {
                "fn quote() { let amount = 4;"
            } else {
                "fn quote(amount: i32) {"
            };
            let source = format!("{caller} {} }}", "calc::price(amount); ".repeat(total));
            let origin = if reverse { "calc.rs" } else { "lib.rs" };
            let fixture = Fixture::at(
                false,
                true,
                &[("lib.rs", &source), ("calc.rs", TARGET)],
                origin,
                false,
                cx,
            )
            .await;
            let counter = Arc::new(AtomicUsize::new(0));
            let count = counter.clone();
            fixture
                .server
                .set_request_handler::<RawDefinition, _, _>(move |_, _| {
                    count.fetch_add(1, Ordering::SeqCst);
                    async { Ok(json!(function_location("calc.rs", TARGET, "price"))) }
                });
            let count = counter.clone();
            fixture
                .server
                .set_request_handler::<request::References, _, _>(move |params, _| {
                    assert_eq!(
                        params.text_document_position.text_document.uri.as_str(),
                        uri("calc.rs")
                    );
                    count.fetch_add(1, Ordering::SeqCst);
                    let locations = source
                        .match_indices("price")
                        .map(|(offset, _)| {
                            lsp::Location::new(
                                uri("lib.rs").parse().expect("local URI"),
                                span(0, offset as u32, offset as u32 + 5),
                            )
                        })
                        .collect();
                    async move { Ok(Some(locations)) }
                });
            let trace = start(&fixture, direction, cx).await.expect("valid part");
            assert_eq!(counter.load(Ordering::SeqCst), 24, "{direction:?} {extra}");
            cx.read(|cx| {
                let (flow, buffers) = trace.checked(&fixture.project, cx).expect("current");
                assert_eq!(buffers.len(), 2);
                assert!(flow.steps.iter().any(|step| step.document != 0
                    && step.kind
                        == if reverse {
                            Kind::Binding
                        } else {
                            Kind::Parameter
                        }));
                assert_eq!(
                    flow.reasons().contains(&IncompleteReason::RequestLimit),
                    extra > 0,
                    "{direction:?} {extra} {:?}",
                    flow.reasons()
                );
            });
        }
    }
}

#[gpui::test]
async fn value_flow_document_and_byte_limits_include_the_source(cx: &mut TestAppContext) {
    for direction in [Direction::Sinks, Direction::Sources] {
        for (files, bytes, blocked) in [
            (11, 0, None),
            (12, 0, Some(IncompleteReason::DocumentLimit)),
            (11, 8 * 1024 * 1024, None),
            (11, 8 * 1024 * 1024 + 1, Some(IncompleteReason::ByteLimit)),
        ] {
            let reverse = direction == Direction::Sources;
            let mut definitions = Vec::new();
            let mut locations = Vec::new();
            let mut source = if reverse {
                TARGET.to_owned()
            } else {
                "fn quote(amount: i32) { ".to_owned()
            };
            let mut others = Vec::new();
            for index in 0..files {
                if reverse {
                    let name = format!("caller{index}.rs");
                    locations.push(function_location(&name, ORIGIN, "price"));
                    others.push((name, ORIGIN.to_owned()));
                } else {
                    let path = format!("calc{index}.rs");
                    source.push_str(&format!("calc{index}::price(amount); "));
                    let location = function_location("lib.rs", &source, "price");
                    definitions.push((
                        location.range.start,
                        function_location(&path, TARGET, "price"),
                    ));
                    others.push((path, TARGET.to_owned()));
                }
            }
            if !reverse {
                source.push('}');
            }
            if bytes > 0 {
                // Spread padding over the targets, keeping each file below the
                // editor's per-file limits and every LSP position unchanged.
                let mut remaining =
                    bytes - source.len() - others.iter().map(|(_, text)| text.len()).sum::<usize>();
                for (index, (_, text)) in others.iter_mut().enumerate() {
                    let count = remaining / (files - index);
                    let line = format!("{}\n", " ".repeat(255));
                    text.push_str(&line.repeat(count / line.len()));
                    text.push_str(&" ".repeat(count % line.len()));
                    remaining -= count;
                }
                assert_eq!(remaining, 0);
            }
            let origin = if reverse { "calc.rs" } else { "lib.rs" };
            others.push((origin.to_owned(), source));
            let contents = others
                .iter()
                .map(|(path, text)| (path.as_str(), text.as_str()))
                .collect::<Vec<_>>();
            let fixture = Fixture::at(false, true, &contents, origin, false, cx).await;
            fixture
                .server
                .set_request_handler::<request::References, _, _>(move |params, _| {
                    let locations = if params.text_document_position.text_document.uri.as_str()
                        == uri("calc.rs")
                    {
                        locations.clone()
                    } else {
                        Vec::new()
                    };
                    async move { Ok(Some(locations)) }
                });
            fixture
                .server
                .set_request_handler::<RawDefinition, _, _>(move |params, _| {
                    let answer = if reverse {
                        function_location("calc.rs", TARGET, "price")
                    } else {
                        definitions
                            .iter()
                            .find(|(position, _)| params["position"] == json!(position))
                            .expect("known call")
                            .1
                            .clone()
                    };
                    async move { Ok(json!(answer)) }
                });
            let trace = start(&fixture, direction, cx).await.expect("bounded query");
            cx.read(|cx| {
                let (flow, buffers) = trace.checked(&fixture.project, cx).expect("current");
                assert_eq!(
                    buffers.len(),
                    1 + files - usize::from(blocked.is_some()),
                    "{direction:?} {files} {bytes} {:?}",
                    flow.reasons()
                );
                assert!(
                    flow.steps
                        .iter()
                        .any(|step| step.kind == Kind::Parameter && step.document != 0)
                );
                for reason in [IncompleteReason::DocumentLimit, IncompleteReason::ByteLimit] {
                    assert_eq!(
                        flow.reasons().contains(&reason),
                        blocked == Some(reason),
                        "{direction:?} {files} {bytes}"
                    );
                }
            });
        }
    }
}

#[gpui::test]
async fn value_flow_editing_an_ancestor_cancels_an_in_flight_proof(cx: &mut TestAppContext) {
    for direction in [Direction::Sinks, Direction::Sources] {
        let (release, gate) = async_channel::bounded(1);
        let fixture = narrow_dispatch_with_gate(ParentAnswer::Unique, Some(gate), cx).await;
        let leaf = if direction == Direction::Sources {
            Some(
                fixture
                    .project
                    .update(cx, |owner, cx| {
                        owner.open_local_buffer_with_lsp(
                            Path::new(path!("/trace")).join("leaf.ts"),
                            cx,
                        )
                    })
                    .await
                    .expect("leaf registration"),
            )
        } else {
            None
        };
        cx.run_until_parked();
        let pending = fixture.project.update(cx, |owner, cx| {
            let (source, text, parameter) = if let Some((leaf, _)) = &leaf {
                (leaf, LEAF_DECL, "x: number")
            } else {
                (&fixture.source, NARROW_CALL, "amount")
            };
            let start = source
                .read(cx)
                .anchor_after(text.find(parameter).expect("parameter"));
            owner.trace_values(source.clone(), start, direction, cx)
        });
        cx.run_until_parked();
        let base = fixture.project.read_with(cx, |owner, cx| {
            owner
                .opened_buffers(cx)
                .into_iter()
                .find(|buffer| buffer.read(cx).text() == BASE_DECL)
                .expect("parent already registered")
        });
        base.update(cx, |buffer, cx| {
            buffer.edit([(0..0, "// changed during resolution\n")], None, cx)
        });
        cx.run_until_parked();
        release.try_send(()).expect("release late reply");
        cx.run_until_parked();
        assert!(
            pending.await.is_err(),
            "a stale {direction:?} proof must not be returned"
        );
    }
}
