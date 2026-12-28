use super::{
    Binding, BufferSnapshot, Dispatch,
    calls::{self, Position},
    children, identifier_text,
};
use std::{borrow::Cow, collections::BTreeMap, ops::Range};
use tree_sitter::Node;

pub(super) const MAX_BINDINGS: usize = 64;
const MAX_DEPTH: usize = 12;
const MAX_DECLARATIONS: usize = 32;
const MAX_EDGES: usize = 64;
const MAX_PATHS: usize = 64;

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Class,
    Interface,
}

#[derive(Clone, Copy)]
struct Declaration<'a> {
    document: usize,
    node: Node<'a>,
    name: Node<'a>,
    kind: Kind,
}

impl<'a> Declaration<'a> {
    fn new(document: usize, node: Node<'a>) -> Option<Self> {
        let name = node.child_by_field_name("name")?;
        let kind = match node.kind() {
            "class_declaration" | "abstract_class_declaration" => Kind::Class,
            "interface_declaration" => Kind::Interface,
            _ => return None,
        };
        if !matches!(name.kind(), "identifier" | "type_identifier") || name.is_missing() {
            return None;
        }
        Some(Self {
            document,
            node,
            name,
            kind,
        })
    }

    fn key(self) -> Position {
        Position::new(self.document, self.name.byte_range())
    }

    fn parents(self) -> Option<Vec<(Kind, Node<'a>)>> {
        let mut parents = Vec::new();
        for clause in children(self.node) {
            if clause.is_error() || clause.is_missing() {
                return None;
            }
            if matches!(
                clause.kind(),
                "superclass"
                    | "super_interfaces"
                    | "extends_interfaces"
                    | "extends_type_clause"
                    | "class_heritage"
            ) && (clause.has_error() || clause.descendant_count() > calls::MAX_NODES)
            {
                return None;
            }
            match clause.kind() {
                "superclass" if self.kind == Kind::Class => {
                    parents.push((Kind::Class, children(clause).next()?));
                }
                "super_interfaces" | "extends_interfaces" => {
                    let list = children(clause).find(|child| child.kind() == "type_list")?;
                    parents.extend(children(list).map(|name| (Kind::Interface, name)));
                }
                "extends_type_clause" if self.kind == Kind::Interface => {
                    parents.extend(children(clause).map(|name| (Kind::Interface, name)));
                }
                "class_heritage" if self.kind == Kind::Class => {
                    for item in children(clause) {
                        match item.kind() {
                            "extends_clause" if children(item).count() == 1 => {
                                parents.push((Kind::Class, item.child_by_field_name("value")?));
                            }
                            "implements_clause" => {
                                parents.extend(children(item).map(|name| (Kind::Interface, name)));
                            }
                            _ => return None,
                        }
                    }
                }
                _ => continue,
            }
            if parents.len() > MAX_EDGES {
                return None;
            }
        }
        Some(parents)
    }
}

fn type_declaration(node: Node<'_>) -> bool {
    matches!(
        node.kind(),
        "class_declaration"
            | "abstract_class_declaration"
            | "interface_declaration"
            | "type_alias_declaration"
            | "enum_declaration"
            | "record_declaration"
            | "annotation_type_declaration"
            | "internal_module"
    )
}

fn unshadowed(source: &BufferSnapshot, reference: Node<'_>, spelling: &str) -> Option<()> {
    let mut current = reference;
    for _ in 0..=96 {
        current = current.parent()?;
        if current.kind() == "program" {
            return Some(());
        }
        if let Some(parameters) = current.child_by_field_name("type_parameters") {
            for parameter in children(parameters) {
                let name = parameter.child_by_field_name("name").or_else(|| {
                    children(parameter).find(|child| child.kind() == "type_identifier")
                })?;
                if identifier_text(source, name) == spelling {
                    return None;
                }
            }
        }
        if matches!(
            current.kind(),
            "block" | "statement_block" | "class_body" | "interface_body"
        ) {
            if current.child_count() as usize > calls::MAX_NODES {
                return None;
            }
            for item in children(current).filter(|item| type_declaration(*item)) {
                if identifier_text(source, item.child_by_field_name("name")?) == spelling {
                    return None;
                }
            }
        }
    }
    None
}

#[derive(Clone, Copy)]
enum Symbol<'a> {
    Declared(Declaration<'a>),
    Imported,
    Ambiguous,
}

impl<'a> Symbol<'a> {
    fn declaration(self) -> Option<Declaration<'a>> {
        match self {
            Self::Declared(declaration) => Some(declaration),
            Self::Imported | Self::Ambiguous => None,
        }
    }
}

type Scope<'a> = BTreeMap<Cow<'a, str>, Symbol<'a>>;

fn scope<'a>(source: &'a BufferSnapshot, document: usize, root: Node<'a>) -> Option<Scope<'a>> {
    if root.child_count() as usize > calls::MAX_NODES {
        return None;
    }
    let mut types = BTreeMap::new();
    let mut register = |name: Node<'a>, symbol| {
        types
            .entry(identifier_text(source, name))
            .and_modify(|entry| *entry = Symbol::Ambiguous)
            .or_insert(symbol);
    };
    for item in children(root) {
        if item.kind() == "import_statement" {
            if item.descendant_count() > calls::MAX_NODES {
                return None;
            }
            for (part, _) in calls::walk(item) {
                match part.kind() {
                    "import_specifier" => {
                        let original = part.child_by_field_name("name")?;
                        let local = part.child_by_field_name("alias").unwrap_or(original);
                        let symbol = if identifier_text(source, local)
                            == identifier_text(source, original)
                        {
                            Symbol::Imported
                        } else {
                            Symbol::Ambiguous
                        };
                        register(local, symbol);
                    }
                    "namespace_import" => register(children(part).next()?, Symbol::Ambiguous),
                    "identifier" if part.parent()?.kind() == "import_clause" => {
                        register(part, Symbol::Ambiguous);
                    }
                    _ => {}
                }
            }
            continue;
        }
        let declaration = if item.kind() == "export_statement" {
            let Some(declaration) = item.child_by_field_name("declaration") else {
                continue;
            };
            declaration
        } else {
            item
        };
        if type_declaration(declaration) {
            let name = declaration.child_by_field_name("name")?;
            let symbol = Declaration::new(document, declaration)
                .map(Symbol::Declared)
                .unwrap_or(Symbol::Ambiguous);
            register(name, symbol);
        }
    }
    Some(types)
}

#[derive(Clone, Copy)]
struct Route<'a> {
    declaration: Declaration<'a>,
    receiver: Option<Position>,
    direct: Option<Position>,
}

#[derive(Clone, Copy, Default)]
struct Paths {
    reaches_declaration: bool,
    through_receiver: bool,
    depth: usize,
    count: usize,
}

pub(super) struct Proof<'a> {
    pub(super) documents: &'a [BufferSnapshot],
    roots: BTreeMap<usize, Node<'a>>,
    scopes: BTreeMap<usize, Scope<'a>>,
    bindings: BTreeMap<Position, Option<&'a Binding>>,
    pub(super) queries: Vec<(usize, Range<usize>)>,
    // A vacant result marks an ancestor of the active path. Completed entries
    // can be shared by both sides of a diamond without revisiting their parents.
    paths: BTreeMap<Position, Option<Paths>>,
    edges: usize,
}

impl<'a> Proof<'a> {
    pub(super) fn new(
        documents: &'a [BufferSnapshot],
        roots: impl Iterator<Item = (usize, Node<'a>)>,
        type_bindings: &'a [Binding],
    ) -> Self {
        let mut bindings = BTreeMap::new();
        for binding in type_bindings {
            let key = Position::new(binding.caller, binding.reference.clone());
            let unique = bindings.entry(key).or_insert(Some(binding));
            if *unique != Some(binding) {
                *unique = None;
            }
        }
        Self {
            documents,
            roots: roots.collect(),
            scopes: BTreeMap::new(),
            bindings,
            queries: Vec::new(),
            paths: BTreeMap::new(),
            edges: 0,
        }
    }

    fn local(&mut self, document: usize, spelling: &str) -> Option<Symbol<'a>> {
        if let std::collections::btree_map::Entry::Vacant(entry) = self.scopes.entry(document) {
            entry.insert(scope(
                self.documents.get(document)?,
                document,
                *self.roots.get(&document)?,
            )?);
        }
        // An undeclared name may be imported implicitly. Only a unique type
        // binding or the original direct dispatch can then establish its owner.
        let symbol = self
            .scopes
            .get(&document)?
            .get(spelling)
            .copied()
            .unwrap_or(Symbol::Imported);
        (!matches!(symbol, Symbol::Ambiguous)).then_some(symbol)
    }

    fn resolve(
        &mut self,
        document: usize,
        reference: Node<'a>,
        direct: Option<Declaration<'a>>,
    ) -> Option<Option<Declaration<'a>>> {
        if !matches!(reference.kind(), "type_identifier" | "identifier") || reference.is_missing() {
            return None;
        }
        let source = self.documents.get(document)?;
        let spelling = identifier_text(source, reference);
        unshadowed(source, reference, &spelling)?;
        let local = self.local(document, &spelling)?.declaration();
        let key = Position::new(document, reference.byte_range());
        let target = if let Some(binding) = self.bindings.get(&key) {
            let binding = (*binding)?;
            let target = self.local(binding.callee, &spelling)?.declaration()?;
            if target.name.byte_range() != binding.declaration
                || local.is_some_and(|declaration| declaration.key() != target.key())
            {
                return None;
            }
            Some(target)
        } else {
            local.or(direct)
        };
        if let (Some(target), Some(expected)) = (target, direct)
            && target.key() != expected.key()
        {
            return None;
        }
        Some(target)
    }

    pub(super) fn verify(
        &mut self,
        dispatch: &Dispatch,
        annotation: Node<'a>,
        base: Node<'a>,
        owner: Node<'a>,
    ) -> Option<()> {
        let binding = &dispatch.definition;
        let declaration = Declaration::new(binding.callee, base)?;
        let implementation = Declaration::new(dispatch.implementation, owner)?;
        let name = identifier_text(self.documents.get(binding.callee)?, declaration.name);
        let source = self.documents.get(dispatch.implementation)?;
        let implementation_name = identifier_text(source, implementation.name);
        if declaration.key() == implementation.key()
            || self.local(binding.callee, &name)?.declaration()?.key() != declaration.key()
            || self
                .local(dispatch.implementation, &implementation_name)?
                .declaration()?
                .key()
                != implementation.key()
            || base.child_by_field_name("type_parameters").is_some()
        {
            return None;
        }
        // A direct declaration + implementation pair already identifies the
        // immediate parent. Keep checking available parallel paths for conflicts.
        let direct = if identifier_text(self.documents.get(binding.caller)?, annotation) == name {
            implementation
                .parents()?
                .into_iter()
                .find_map(|(kind, parent)| {
                    (kind == declaration.kind
                        && matches!(parent.kind(), "identifier" | "type_identifier")
                        && identifier_text(source, parent) == name)
                        .then(|| Position::new(implementation.document, parent.byte_range()))
                })
        } else {
            None
        };
        let receiver = self.resolve(binding.caller, annotation, direct.map(|_| declaration))?;
        if receiver.is_none() {
            self.queries.push((binding.caller, annotation.byte_range()));
        }
        let route = Route {
            declaration,
            receiver: receiver.map(Declaration::key),
            direct,
        };
        let paths = self.visit(implementation, route, 0, direct.is_some())?;
        paths.through_receiver.then_some(())
    }

    fn visit(
        &mut self,
        current: Declaration<'a>,
        route: Route<'a>,
        depth: usize,
        known_only: bool,
    ) -> Option<Paths> {
        let key = current.key();
        if let Some(paths) = self.paths.get(&key) {
            let paths = (*paths)?;
            return (depth + paths.depth <= MAX_DEPTH).then_some(paths);
        }
        if depth > MAX_DEPTH
            || self.paths.len() >= MAX_DECLARATIONS
            || (depth != 0 || route.direct.is_none())
                && current
                    .node
                    .child_by_field_name("type_parameters")
                    .is_some()
        {
            return None;
        }
        self.paths.insert(key, None);
        let mut paths = Paths {
            reaches_declaration: key == route.declaration.key(),
            ..Paths::default()
        };
        let known_only = known_only || paths.reaches_declaration;
        let parents = current.parents()?;
        self.edges += parents.len();
        if self.edges > MAX_EDGES || depth == MAX_DEPTH && !parents.is_empty() {
            return None;
        }
        for (kind, reference) in parents {
            let direct =
                route.direct == Some(Position::new(current.document, reference.byte_range()));
            // An unrelated generic superclass may coexist with a directly
            // implemented non-generic interface. It cannot prove an edge.
            let generic = reference.kind() == "generic_type";
            let reference = if generic && known_only {
                children(reference).next()?
            } else {
                reference
            };
            let Some(parent) = self.resolve(
                current.document,
                reference,
                direct.then_some(route.declaration),
            )?
            else {
                if !known_only {
                    self.queries
                        .push((current.document, reference.byte_range()));
                }
                continue;
            };
            if parent.kind != kind || generic {
                return None;
            }
            let branch = self.visit(parent, route, depth + 1, known_only)?;
            paths.reaches_declaration |= branch.reaches_declaration;
            paths.through_receiver |= branch.through_receiver;
            paths.depth = paths.depth.max(branch.depth + 1);
            paths.count += branch.count;
            if paths.count > MAX_PATHS {
                return None;
            }
        }
        paths.through_receiver |= route.receiver == Some(key) && paths.reaches_declaration;
        paths.count = paths.count.max(1);
        self.paths.insert(key, Some(paths));
        Some(paths)
    }
}
