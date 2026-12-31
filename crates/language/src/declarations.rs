use crate::{
    BufferSnapshot, Grammar, HighlightSource, Language, LineEnding, Node, OutlineConfig,
    SymbolKind, with_query_cursor,
};
use anyhow::Result;
use std::{cmp::Reverse, ops::Range, path::Path};
use streaming_iterator::StreamingIterator as _;

mod java;
pub use java::{java_annotation_names, java_declaration_fingerprint};

/// A source declaration independent of the buffer and syntax tree it came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Declaration {
    pub name: String,
    /// Enclosing declarations, outermost first, separated by `::`.
    pub container: String,
    pub kind: SymbolKind,
    /// UTF-8 byte offsets of the name in the LF-normalized buffer.
    pub range: Range<usize>,
    /// Complete, independently selectable syntax. An incomplete item may
    /// still be navigable by name without providing safe surrounding text.
    pub item_range: Option<Range<usize>>,
}

pub fn is_type_declaration(kind: SymbolKind) -> bool {
    matches!(
        kind,
        SymbolKind::Class | SymbolKind::Interface | SymbolKind::Struct | SymbolKind::Enum
    )
}

fn declaration_query(language: &Language) -> Option<(&Grammar, &OutlineConfig)> {
    // These outlines describe document sections, selectors, or data keys.
    if matches!(
        language.config().grammar.as_deref(),
        Some("css" | "json" | "markdown" | "yaml")
    ) {
        return None;
    }
    let grammar = language.grammar()?;
    Some((grammar, grammar.outline_config.as_ref()?))
}

pub fn supports_declarations(language: Option<&Language>, path: &Path) -> bool {
    language.and_then(declaration_query).is_some() || java::matches(path)
}

/// Uses the same root language as disk indexing, including when a background reparse is pending.
pub fn buffer_declarations(snapshot: &BufferSnapshot, path: &Path) -> Result<Vec<Declaration>> {
    let language = snapshot.language().map(AsRef::as_ref);
    let text = snapshot.text();
    // A snapshot can contain an interpolated tree. Its offsets already track edits, but its
    // nodes still describe the old program until the background parser has finished.
    if let Some(layer) = snapshot.syntax_layers().next()
        && layer.depth == 0
        && language.is_some_and(|language| layer.language.id() == language.id())
        && let Some((_, outline)) = declaration_query(layer.language)
        && !layer.node().has_changes()
        && layer.node().end_byte() == text.len()
    {
        return Ok(from_tree(&text, layer.node(), outline, path, 0..text.len()));
    }
    declarations(&text, language, path)
}

/// Extracts name ranges on a worker thread without constructing a buffer or retaining a tree.
pub fn declarations(
    text: &str,
    language: Option<&Language>,
    path: &Path,
) -> Result<Vec<Declaration>> {
    let mut normalized;
    let text = if text.contains('\r') {
        normalized = text.to_owned();
        LineEnding::normalize(&mut normalized);
        normalized.as_str()
    } else {
        text
    };
    let Some((grammar, outline)) = language.and_then(declaration_query) else {
        return Ok(if java::matches(path) {
            java::fallback(text)
        } else {
            Vec::new()
        });
    };
    let tree = HighlightSource::parse(text, grammar)?;
    Ok(from_tree(
        text,
        tree.root_node(),
        outline,
        path,
        0..text.len(),
    ))
}

/// Restrict the query cursor to intersecting declarations. The matches still
/// include enclosing items, which establish the identity of methods and traits.
pub fn declaration_at(
    snapshot: &BufferSnapshot,
    text: &str,
    path: &Path,
    range: Range<usize>,
) -> Option<Declaration> {
    let layer = snapshot.syntax_layers().next()?;
    if layer.depth != 0
        || layer.language.id() != snapshot.language()?.id()
        || layer.node().has_changes()
        || layer.node().end_byte() != text.len()
        || range.is_empty()
        || text.get(range.clone()).is_none()
    {
        return None;
    }
    let (_, outline) = declaration_query(layer.language)?;
    from_tree(text, layer.node(), outline, path, range.clone())
        .into_iter()
        .find(|item| item.range == range)
}

fn from_tree(
    text: &str,
    root: Node<'_>,
    outline: &OutlineConfig,
    path: &Path,
    range: Range<usize>,
) -> Vec<Declaration> {
    let mut captures = with_query_cursor(|cursor| {
        cursor.set_byte_range(range);
        let mut matches = cursor.matches(&outline.query, root, text.as_bytes());
        let mut captures = Vec::new();
        while let Some(matched) = matches.next() {
            let Some(item) = matched
                .nodes_for_capture_index(outline.item_capture_ix)
                .next()
            else {
                continue;
            };
            // Rust outline queries capture both the trait and the implementing type as names.
            let name = if item.kind() == "impl_item" {
                item.child_by_field_name("type")
            } else {
                matched
                    .nodes_for_capture_index(outline.name_capture_ix)
                    .next()
            };
            if let Some(name) = name
                && !matches!(
                    name.kind(),
                    "computed_property_name" | "string" | "string_fragment"
                )
            {
                captures.push((item, name));
            }
        }
        captures
    });
    // A query can finish matching a body after its members. Parents must precede their children.
    captures.sort_unstable_by_key(|(item, _)| (item.start_byte(), Reverse(item.end_byte())));
    captures.dedup_by_key(|(_, name)| name.byte_range());

    let mut declarations = Vec::with_capacity(captures.len());
    let mut scopes = Vec::new();
    let mut container = if java::matches(path) {
        java::package(text)
    } else {
        String::new()
    };
    for (item, captured_name) in captures {
        while let Some(&(end, length, _)) = scopes.last() {
            if item.end_byte() <= end {
                break;
            }
            container.truncate(length);
            scopes.pop();
        }
        let in_type = scopes
            .last()
            .is_some_and(|&(_, _, kind)| is_type_declaration(kind));
        let Some(kind) = declaration_kind(item, in_type) else {
            continue;
        };
        let name_node = identifier(captured_name);
        let range = name_node.byte_range();
        let Some(name) = text.get(range.clone()) else {
            continue;
        };
        if name.is_empty() || name_node.has_error() || name.contains('\n') {
            continue;
        }

        let length = container.len();
        let receiver = match (item.kind(), captured_name.kind()) {
            ("method_declaration", _) => item
                .child_by_field_name("receiver")
                .and_then(|list| list.named_child(0))
                .and_then(|parameter| parameter.child_by_field_name("type")),
            (_, "qualified_identifier") => captured_name.child_by_field_name("scope"),
            _ => None,
        };
        if let Some(receiver) = receiver
            && let Some(receiver) = text.get(identifier(receiver).byte_range())
        {
            append_segment(&mut container, receiver);
        }
        // An impl contributes a scope for its members, but is a reference to an existing type.
        if item.kind() != "impl_item" {
            declarations.push(Declaration {
                name: name.to_owned(),
                container: container.clone(),
                kind,
                item_range: (!item.has_error()
                    && item.start_byte() <= range.start
                    && item.end_byte() >= range.end)
                    .then(|| item.byte_range()),
                range,
            });
        }
        append_segment(&mut container, name);
        scopes.push((item.end_byte(), length, kind));
    }
    declarations
}

fn append_segment(container: &mut String, name: &str) {
    if !container.is_empty() {
        container.push_str("::");
    }
    container.push_str(name);
}

fn identifier(mut node: Node<'_>) -> Node<'_> {
    loop {
        let inner = match node.kind() {
            "generic_type" | "reference_type" | "pointer_type" => node
                .child_by_field_name("type")
                .or_else(|| node.named_child(0)),
            // A Rust impl targets the full scoped_type_identifier, even outside its module.
            "qualified_identifier" => node.child_by_field_name("name"),
            "pointer_declarator" | "function_declarator" | "array_declarator" => {
                node.child_by_field_name("declarator")
            }
            _ => None,
        };
        let Some(inner) = inner else {
            return node;
        };
        node = inner;
    }
}

fn declaration_kind(item: Node<'_>, in_type: bool) -> Option<SymbolKind> {
    use SymbolKind::*;
    Some(match item.kind() {
        // In C, a type used in a parameter can also be captured as a specifier.
        "class_specifier" | "struct_specifier" | "union_specifier" | "enum_specifier"
            if item.child_by_field_name("body").is_none() =>
        {
            return None;
        }
        "class"
        | "class_declaration"
        | "abstract_class_declaration"
        | "class_definition"
        | "class_specifier"
        | "record_declaration"
        | "object_declaration" => Class,
        "struct_declaration"
        | "struct_definition"
        | "struct_item"
        | "struct_specifier"
        | "union_item"
        | "union_specifier"
        | "impl_item"
        | "type_definition"
        | "type_item"
        | "type_alias_declaration"
        | "associated_type" => Struct,
        "type_spec" => match item.child_by_field_name("type").map(|node| node.kind()) {
            Some("interface_type") => Interface,
            _ => Struct,
        },
        "trait_item"
        | "trait_declaration"
        | "interface_definition"
        | "interface_declaration"
        | "annotation_type_declaration" => Interface,
        "enum_item" | "enum_declaration" | "enum_specifier" => Enum,
        "enum_variant" | "enum_constant" | "enum_member" | "enumerator" => EnumMember,
        "mod_item" | "module_declaration" | "module" => Module,
        "namespace_definition" | "internal_module" => Namespace,
        "constructor_declaration" | "compact_constructor_declaration" => Constructor,
        "method"
        | "method_declaration"
        | "method_elem"
        | "method_definition"
        | "method_signature"
        | "annotation_type_element_declaration" => Method,
        "function_item"
        | "function_signature_item"
        | "function_declaration"
        | "function_definition"
        | "function_declarator"
        | "generator_function_declaration"
        | "declaration" => {
            if in_type {
                Method
            } else {
                Function
            }
        }
        "macro_definition" | "preproc_function_def" => Function,
        "const_item" | "const_spec" | "constant_declaration" | "preproc_def" => Constant,
        "property_declaration" | "property_definition" => Property,
        "public_field_definition" | "field_declaration" | "field_identifier" => Field,
        "variable_declarator" => match item.child_by_field_name("value").map(|node| node.kind()) {
            Some("arrow_function" | "function_expression" | "generator_function") => Function,
            _ if in_type => Field,
            _ => Variable,
        },
        "static_item" | "identifier" | "shorthand_property_identifier_pattern" => Variable,
        // Language outlines can also include ordinary calls (test runners), strings, and imports.
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Buffer, rust_lang, test_language};
    use SymbolKind::*;
    use gpui::AppContext as _;
    use pretty_assertions::assert_eq;

    fn check(
        text: &str,
        language: Option<&Language>,
        path: &str,
        expected: &[(&str, &str, SymbolKind)],
    ) {
        let path = Path::new(path);
        assert!(supports_declarations(language, path));
        let declarations = declarations(text, language, path).expect("extract declarations");
        let mut normalized = text.to_owned();
        LineEnding::normalize(&mut normalized);
        assert!(
            declarations.windows(2).all(|pair| {
                matches!(pair, [left, right] if left.range.end <= right.range.start)
            })
        );
        for declaration in &declarations {
            assert_eq!(
                normalized.get(declaration.range.clone()),
                Some(declaration.name.as_str())
            );
        }
        assert_eq!(
            declarations
                .iter()
                .map(|declaration| (
                    declaration.container.as_str(),
                    declaration.name.as_str(),
                    declaration.kind,
                ))
                .collect::<Vec<_>>(),
            expected
        );
    }

    #[test]
    fn declaration_extents_exclude_the_parent_and_adjacent_overloads() {
        let rust = "impl Queue { pub fn first() { let _n=1; } pub fn second() {\n    run();\n} }";
        let methods = declarations(rust, Some(&rust_lang()), Path::new("queue.rs")).expect("rust");
        let first = methods
            .iter()
            .find(|item| item.name == "first")
            .expect("first");
        assert_eq!(
            first.item_range.clone().and_then(|range| rust.get(range)),
            Some("pub fn first() { let _n=1; }")
        );
        let second = methods
            .iter()
            .find(|item| item.name == "second")
            .expect("second");
        assert_eq!(
            second.item_range.clone().and_then(|range| rust.get(range)),
            Some("pub fn second() {\n    run();\n}")
        );
        let java = "class 服务 { void add(int a) { print(\"}\"); } void add(String b) { /* } */ print(b); } }";
        let declarations = declarations(java, None, Path::new("Queue.java")).expect("java");
        let methods = declarations
            .iter()
            .filter(|item| item.name == "add")
            .filter_map(|item| java.get(item.item_range.clone()?))
            .collect::<Vec<_>>();
        assert_eq!(
            methods,
            [
                "void add(int a) { print(\"}\"); }",
                "void add(String b) { /* } */ print(b); }"
            ]
        );
        let owner = declarations.first().expect("owner");
        assert_eq!(
            owner.item_range.clone().and_then(|range| java.get(range)),
            Some(java)
        );
    }

    #[test]
    fn rust_impls_contribute_scopes_and_name_ranges_survive_crlf() {
        let text = r#"
            // struct 幻影; fn skipped() {}
            mod api {
                pub struct 服务<T> { value: T }
                pub trait Read { fn read(&self); }
                impl<T> Read for 服务<T> {
                    fn read(&self) { println!("fn inside_string() {}"); }
                }
                impl<T> 服务<T> { pub fn start() {} }
                enum State { Ready, Failed { code: u8 } }
                type Alias = 服务<i32>;
            }
            impl<T> api::服务<T> { fn outside() {} }
            fn main() { api::服务::start(); }
        "#
        .replace('\n', "\r\n");
        check(
            &text,
            Some(&rust_lang()),
            "lib.rs",
            &[
                ("", "api", Module),
                ("api", "服务", Struct),
                ("api::服务", "value", Field),
                ("api", "Read", Interface),
                ("api::Read", "read", Method),
                ("api::服务", "read", Method),
                ("api::服务", "start", Method),
                ("api", "State", Enum),
                ("api::State", "Ready", EnumMember),
                ("api::State", "Failed", EnumMember),
                ("api::State::Failed", "code", Field),
                ("api", "Alias", Struct),
                ("api::服务", "outside", Method),
                ("", "main", Function),
            ],
        );
    }

    #[test]
    fn declarations_ignore_test_calls_and_object_literal_keys() {
        let language = test_language(
            "typescript",
            tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        );
        check(
            r#"
            export interface Endpoint {}
            class Client implements Endpoint { fetch() {} [lookup()]() {} }
            const run = () => new Client().fetch();
            describe("phantom", () => run());
            test(run, () => run());
            inspect({ reference: run, "class Phantom": "interface Unknown" });
        "#,
            Some(&language),
            "client.ts",
            &[
                ("", "Endpoint", Interface),
                ("", "Client", Class),
                ("Client", "fetch", Method),
                ("", "run", Function),
            ],
        );
    }

    #[test]
    fn c_type_references_are_not_declarations() {
        let language = test_language("c", tree_sitter_c::LANGUAGE.into());
        check(
            "struct Data { int key; }; int read(struct Data *data) { return data->key; }",
            Some(&language),
            "reader.c",
            &[
                ("", "Data", Struct),
                ("Data", "key", Field),
                ("", "read", Function),
            ],
        );
    }

    #[test]
    fn python_methods_and_nested_functions_have_distinct_owners() {
        let language = test_language("python", tree_sitter_python::LANGUAGE.into());
        check(
            "class Worker:\n    def run(self):\n        def inner(): pass\n        inner()\n",
            Some(&language),
            "worker.py",
            &[
                ("", "Worker", Class),
                ("Worker", "run", Method),
                ("Worker::run", "inner", Function),
            ],
        );
    }

    #[test]
    fn java_without_an_extension_skips_comments_annotations_literals_and_calls() {
        check(
            r#"
            /* class Ghost {} */ package demo.api;
            import java.util.List;
            @Tag(value = "class Annotated {}")
            public class 服务<T> {
                private final String text = """
                    } class Phantom { void invoke() {} }
                    """;
                private final Class<?> type = 服务.class;
                private final Runnable task = () -> { invoke(); };
                public 服务() { this.invoke(); }
                // void fake();
                @Override public List<T> invoke(@Valid T value) throws Exception {
                    call("escaped \" class Ghost {}");
                    return List.of(value);
                }
                interface Nested { void execute(); }
                enum State { READY(1), FAILED(2) { void handle() {} }; }
            }
            record 后续(int id) {}
            @interface Marker { String label(); }
        "#,
            None,
            "Service.java",
            &[
                ("demo::api", "服务", Class),
                ("demo::api::服务", "text", Field),
                ("demo::api::服务", "type", Field),
                ("demo::api::服务", "task", Field),
                ("demo::api::服务", "服务", Constructor),
                ("demo::api::服务", "invoke", Method),
                ("demo::api::服务", "Nested", Interface),
                ("demo::api::服务::Nested", "execute", Method),
                ("demo::api::服务", "State", Enum),
                ("demo::api::服务::State", "READY", EnumMember),
                ("demo::api::服务::State", "FAILED", EnumMember),
                ("demo::api", "后续", Class),
                ("demo::api", "Marker", Interface),
                ("demo::api::Marker", "label", Method),
            ],
        );
    }

    #[test]
    fn skips_non_code_outlines_and_unsupported_paths() {
        assert!(!supports_declarations(
            Some(&crate::json_lang()),
            Path::new("data.json")
        ));
        assert!(!supports_declarations(None, Path::new("Fake.java.txt")));
        assert!(!is_type_declaration(Method));
        assert!(!is_type_declaration(EnumMember));
        assert!(is_type_declaration(Interface));
    }

    #[gpui::test]
    async fn declarations_are_shared_only_in_one_syntax_generation(cx: &mut gpui::TestAppContext) {
        use std::sync::Arc;
        let path = Path::new("worker.rs");
        let buffer =
            cx.new(|cx| Buffer::local("struct Before;", cx).with_language(rust_lang(), cx));
        cx.executor().run_until_parked();
        let before = buffer.read_with(cx, |buffer, _| buffer.snapshot());
        let names = before.shared_declarations(path).expect("first lookup");
        let again = buffer
            .read_with(cx, |buffer, _| buffer.snapshot().shared_declarations(path))
            .expect("next picker");
        assert!(Arc::ptr_eq(&names, &again));
        assert_eq!(names.first().expect("before").name, "Before");
        buffer.update(cx, |buffer, cx| {
            buffer.set_sync_parse_timeout(None);
            buffer.set_text("struct During;", cx);
            let pending = buffer
                .snapshot()
                .shared_declarations(path)
                .expect("during parse");
            assert_eq!(pending.first().expect("during").name, "During");
        });
        cx.executor().run_until_parked();
        buffer.update(cx, |buffer, cx| {
            let current = buffer
                .snapshot()
                .shared_declarations(path)
                .expect("after parse");
            assert!(!Arc::ptr_eq(&names, &current));
            assert_eq!(current.first().expect("after").name, "During");
            buffer.set_language(None, cx);
            assert!(
                buffer
                    .snapshot()
                    .shared_declarations(path)
                    .expect("plain text")
                    .is_empty()
            );
            buffer.set_text("class Item {}", cx);
            let snapshot = buffer.snapshot();
            assert!(
                snapshot
                    .shared_declarations(path)
                    .expect("no grammar")
                    .is_empty()
            );
            let java = snapshot
                .shared_declarations(Path::new("Item.java"))
                .expect("Java fallback");
            assert_eq!(java.first().expect("class").name, "Item");
        });
        assert!(Arc::ptr_eq(
            &names,
            &before.shared_declarations(path).expect("old reader")
        ));
    }

    #[gpui::test]
    async fn buffer_declarations_match_current_text_during_and_after_a_reparse(
        cx: &mut gpui::TestAppContext,
    ) {
        let path = Path::new("worker.rs");
        let buffer =
            cx.new(|cx| Buffer::local("struct Before;", cx).with_language(rust_lang(), cx));
        cx.executor().run_until_parked();
        let expected = declarations("fn after() {}", Some(&rust_lang()), path).expect("parse edit");
        buffer.update(cx, |buffer, cx| {
            buffer.set_sync_parse_timeout(None);
            buffer.edit([(0..buffer.len(), "fn after() {}")], None, cx);
            assert!(buffer.is_parsing());
            assert_eq!(
                buffer_declarations(&buffer.snapshot(), path).expect("extract while parsing"),
                expected
            );
        });
        cx.executor().run_until_parked();
        buffer.update(cx, |buffer, _| {
            assert!(!buffer.is_parsing());
            assert_eq!(
                buffer_declarations(&buffer.snapshot(), path).expect("extract after parsing"),
                expected
            );
        });
    }
}
