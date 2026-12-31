use super::{
    BufferSnapshot,
    calls::{self, token, walk},
    children, dispatch, function, identifier_text,
};
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    ops::Range,
};
use tree_sitter::Node;

struct Import<'a> {
    module: Node<'a>,
    // A namespace gets its exported name from the property at the call site.
    original: Option<Node<'a>>,
    shadowed: Vec<Range<usize>>,
}

#[derive(Default)]
pub(super) struct Scope<'a> {
    // Unsupported and duplicate imports still block same-name fallback.
    imports: BTreeMap<Cow<'a, str>, Option<Import<'a>>>,
    pub(super) mutable: BTreeSet<Cow<'a, str>>,
}

pub(super) struct Target<'a, 'tree> {
    pub(super) reference: Node<'tree>,
    pub(super) name: Cow<'a, str>,
    pub(super) module: Option<Node<'a>>,
}

pub(super) fn invocation(reference: Node<'_>) -> Option<Node<'_>> {
    let parent = reference.parent()?;
    if parent.kind() == "member_expression" {
        parent.parent()
    } else {
        Some(parent)
    }
}

fn type_only(node: Node<'_>) -> bool {
    token(node, "type") || token(node, "typeof")
}

impl<'a> Scope<'a> {
    pub(super) fn read(source: &'a BufferSnapshot, program: Node<'a>) -> Option<Self> {
        if program.kind() != "program"
            || program.has_error()
            || program.descendant_count() > calls::MAX_NODES * 4
        {
            return None;
        }
        let mut scope = Self::default();
        for statement in children(program).filter(|item| item.kind() == "import_statement") {
            scope.collect_import(source, statement);
        }
        for (node, _) in walk(program) {
            // A write in another function can run before this call. Include
            // writes through namespace properties and destructuring targets.
            let write = match node.kind() {
                "assignment_expression"
                | "augmented_assignment_expression"
                | "for_in_statement" => node.child_by_field_name("left"),
                "update_expression" => node.child_by_field_name("argument"),
                "unary_expression" if token(node, "delete") => node.child_by_field_name("argument"),
                _ => None,
            };
            if let Some(write) = write {
                for (part, _) in walk(write) {
                    if matches!(
                        part.kind(),
                        "identifier" | "shorthand_property_identifier_pattern"
                    ) {
                        scope.mutable.insert(identifier_text(source, part));
                    }
                }
            }
            let (pattern, owner) = match node.kind() {
                "variable_declarator" => {
                    let hoisted = node.parent()?.kind() == "variable_declaration";
                    (
                        node.child_by_field_name("name")?,
                        enclosing_scope(node, hoisted)?,
                    )
                }
                "function_declaration"
                | "function_signature"
                | "generator_function_declaration"
                | "class_declaration"
                | "abstract_class_declaration"
                | "enum_declaration"
                | "module"
                | "internal_module" => (
                    node.child_by_field_name("name")?,
                    enclosing_scope(node, false)?,
                ),
                "function_expression" | "generator_function" | "class" => {
                    let Some(name) = node.child_by_field_name("name") else {
                        continue;
                    };
                    (name, node)
                }
                "arrow_function" | "catch_clause" => {
                    let Some(parameter) = node.child_by_field_name("parameter") else {
                        continue;
                    };
                    (parameter, node)
                }
                "required_parameter" | "optional_parameter" => {
                    let Some(name) = node
                        .child_by_field_name("pattern")
                        .or_else(|| node.child_by_field_name("name"))
                    else {
                        continue;
                    };
                    (name, node.parent()?.parent()?)
                }
                "import_alias" => (children(node).next()?, enclosing_scope(node, false)?),
                _ => continue,
            };
            for (name, _) in walk(pattern) {
                if !matches!(
                    name.kind(),
                    "identifier" | "type_identifier" | "shorthand_property_identifier_pattern"
                ) {
                    continue;
                }
                let name = identifier_text(source, name);
                if let Some(Some(import)) = scope.imports.get_mut(&name) {
                    import.shadowed.push(owner.byte_range());
                }
                if owner == program && node.kind() == "variable_declarator" {
                    scope.mutable.insert(name);
                }
            }
        }
        Some(scope)
    }

    fn collect_import(&mut self, source: &'a BufferSnapshot, statement: Node<'a>) {
        let Some(clause) = statement.child_by_field_name("import_clause") else {
            return;
        };
        let require = clause.kind() == "import_require_clause";
        let source_node = if require { clause } else { statement };
        let module = source_node.child_by_field_name("source").filter(|module| {
            !type_only(statement)
                && module.named_child_count() == 1
                && module
                    .named_child(0)
                    .is_some_and(|part| part.kind() == "string_fragment")
        });
        for (item, _) in walk(clause) {
            let (local, original, supported) = match item.kind() {
                "import_specifier" => {
                    let Some(name) = item.child_by_field_name("name") else {
                        continue;
                    };
                    (
                        item.child_by_field_name("alias").unwrap_or(name),
                        Some(name),
                        name.kind() == "identifier" && !type_only(item),
                    )
                }
                "namespace_import" => {
                    let Some(local) = children(item).next() else {
                        continue;
                    };
                    (local, None, true)
                }
                "identifier" if item.parent() == Some(clause) => (item, None, require),
                _ => continue,
            };
            self.imports
                .entry(identifier_text(source, local))
                .and_modify(|entry| *entry = None)
                .or_insert_with(|| {
                    module.filter(|_| supported).map(|module| Import {
                        module,
                        original,
                        shadowed: Vec::new(),
                    })
                });
        }
    }

    pub(super) fn call<'tree>(
        &self,
        source: &'a BufferSnapshot,
        call: Node<'tree>,
    ) -> Option<Target<'a, 'tree>> {
        let (local, reference) = if let Some(name) = calls::direct_reference(call) {
            (name, name)
        } else {
            dispatch::instance(call)?
        };
        let word = identifier_text(source, local);
        if self.mutable.contains(&word) {
            return None;
        }
        let Some(entry) = self.imports.get(&word) else {
            return (local == reference).then_some(Target {
                reference,
                name: word,
                module: None,
            });
        };
        let import = entry.as_ref()?;
        if import
            .shadowed
            .iter()
            .any(|range| range.contains(&local.start_byte()))
        {
            return None;
        }
        let name = match (import.original, local == reference) {
            (Some(original), true) => original,
            (None, false) => reference,
            _ => return None,
        };
        Some(Target {
            name: identifier_text(source, name),
            reference,
            module: Some(import.module),
        })
    }
}

fn enclosing_scope(node: Node<'_>, hoisted: bool) -> Option<Node<'_>> {
    std::iter::successors(node.parent(), Node::parent).find(|parent| {
        function(*parent)
            || parent.kind() == "program"
            || (!hoisted
                && matches!(
                    parent.kind(),
                    "statement_block" | "switch_body" | "for_statement" | "for_in_statement"
                ))
    })
}
