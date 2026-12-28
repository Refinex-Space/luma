use super::{
    Binding, Direction, Kind, Query, Trace,
    tests::{document, java, typescript},
    trace_linked,
};
use crate::rust_lang;
use gpui::TestAppContext;
use std::ops::Range;

fn identifier(source: &str, marker: &str) -> Range<usize> {
    let start = source.find(marker).expect("marker");
    let length = marker.find('(').expect("identifier followed by arguments");
    start..start + length
}

fn contains(trace: &Trace, document: usize, source: &str, kind: Kind, spelling: &str) -> bool {
    trace.steps.iter().any(|step| {
        step.document == document
            && step.kind == kind
            && source.get(step.range.clone()) == Some(spelling)
    })
}

#[gpui::test]
fn data_flow_linked_java_preserves_slots_calls_and_queries(cx: &mut TestAppContext) {
    let Some(java) = java() else {
        return;
    };
    let app = "class App {
        static int run(int unused, int left, int right) {
            int first = Service.relay(unused, left);
            int other = Service.relay(42, right);
            return first + other;
        }
    }";
    let service = "class Service {
        static int relay(int ignored, int value) { return Core.pick(ignored, value); }
    }";
    let core = "class Core {
        static long pick(long a, long b) { return a; }
        static int pick(int discard, int keep) { return keep; }
    }";
    let first = Binding {
        caller: 0,
        reference: identifier(app, "relay(unused"),
        callee: 1,
        declaration: identifier(service, "relay(int"),
    };
    let second = Binding {
        reference: identifier(app, "relay(42"),
        ..first.clone()
    };
    let third = Binding {
        caller: 1,
        reference: identifier(service, "pick(ignored"),
        callee: 2,
        declaration: identifier(core, "pick(int"),
    };
    let root = document(java.clone(), app, cx);
    let middle = document(java.clone(), service, cx);
    let leaf = document(java, core, cx);
    let start = app.find("first +").expect("result");
    let (partial, queries) =
        trace_linked(std::slice::from_ref(&root), start, Direction::Sources, &[]).expect("unbound");
    assert!(partial.incomplete);
    assert_eq!(
        queries,
        [Query::Definition {
            document: 0,
            reference: first.reference.clone()
        }]
    );
    let docs = [root, middle, leaf];
    let (partial, queries) = trace_linked(
        &docs,
        start,
        Direction::Sources,
        std::slice::from_ref(&first),
    )
    .expect("one hop");
    assert!(contains(
        &partial,
        1,
        service,
        Kind::Call,
        "Core.pick(ignored, value)"
    ));
    assert_eq!(
        queries,
        [Query::Definition {
            document: 1,
            reference: third.reference.clone()
        }]
    );
    let bindings = [first, second, third];
    let (sources, queries) =
        trace_linked(&docs, start, Direction::Sources, &bindings).expect("chain");
    assert!(!sources.incomplete, "{sources:?}");
    assert_eq!(
        queries,
        [Query::References {
            document: 0,
            declaration: identifier(app, "run(int")
        }]
    );
    assert!(contains(&sources, 0, app, Kind::Parameter, "left"));
    assert!(contains(&sources, 1, service, Kind::Parameter, "value"));
    assert!(contains(&sources, 2, core, Kind::Parameter, "keep"));
    assert!(!contains(&sources, 0, app, Kind::Parameter, "right"));
    assert!(!contains(&sources, 0, app, Kind::Parameter, "unused"));
    assert!(!contains(&sources, 2, core, Kind::Parameter, "discard"));
    assert!(!contains(&sources, 2, core, Kind::Parameter, "a"));
    let (sinks, _) = trace_linked(
        &docs,
        app.find("right)").expect("right"),
        Direction::Sinks,
        &bindings,
    )
    .expect("sinks");
    assert!(!sinks.incomplete, "{sinks:?}");
    assert!(contains(&sinks, 0, app, Kind::Binding, "other"));
    assert!(!contains(&sinks, 0, app, Kind::Binding, "first"));
    let (discarded, _) = trace_linked(
        &docs,
        app.find("unused,").expect("unused"),
        Direction::Sinks,
        &bindings,
    )
    .expect("discard");
    assert!(contains(&discarded, 2, core, Kind::Parameter, "discard"));
    assert!(
        !discarded
            .steps
            .iter()
            .any(|step| step.kind == Kind::Binding)
    );
    let [root, middle, leaf] = docs;
    let reversed = bindings.map(|link| Binding {
        caller: 2 - link.caller,
        callee: 2 - link.callee,
        ..link
    });
    let (callers, _) = trace_linked(
        &[leaf, middle, root],
        core.find("keep)").expect("parameter"),
        Direction::Sources,
        &reversed,
    )
    .expect("callers");
    assert!(contains(&callers, 2, app, Kind::Parameter, "left"));
    assert!(contains(&callers, 2, app, Kind::Parameter, "right"));
    assert!(!contains(&callers, 2, app, Kind::Parameter, "unused"));
}

#[gpui::test]
fn data_flow_linked_rust_and_typescript_use_identifiers_in_both_directions(
    cx: &mut TestAppContext,
) {
    for (language, caller, callee, marker) in [
        (
            rust_lang(),
            "fn run(input: i32) -> i32 { let result = library::pick(input); return result; }",
            "pub fn pick(value: i32) -> i32 { value }",
            "pick(input",
        ),
        (
            typescript(),
            "import { pick as select } from './library'; function run(input: number) { const result = select(input); return result; }",
            "export function pick(value: number) { return value; }",
            "select(input",
        ),
    ] {
        let binding = Binding {
            caller: 0,
            reference: identifier(caller, marker),
            callee: 1,
            declaration: identifier(callee, "pick(value"),
        };
        let documents = [
            document(language.clone(), caller, cx),
            document(language, callee, cx),
        ];
        let offset = caller.find("result;").expect("use");
        let (pending, queries) =
            trace_linked(&documents, offset, Direction::Sources, &[]).expect("pending");
        assert!(pending.incomplete);
        assert_eq!(
            queries,
            [Query::Definition {
                document: 0,
                reference: binding.reference.clone()
            }]
        );
        let (sources, _) = trace_linked(
            &documents,
            offset,
            Direction::Sources,
            std::slice::from_ref(&binding),
        )
        .expect("sources");
        assert!(!sources.incomplete, "{sources:?}");
        assert!(contains(&sources, 0, caller, Kind::Parameter, "input"));
        assert!(contains(&sources, 1, callee, Kind::Parameter, "value"));
        let (sinks, _) = trace_linked(
            &documents,
            caller.find("input:").expect("argument"),
            Direction::Sinks,
            &[binding],
        )
        .expect("sinks");
        assert!(contains(
            &sinks,
            1,
            callee,
            Kind::Return,
            if marker == "pick(input" {
                "value"
            } else {
                "return value;"
            }
        ));
        assert!(contains(&sinks, 0, caller, Kind::Binding, "result"));
    }
}

#[gpui::test]
fn data_flow_linked_conflicting_or_invalid_ranges_never_add_steps(cx: &mut TestAppContext) {
    let caller = "fn run(x: i32) -> i32 { let result = pick(x); return result; }";
    let callee = "fn pick(y: i32) -> i32 { y } fn fake(z: i32) -> i32 { z }";
    let foreign = "function pick(value: number) { return value; }";
    let docs = [
        document(rust_lang(), caller, cx),
        document(rust_lang(), callee, cx),
        document(rust_lang(), callee, cx),
        document(typescript(), foreign, cx),
    ];
    let selected = caller.find("result;").expect("use");
    let valid = Binding {
        caller: 0,
        reference: identifier(caller, "pick(x"),
        callee: 1,
        declaration: identifier(callee, "pick(y"),
    };
    let conflict = Binding {
        callee: 2,
        ..valid.clone()
    };
    let missing = Binding {
        callee: usize::MAX,
        ..valid.clone()
    };
    for bindings in [
        vec![valid.clone(), conflict],
        vec![missing.clone(), valid.clone()],
        vec![missing],
        vec![Binding {
            caller: 9,
            ..valid.clone()
        }],
        vec![Binding {
            reference: 0..usize::MAX,
            ..valid.clone()
        }],
        vec![Binding {
            declaration: 0..usize::MAX,
            ..valid.clone()
        }],
        vec![Binding {
            declaration: 3..6,
            ..valid.clone()
        }],
        vec![Binding {
            declaration: 3..3,
            ..valid.clone()
        }],
        vec![Binding {
            declaration: identifier(callee, "fake(z"),
            ..valid.clone()
        }],
        vec![Binding {
            callee: 3,
            declaration: identifier(foreign, "pick(value"),
            ..valid.clone()
        }],
        vec![valid; super::calls::MAX_SITES + 1],
    ] {
        let (trace, _) =
            trace_linked(&docs, selected, Direction::Sources, &bindings).expect("boundary");
        assert!(
            trace.incomplete && trace.steps.iter().all(|step| step.document == 0),
            "{bindings:?} {trace:?}"
        );
        assert!(contains(&trace, 0, caller, Kind::Call, "pick(x)"));
    }
    assert!(trace_linked(&[], selected, Direction::Sources, &[]).is_err());
    assert!(trace_linked(&docs, usize::MAX, Direction::Sources, &[]).is_err());
}

#[gpui::test]
fn data_flow_linked_rejects_dynamic_targets_and_incompatible_parameters(cx: &mut TestAppContext) {
    let mut cases = vec![
        (
            rust_lang(),
            "fn run(x: i32) { let result = pick(x); return result; }",
            "fn pick(y: bool) -> bool { y }",
        ),
        (
            rust_lang(),
            "fn run(x: i32) { let result = pick(x); return result; }",
            "impl C { fn pick(y: i32) -> i32 { y } }",
        ),
        (
            rust_lang(),
            "fn run(x: i32) { let result = pick(x); return result; }",
            "fn pick(y: i32, z: i32) -> i32 { z }",
        ),
        (
            rust_lang(),
            "fn run(x: i32) { let result = pick(x); return result; }",
            "fn pick(y: i32) -> i32 { y + }",
        ),
        (
            rust_lang(),
            "fn run(x: i32) { let pick = |v| v; let result = pick(x); return result; }",
            "fn pick(y: i32) -> i32 { y }",
        ),
        (
            rust_lang(),
            "fn run(x: i32) { let result = pick(&x); return result; }",
            "fn pick(y: &i32) -> i32 { *y }",
        ),
        (
            typescript(),
            "function run(x: number) { let result = pick(x); return result; }",
            "export function pick(y: string) { return y; }",
        ),
        (
            typescript(),
            "function run(x: number) { let result = pick(x); return result; }",
            "function outer() { function pick(y: number) { return y; } }",
        ),
        (
            typescript(),
            "function run(x: number) { let result = pick(x); return result; }",
            "export function pick(...values: number[]) { return values; }",
        ),
        (
            typescript(),
            "function run(x: number) { let result = pick(x); return result; }",
            "export function pick(y: number) { return y; } function mutate() { pick = other; }",
        ),
        (
            typescript(),
            "function run(x: number) { let result = pick(...x); return result; }",
            "export function pick(y: number) { return y; }",
        ),
        (
            typescript(),
            "function run(x: number) { let result = obj.pick(x); return result; }",
            "export function pick(y: number) { return y; }",
        ),
        (
            typescript(),
            "const pick = factory(); function run(x: number) { let result = pick(x); return result; }",
            "export function pick(y: number) { return y; }",
        ),
    ];
    if let Some(java) = java() {
        let caller =
            "class App { int run(int x) { int result = Service.pick(x); return result; } }";
        let callee = "class Service { static int pick(int y) { return y; } }";
        cases.extend([
            (java.clone(), caller, "class Service { static int pick(String y) { return 1; } }"),
            (java.clone(), caller, "class Service { int pick(int y) { return y; } }"),
            (java.clone(), caller, "class Service { static int pick(int... y) { return 1; } }"),
            (java.clone(), caller, "class Wrong { static int pick(int y) { return y; } }"),
            (java.clone(), "class App { int run(int x, Object Service) { int result = Service.pick(x); return result; } }", callee),
            (java, "class App { Object Service; int run(int x) { int result = Service.pick(x); return result; } }", callee),
        ]);
    }
    let mut accepted = Vec::new();
    for (language, caller, callee) in cases {
        let docs = [
            document(language.clone(), caller, cx),
            document(language, callee, cx),
        ];
        let binding = Binding {
            caller: 0,
            reference: identifier(caller, "pick("),
            callee: 1,
            declaration: identifier(callee, "pick("),
        };
        let (trace, _) = trace_linked(
            &docs,
            caller.find("result;").expect("use"),
            Direction::Sources,
            &[binding],
        )
        .expect("boundary");
        if !trace.incomplete || trace.steps.iter().any(|step| step.document != 0) {
            accepted.push((caller, callee));
        }
    }
    assert!(accepted.is_empty(), "unexpected bindings: {accepted:#?}");
}

#[gpui::test]
fn data_flow_linked_recursion_and_matching_offsets_keep_document_identity(cx: &mut TestAppContext) {
    let first = "fn one(value: i32) -> i32 { let result = two(value); return result; }";
    let second = "fn two(input: i32) -> i32 { let result = one(input); return result; }";
    let docs = [
        document(rust_lang(), first, cx),
        document(rust_lang(), second, cx),
    ];
    let forward = Binding {
        caller: 0,
        reference: identifier(first, "two(value"),
        callee: 1,
        declaration: identifier(second, "two(input"),
    };
    let back = Binding {
        caller: 1,
        reference: identifier(second, "one(input"),
        callee: 0,
        declaration: identifier(first, "one(value"),
    };
    let (cycle, queries) = trace_linked(
        &docs,
        first.find("result;").expect("use"),
        Direction::Sources,
        &[forward.clone(), back],
    )
    .expect("cycle");
    assert!(cycle.incomplete && queries.is_empty(), "{cycle:?}");
    assert!(contains(&cycle, 0, first, Kind::Call, "two(value)"));
    assert!(cycle.steps.iter().all(|step| step.document == 0));

    let second = "fn two(input: i32) -> i32 { if input > 4 { return input; } return 5; return 6; }";
    let docs = [
        document(rust_lang(), first, cx),
        document(rust_lang(), second, cx),
    ];
    let (branch, _) = trace_linked(
        &docs,
        first.find("result;").expect("use"),
        Direction::Sources,
        &[forward],
    )
    .expect("conditional returns");
    assert!(!branch.incomplete, "{branch:?}");
    assert!(contains(&branch, 0, first, Kind::Parameter, "value"));
    assert!(contains(&branch, 1, second, Kind::Parameter, "input"));
    let parameters = branch
        .steps
        .iter()
        .filter(|step| step.kind == Kind::Parameter)
        .collect::<Vec<_>>();
    assert_eq!(parameters.len(), 2);
    assert_eq!(
        parameters.first().map(|step| &step.range),
        parameters.last().map(|step| &step.range)
    );
    assert!(contains(&branch, 1, second, Kind::Expression, "5"));
    assert!(!contains(&branch, 1, second, Kind::Expression, "6"));
    assert_eq!(
        branch
            .steps
            .iter()
            .filter(|step| step.kind == Kind::Return && step.conditional)
            .count(),
        2
    );
}

#[gpui::test]
fn data_flow_linked_references_must_be_calls(cx: &mut TestAppContext) {
    let mut cases = vec![
        (
            rust_lang(),
            "fn run(x: i32) { let alias = lib::pick; let result = pick(x); return result; }",
            "pub fn pick(y: i32) -> i32 { y }",
        ),
        (
            typescript(),
            "import { pick } from './lib'; function run(x: number) { let result = pick(x); return result; }",
            "export function pick(y: number) { return y; }",
        ),
    ];
    if let Some(java) = java() {
        cases.push((
            java,
            "class App { int run(int x) { Object alias = Lib::pick; int result = Lib.pick(x); return result; } }",
            "class Lib { static int pick(int y) { return y; } }",
        ));
    }
    for (language, caller, callee) in cases {
        let docs = [
            document(language.clone(), caller, cx),
            document(language.clone(), callee, cx),
            document(language, callee, cx),
        ];
        let reference = caller.find("pick").expect("non-call");
        let binding = Binding {
            caller: 0,
            reference: identifier(caller, "pick(x"),
            callee: 1,
            declaration: identifier(callee, "pick("),
        };
        let invalid = Binding {
            reference: reference..reference + 4,
            ..binding.clone()
        };
        let other = Binding {
            callee: 2,
            ..binding.clone()
        };
        for bindings in [vec![invalid], vec![binding, other]] {
            let (trace, _) = trace_linked(
                &docs,
                caller.find("result;").expect("use"),
                Direction::Sources,
                &bindings,
            )
            .expect("unresolved call");
            assert!(trace.incomplete);
            assert!(trace.steps.iter().all(|step| step.document == 0));
            assert!(trace.steps.iter().any(|step| step.kind == Kind::Call));
        }
    }
}

#[gpui::test]
fn data_flow_linked_overloads_still_reach_local_helpers(cx: &mut TestAppContext) {
    let Some(java) = java() else {
        return;
    };
    let caller = "class App { int run(int x) { int result = Lib.pick(x); return result; } }";
    let callee = "class Lib {
        static String pick(String s) { return s; }
        static int pick(int v) { return helper(v); }
        static int helper(int value) { return nested(value); }
        static int nested(int end) { return end; }
    }";
    let docs = [
        document(java.clone(), caller, cx),
        document(java, callee, cx),
    ];
    let binding = Binding {
        caller: 0,
        callee: 1,
        reference: identifier(caller, "pick(x"),
        declaration: identifier(callee, "pick(int"),
    };
    let (trace, queries) = trace_linked(
        &docs,
        caller.find("result;").expect("use"),
        Direction::Sources,
        &[binding],
    )
    .expect("overloaded caller");
    assert!(
        !trace.incomplete && queries.is_empty(),
        "{trace:?} {queries:?}"
    );
    assert!(contains(&trace, 0, caller, Kind::Parameter, "x"));
    assert!(contains(&trace, 1, callee, Kind::Parameter, "end"));
    assert!(!contains(&trace, 1, callee, Kind::Parameter, "s"));
}

#[gpui::test]
fn data_flow_linked_large_siblings_do_not_consume_method_budget(cx: &mut TestAppContext) {
    let caller = "fn run(input: i32) -> i32 { let result = lib::pick(input); return result; }";
    let callee = format!(
        "fn large() {{ {} }} pub fn pick(keep: i32) -> i32 {{ keep }}",
        "let x = 1; ".repeat(12_000)
    );
    let docs = [
        document(rust_lang(), caller, cx),
        document(rust_lang(), &callee, cx),
    ];
    let binding = Binding {
        caller: 0,
        callee: 1,
        reference: identifier(caller, "pick(input"),
        declaration: identifier(&callee, "pick(keep"),
    };
    let (trace, _) = trace_linked(
        &docs,
        caller.find("result;").expect("use"),
        Direction::Sources,
        &[binding],
    )
    .expect("bounded analysis");
    assert!(trace.incomplete);
    assert!(contains(&trace, 0, caller, Kind::Parameter, "input"));
    assert!(contains(&trace, 1, &callee, Kind::Parameter, "keep"));
    assert!(!contains(&trace, 1, &callee, Kind::Binding, "x"));
}

#[gpui::test]
#[ignore = "requires local JDT bindings, source snapshots and the Java extension grammar"]
fn benchmark_linked_java_sources(cx: &mut TestAppContext) {
    use crate::Buffer;
    use gpui::AppContext as _;
    use settings::SettingsStore;

    #[derive(serde::Deserialize)]
    struct Fixture {
        texts: Vec<String>,
        bindings: Vec<Definition>,
        offset: usize,
    }

    #[derive(serde::Deserialize)]
    struct Definition {
        caller: usize,
        callee: usize,
        reference: usize,
        declaration: usize,
        name: String,
    }

    let path = std::env::var_os("LUMA_REAL_FLOW_FIXTURE").expect("local JDT fixture");
    let fixture: Fixture = serde_json::from_slice(&std::fs::read(path).expect("read fixture"))
        .expect("fixture format");
    let bindings = fixture
        .bindings
        .iter()
        .map(|location| Binding {
            caller: location.caller,
            callee: location.callee,
            reference: location.reference..location.reference + location.name.len(),
            declaration: location.declaration..location.declaration + location.name.len(),
        })
        .collect::<Vec<_>>();
    let java = java().expect("LUMA_JAVA_TEST_GRAMMAR");
    cx.update(|cx| {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
    });
    let buffers = fixture
        .texts
        .iter()
        .map(|text| {
            cx.new(|cx| Buffer::local(text.as_str(), cx).with_language_async(java.clone(), cx))
        })
        .collect::<Vec<_>>();
    cx.run_until_parked();
    let documents = buffers
        .iter()
        .map(|buffer| {
            buffer.read_with(cx, |buffer, _| {
                assert!(!buffer.is_parsing());
                buffer.snapshot()
            })
        })
        .collect::<Vec<_>>();
    assert_eq!(documents.len(), 3);
    for iteration in 1..=5 {
        let started = std::time::Instant::now();
        let (trace, queries) =
            trace_linked(&documents, fixture.offset, Direction::Sinks, &bindings)
                .expect("trace JDT bindings");
        let elapsed = started.elapsed();
        println!(
            "linked_java iteration={iteration} elapsed_us={} documents={} bindings={} steps={} queries={} incomplete={}",
            elapsed.as_micros(),
            documents.len(),
            bindings.len(),
            trace.steps.len(),
            queries.len(),
            trace.incomplete
        );
        let path = trace
            .steps
            .iter()
            .filter(|step| matches!(step.kind, Kind::Parameter | Kind::Invocation))
            .map(|step| (step.document, step.kind))
            .collect::<Vec<_>>();
        assert_eq!(
            path,
            [
                (0, Kind::Parameter),
                (1, Kind::Parameter),
                (2, Kind::Parameter),
                (1, Kind::Invocation),
                (0, Kind::Invocation)
            ]
        );
        for (callee, parameter) in [(1, "a"), (2, "ch")] {
            let source = fixture.texts.get(callee).expect("callee text");
            let binding = bindings
                .iter()
                .find(|binding| {
                    binding.callee == callee
                        && source.get(binding.declaration.clone()) == Some("toLowerCase")
                })
                .expect("bound overload");
            let signature = source.get(binding.declaration.end..).expect("signature");
            let prefix = if callee == 1 {
                "(final char "
            } else {
                "(char "
            };
            assert!(signature.starts_with(prefix));
            let start = binding.declaration.end + prefix.len();
            let parameter_range = start..start + parameter.len();
            assert!(source.get(parameter_range.clone()) == Some(parameter));
            assert!(trace.steps.iter().any(|step| step.document == callee
                && step.kind == Kind::Parameter
                && step.range == parameter_range
                && step.owner.as_ref() == Some(&binding.declaration)));
            assert!(trace.steps.iter().any(|step| step.document == callee
                && step.kind == Kind::Return
                && step.owner.as_ref() == Some(&binding.declaration)));
            assert!(
                trace
                    .steps
                    .iter()
                    .any(|step| step.document == binding.caller
                        && step.kind == Kind::Invocation
                        && step.range.contains(&binding.reference.start))
            );
            assert!(!queries.contains(&Query::Definition {
                document: binding.caller,
                reference: binding.reference.clone()
            }));
        }
        assert!(
            trace
                .steps
                .iter()
                .any(|step| step.document == 0 && step.kind == Kind::Return)
        );
        assert!(
            trace.incomplete
                && trace
                    .steps
                    .iter()
                    .any(|step| step.document == 2 && step.kind == Kind::Call)
        );
    }
}
