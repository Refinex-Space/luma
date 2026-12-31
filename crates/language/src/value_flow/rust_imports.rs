use super::{BufferSnapshot, calls, children, identifier_text};
use std::{borrow::Cow, collections::BTreeMap};
use tree_sitter::Node;

// The project proves the crate and the server proves the exact declaration.
// Keep the two ends of a path to check both, including through nested use lists.
#[derive(Clone)]
pub(super) struct Path<'a> {
    pub root: Cow<'a, str>,
    pub member: Option<Cow<'a, str>>,
    absolute: bool,
}

impl<'a> Path<'a> {
    fn parse(source: &'a BufferSnapshot, prefix: Option<&Self>, node: Node<'_>) -> Option<Self> {
        if node.kind() == "self" && prefix.is_some() {
            return prefix.cloned();
        }
        let mut root = node;
        while root.kind() == "scoped_identifier" {
            let name = root.child_by_field_name("name")?;
            if name.kind() != "identifier" {
                return None;
            }
            root = root.child_by_field_name("path").unwrap_or(name);
        }
        if !matches!(root.kind(), "identifier" | "crate" | "self" | "super") {
            return None;
        }
        let name = node.child_by_field_name("name").unwrap_or(node);
        Some(Self {
            root: prefix
                .map(|path| path.root.clone())
                .unwrap_or_else(|| identifier_text(source, root)),
            member: (prefix.is_some() || name != root).then(|| identifier_text(source, name)),
            absolute: prefix.map_or(root.start_byte() != node.start_byte(), |path| path.absolute),
        })
    }

    pub fn name(&self) -> &str {
        self.member.as_deref().unwrap_or(&self.root)
    }
}

struct Scope<'a> {
    source: &'a BufferSnapshot,
    // A local binding or conflicting import must not fall through to the extern prelude.
    names: BTreeMap<Cow<'a, str>, Option<(usize, Path<'a>)>>,
}

impl<'a> Scope<'a> {
    fn mask(&mut self, pattern: Node<'_>) {
        for (name, _) in calls::walk(pattern) {
            if matches!(
                name.kind(),
                "identifier" | "type_identifier" | "shorthand_field_identifier"
            ) {
                self.names.insert(identifier_text(self.source, name), None);
            }
        }
    }

    fn import(
        &mut self,
        argument: Node<'_>,
        prefix: Option<&Path<'a>>,
        scope_start: usize,
        depth: usize,
    ) -> Option<()> {
        if depth > 96 || argument.kind() == "use_wildcard" {
            return None;
        }
        if argument.kind() == "scoped_use_list" {
            let path = Path::parse(self.source, prefix, argument.child_by_field_name("path")?)?;
            return self.import(
                argument.child_by_field_name("list")?,
                Some(&path),
                scope_start,
                depth + 1,
            );
        }
        if argument.kind() == "use_list" {
            for item in children(argument) {
                self.import(item, prefix, scope_start, depth + 1)?;
            }
            return Some(());
        }
        let path = if argument.kind() == "use_as_clause" {
            argument.child_by_field_name("path")?
        } else {
            argument
        };
        let path = Path::parse(self.source, prefix, path)?;
        let local = argument
            .child_by_field_name("alias")
            .map(|alias| identifier_text(self.source, alias))
            .unwrap_or_else(|| path.member.clone().unwrap_or_else(|| path.root.clone()));
        self.names
            .entry(local)
            .and_modify(|name| *name = None)
            .or_insert(Some((scope_start, path)));
        Some(())
    }

    fn collect(&mut self, reference: Node<'_>) -> Option<()> {
        for scope in std::iter::successors(reference.parent(), Node::parent) {
            if scope.descendant_count() > calls::MAX_NODES * 4 || scope.has_error() {
                return None;
            }
            if let Some(parameters) = scope.child_by_field_name("type_parameters") {
                for name in children(parameters).filter_map(|item| item.child_by_field_name("name"))
                {
                    self.mask(name);
                }
            }
            match scope.kind() {
                "block" | "source_file" | "declaration_list" => {
                    let mut attributed = false;
                    for item in children(scope) {
                        match item.kind() {
                            "use_declaration" => {
                                if attributed {
                                    if calls::walk(item)
                                        .any(|(node, _)| node.kind() == "use_wildcard")
                                    {
                                        return None;
                                    }
                                    self.mask(item);
                                } else {
                                    self.import(
                                        item.child_by_field_name("argument")?,
                                        None,
                                        scope.start_byte(),
                                        0,
                                    )?;
                                }
                            }
                            "let_declaration" if item.end_byte() <= reference.start_byte() => {
                                self.mask(item.child_by_field_name("pattern")?);
                            }
                            "extern_crate_declaration" => self.mask(item),
                            _ if item.kind().ends_with("_item") => {
                                if let Some(name) = item.child_by_field_name("name") {
                                    self.mask(name);
                                }
                            }
                            _ => {}
                        }
                        attributed = item.kind() == "attribute_item";
                    }
                    // Items from the containing module do not enter a child module's scope.
                    if scope.kind() == "source_file"
                        || scope.parent().is_some_and(|item| item.kind() == "mod_item")
                    {
                        return Some(());
                    }
                }
                "function_item" | "closure_expression" => {
                    for parameter in children(scope.child_by_field_name("parameters")?) {
                        self.mask(
                            parameter
                                .child_by_field_name("pattern")
                                .unwrap_or(parameter),
                        );
                    }
                }
                "for_expression" | "match_arm" => self.mask(scope.child_by_field_name("pattern")?),
                "if_expression" | "while_expression" => {
                    for (item, _) in calls::walk(scope.child_by_field_name("condition")?) {
                        if item.kind() == "let_condition"
                            && item.end_byte() <= reference.start_byte()
                        {
                            self.mask(item.child_by_field_name("pattern")?);
                        }
                    }
                }
                _ => {}
            }
        }
        None
    }
}

pub(super) fn call<'a>(source: &'a BufferSnapshot, reference: Node<'_>) -> Option<Path<'a>> {
    let mut call = reference.parent()?;
    if call.kind() == "scoped_identifier" {
        call = call.parent()?;
    }
    if calls::direct_reference(call) != Some(reference) {
        return None;
    }
    let mut path = Path::parse(source, None, call.child_by_field_name("function")?)?;
    let mut scope = Scope {
        source,
        names: BTreeMap::new(),
    };
    scope.collect(reference)?;
    let mut scope_start = reference.start_byte();
    for _ in 0..calls::MAX_DEPTH {
        if path.absolute {
            return Some(path);
        }
        let Some(import) = scope.names.get(&path.root) else {
            return Some(path);
        };
        let (start, import) = import.as_ref()?;
        // Resolve an alias where its use item was written. A nested block's
        // imports must never rewrite the origin of an outer use.
        if *start > scope_start {
            return None;
        }
        scope_start = *start;
        if import.root == path.root {
            return import.member.is_none().then_some(path);
        }
        path.root = import.root.clone();
        path.absolute = import.absolute;
        if path.member.is_none() {
            path.member = import.member.clone();
        }
    }
    None
}
