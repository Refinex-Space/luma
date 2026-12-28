use super::{
    Binding, Direction, Dispatch, IncompleteReason, Kind, Query, Trace, dispatch_reference,
    dispatch_type_queries, rust_call_import,
    tests::{document, java, typescript},
    trace_linked, trace_with_dispatch, trace_with_dispatch_evidence, typescript_call_import,
};
use crate::{Language, LanguageConfig, rust_lang};
use gpui::TestAppContext;
use std::{ops::Range, sync::Arc};

fn tsx() -> Arc<Language> {
    Arc::new(Language::new(
        LanguageConfig {
            name: "TSX".into(),
            ..Default::default()
        },
        Some(tree_sitter_typescript::LANGUAGE_TSX.into()),
    ))
}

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
fn data_flow_dispatch_only_queries_the_selected_typed_call(cx: &mut TestAppContext) {
    let documents = [document(rust_lang(), RATE, cx)];
    let offset = RATE.find("amount:").expect("parameter");
    let (trace, queries) = trace_with_dispatch(&documents, offset, Direction::Sinks, &[], &[])
        .expect("pending dispatch");
    assert!(trace.incomplete);
    assert!(contains(&trace, 0, RATE, Kind::Call, "rate.scale(amount)"));
    assert_eq!(
        queries,
        [Query::Dispatch {
            document: 0,
            reference: identifier(RATE, "scale(amount")
        }]
    );
    let (_, queries) =
        trace_linked(&documents, offset, Direction::Sinks, &[]).expect("static only");
    assert!(queries.is_empty());
}

fn local_dispatch(source: &str, call: &str, declaration: &str, implementation: &str) -> Dispatch {
    Dispatch {
        definition: Binding {
            caller: 0,
            reference: identifier(source, call),
            callee: 0,
            declaration: identifier(source, declaration),
        },
        implementation: 0,
        method: identifier(source, implementation),
    }
}

fn assert_dispatch_alternatives(
    source: &str,
    candidate: Dispatch,
    direct: Dispatch,
    reason: Option<IncompleteReason>,
    cx: &mut TestAppContext,
) {
    let documents = [document(typescript(), source, cx)];
    let targets = [candidate, direct];
    let [candidate, direct] = &targets;
    for (anchor, direction, target, expected, accepted) in [
        (
            "amount:",
            Direction::Sinks,
            candidate,
            "value",
            reason.is_none(),
        ),
        (
            "value:",
            Direction::Sources,
            candidate,
            "amount",
            reason.is_none(),
        ),
        ("other:", Direction::Sources, direct, "amount", true),
    ] {
        let (trace, _) = trace_with_dispatch(
            &documents,
            source.find(anchor).expect("parameter"),
            direction,
            &[],
            &targets,
        )
        .expect("independent candidates");
        assert_eq!(trace.incomplete, reason.is_some(), "{source} {trace:?}");
        if let Some(reason) = reason {
            assert!(trace.reasons().contains(&reason), "{source} {trace:?}");
        } else {
            assert!(trace.reasons().is_empty(), "{source} {trace:?}");
        }
        let check = |target: &Dispatch, name: &str, reachable: bool| {
            assert_eq!(
                contains(&trace, 0, source, Kind::Parameter, name),
                reachable,
                "{source} {trace:?}"
            );
            let matches = trace.steps.iter().filter(|step| {
                step.kind == Kind::Parameter
                    && step.dispatch.as_ref() == Some(target)
                    && source.get(step.range.clone()) == Some(name)
            });
            assert_eq!(
                matches.count(),
                usize::from(reachable),
                "{source} {trace:?}"
            );
        };
        check(target, expected, accepted);
        if direction == Direction::Sinks {
            check(direct, "other", true);
        }
        if reason.is_some() {
            assert!(
                trace
                    .steps
                    .iter()
                    .all(|step| step.dispatch.as_ref() != Some(candidate))
            );
        }
    }
}

#[gpui::test]
fn data_flow_generic_rejects_conflicting_paths_slots_and_raw_types(cx: &mut TestAppContext) {
    use IncompleteReason::{ConflictingTypeArguments, UnverifiedType};
    for (parents, result, reason) in [
        ("Left<number>, Right<number>", "number", None),
        (
            "Left<number>, Right<string>",
            "number",
            Some(ConflictingTypeArguments),
        ),
        (
            "Right<string>, Left<number>",
            "number",
            Some(ConflictingTypeArguments),
        ),
        (
            "Step<number>, Right<string>",
            "number",
            Some(ConflictingTypeArguments),
        ),
        (
            "Right<string>, Step<number>",
            "number",
            Some(ConflictingTypeArguments),
        ),
        ("Left, Right<number>", "number", Some(UnverifiedType)),
        ("Left<number, string>", "number", Some(UnverifiedType)),
        ("Step<any>", "number", Some(UnverifiedType)),
        ("Step<number>", "string", Some(UnverifiedType)),
    ] {
        let source = format!("interface Step<T> {{ apply(input: number): number; }}
            interface Left<T> extends Step<T> {{}}
            interface Right<S> extends Step<S> {{}}
            class Candidate implements {parents} {{ apply(value: number): {result} {{ return value; }} }}
            class Direct implements Step<number> {{ apply(other: number): number {{ return other; }} }}
            function run(service: Step<number>, amount: number) {{ return service.apply(amount); }}");
        let [candidate, direct] = ["apply(value", "apply(other"]
            .map(|marker| local_dispatch(&source, "apply(amount", "apply(input", marker));
        assert_dispatch_alternatives(&source, candidate, direct, reason, cx);
    }
    for (receiver, accepted) in [("number, number", true), ("number, string", false)] {
        let source = format!("interface Pair<A, B> {{ apply(input: A): A; }}
            class Same<X> implements Pair<X, X> {{ apply(value: X): X {{ return value; }} }}
            function run(service: Pair<{receiver}>, amount: number) {{ return service.apply(amount); }}");
        let docs = [document(typescript(), &source, cx)];
        let target = local_dispatch(&source, "apply(amount", "apply(input", "apply(value");
        for (anchor, direction, expected) in [
            ("amount:", Direction::Sinks, "value"),
            ("value:", Direction::Sources, "amount"),
        ] {
            let (trace, _) = trace_with_dispatch(
                &docs,
                source.find(anchor).expect("start"),
                direction,
                &[],
                std::slice::from_ref(&target),
            )
            .expect("repeated variable");
            assert_eq!(
                contains(&trace, 0, &source, Kind::Parameter, expected),
                accepted
            );
            assert_eq!(trace.incomplete, !accepted, "{trace:?}");
            assert_eq!(
                trace.reasons().contains(&ConflictingTypeArguments),
                !accepted
            );
        }
    }
}

#[gpui::test]
fn data_flow_generic_rejects_unknown_or_shadowed_type_variables(cx: &mut TestAppContext) {
    let mut cases = vec![
        (typescript(), "class Item {}
            interface Step { apply(input: Item): Item; }
            class Unknown<Item> implements Step { apply(value: Item): Item { return value; } }
            function run(service: Step, amount: Item) { return service.apply(amount); }"),
        (typescript(), "interface Step<T> { apply(input: T): T; }
            class Bound<T extends number> implements Step<T> { apply(value: T): T { return value; } }
            function run(service: Step<number>, amount: number) { return service.apply(amount); }"),
        (typescript(), "interface Step<T> { apply(input: T): T; }
            class Hidden implements Step<number> { apply<T>(value: T): T { return value; } }
            function run(service: Step<number>, amount: number) { return service.apply(amount); }"),
    ];
    if let Some(java) = java() {
        cases.push((java, "import java.util.List;
            interface Step<T> { T apply(T input); }
            class Raw implements Step<List> { public List apply(List value) { return value; } }
            class App { List run(Step<List> service, List amount) { return service.apply(amount); } }"));
    }
    for (language, source) in cases {
        let docs = [document(language, source, cx)];
        let [declaration, implementation, reference] = source
            .match_indices("apply")
            .map(|(offset, _)| offset..offset + "apply".len())
            .collect::<Vec<_>>()
            .try_into()
            .expect("three selectors");
        let target = Dispatch {
            definition: Binding {
                caller: 0,
                reference,
                callee: 0,
                declaration,
            },
            implementation: 0,
            method: implementation,
        };
        for (anchor, direction, rejected) in [
            ("amount", Direction::Sinks, "value"),
            ("value", Direction::Sources, "amount"),
        ] {
            let (trace, _) = trace_with_dispatch(
                &docs,
                source.find(anchor).expect("parameter"),
                direction,
                &[],
                std::slice::from_ref(&target),
            )
            .expect("unprovable variable");
            assert!(
                trace.incomplete && trace.steps.iter().all(|step| step.dispatch.is_none()),
                "{source} {trace:?}"
            );
            assert!(
                trace.reasons().contains(&IncompleteReason::UnverifiedType),
                "{source} {trace:?}"
            );
            assert!(!contains(&trace, 0, source, Kind::Parameter, rejected));
        }
    }
}

#[gpui::test]
fn data_flow_generic_rust_requires_the_exact_direct_trait_instance(cx: &mut TestAppContext) {
    let source = "trait Price<T> { fn apply(&self, input: T) -> T; }
        struct Double; struct Half;
        impl Price<i32> for Double { fn apply(&self, value: i32) -> i32 { value } }
        impl Price<u64> for Half { fn apply(&self, other: u64) -> u64 { other } }
        fn run(service: &dyn Price<i32>, amount: i32) -> i32 { service.apply(amount) }";
    let docs = [document(rust_lang(), source, cx)];
    let targets = ["apply(&self, other", "apply(&self, value"]
        .map(|marker| local_dispatch(source, "apply(amount", "apply(&self, input", marker));
    for (anchor, direction, to) in [
        ("amount:", Direction::Sinks, "value"),
        ("value:", Direction::Sources, "amount"),
    ] {
        let (trace, _) = trace_with_dispatch(
            &docs,
            source.find(anchor).expect("parameter"),
            direction,
            &[],
            &targets,
        )
        .expect("direct trait");
        assert!(
            contains(&trace, 0, source, Kind::Parameter, to),
            "{trace:?}"
        );
        assert!(!contains(&trace, 0, source, Kind::Parameter, "other"));
    }
}

#[gpui::test]
fn data_flow_direct_parent_requires_visibility_even_with_generic_siblings(cx: &mut TestAppContext) {
    let caller = "function run(service: Step, amount: number) { return service.apply(amount); }";
    let root = "export interface Step { apply(input: number): number; }";
    let leaf = "interface Marker<T> {} export class Leaf implements Step, Marker<Other> { apply(value: number): number { return value; } }";
    let other = "export class Other {}";
    let documents = [caller, root, leaf, other].map(|text| document(typescript(), text, cx));
    let target = candidate(caller, "apply(amount", root, leaf, 2);
    let binding = type_binding((2, leaf), (3, other), "Other");
    let pending = dispatch_type_queries(&documents, &target, &[]).expect("first step");
    assert!(pending.direct_parent);
    assert_eq!(pending.references, [(2, binding.reference.clone())]);
    let complete = dispatch_type_queries(&documents, &target, &[binding]).expect("second step");
    assert!(complete.references.is_empty());
    assert!(complete.direct_parent);
}

#[gpui::test]
fn data_flow_generic_nominal_arguments_require_the_same_document_and_name(cx: &mut TestAppContext) {
    let caller =
        "function run(service: Step<Item>, amount: Item) { return service.apply(amount); }";
    let root = "export interface Step<T> { apply(input: T): T; }";
    let leaf =
        "export class Leaf implements Step<Item> { apply(value: Item): Item { return value; } }";
    let item = "export class Item {}";
    let documents = [caller, root, leaf, item, item].map(|text| document(typescript(), text, cx));
    let target = candidate(caller, "apply(amount", root, leaf, 2);
    let mut evidence = vec![
        type_binding((0, caller), (1, root), "Step"),
        type_binding((2, leaf), (1, root), "Step"),
    ];
    let mut missing = Vec::new();
    for (document, source) in [(0, caller), (2, leaf)] {
        for (offset, name) in source.match_indices("Item") {
            let mut binding = type_binding((document, source), (3, item), "Item");
            binding.reference = offset..offset + name.len();
            missing.push(binding);
        }
    }
    while !missing.is_empty() {
        let queries = dispatch_type_queries(&documents, &target, &evidence)
            .expect("queries")
            .references;
        assert!(!queries.is_empty(), "missing {missing:?}");
        for (document, range) in queries {
            let index = missing
                .iter()
                .position(|binding| binding.caller == document && binding.reference == range)
                .expect("only unresolved nominal references");
            evidence.push(missing.swap_remove(index));
        }
    }
    assert!(
        dispatch_type_queries(&documents, &target, &evidence)
            .expect("resolved")
            .references
            .is_empty()
    );
    let check = |bindings: &[Binding], reason: Option<IncompleteReason>| {
        for (source, anchor, direction, destination, expected) in [
            (caller, "amount:", Direction::Sinks, leaf, "value"),
            (leaf, "value:", Direction::Sources, caller, "amount"),
        ] {
            let mut documents = documents.clone();
            let mut target = target.clone();
            let mut bindings = bindings.to_vec();
            if direction == Direction::Sources {
                // The selected document always occupies slot zero. Neither
                // the Step nor the Item declarations move with the endpoints.
                documents.swap(0, 2);
                target.definition.caller = 2;
                target.implementation = 0;
                for binding in &mut bindings {
                    binding.caller = if binding.caller == 0 { 2 } else { 0 };
                }
            }
            let (trace, _) = trace_with_dispatch_evidence(
                &documents,
                source.find(anchor).expect("parameter"),
                direction,
                &[],
                std::slice::from_ref(&target),
                &bindings,
            )
            .expect("nominal identity");
            assert_eq!(
                contains(&trace, 2, destination, Kind::Parameter, expected),
                reason.is_none(),
                "{trace:?}"
            );
            assert!(
                trace
                    .steps
                    .iter()
                    .all(|step| matches!(step.document, 0 | 2))
            );
            assert_eq!(trace.incomplete, reason.is_some());
            if let Some(reason) = reason {
                assert!(trace.reasons().contains(&reason), "{bindings:?} {trace:?}");
                assert!(trace.steps.iter().all(|step| step.dispatch.is_none()));
            }
        }
    };
    check(&evidence, None);
    for (index, binding) in evidence
        .iter()
        .enumerate()
        .filter(|(_, edge)| edge.callee == 3)
    {
        let mut changed = evidence.clone();
        changed.get_mut(index).expect("existing edge").callee = 4;
        let source = if binding.caller == 0 { caller } else { leaf };
        let reason = if binding.reference.start == source.find("Item").expect("Step<Item>") {
            IncompleteReason::ConflictingTypeArguments
        } else {
            IncompleteReason::UnverifiedType
        };
        check(&changed, Some(reason));
        changed.push(binding.clone());
        check(&changed, Some(IncompleteReason::AmbiguousDefinition));
        changed.reverse();
        check(&changed, Some(IncompleteReason::AmbiguousDefinition));
    }
}

#[gpui::test]
fn data_flow_generic_expansion_is_bounded_independently_of_inheritance_depth(
    cx: &mut TestAppContext,
) {
    let mut layers = String::new();
    let mut previous = "Root".to_owned();
    let mut nested = "number".to_owned();
    for level in 1..=8 {
        layers.push_str(&format!(
            "interface Level{level}<X> extends {previous}<Pair<X, X>> {{}}\n"
        ));
        previous = format!("Level{level}");
        nested = format!("Pair<{nested}, {nested}>");
        if !matches!(level, 3 | 8) {
            continue;
        }
        let source = format!("class Pair<A, B> {{}}
            interface Root<T> {{ apply(input: number): number; }}
            {layers}
            class Leaf implements {previous}<number> {{ apply(value: number): number {{ return value; }} }}
            function run(service: Root<{nested}>, amount: number) {{ return service.apply(amount); }}");
        let docs = [document(typescript(), &source, cx)];
        let target = local_dispatch(&source, "apply(amount", "apply(input", "apply(value");
        for (anchor, direction, expected) in [
            ("amount:", Direction::Sinks, "value"),
            ("value:", Direction::Sources, "amount"),
        ] {
            let (trace, _) = trace_with_dispatch(
                &docs,
                source.find(anchor).expect("start"),
                direction,
                &[],
                std::slice::from_ref(&target),
            )
            .expect("bounded type expansion");
            assert_eq!(
                contains(&trace, 0, &source, Kind::Parameter, expected),
                level == 3,
                "{trace:?}"
            );
            assert_eq!(trace.incomplete, level == 8);
            assert_eq!(
                trace.reasons().contains(&IncompleteReason::TraversalLimit),
                level == 8
            );
        }
    }
}

#[gpui::test]
fn data_flow_generic_substitution_accepts_512_nodes_and_rejects_513(cx: &mut TestAppContext) {
    // Each binary tree costs 63 nodes. The octet adds one to 8 * 63.
    // The two Step arguments, four signature types and call argument cost seven.
    let mut branch = "number".to_owned();
    for _ in 0..5 {
        branch = format!("Pair<{branch}, {branch}>");
    }
    let octet = format!("Octet<{}>", vec![branch; 8].join(", "));
    for (nested, reason) in [
        (octet.clone(), None),
        (
            format!("Box<{octet}>"),
            Some(IncompleteReason::TraversalLimit),
        ),
    ] {
        let source = format!("class Pair<A, B> {{}}
            class Box<A> {{}}
            class Octet<A, B, C, D, E, F, G, H> {{}}
            interface Marker<T> {{}}
            interface Step<T> {{ apply(input: number): number; }}
            class Leaf implements Step<number>, Marker<{nested}> {{ apply(value: number): number {{ return value; }} }}
            class Direct implements Step<number> {{ apply(other: number): number {{ return other; }} }}
            function run(service: Step<number>, amount: number) {{ return service.apply(amount); }}");
        let [candidate, direct] = ["apply(value", "apply(other"]
            .map(|marker| local_dispatch(&source, "apply(amount", "apply(input", marker));
        assert_dispatch_alternatives(&source, candidate, direct, reason, cx);
    }
}

#[gpui::test]
fn data_flow_generic_checks_each_nested_argument_and_signature_slot(cx: &mut TestAppContext) {
    use IncompleteReason::{ConflictingTypeArguments, UnverifiedType};
    for (argument, parameter, result, reason) in [
        ("Item", "Item", "Item", None),
        ("Other", "Item", "Item", Some(ConflictingTypeArguments)),
        ("Item", "Other", "Item", Some(UnverifiedType)),
        ("Item", "Item", "Other", Some(UnverifiedType)),
        ("Item", "Item | Other", "Item", Some(UnverifiedType)),
    ] {
        let source = format!("class Item {{}}
            class Other {{}}
            class Box<T> {{}}
            interface Step<T> {{ apply(input: T): T; }}
            interface Mid<U> extends Step<Box<U>> {{}}
            class Leaf implements Mid<{argument}> {{ apply(value: Box<{parameter}>): Box<{result}> {{ return value; }} }}
            class Direct implements Step<Box<Item>> {{ apply(other: Box<Item>): Box<Item> {{ return other; }} }}
            function run(service: Step<Box<Item>>, amount: Box<Item>) {{ return service.apply(amount); }}");
        let [candidate, direct] = ["apply(value", "apply(other"]
            .map(|marker| local_dispatch(&source, "apply(amount", "apply(input", marker));
        assert_dispatch_alternatives(&source, candidate, direct, reason, cx);
    }
}

#[gpui::test]
fn data_flow_generic_projects_nested_and_reordered_parameters(cx: &mut TestAppContext) {
    let typescript = "class Item {}
        class Box<X> {}
        interface Converter<A, B> { convert(input: A, other: B): A; }
        interface Intermediate<Y, X> extends Converter<Box<X>, Y> {}
        abstract class Base<P, Q> implements Intermediate<Q, P> {
            convert(kept: Box<P>, unused: Q): Box<P> { return kept; }
        }
        class Leaf extends Base<Item, number> {
            convert(special: Box<Item>, ignored: number): Box<Item> { return special; }
        }
        function run(service: Converter<Box<Item>, number>, amount: Box<Item>, count: number) {
            const result = service.convert(amount, count); return result;
        }";
    let mut cases = vec![
        (
            super::tests::typescript(),
            typescript,
            "convert(input",
            "convert(kept",
            "convert(special",
        ),
        (
            tsx(),
            typescript,
            "convert(input",
            "convert(kept",
            "convert(special",
        ),
    ];
    if let Some(java) = java() {
        cases.push((java, "import java.util.List;
            class Item {}
            interface Converter<A, B> { A convert(A input, B other); }
            interface Intermediate<Y, X> extends Converter<List<X>, Y> {}
            abstract class Base<P, Q> implements Intermediate<Q, P> {
                public List<P> convert(List<P> kept, Q unused) { return kept; }
            }
            class Leaf extends Base<Item, Integer> {
                public List<Item> convert(List<Item> special, Integer ignored) { return special; }
            }
            class App {
                List<Item> run(Converter<List<Item>, Integer> service, List<Item> amount, Integer count) {
                    List<Item> result = service.convert(amount, count); return result;
                }
            }", "convert(A input", "convert(List<P> kept", "convert(List<Item> special"));
    }
    for (language, source, declaration, base, leaf) in cases {
        let docs = [document(language, source, cx)];
        let targets = [base, leaf]
            .map(|signature| local_dispatch(source, "convert(amount", declaration, signature));
        let input = source.find("amount").expect("parameter");
        let (_, pending) =
            trace_with_dispatch(&docs, input, Direction::Sinks, &[], &[]).expect("query");
        assert_eq!(
            pending,
            [Query::Dispatch {
                document: 0,
                reference: identifier(source, "convert(amount")
            }]
        );
        for (from, direction, expected) in [
            ("amount", Direction::Sinks, "result"),
            ("result;", Direction::Sources, "amount"),
        ] {
            let (trace, _) = trace_with_dispatch(
                &docs,
                source.find(from).expect("anchor"),
                direction,
                &[],
                &targets,
            )
            .expect("nested dispatch");
            assert!(!trace.incomplete, "{trace:?}");
            for target in &targets {
                assert!(
                    trace
                        .steps
                        .iter()
                        .any(|step| step.dispatch.as_ref() == Some(target)
                            && source.get(step.range.clone()) == Some(expected)),
                    "{trace:?}"
                );
            }
            assert!(!contains(&trace, 0, source, Kind::Parameter, "count"));
        }
        for (index, from) in ["kept", "special"].into_iter().enumerate() {
            let (trace, _) = trace_with_dispatch(
                &docs,
                source.find(from).expect("parameter"),
                Direction::Sources,
                &[],
                &targets,
            )
            .expect("reverse dispatch");
            assert!(
                trace.steps.iter().any(|step| step.kind == Kind::Parameter
                    && step.dispatch.as_ref() == targets.get(index)
                    && source.get(step.range.clone()) == Some("amount")),
                "{trace:?}"
            );
        }
    }
}

#[gpui::test]
fn data_flow_generic_specialization_is_per_call_and_checks_return_types(cx: &mut TestAppContext) {
    let source = "interface Step<T> { apply(input: T): T; }
        class Generic<U> implements Step<U> { apply(shared: U): U { return shared; } }
        class NumberStep implements Step<number> { apply(amount: number): number { return amount; } }
        class StringStep implements Step<string> { apply(name: string): string { return name; } }
        class WrongReturn implements Step<number> { apply(bad: number): string { return 'x'; } }
        class WrongSlot implements Step<string> { apply(wrong: number): string { return 'x'; } }
        function run(a: Step<number>, b: Step<string>, price: number, label: string) {
            const first = a.apply(price);
            const second = b.apply(label);
            const invalid = a.apply(label);
            return first + second + invalid;
        }";
    let docs = [document(typescript(), source, cx)];
    let mut targets = Vec::new();
    for reference in source.match_indices(".apply(").map(|(start, _)| start + 1) {
        for implementation in [
            "apply(bad",
            "apply(wrong",
            "apply(shared",
            "apply(amount",
            "apply(name",
        ] {
            let mut target = local_dispatch(source, "apply(price", "apply(input", implementation);
            target.definition.reference = reference..reference + "apply".len();
            targets.push(target);
        }
    }
    for (from, direction, expected) in [
        ("price:", Direction::Sinks, vec!["amount", "shared"]),
        ("label:", Direction::Sinks, vec!["name", "shared"]),
        ("shared:", Direction::Sources, vec!["label", "price"]),
        ("amount:", Direction::Sources, vec!["price"]),
        ("name:", Direction::Sources, vec!["label"]),
        ("bad:", Direction::Sources, vec![]),
        ("wrong:", Direction::Sources, vec![]),
    ] {
        let (trace, _) = trace_with_dispatch(
            &docs,
            source.find(from).expect("anchor"),
            direction,
            &[],
            &targets,
        )
        .expect("receiver-specific filtering");
        assert!(trace.incomplete);
        let mut matched = trace
            .steps
            .iter()
            .filter(|step| step.kind == Kind::Parameter && step.dispatch.is_some())
            .map(|step| source.get(step.range.clone()).expect("identifier"))
            .collect::<Vec<_>>();
        matched.sort_unstable();
        assert_eq!(matched, expected, "{trace:?}");
    }
}

const PRICE: &str = "trait Price { fn scale(&self, input: i32) -> i32; }";
const RATE: &str = "fn calculate(rate: &dyn Price, amount: i32, other: i32) -> i32 {
    let value = rate.scale(amount);
    let ignored = rate.scale(other);
    value + ignored
}";
const DOUBLE: &str = "impl Price for Double { fn scale(&self, input: i32) -> i32 { input + 1 } }";
const HALF: &str = "impl Price for Half { fn scale(&self, value: i32) -> i32 { value / 2 } }";

fn candidate(
    caller: &str,
    reference: &str,
    base: &str,
    body: &str,
    implementation: usize,
) -> Dispatch {
    let method = reference.split_once('(').expect("call").0.to_owned() + "(";
    Dispatch {
        definition: Binding {
            caller: 0,
            reference: identifier(caller, reference),
            callee: 1,
            declaration: identifier(base, &method),
        },
        implementation,
        method: identifier(body, &method),
    }
}

#[gpui::test]
fn data_flow_dispatch_narrow_receiver_requires_the_whole_inheritance_path(cx: &mut TestAppContext) {
    let source = "interface Root { transform(input: number): number; }
        interface Narrow extends Root {}
        abstract class Base implements Narrow { abstract transform(n: number): number; }
        class Leaf extends Base { transform(value: number): number { return value; } }
        class Peer implements Root { transform(other: number): number { return other; } }
        function run(service: Narrow, amount: number) { return service.transform(amount); }";
    let documents = [document(typescript(), source, cx)];
    let [leaf, peer] = ["transform(value", "transform(other"].map(|signature| Dispatch {
        definition: Binding {
            caller: 0,
            reference: identifier(source, "transform(amount"),
            callee: 0,
            declaration: identifier(source, "transform(input"),
        },
        implementation: 0,
        method: identifier(source, signature),
    });
    for (from, direction, to) in [
        ("amount:", Direction::Sinks, "value"),
        ("value:", Direction::Sources, "amount"),
    ] {
        for (targets, incomplete) in [
            (vec![leaf.clone()], false),
            (vec![peer.clone(), leaf.clone()], true),
        ] {
            let (trace, _) = trace_with_dispatch(
                &documents,
                source.find(from).expect("parameter"),
                direction,
                &[],
                &targets,
            )
            .expect("narrow receiver");
            assert!(
                contains(&trace, 0, source, Kind::Parameter, to),
                "{trace:?}"
            );
            assert_eq!(trace.incomplete, incomplete, "{trace:?}");
            assert!(
                trace
                    .steps
                    .iter()
                    .all(|step| step.dispatch.as_ref() != Some(&peer))
            );
        }
    }
}

fn type_binding(
    (caller, source): (usize, &str),
    (callee, target): (usize, &str),
    name: &str,
) -> Binding {
    let reference = source.rfind(name).expect("type reference");
    let declaration = target.find(name).expect("type name");
    Binding {
        caller,
        reference: reference..reference + name.len(),
        callee,
        declaration: declaration..declaration + name.len(),
    }
}

#[gpui::test]
fn data_flow_dispatch_verifies_cross_document_ancestry_in_both_directions(cx: &mut TestAppContext) {
    let mut cases = vec![(
        typescript(),
        tsx(),
        "function run(service: Narrow, amount: number) { return service.transform(amount); }",
        "export interface Root { transform(input: number): number; }",
        "export class Leaf extends Base { transform(value: number): number { return value; } }",
        "export abstract class Base implements Narrow { abstract transform(n: number): number; }",
        "export interface Narrow extends Root {}",
    )];
    if let Some(java) = java() {
        cases.push((
            java.clone(), java,
            "class App { int run(Narrow service, int amount) { return service.transform(amount); } }",
            "interface Root { int transform(int input); }",
            "class Leaf extends Base { @Override public int transform(int value) { return value; } }",
            "abstract class Base implements Narrow {}",
            "interface Narrow extends Root {}",
        ));
    }
    for (language, implementation_language, caller, root, leaf, base, narrow) in cases {
        let docs = [
            document(language.clone(), caller, cx),
            document(language.clone(), root, cx),
            document(implementation_language, leaf, cx),
            document(language.clone(), base, cx),
            document(language.clone(), narrow, cx),
            document(language, narrow, cx),
        ];
        for (call, body, source, from, direction, to) in [
            (0, 2, caller, "amount", Direction::Sinks, "value"),
            (2, 0, leaf, "value", Direction::Sources, "amount"),
        ] {
            let mut documents = docs.clone();
            documents.swap(0, call);
            let mut target = candidate(caller, "transform(amount", root, leaf, body);
            target.definition.caller = call;
            let evidence = [
                type_binding((call, caller), (4, narrow), "Narrow"),
                type_binding((body, leaf), (3, base), "Base"),
                type_binding((3, base), (4, narrow), "Narrow"),
                type_binding((4, narrow), (1, root), "Root"),
            ];
            let offset = source.find(from).expect("anchor");
            let check = |bindings: &[Binding], accepted: bool| {
                let (trace, _) = trace_with_dispatch_evidence(
                    &documents,
                    offset,
                    direction,
                    &[],
                    std::slice::from_ref(&target),
                    bindings,
                )
                .expect("cross-document dispatch");
                assert_eq!(trace.incomplete, !accepted, "{trace:?} {bindings:?}");
                assert!(
                    trace
                        .steps
                        .iter()
                        .all(|step| step.document == call || step.document == body)
                );
                let parameter = trace
                    .steps
                    .iter()
                    .find(|step| step.document == 2 && step.kind == Kind::Parameter);
                assert_eq!(parameter.is_some(), accepted, "{trace:?}");
                if let Some(step) = parameter {
                    let result = if direction == Direction::Sources {
                        caller
                    } else {
                        leaf
                    };
                    assert_eq!(result.get(step.range.clone()), Some(to));
                    assert_eq!(step.dispatch.as_ref(), Some(&target));
                }
            };
            for (given, wanted) in [(0, 2), (2, 3), (3, 4), (4, 4)] {
                let proof = &evidence[..given];
                let requests = dispatch_type_queries(&documents, &target, proof)
                    .expect("queries")
                    .references;
                let expected = evidence[given..wanted]
                    .iter()
                    .map(|binding| (binding.caller, binding.reference.clone()))
                    .collect::<Vec<_>>();
                assert_eq!(requests, expected);
                check(proof, given == evidence.len());
            }
            let [receiver, _, intermediate, terminal] = &evidence;
            let mut duplicated = evidence.to_vec();
            duplicated.push(intermediate.clone());
            check(&duplicated, true);
            for invalid in [
                Binding {
                    callee: 5,
                    ..intermediate.clone()
                },
                Binding {
                    callee: 5,
                    ..receiver.clone()
                },
                Binding {
                    declaration: 0..usize::MAX,
                    ..terminal.clone()
                },
                Binding {
                    declaration: intermediate.reference.clone(),
                    callee: 3,
                    ..intermediate.clone()
                },
                Binding {
                    reference: intermediate.reference.start..intermediate.reference.end - 1,
                    ..intermediate.clone()
                },
                Binding {
                    declaration: target.definition.declaration.clone(),
                    ..terminal.clone()
                },
            ] {
                let mut changed = evidence.to_vec();
                changed.retain(|edge| edge.caller != invalid.caller);
                changed.push(invalid.clone());
                check(&changed, false);
                if evidence.iter().any(|edge| {
                    edge.caller == invalid.caller && edge.reference == invalid.reference
                }) {
                    let mut conflict = evidence.to_vec();
                    conflict.push(invalid);
                    check(&conflict, false);
                    conflict.reverse();
                    check(&conflict, false);
                }
            }
        }
    }
}

#[gpui::test]
fn data_flow_dispatch_diamond_keeps_independent_implementations_and_calls(cx: &mut TestAppContext) {
    let source = "interface Root { transform(input: number): number; }
        interface Left extends Root {}
        interface Right extends Root {}
        class Both implements Left, Right { transform(value: number): number { return value; } }
        class Other implements Root { transform(other: number): number { return other; } }
        function run(service: Root, first: number, next: number) {
            const a = service.transform(first);
            const b = service.transform(next);
            return a + b;
        }";
    let documents = [document(typescript(), source, cx)];
    let mut targets = Vec::new();
    for call in ["transform(first", "transform(next"] {
        for implementation in ["transform(value", "transform(other", "transform(value"] {
            let mut target = candidate(source, call, source, source, 0);
            target.definition.callee = 0;
            target.method = identifier(source, implementation);
            assert!(
                dispatch_type_queries(&documents, &target, &[])
                    .expect("local")
                    .references
                    .is_empty()
            );
            targets.push(target);
        }
    }
    for _ in 0..2 {
        for (anchor, direction, expected) in [
            ("first:", Direction::Sinks, ["value", "other"]),
            ("next:", Direction::Sinks, ["value", "other"]),
            ("value:", Direction::Sources, ["first", "next"]),
            ("other:", Direction::Sources, ["first", "next"]),
        ] {
            let (trace, _) = trace_with_dispatch(
                &documents,
                source.find(anchor).expect("parameter"),
                direction,
                &[],
                &targets,
            )
            .expect("diamond dispatch");
            assert!(!trace.incomplete, "{trace:?}");
            let parameters = trace
                .steps
                .iter()
                .filter(|step| step.kind == Kind::Parameter && step.dispatch.is_some())
                .collect::<Vec<_>>();
            assert_eq!(parameters.len(), 2, "{trace:?}");
            for name in expected {
                let step = parameters
                    .iter()
                    .find(|step| source.get(step.range.clone()) == Some(name))
                    .expect("distinct parameter");
                let target = step.dispatch.as_ref().expect("possible target");
                let (call, body) = if direction == Direction::Sinks {
                    (anchor.trim_end_matches(':'), name)
                } else {
                    (name, anchor.trim_end_matches(':'))
                };
                assert_eq!(
                    target.definition.reference,
                    identifier(source, &format!("transform({call}"))
                );
                assert_eq!(
                    target.method,
                    identifier(source, &format!("transform({body}"))
                );
                assert!(step.is_possible());
            }
        }
        targets.reverse();
    }
}

fn assert_hierarchy_alternative(
    declarations: &str,
    parents: &str,
    reason: Option<IncompleteReason>,
    cx: &mut TestAppContext,
) {
    let source = format!(
        "interface Root {{ transform(input: number): number; }}
        {declarations}
        class Direct implements Root {{ transform(other: number): number {{ return other; }} }}
        class Leaf implements {parents} {{ transform(value: number): number {{ return value; }} }}
        function run(service: Root, amount: number) {{ return service.transform(amount); }}"
    );
    let [candidate, direct] = ["transform(value", "transform(other"]
        .map(|marker| local_dispatch(&source, "transform(amount", "transform(input", marker));
    assert_dispatch_alternatives(&source, candidate, direct, reason, cx);
}

#[gpui::test]
fn data_flow_dispatch_direct_evidence_does_not_hide_invalid_paths(cx: &mut TestAppContext) {
    use IncompleteReason::{AmbiguousDefinition, CyclicInheritance, UnverifiedType};
    for (parents, extra, reason) in [
        ("Root, Middle", "interface Middle extends Root {}", None),
        (
            "Root, Middle",
            "interface Middle extends Middle {}",
            Some(CyclicInheritance),
        ),
        (
            "Middle, Root",
            "interface Middle extends Middle {}",
            Some(CyclicInheritance),
        ),
        (
            "Root, Middle",
            "interface Middle {} interface Middle extends Root {}",
            Some(AmbiguousDefinition),
        ),
        ("Root, Middle", "class Middle {}", Some(UnverifiedType)),
        (
            "Root, Middle",
            "interface Middle extends Root {} type Middle = Root;",
            Some(AmbiguousDefinition),
        ),
        (
            "Middle",
            "interface Middle extends Root {} interface Middle extends Root {}",
            Some(AmbiguousDefinition),
        ),
        (
            "Middle",
            "interface Middle extends Other {} interface Other extends Middle, Root {}",
            Some(CyclicInheritance),
        ),
    ] {
        assert_hierarchy_alternative(extra, parents, reason, cx);
    }
}

#[gpui::test]
fn data_flow_dispatch_hierarchy_limits_preserve_short_alternatives(cx: &mut TestAppContext) {
    let mut check = |declarations: &str, parents: &str, accepted: bool| {
        assert_hierarchy_alternative(
            declarations,
            parents,
            (!accepted).then_some(IncompleteReason::TraversalLimit),
            cx,
        );
    };
    let mut chain = String::new();
    let mut previous = "Root".to_owned();
    for level in 1..=12 {
        let name = format!("Layer{level}");
        chain.push_str(&format!("interface {name} extends {previous} {{}}\n"));
        previous = name;
    }
    check(&chain, "Layer11", true);
    check(&chain, "Layer12", false);

    let declarations = (0..31)
        .map(|index| format!("interface Side{index} extends Root {{}}\n"))
        .collect::<String>();
    let sides = |count| {
        (0..count)
            .map(|index| format!("Side{index}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    check(&declarations, &sides(30), true);
    check(&declarations, &sides(31), false);

    for extra in ["", ", Tail"] {
        let mut declarations = "interface Tail {} ".to_owned();
        for name in ["A", "B", "C", "D", "E", "F"] {
            declarations.push_str(&format!("interface {name} {{}}\n"));
        }
        for index in 0..8 {
            let suffix = if index == 0 { extra } else { "" };
            declarations.push_str(&format!(
                "interface Side{index} extends Root, A, B, C, D, E, F{suffix} {{}}\n"
            ));
        }
        check(&declarations, &sides(8), extra.is_empty());
    }

    let mut diamond = String::new();
    let mut previous = "Root".to_owned();
    for level in 1..=6 {
        for side in ["Left", "Right"] {
            diamond.push_str(&format!(
                "interface {side}{level} extends {previous} {{}}\n"
            ));
        }
        previous = format!("Left{level}, Right{level}");
    }
    check(&diamond, &previous, true);
    check(&diamond, &format!("{previous}, Root"), false);
}

#[gpui::test]
fn data_flow_dispatch_does_not_guess_lexically_hidden_types_or_supertraits(
    cx: &mut TestAppContext,
) {
    let root = "interface Root { transform(input: number): number; }";
    let leaf = "class Leaf implements Root { transform(value: number): number { return value; } }";
    for caller in [
        "function run<Root>(service: Root, amount: number) { return service.transform(amount); }",
        "function run(amount: number) { type Root = Other; const service: Root = other; return service.transform(amount); }",
        "import { Other as Root } from './api'; function run(service: Root, amount: number) { return service.transform(amount); }",
    ] {
        let documents = [caller, root, leaf].map(|source| document(typescript(), source, cx));
        let target = candidate(caller, "transform(amount", root, leaf, 2);
        let (trace, _) = trace_with_dispatch(
            &documents,
            caller.find("amount:").expect("parameter"),
            Direction::Sinks,
            &[],
            &[target],
        )
        .expect("shadowed type");
        assert!(
            trace.incomplete && trace.steps.iter().all(|step| step.document == 0),
            "{caller} {trace:?}"
        );
    }
    let caller =
        "trait Child: Price {} fn run(rate: &dyn Child, amount: i32) -> i32 { rate.scale(amount) }";
    let documents = [caller, PRICE, DOUBLE].map(|source| document(rust_lang(), source, cx));
    let target = candidate(caller, "scale(amount", PRICE, DOUBLE, 2);
    assert!(
        dispatch_type_queries(&documents, &target, &[])
            .expect("Rust")
            .references
            .is_empty()
    );
    let (trace, _) = trace_with_dispatch(
        &documents,
        caller.find("amount:").expect("parameter"),
        Direction::Sinks,
        &[],
        &[target],
    )
    .expect("unproven supertrait implementation");
    assert!(trace.incomplete && trace.steps.iter().all(|step| step.document == 0));
}

#[gpui::test]
fn data_flow_dispatch_repeated_calls_keep_each_return_on_its_own_path(cx: &mut TestAppContext) {
    let documents = [RATE, PRICE, DOUBLE, HALF].map(|source| document(rust_lang(), source, cx));
    let candidates = ["scale(amount", "scale(other"]
        .into_iter()
        .flat_map(|call| {
            [
                candidate(RATE, call, PRICE, DOUBLE, 2),
                candidate(RATE, call, PRICE, HALF, 3),
            ]
        })
        .collect::<Vec<_>>();
    for (marker, direction) in [
        ("value +", Direction::Sources),
        ("amount:", Direction::Sinks),
    ] {
        let offset = RATE.find(marker).expect("anchor");
        let (trace, queries) = trace_with_dispatch(&documents, offset, direction, &[], &candidates)
            .expect("two candidates");
        assert!(
            !trace.incomplete && queries.is_empty(),
            "{trace:?}, {queries:?}"
        );
        assert!(!contains(&trace, 0, RATE, Kind::Binding, "ignored"));
        assert!(!contains(&trace, 0, RATE, Kind::Parameter, "other"));
        assert!(!contains(&trace, 0, RATE, Kind::Parameter, "rate"));
        assert!(trace.steps.iter().all(|step| step.document != 1));
        for target in candidates.iter().take(2) {
            for kind in [Kind::Parameter, Kind::Return] {
                assert!(
                    trace
                        .steps
                        .iter()
                        .any(|step| step.document == target.implementation
                            && step.kind == kind
                            && step.dispatch.as_ref() == Some(target)
                            && step.owner.as_ref() == Some(&target.method)),
                    "{trace:?}"
                );
            }
            assert!(
                trace.steps.iter().any(|step| step.document == 0
                    && step.kind
                        == if direction == Direction::Sources {
                            Kind::Parameter
                        } else {
                            Kind::Binding
                        }
                    && step.dispatch.as_ref() == Some(target)),
                "{trace:?}"
            );
        }
    }
    let reverse = candidates
        .into_iter()
        .map(|target| Dispatch {
            definition: Binding {
                caller: 2,
                ..target.definition
            },
            implementation: if target.implementation == 2 { 0 } else { 3 },
            ..target
        })
        .collect::<Vec<_>>();
    let [caller, base, first, second] = documents;
    let documents = [first, base, caller, second];
    for direction in [Direction::Sources, Direction::Sinks] {
        let offset = DOUBLE.find("input:").expect("parameter");
        let (trace, queries) = trace_with_dispatch(&documents, offset, direction, &[], &reverse)
            .expect("from one implementation");
        assert!(
            queries.contains(&Query::DispatchReferences {
                document: 0,
                declaration: identifier(DOUBLE, "scale("),
            }),
            "{trace:?} {queries:?}"
        );
        assert!(
            trace
                .steps
                .iter()
                .all(|step| step.document == 0 || step.document == 2)
        );
        for target in reverse.iter().filter(|target| target.implementation == 0) {
            assert!(
                trace.steps.iter().any(|step| step.document == 2
                    && step.dispatch.as_ref() == Some(target)
                    && step.kind
                        == if direction == Direction::Sources {
                            Kind::Parameter
                        } else {
                            Kind::Binding
                        }),
                "{trace:?}"
            );
        }
    }
}

#[gpui::test]
fn data_flow_dispatch_keeps_partial_candidates_possible_and_conflicts_closed(
    cx: &mut TestAppContext,
) {
    let wrong = "impl Price for Half { fn scale(&self, value: bool) -> i32 { 0 } }";
    let documents =
        [RATE, PRICE, DOUBLE, wrong, PRICE].map(|source| document(rust_lang(), source, cx));
    let offset = RATE.find("value +").expect("result");
    let valid = candidate(RATE, "scale(amount", PRICE, DOUBLE, 2);
    let rejected = candidate(RATE, "scale(amount", PRICE, wrong, 3);
    let conflicting = Dispatch {
        definition: Binding {
            callee: 4,
            ..valid.definition.clone()
        },
        ..valid.clone()
    };
    for (bindings, targets) in [
        (vec![], vec![]),
        (vec![], vec![rejected.clone()]),
        (vec![], vec![valid.clone(), conflicting]),
        (vec![valid.definition.clone()], vec![valid.clone()]),
        (
            vec![],
            vec![Dispatch {
                method: 1..usize::MAX,
                ..valid.clone()
            }],
        ),
        (vec![], vec![valid.clone(); super::calls::MAX_SITES + 1]),
    ] {
        let (trace, _) =
            trace_with_dispatch(&documents, offset, Direction::Sources, &bindings, &targets)
                .expect("unresolved dispatch");
        assert!(
            trace.incomplete
                && trace
                    .steps
                    .iter()
                    .all(|step| step.document == 0 && step.dispatch.is_none()),
            "{trace:?}"
        );
        assert!(contains(&trace, 0, RATE, Kind::Call, "rate.scale(amount)"));
    }
    for (targets, incomplete) in [
        (vec![valid.clone()], false),
        (vec![valid.clone(), valid.clone()], false),
        (vec![valid.clone(), rejected], true),
    ] {
        let (trace, _) = trace_with_dispatch(&documents, offset, Direction::Sources, &[], &targets)
            .expect("one verified implementation");
        assert_eq!(trace.incomplete, incomplete, "{trace:?}");
        let returned = trace
            .steps
            .iter()
            .filter(|step| step.kind == Kind::Return)
            .collect::<Vec<_>>();
        assert_eq!(returned.len(), 1);
        assert!(
            returned
                .iter()
                .all(|step| step.is_possible() && !step.conditional)
        );
        assert_eq!(
            returned.first().and_then(|step| step.dispatch.as_ref()),
            Some(&valid)
        );
    }
}

#[gpui::test]
fn data_flow_dispatch_default_body_keeps_implementation_set_open(cx: &mut TestAppContext) {
    let default = "trait Price { fn scale(&self, input: i32) -> i32 { input } }";
    let documents = [RATE, default, DOUBLE].map(|source| document(rust_lang(), source, cx));
    let target = candidate(RATE, "scale(amount", default, DOUBLE, 2);
    let (trace, _) = trace_with_dispatch(
        &documents,
        RATE.find("value +").expect("result"),
        Direction::Sources,
        &[],
        std::slice::from_ref(&target),
    )
    .expect("default implementation");
    assert!(
        trace.incomplete && trace.steps.iter().all(|step| step.document != 1),
        "{trace:?}"
    );
    assert!(
        trace
            .steps
            .iter()
            .any(|step| step.kind == Kind::Return && step.dispatch.as_ref() == Some(&target))
    );
}

#[gpui::test]
fn data_flow_dispatch_java_local_receiver_and_jdt_ranges(cx: &mut TestAppContext) {
    let Some(java) = java() else {
        return;
    };
    let caller = "final class Filter extends CharFilter {
        public @Nullable Result acceptChar(char c, int prefixLength, @NotNull Lookup lookup) {
            TextCompletionProvider provider = TextCompletionUtil.getProvider(lookup);
            if (provider != null) return provider.acceptChar(c);
            return null;
        }
    }";
    let base =
        "interface TextCompletionProvider { @Nullable CharFilter.Result acceptChar(char c); }";
    let implementation = "public abstract class Provider<T> extends Parent<T>
        implements TextCompletionProvider, PossiblyDumbAware {
            @Override public @Nullable CharFilter.Result acceptChar(char value) { return null; }
        }";
    let target = candidate(caller, "acceptChar(c)", base, implementation, 2);
    let docs = [caller, base, implementation].map(|source| document(java.clone(), source, cx));
    let selection = target.definition.reference.clone();
    let call = selection.start..selection.end + "(c)".len();
    let root = docs.first().expect("caller");
    for range in [selection.clone(), call.clone()] {
        assert_eq!(dispatch_reference(root, range), Some(selection.clone()));
    }
    for range in [
        call.start..call.start,
        call.start + 1..call.end,
        call.start..call.end - 1,
        call.start..call.end + 1,
        call.start..usize::MAX,
        caller.find("provider.").expect("qualifier")..call.end,
        identifier(caller, "acceptChar(char"),
        identifier(caller, "getProvider(").end..call.end,
    ] {
        assert_eq!(dispatch_reference(root, range.clone()), None, "{range:?}");
    }
    let start = caller.find("c, int").expect("parameter");
    let (_, queries) =
        trace_with_dispatch(&docs, start, Direction::Sinks, &[], &[]).expect("pending");
    assert_eq!(
        queries,
        [Query::Dispatch {
            document: 0,
            reference: selection
        }]
    );
    let (trace, _) = trace_with_dispatch(
        &docs,
        start,
        Direction::Sinks,
        &[],
        std::slice::from_ref(&target),
    )
    .expect("concrete body");
    assert!(!trace.incomplete, "{trace:?}");
    let parameter = trace
        .steps
        .iter()
        .find(|step| step.document == 2 && step.kind == Kind::Parameter)
        .expect("candidate parameter");
    assert!(parameter.conditional && parameter.is_possible());
    assert_eq!(parameter.dispatch.as_ref(), Some(&target));
    let owners = parameter.dispatch_owners.as_ref().expect("type names");
    assert_eq!(
        base.get(owners.declaration.clone()),
        Some("TextCompletionProvider")
    );
    assert_eq!(
        implementation.get(owners.implementation.clone()),
        Some("Provider")
    );
    assert!(!trace.steps.iter().any(|step| step.kind == Kind::Invocation));
}

#[gpui::test]
fn data_flow_dispatch_java_override_and_typescript_interface_match_argument_slots(
    cx: &mut TestAppContext,
) {
    let mut cases = vec![(
        typescript(),
        "function run(rate: Price, left: number, right: number) { const result = rate.scale(left, right); return result; }",
        "export interface Price { scale(x: number, y: number): number; }",
        "export class Double implements Price { scale(keep: number, unused: number): number { return keep; } }",
    )];
    if let Some(java) = java() {
        cases.push((
            java,
            "class App { int run(Price rate, int left, int right) { int result = rate.scale(left, right); return result; } }",
            "abstract class Price { abstract int scale(int x, int y); }",
            "class Double extends Price { @Override int scale(int keep, int unused) { return keep; } }",
        ));
    }
    for (language, caller, base, body) in cases {
        let documents = [caller, base, body].map(|source| document(language.clone(), source, cx));
        let target = candidate(caller, "scale(left", base, body, 2);
        let offset = caller.find("result;").expect("return");
        let (trace, _) =
            trace_with_dispatch(&documents, offset, Direction::Sources, &[], &[target])
                .expect("argument slots");
        assert!(!trace.incomplete, "{trace:?} {body}");
        assert!(contains(&trace, 2, body, Kind::Parameter, "keep"));
        assert!(!contains(&trace, 2, body, Kind::Parameter, "unused"));
        assert!(contains(&trace, 0, caller, Kind::Parameter, "left"));
        assert!(!contains(&trace, 0, caller, Kind::Parameter, "right"));
    }
}

#[gpui::test]
fn data_flow_dispatch_rejects_wrong_receiver_static_members_and_signatures(
    cx: &mut TestAppContext,
) {
    let mut cases = vec![
        (
            rust_lang(),
            RATE,
            PRICE,
            "impl Other for Double { fn scale(&self, input: i32) -> i32 { input } }",
        ),
        (
            rust_lang(),
            RATE,
            PRICE,
            "impl Price for Double { fn scale(input: i32) -> i32 { input } }",
        ),
        (
            rust_lang(),
            RATE,
            PRICE,
            "impl Price for Double { fn scale(&mut self, input: i32) -> i32 { input } }",
        ),
        (
            rust_lang(),
            RATE,
            PRICE,
            "impl Price for Double { fn scale(&self, input: i32) -> u32 { 1 } }",
        ),
        (
            rust_lang(),
            RATE,
            PRICE,
            "impl Price for Double { fn scale(&self, input: i32, other: i32) -> i32 { input } }",
        ),
        (
            rust_lang(),
            "fn run(rate: &dyn Other, amount: i32) { let value = rate.scale(amount); value + 1 }",
            PRICE,
            DOUBLE,
        ),
        (
            rust_lang(),
            "fn run(rate: Price, amount: i32) { let value = rate.scale(amount); value + 1 }",
            PRICE,
            DOUBLE,
        ),
        (
            rust_lang(),
            "fn run(rate: &dyn Price, amount: bool) { let value = rate.scale(amount); value + 1 }",
            PRICE,
            DOUBLE,
        ),
        (
            rust_lang(),
            "fn run(rate: &dyn Price, amount: u64) { let value = rate.scale(amount); value + 1 }",
            PRICE,
            DOUBLE,
        ),
    ];
    let caller = "function run(rate: Price, amount: number) { const value = rate.scale(amount); return value + 1; }";
    let base = "interface Price { scale(input: number): number; }";
    let body = "class Double implements Price { scale(input: number): number { return input; } }";
    cases.extend([
        (typescript(), caller, base, "class Double implements Price { static scale(input: number): number { return input; } }"),
        (typescript(), caller, base, "class Double implements Price { scale(...input: number[]): number { return 0; } }"),
        (typescript(), caller, base, "class Double { scale(input: number): number { return input; } }"),
        (typescript(), "function run(rate: Price, amount: number) { { const rate = other; const value = rate.scale(amount); return value + 1; } }", base, body),
        (typescript(), "function run(rate: Price, amount: number) { const value = rate?.scale(amount); return value + 1; }", base, body),
        (typescript(), "function run(rate: Price, amount: number) { rate.scale = replacement; const value = rate.scale(amount); return value + 1; }", base, body),
    ]);
    if let Some(java) = java() {
        let caller = "class App { int run(Price rate, int amount) { int value = rate.scale(amount); return value + 1; } }";
        let base = "interface Price { int scale(int x); }";
        for body in [
            "class Double implements Price { static int scale(int input) { return input; } }",
            "class Double implements Price { private int scale(int input) { return input; } }",
            "class Double implements Price { int scale(long input) { return 0; } }",
            "class Double implements Price { int scale(int... input) { return 0; } }",
            "abstract class Double implements Price { abstract int scale(int input); }",
            "class Double extends Price { int scale(int input) { return input; } }",
        ] {
            cases.push((java.clone(), caller, base, body));
        }
    }
    let mut accepted = Vec::new();
    for (language, caller, base, body) in cases {
        let documents = [caller, base, body].map(|source| document(language.clone(), source, cx));
        let target = candidate(caller, "scale(amount", base, body, 2);
        let offset = caller.find("value +").expect("return");
        let (trace, _) =
            trace_with_dispatch(&documents, offset, Direction::Sources, &[], &[target])
                .expect("unsupported dispatch");
        if !trace.incomplete
            || trace
                .steps
                .iter()
                .any(|step| step.document != 0 || step.dispatch.is_some())
        {
            accepted.push((caller, body));
        }
    }
    assert!(accepted.is_empty(), "{accepted:?}");
}

#[gpui::test]
fn data_flow_dispatch_same_file_methods_keep_conditions_and_loops(cx: &mut TestAppContext) {
    let source = "trait Price { fn scale(&self, input: i32) -> i32; }
        impl Price for Constant { fn scale(&self, ignored: i32) -> i32 { 5 } }
        impl Price for Changing { fn scale(&self, mut value: i32) -> i32 {
            while value < 10 { value += 1; }
            value
        } }
        fn run(rate: &dyn Price, amount: i32) -> i32 {
            let result = rate.scale(amount);
            result
        }";
    let targets = ["scale(&self, ignored", "scale(&self, mut value"].map(|signature| Dispatch {
        definition: Binding {
            caller: 0,
            reference: identifier(source, "scale(amount"),
            callee: 0,
            declaration: identifier(source, "scale(&self, input"),
        },
        implementation: 0,
        method: identifier(source, signature),
    });
    let documents = [document(rust_lang(), source, cx)];
    let (trace, _) = trace_with_dispatch(
        &documents,
        source.rfind("result").expect("return"),
        Direction::Sources,
        &[],
        &targets,
    )
    .expect("same file");
    let [constant, changing] = &targets;
    assert!(trace.incomplete, "{trace:?}");
    assert!(trace.steps.iter().any(|step| step.kind == Kind::Loop
        && step.conditional
        && step.dispatch.as_ref() == Some(changing)));
    assert!(trace.steps.iter().any(|step| step.kind == Kind::Expression
        && source.get(step.range.clone()) == Some("5")
        && step.dispatch.as_ref() == Some(constant)));
    let (sinks, _) = trace_with_dispatch(
        &documents,
        source.find("amount:").expect("argument"),
        Direction::Sinks,
        &[],
        &targets,
    )
    .expect("only changing returns its argument");
    assert!(
        sinks
            .steps
            .iter()
            .any(|step| step.kind == Kind::Binding && step.dispatch.as_ref() == Some(changing))
    );
    assert!(
        !sinks
            .steps
            .iter()
            .any(|step| step.kind == Kind::Invocation && step.dispatch.as_ref() == Some(constant))
    );
}

#[gpui::test]
fn data_flow_dispatch_reverse_rechecks_lexical_receiver(cx: &mut TestAppContext) {
    let caller = "fn run(rate: &dyn Price, amount: i32) -> i32 {
        let rate = other;
        rate.scale(amount)
    }";
    let documents = [DOUBLE, PRICE, caller].map(|source| document(rust_lang(), source, cx));
    let mut target = candidate(caller, "scale(amount", PRICE, DOUBLE, 0);
    target.definition.caller = 2;
    let (trace, _) = trace_with_dispatch(
        &documents,
        DOUBLE.find("input:").expect("parameter"),
        Direction::Sources,
        &[],
        &[target],
    )
    .expect("unverified incoming edge");
    assert!(
        trace.incomplete && trace.steps.iter().all(|step| step.document == 0),
        "{trace:?}"
    );
}

#[gpui::test]
fn data_flow_dispatch_rust_sink_has_no_synthetic_return(cx: &mut TestAppContext) {
    let caller = "fn run(out: &dyn Sink, amount: i32) { out.send(amount); }";
    let base = "trait Sink { fn send(&self, input: i32); }";
    let body = "impl Sink for Filter { fn send(&self, value: i32) { let checked = value > 0; } }";
    let documents = [caller, base, body].map(|source| document(rust_lang(), source, cx));
    let target = candidate(caller, "send(amount", base, body, 2);
    let (trace, _) = trace_with_dispatch(
        &documents,
        caller.find("amount:").expect("argument"),
        Direction::Sinks,
        &[],
        &[target],
    )
    .expect("sink without a return value");
    assert!(
        !trace.incomplete && contains(&trace, 2, body, Kind::Binding, "checked"),
        "{trace:?}"
    );
    assert!(
        !trace
            .steps
            .iter()
            .any(|step| matches!(step.kind, Kind::Return | Kind::Invocation))
    );
}

#[gpui::test]
fn data_flow_dispatch_nested_calls_restore_outer_branch(cx: &mut TestAppContext) {
    let caller = "function run(price: Price, input: number) {
        const value = price.scale(input);
        return value;
    }";
    let base = "interface Price { scale(x: number): number; }
        interface Tax { apply(y: number): number; }";
    let outer = "class Total implements Price { scale(cost: number): number {
        const tax: Tax = current;
        return tax.apply(cost);
    } }";
    let inner =
        "class Flat implements Tax { apply(amount: number): number { return amount + 1; } }";
    let language = typescript();
    let documents =
        [caller, base, outer, inner].map(|source| document(language.clone(), source, cx));
    let first = candidate(caller, "scale(input", base, outer, 2);
    let mut second = candidate(outer, "apply(cost", base, inner, 3);
    second.definition.caller = 2;
    let targets = [first, second];
    for (marker, direction, kind) in [
        ("input:", Direction::Sinks, Kind::Binding),
        ("value;", Direction::Sources, Kind::Parameter),
    ] {
        let (trace, _) = trace_with_dispatch(
            &documents,
            caller.find(marker).expect("anchor"),
            direction,
            &[],
            &targets,
        )
        .expect("nested dispatch");
        assert!(!trace.incomplete, "{trace:?}");
        assert!(
            trace.steps.iter().any(|step| step.document == 3
                && step.kind == Kind::Parameter
                && step.dispatch.as_ref() == targets.last()),
            "{trace:?}"
        );
        assert!(
            trace.steps.iter().any(|step| step.document == 0
                && step.kind == kind
                && step.dispatch.as_ref() == targets.first()),
            "{trace:?}"
        );
    }
}

#[gpui::test]
fn data_flow_dispatch_recursion_stops_at_the_inner_call(cx: &mut TestAppContext) {
    let caller = "function run(rate: Price, amount: number) { const value = rate.scale(amount); return value; }";
    let base = "interface Price { scale(x: number): number; }";
    let body = "class Recursive implements Price { scale(input: number): number {
        const again: Price = this;
        return again.scale(input);
    } }";
    let language = typescript();
    let documents = [caller, base, body].map(|source| document(language.clone(), source, cx));
    let first = candidate(caller, "scale(amount", base, body, 2);
    let second = Dispatch {
        definition: Binding {
            caller: 2,
            reference: identifier(body, "scale(input)"),
            ..first.definition.clone()
        },
        ..first.clone()
    };
    let (trace, queries) = trace_with_dispatch(
        &documents,
        caller.find("value;").expect("return"),
        Direction::Sources,
        &[],
        &[first.clone(), second],
    )
    .expect("recursive body");
    assert!(
        trace.incomplete && queries.is_empty(),
        "{trace:?} {queries:?}"
    );
    assert!(trace.steps.iter().any(|step| step.document == 2
        && step.kind == Kind::Call
        && step.dispatch.as_ref() == Some(&first)));
    assert!(!contains(&trace, 0, caller, Kind::Parameter, "amount"));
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
fn data_flow_typescript_import_checks_the_exact_package_and_call(cx: &mut TestAppContext) {
    let allowed = ["@shop/core".to_owned(), "@shop/core/price".to_owned()];
    for (imports, function) in [
        ("import { type Order, total } from '@shop/core';", "total"),
        (
            r#"import other, { total as charge } from "@shop/core/price";"#,
            "charge",
        ),
        ("import * as costs from '@shop/core';", "costs.total"),
    ] {
        let caller =
            format!("{imports} function run(input: number) {{ return {function}(input); }}");
        let name = function.rsplit('.').next().expect("call name");
        let reference = identifier(&caller, &format!("{name}(input"));
        for language in [typescript(), tsx()] {
            let snapshot = document(language, &caller, cx);
            assert!(
                typescript_call_import(&snapshot, reference.clone(), &allowed),
                "{caller}"
            );
            for invalid in [
                0..usize::MAX,
                reference.start..reference.start,
                reference.start..reference.end - 1,
                reference.start..reference.end + 1,
                caller.find("input)").expect("argument")..caller.rfind(')').expect("end"),
            ] {
                assert!(!typescript_call_import(&snapshot, invalid, &allowed));
            }
            assert!(!typescript_call_import(&snapshot, reference.clone(), &[]));
            assert!(!typescript_call_import(
                &snapshot,
                reference.clone(),
                &["@shop/other".to_owned()]
            ));
        }
    }
}

#[gpui::test]
fn data_flow_typescript_import_preserves_module_resolution_mode(cx: &mut TestAppContext) {
    let allowed = ["@shop/core".to_owned()];
    for (prefix, esm, require) in [
        ("import * as costs from '@shop/core';", true, false),
        ("import costs = require('@shop/core');", false, true),
        ("import type costs = require('@shop/core');", false, false),
        ("const costs = require('@shop/core');", false, false),
        (
            "import costs = require('@shop/core'); costs.total = other;",
            false,
            false,
        ),
    ] {
        let caller = format!(
            "{prefix} export function view(input: number) {{ return costs.total(input); }}"
        );
        let offset = caller.rfind("total").expect("member");
        let reference = offset..offset + "total".len();
        for language in [typescript(), tsx()] {
            let snapshot = document(language, &caller, cx);
            assert_eq!(
                typescript_call_import(&snapshot, reference.clone(), &allowed),
                esm,
                "{caller}"
            );
            assert_eq!(
                super::typescript_call_imports(&snapshot, reference.clone(), &[], &allowed),
                require,
                "{caller}"
            );
        }
    }
}

#[gpui::test]
fn data_flow_typescript_import_rejects_ambiguous_or_shadowed_names(cx: &mut TestAppContext) {
    let named = "import { total as charge } from '@shop/core';";
    let namespace = "import * as costs from '@shop/core';";
    let allowed = ["@shop/core".to_owned(), "../core".to_owned()];
    for (imports, body) in [
        ("", "charge(input)"),
        ("// import { charge } from '@shop/core';\n", "charge(input)"),
        ("import { charge } from '../core';", "charge(input)"),
        (
            "import { charge } from '@shop/core/price';",
            "charge(input)",
        ),
        ("import type { charge } from '@shop/core';", "charge(input)"),
        ("import { type charge } from '@shop/core';", "charge(input)"),
        ("import charge from '@shop/core';", "charge(input)"),
        ("import charge = require('@shop/core');", "charge(input)"),
        (
            "import { charge } from '@shop/core'; import { charge } from 'other';",
            "charge(input)",
        ),
        (
            "import { charge } from '@shop/core'; import charge from 'other';",
            "charge(input)",
        ),
        (
            "import { charge } from '@shop/core'; function charge() {}",
            "charge(input)",
        ),
        (named, "charge(input); const charge = other"),
        (named, "charge(input); if (input) { var charge = other; }"),
        (named, "const { charge } = other; charge(input)"),
        (named, "function inner(charge: any) { charge(input); }"),
        (named, "try {} catch (charge) { charge(input); }"),
        (named, "charge = other; charge(input)"),
        (
            named,
            "function replace() { charge = other; } charge(input)",
        ),
        (named, "total(input)"),
        (named, "other.charge(input)"),
        (named, "new charge(input)"),
        (namespace, "const costs = other; costs.charge(input)"),
        (namespace, "costs.charge = other; costs.charge(input)"),
        (namespace, "costs[method] = other; costs.charge(input)"),
        (namespace, "costs?.charge(input)"),
        (namespace, "other.costs.charge(input)"),
        (namespace, "costs(input)"),
        ("import { costs } from '@shop/core';", "costs.charge(input)"),
        (
            "import type * as costs from '@shop/core';",
            "costs.charge(input)",
        ),
    ] {
        let caller = format!("{imports} function run(input: number) {{ {body} }}");
        let end = caller.find("(input)").expect("call");
        let start = caller
            .get(..end)
            .expect("prefix")
            .rfind(|ch: char| !ch.is_alphabetic())
            .expect("separator")
            + 1;
        assert!(
            !typescript_call_import(&document(typescript(), &caller, cx), start..end, &allowed),
            "{caller}"
        );
    }
}

#[gpui::test]
fn data_flow_typescript_import_requires_the_original_name(cx: &mut TestAppContext) {
    let caller = "import { total as charge } from '@shop/core';
        function run(input: number) { return charge(input); }";
    let callee = "export function charge(amount: number) { return amount; }";
    let documents = [
        document(tsx(), caller, cx),
        document(typescript(), callee, cx),
    ];
    let binding = Binding {
        caller: 0,
        reference: identifier(caller, "charge(input"),
        callee: 1,
        declaration: identifier(callee, "charge(amount"),
    };
    let (trace, _) = trace_linked(
        &documents,
        caller.find("input:").expect("argument"),
        Direction::Sinks,
        &[binding],
    )
    .expect("wrong imported name");
    assert!(
        trace.incomplete && trace.steps.iter().all(|step| step.document == 0),
        "{trace:?}"
    );
}

#[gpui::test]
fn data_flow_typescript_import_crosses_tsx_in_both_directions(cx: &mut TestAppContext) {
    let callee = "export function total(amount: number) { return amount + 1; }";
    for (imports, function) in [
        ("import { total } from '@shop/core';", "total"),
        (
            "import { total as charge } from '@shop/core/price';",
            "charge",
        ),
        ("import * as costs from '@shop/core';", "costs.total"),
    ] {
        let caller = format!(
            "{imports} function run(input: number) {{ const result = {function}(input); return result; }}"
        );
        let name = function.rsplit('.').next().expect("call name");
        let reference = identifier(&caller, &format!("{name}(input"));
        for (from, to) in [(typescript(), tsx()), (tsx(), typescript())] {
            let documents = [document(from, &caller, cx), document(to, callee, cx)];
            let offset = caller.find("result;").expect("use");
            let (_, queries) =
                trace_with_dispatch(&documents, offset, Direction::Sources, &[], &[])
                    .expect("pending import");
            assert_eq!(
                queries,
                [Query::Definition {
                    document: 0,
                    reference: reference.clone()
                }],
                "{caller}"
            );
            let mut binding = Binding {
                caller: 0,
                reference: reference.clone(),
                callee: 1,
                declaration: identifier(callee, "total(amount"),
            };
            let (sources, _) = trace_with_dispatch(
                &documents,
                offset,
                Direction::Sources,
                std::slice::from_ref(&binding),
                &[],
            )
            .expect("imported function");
            assert!(
                contains(&sources, 1, callee, Kind::Parameter, "amount"),
                "{sources:?}"
            );
            assert!(contains(&sources, 0, &caller, Kind::Parameter, "input"));
            assert!(sources.steps.iter().all(|step| step.dispatch.is_none()));

            let mut documents = documents;
            documents.reverse();
            std::mem::swap(&mut binding.caller, &mut binding.callee);
            let (callers, _) = trace_linked(
                &documents,
                callee.find("amount:").expect("parameter"),
                Direction::Sources,
                &[binding],
            )
            .expect("caller through imported name");
            assert!(
                contains(&callers, 1, &caller, Kind::Parameter, "input"),
                "{callers:?}"
            );
        }
    }
}

#[gpui::test]
fn data_flow_linked_rust_imports_pair_calls_and_returns(cx: &mut TestAppContext) {
    let callee = "pub fn total(amount: i64) -> i64 { amount + 1 }";
    for (imports, local, function) in [
        ("", "", "core_cost::total"),
        ("", "", "::core_cost::total"),
        ("use core_cost::total;", "", "total"),
        ("use core_cost as costs;", "", "costs::total"),
        ("use core_cost as costs; use costs::total;", "", "total"),
        ("use core_cost as costs;", "use costs::total;", "total"),
        ("use core_cost::total as charge;", "", "charge"),
        (
            "use core_cost::{price::{base, total as charge}};",
            "",
            "charge",
        ),
        ("", "use core_cost::{self as costs, total};", "costs::total"),
        ("", "use core_cost::total;", "total"),
        ("", "use core_cost::total as charge;", "charge"),
    ] {
        let caller = format!(
            "{imports} fn run(label: &str, input: i64, other: i64) -> i64 {{
                {local}
                let first = {function}(input);
                let second = {function}(other);
                first + second
            }}"
        );
        let documents = [
            document(rust_lang(), &caller, cx),
            document(rust_lang(), callee, cx),
        ];
        let name = function.rsplit("::").next().expect("call name");
        let bindings = ["input", "other"].map(|argument| Binding {
            caller: 0,
            reference: identifier(&caller, &format!("{name}({argument}")),
            callee: 1,
            declaration: identifier(callee, "total("),
        });
        let offset = caller.find("input:").expect("argument");
        assert!(
            rust_call_import(
                &documents[0],
                bindings[0].reference.clone(),
                &["core_cost".into()],
            ),
            "{caller}"
        );
        assert!(!rust_call_import(
            &documents[0],
            bindings[0].reference.clone(),
            &["other".into()],
        ));
        let (_, queries) = trace_linked(&documents, offset, Direction::Sinks, &[]).expect("lookup");
        assert_eq!(
            queries,
            [Query::Definition {
                document: 0,
                reference: bindings[0].reference.clone(),
            }],
            "{caller}"
        );
        let (sinks, _) =
            trace_linked(&documents, offset, Direction::Sinks, &bindings).expect("sinks");
        assert!(
            contains(&sinks, 1, callee, Kind::Parameter, "amount"),
            "{caller} {sinks:?}"
        );
        assert!(contains(&sinks, 0, &caller, Kind::Binding, "first"));
        assert!(!contains(&sinks, 0, &caller, Kind::Binding, "second"));
        let (sources, _) = trace_linked(
            &documents,
            caller.find("first +").expect("result"),
            Direction::Sources,
            &bindings,
        )
        .expect("sources");
        assert!(contains(&sources, 1, callee, Kind::Return, "amount + 1"));
        assert!(contains(&sources, 0, &caller, Kind::Parameter, "input"));
        assert!(!contains(&sources, 0, &caller, Kind::Parameter, "other"));

        let [caller_doc, callee_doc] = documents;
        let incoming = bindings.map(|binding| Binding {
            caller: 1,
            callee: 0,
            ..binding
        });
        let (sources, queries) = trace_linked(
            &[callee_doc, caller_doc],
            callee.find("amount:").expect("parameter"),
            Direction::Sources,
            &incoming,
        )
        .expect("incoming");
        assert!(queries.contains(&Query::References {
            document: 0,
            declaration: identifier(callee, "total("),
        }));
        for argument in ["input", "other"] {
            assert!(contains(&sources, 1, &caller, Kind::Parameter, argument));
        }
    }
}

#[gpui::test]
fn data_flow_rust_import_requires_one_visible_external_path(cx: &mut TestAppContext) {
    let allowed = ["core_cost".to_owned()];
    for (outer, local, function) in [
        ("", "", "total"),
        ("", "", "other::total"),
        ("", "", "crate::core_cost::total"),
        ("", "", "self::core_cost::total"),
        ("", "", "super::core_cost::total"),
        ("mod core_cost {}", "", "core_cost::total"),
        ("use another as core_cost;", "", "core_cost::total"),
        ("use other as core_cost; use core_cost::total;", "", "total"),
        ("use other::total;", "use core_cost as other;", "total"),
        ("use core_cost as costs;", "", "::costs::total"),
        (
            "#[cfg(test)] /* inactive */ use core_cost::total;",
            "",
            "total",
        ),
        ("use core_cost::total;", "let total = factory();", "total"),
        ("use crate::core_cost::total as charge;", "", "charge"),
        (
            "use core_cost::total as charge;",
            "let charge = |v| v;",
            "charge",
        ),
        ("use core_cost::total;", "let (r#total, _) = pair;", "total"),
        (
            "use core_cost::total;",
            "fn total(x: i64) -> i64 { x }",
            "total",
        ),
        ("use core_cost::total;", "use other::*;", "total"),
        ("use core_cost::*;", "", "total"),
        ("use core_cost::{total, nested::*};", "", "total"),
        ("use core_cost::total; use other::total;", "", "total"),
        ("use core_cost::total;", "use other::total;", "total"),
        ("use core_cost as c; use other as c;", "", "c::total"),
        ("mod unrelated { use core_cost::total; }", "", "total"),
        ("", "{ use core_cost::total; }", "total"),
        (
            "#[cfg(feature = \"enabled\")] use core_cost::total;",
            "",
            "total",
        ),
        ("// use core_cost::total;\n", "", "total"),
        ("", "", "core_cost.total"),
    ] {
        let caller = format!("{outer} fn run(input: i64) -> i64 {{ {local} {function}(input) }}");
        let name = function.rsplit([':', '.']).next().expect("call name");
        let reference = identifier(&caller, &format!("{name}(input"));
        assert!(
            !rust_call_import(&document(rust_lang(), &caller, cx), reference, &allowed),
            "{caller}"
        );
    }
    let source = "use core_cost::total; fn run(input: i64) { total(input); }";
    let snapshot = document(rust_lang(), source, cx);
    let name = identifier(source, "total(input");
    for range in [
        0..usize::MAX,
        0..0,
        name.start..name.end - 1,
        name.start..name.end + 1,
        source.find("total;").expect("import")..source.find(';').expect("end"),
        source.find("input)").expect("argument")..source.rfind(')').expect("end"),
    ] {
        assert!(!rust_call_import(&snapshot, range, &allowed));
    }
    assert!(!rust_call_import(&snapshot, name, &[]));
}

#[gpui::test]
fn data_flow_rust_import_does_not_override_ambiguous_or_incompatible_links(
    cx: &mut TestAppContext,
) {
    let caller = "use core_cost::total as charge;
        fn run(input: i64) -> i64 { let result = charge(input); result }";
    let callee = "pub fn total(amount: i64) -> i64 { amount }";
    let binding = Binding {
        caller: 0,
        reference: identifier(caller, "charge("),
        callee: 1,
        declaration: identifier(callee, "total("),
    };
    for (target, bindings) in [
        (
            callee,
            vec![
                binding.clone(),
                Binding {
                    callee: 2,
                    ..binding.clone()
                },
            ],
        ),
        (
            "pub fn total(amount: &i64) -> i64 { *amount }",
            vec![binding.clone()],
        ),
        (
            "pub fn charge(amount: i64) -> i64 { amount }",
            vec![Binding {
                declaration: identifier("pub fn charge(", "charge("),
                ..binding
            }],
        ),
    ] {
        let documents = [caller, target, callee].map(|source| document(rust_lang(), source, cx));
        let (trace, _) = trace_linked(
            &documents,
            caller.find("input:").expect("input"),
            Direction::Sinks,
            &bindings,
        )
        .expect("rejected link");
        assert!(
            trace.incomplete && trace.steps.iter().all(|step| step.document == 0),
            "{trace:?}"
        );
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
