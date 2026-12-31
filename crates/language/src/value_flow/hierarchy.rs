use super::{
    Binding, BufferSnapshot, Dispatch, IncompleteReason,
    calls::{self, Position},
    children, identifier_text,
    substitution::{Environment, Reference, Substitution, Type, parameters},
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
    Trait,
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
            "trait_item" => Kind::Trait,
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

    fn parents(self, failure: &mut IncompleteReason) -> Option<Vec<(Kind, Node<'a>)>> {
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
            ) {
                if clause.descendant_count() > calls::MAX_NODES {
                    *failure = IncompleteReason::TraversalLimit;
                    return None;
                }
                if clause.has_error() {
                    return None;
                }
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
                            "extends_clause" => parents.push((Kind::Class, item)),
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
                *failure = IncompleteReason::TraversalLimit;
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
            | "trait_item"
            | "struct_item"
            | "enum_item"
            | "type_item"
            | "union_item"
    )
}

fn unshadowed(source: &BufferSnapshot, reference: Node<'_>, spelling: &str) -> Option<()> {
    let mut current = reference;
    for _ in 0..=96 {
        current = current.parent()?;
        if matches!(current.kind(), "program" | "source_file") {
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
    JavaImport(Node<'a>),
    Ambiguous,
}

impl<'a> Symbol<'a> {
    fn declaration(self) -> Option<Declaration<'a>> {
        match self {
            Self::Declared(declaration) => Some(declaration),
            Self::Imported | Self::JavaImport(_) | Self::Ambiguous => None,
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
        if item.kind() == "import_declaration"
            && !calls::token(item, "static")
            && !calls::token(item, "asterisk")
            && let Some(path) = children(item).find(|part| part.kind() == "scoped_identifier")
        {
            register(path.child_by_field_name("name")?, Symbol::JavaImport(path));
            continue;
        }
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
    pub(super) direct_parent: bool,
    // A vacant result marks an ancestor of the active path. Completed entries
    // can be shared by both sides of a diamond without revisiting their parents.
    paths: BTreeMap<Position, Option<(Paths, Vec<Type>)>>,
    failure: IncompleteReason,
    substitution: Substitution,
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
            direct_parent: false,
            paths: BTreeMap::new(),
            failure: IncompleteReason::UnverifiedType,
            substitution: Substitution::default(),
            edges: 0,
        }
    }

    pub(super) fn failure_reason(&self) -> IncompleteReason {
        if self.substitution.exhausted {
            IncompleteReason::TraversalLimit
        } else {
            self.failure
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
        if matches!(symbol, Symbol::Ambiguous) {
            self.failure = IncompleteReason::AmbiguousDefinition;
            return None;
        }
        Some(symbol)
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
            let Some(binding) = *binding else {
                self.failure = IncompleteReason::AmbiguousDefinition;
                return None;
            };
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

    fn platform(&mut self, document: usize, name: Node<'a>) -> Option<Option<String>> {
        let source = self.documents.get(document)?;
        if source.language()?.name().as_ref() != "Java"
            || self
                .bindings
                .contains_key(&Position::new(document, name.byte_range()))
        {
            return Some(None);
        }
        let spelling = identifier_text(source, name);
        unshadowed(source, name, &spelling)?;
        let platform = match self.local(document, &spelling)? {
            Symbol::JavaImport(path) => {
                let path = identifier_text(source, path);
                path.starts_with("java.").then(|| path.into_owned())
            }
            Symbol::Imported
                if matches!(
                    spelling.as_ref(),
                    "String"
                        | "Integer"
                        | "Long"
                        | "Short"
                        | "Byte"
                        | "Character"
                        | "Boolean"
                        | "Double"
                        | "Float"
                        | "Object"
                        | "Number"
                        | "Void"
                ) =>
            {
                if children(*self.roots.get(&document)?).any(|item| {
                    item.kind() == "import_declaration" && calls::token(item, "asterisk")
                }) {
                    return None;
                }
                Some(format!("java.lang.{spelling}"))
            }
            _ => None,
        };
        Some(platform)
    }

    fn arguments(
        &mut self,
        document: usize,
        reference: Reference<'a>,
        environment: &Environment,
        concrete: bool,
        depth: usize,
    ) -> Option<Vec<Type>> {
        reference
            .arguments
            .into_iter()
            .flat_map(children)
            .map(|node| self.term(document, node, environment, concrete, depth + 1))
            .collect()
    }

    fn term(
        &mut self,
        document: usize,
        node: Node<'a>,
        environment: &Environment,
        concrete: bool,
        depth: usize,
    ) -> Option<Type> {
        self.substitution.charge(depth)?;
        let source = self.documents.get(document)?;
        if matches!(
            node.kind(),
            "primitive_type"
                | "unit_type"
                | "integral_type"
                | "floating_point_type"
                | "boolean_type"
                | "void_type"
                | "predefined_type"
        ) {
            let name = identifier_text(source, node);
            if node.kind() == "predefined_type"
                && !matches!(
                    name.as_ref(),
                    "number" | "bigint" | "boolean" | "string" | "void"
                )
            {
                return None;
            }
            return Some(Type::Builtin(name.into_owned(), Vec::new()));
        }
        let reference = Reference::parse(node)?;
        let name = identifier_text(source, reference.name);
        if let Some(variable) = environment.get(name.as_ref()) {
            if reference.arguments.is_some() {
                return None;
            }
            return self.substitution.expand(variable, depth, concrete);
        }
        if source.language()?.name().as_ref() == "Rust" {
            return None;
        }
        let arguments = self.arguments(document, reference, environment, concrete, depth)?;
        if let Some(platform) = self.platform(document, reference.name)? {
            let arity = match platform.as_str() {
                "java.util.Map" | "java.util.HashMap" | "java.util.TreeMap" => 2,
                "java.util.List"
                | "java.util.Set"
                | "java.util.HashSet"
                | "java.util.ArrayList"
                | "java.util.Optional"
                | "java.util.Collection"
                | "java.util.Iterator"
                | "java.lang.Iterable"
                | "java.lang.Class"
                | "java.lang.Comparable" => 1,
                "java.lang.String"
                | "java.lang.Integer"
                | "java.lang.Long"
                | "java.lang.Short"
                | "java.lang.Byte"
                | "java.lang.Character"
                | "java.lang.Boolean"
                | "java.lang.Double"
                | "java.lang.Float"
                | "java.lang.Object"
                | "java.lang.Number"
                | "java.lang.Void" => 0,
                _ => return None,
            };
            return (arguments.len() == arity).then_some(Type::Builtin(platform, arguments));
        }
        let Some(declaration) = self.resolve(document, reference.name, None)? else {
            self.queries.push((document, reference.name.byte_range()));
            return None;
        };
        let parameters = parameters(
            self.documents.get(declaration.document)?,
            declaration.document,
            declaration.node,
        )?;
        (parameters.len() == arguments.len()).then(|| Type::Nominal(declaration.key(), arguments))
    }

    pub(super) fn project(
        &mut self,
        document: usize,
        node: Node<'a>,
        environment: &Environment,
    ) -> Option<Type> {
        self.term(document, node, environment, true, 0)
    }

    pub(super) fn environment(&self, document: usize, owner: Node<'a>) -> Option<Environment> {
        let key = Position::new(document, owner.child_by_field_name("name")?.byte_range());
        let (_, arguments) = self.paths.get(&key)?.as_ref()?;
        let parameters = parameters(self.documents.get(document)?, document, owner)?;
        if parameters.len() != arguments.len() {
            return None;
        }
        Some(
            parameters
                .into_iter()
                .map(|(name, _)| name)
                .zip(arguments.iter().cloned())
                .collect(),
        )
    }

    pub(super) fn verify_trait(
        &mut self,
        dispatch: &Dispatch,
        annotation: Node<'a>,
        base: Node<'a>,
        owner: Node<'a>,
    ) -> Option<Environment> {
        let binding = &dispatch.definition;
        let declaration = Declaration::new(binding.callee, base)?;
        if declaration.kind != Kind::Trait
            || base.child_by_field_name("bounds").is_some()
            || [base, owner].into_iter().any(|node| {
                node.prev_named_sibling()
                    .is_some_and(|item| item.kind() == "attribute_item")
                    || children(node).any(|item| item.kind() == "where_clause")
            })
        {
            return None;
        }
        let receiver = Reference::parse(annotation)?;
        let implemented = Reference::parse(owner.child_by_field_name("trait")?)?;
        for (document, reference) in [
            (binding.caller, receiver),
            (dispatch.implementation, implemented),
        ] {
            match self.resolve(document, reference.name, None)? {
                Some(target) if target.key() == declaration.key() => {}
                Some(_) => return None,
                None => self.queries.push((document, reference.name.byte_range())),
            }
        }
        if !self.queries.is_empty() {
            return None;
        }
        let arguments = self.arguments(binding.caller, receiver, &Environment::new(), true, 0)?;
        let parameters = parameters(self.documents.get(binding.callee)?, binding.callee, base)?;
        if arguments.is_empty()
            || parameters.len() != arguments.len()
            || arguments
                != self.arguments(
                    dispatch.implementation,
                    implemented,
                    &Environment::new(),
                    true,
                    0,
                )?
        {
            return None;
        }
        Some(
            parameters
                .into_iter()
                .map(|(name, _)| name)
                .zip(arguments)
                .collect(),
        )
    }

    pub(super) fn verify(
        &mut self,
        dispatch: &Dispatch,
        annotation: Node<'a>,
        base: Node<'a>,
        owner: Node<'a>,
        specialized: bool,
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
        {
            return None;
        }
        let annotation = Reference::parse(annotation)?;
        // A direct declaration + implementation pair already identifies the
        // immediate parent. Keep checking available parallel paths for conflicts.
        let direct = if !specialized
            && identifier_text(self.documents.get(binding.caller)?, annotation.name) == name
        {
            implementation
                .parents(&mut self.failure)?
                .into_iter()
                .find_map(|(kind, parent)| {
                    let parent = Reference::parse(parent)?;
                    (kind == declaration.kind
                        && parent.arguments.is_none()
                        && identifier_text(source, parent.name) == name)
                        .then(|| Position::new(implementation.document, parent.name.byte_range()))
                })
        } else {
            None
        };
        self.direct_parent = direct.is_some();
        let receiver =
            self.resolve(binding.caller, annotation.name, direct.map(|_| declaration))?;
        if receiver.is_none() {
            self.queries
                .push((binding.caller, annotation.name.byte_range()));
        }
        let route = Route {
            declaration,
            receiver: receiver.map(Declaration::key),
            direct,
        };
        let arguments = parameters(source, implementation.document, owner)?
            .into_iter()
            .map(|(_, slot)| Type::Variable(slot))
            .collect();
        let paths = self.visit(implementation, route, 0, direct.is_some(), arguments)?;
        if !paths.through_receiver {
            return None;
        }
        if specialized {
            if !self.queries.is_empty() {
                return None;
            }
            let actual =
                self.arguments(binding.caller, annotation, &Environment::new(), true, 0)?;
            let (_, formal) = self.paths.get(&route.receiver?)?.as_ref()?;
            if self.substitution.unify(formal, &actual).is_none() {
                self.failure = IncompleteReason::ConflictingTypeArguments;
                return None;
            }
        }
        Some(())
    }

    fn visit(
        &mut self,
        current: Declaration<'a>,
        route: Route<'a>,
        depth: usize,
        known_only: bool,
        arguments: Vec<Type>,
    ) -> Option<Paths> {
        let key = current.key();
        if let Some(paths) = self.paths.get(&key) {
            let Some((paths, previous)) = paths else {
                self.failure = IncompleteReason::CyclicInheritance;
                return None;
            };
            if depth + paths.depth > MAX_DEPTH {
                self.failure = IncompleteReason::TraversalLimit;
                return None;
            }
            if *previous != arguments {
                self.failure = IncompleteReason::ConflictingTypeArguments;
                return None;
            }
            return Some(*paths);
        }
        if depth > MAX_DEPTH || self.paths.len() >= MAX_DECLARATIONS {
            self.failure = IncompleteReason::TraversalLimit;
            return None;
        }
        let parameters = parameters(
            self.documents.get(current.document)?,
            current.document,
            current.node,
        )?;
        if parameters.len() != arguments.len() {
            return None;
        }
        let environment = parameters
            .into_iter()
            .map(|(name, _)| name)
            .zip(arguments.iter().cloned())
            .collect();
        self.paths.insert(key, None);
        let mut paths = Paths {
            reaches_declaration: key == route.declaration.key(),
            ..Paths::default()
        };
        let known_only = known_only || paths.reaches_declaration;
        let parents = current.parents(&mut self.failure)?;
        self.edges += parents.len();
        if self.edges > MAX_EDGES || depth == MAX_DEPTH && !parents.is_empty() {
            self.failure = IncompleteReason::TraversalLimit;
            return None;
        }
        for (kind, parent) in parents {
            let reference = Reference::parse(parent)?;
            let direct =
                route.direct == Some(Position::new(current.document, reference.name.byte_range()));
            if self.platform(current.document, reference.name)?.is_some() {
                continue;
            }
            let Some(parent) = self.resolve(
                current.document,
                reference.name,
                direct.then_some(route.declaration),
            )?
            else {
                if !known_only {
                    self.queries
                        .push((current.document, reference.name.byte_range()));
                }
                continue;
            };
            if parent.kind != kind {
                return None;
            }
            let projected = self.arguments(current.document, reference, &environment, false, 0)?;
            let branch = self.visit(parent, route, depth + 1, known_only, projected)?;
            paths.reaches_declaration |= branch.reaches_declaration;
            paths.through_receiver |= branch.through_receiver;
            paths.depth = paths.depth.max(branch.depth + 1);
            paths.count += branch.count;
            if paths.count > MAX_PATHS {
                self.failure = IncompleteReason::TraversalLimit;
                return None;
            }
        }
        paths.through_receiver |= route.receiver == Some(key) && paths.reaches_declaration;
        paths.count = paths.count.max(1);
        self.paths.insert(key, Some((paths, arguments)));
        Some(paths)
    }
}
