use super::{
    Binding, BufferSnapshot, Calls, Direction, Dispatch, Flow, Frame, IncompleteReason, Kind,
    Query, State, Trace,
    calls::{self, Method, Position},
    children, dispatch, function, hierarchy, identifier_text, rust_imports, typescript_imports,
};
use crate::HighlightSource;
use anyhow::{Context as _, Result, ensure};
use std::{collections::BTreeMap, ops::Range};
use tree_sitter::{Node, Tree};

enum Syntax<'a> {
    Current(Node<'a>),
    Parsed(Tree),
}

impl<'a> Syntax<'a> {
    fn from_snapshot(snapshot: &'a BufferSnapshot) -> Result<Self> {
        let language = snapshot.language().context("No data flow language")?;
        let grammar = language.grammar().context("Missing data flow grammar")?;
        // Interpolation adjusts offsets while leaving the previous syntax in place.
        if let Some(layer) = snapshot.syntax_layers().next()
            && layer.depth == 0
            && layer.language.id() == language.id()
            && !layer.node().has_changes()
            && layer.node().end_byte() == snapshot.len()
        {
            return Ok(Self::Current(layer.node()));
        }
        Ok(Self::Parsed(snapshot.as_rope().parse(grammar)?))
    }

    fn root(&self) -> Node<'_> {
        match self {
            Self::Current(root) => *root,
            Self::Parsed(tree) => tree.root_node(),
        }
    }

    fn identifier(&self, range: &Range<usize>) -> Option<Node<'_>> {
        let root = self.root();
        if range.is_empty() || range.end > root.end_byte() {
            return None;
        }
        let node = root.named_descendant_for_byte_range(range.start, range.end)?;
        (matches!(
            node.kind(),
            "identifier" | "field_identifier" | "property_identifier"
        ) && node.byte_range() == *range)
            .then_some(node)
    }
}

/// Checks a Rust call against the dependency names visible to the caller.
/// The project must separately verify the package and the unique definition.
pub fn rust_call_import(
    snapshot: &BufferSnapshot,
    reference: Range<usize>,
    allowed: &[String],
) -> bool {
    if allowed.is_empty()
        || snapshot
            .language()
            .is_none_or(|language| language.name().as_ref() != "Rust")
    {
        return false;
    }
    let Ok(tree) = Syntax::from_snapshot(snapshot) else {
        return false;
    };
    tree.identifier(&reference)
        .and_then(|name| rust_imports::call(snapshot, name))
        .is_some_and(|path| {
            path.member.is_some()
                && !matches!(path.root.as_ref(), "crate" | "self" | "super" | "Self")
                && allowed.iter().any(|name| *name == path.root)
        })
}

/// The project supplies exact permitted package entry points. A successful
/// import check still needs a unique definition with the exported name.
pub fn typescript_call_import(
    snapshot: &BufferSnapshot,
    reference: Range<usize>,
    allowed: &[String],
) -> bool {
    typescript_call_imports(snapshot, reference, allowed, &[])
}

/// TypeScript's import assignment can select a different package export
/// even when the module specifier and exported member are identical.
pub fn typescript_call_imports(
    snapshot: &BufferSnapshot,
    reference: Range<usize>,
    imports: &[String],
    requires: &[String],
) -> bool {
    if (imports.is_empty() && requires.is_empty())
        || snapshot
            .language()
            .is_none_or(|language| !matches!(language.name().as_ref(), "TypeScript" | "TSX"))
    {
        return false;
    }
    let Ok(tree) = Syntax::from_snapshot(snapshot) else {
        return false;
    };
    let module = tree.identifier(&reference).and_then(|name| {
        let call = typescript_imports::invocation(name)?;
        let scope = typescript_imports::Scope::read(snapshot, tree.root())?;
        let target = scope.call(snapshot, call)?;
        (target.reference == name).then_some(target.module?)
    });
    module.is_some_and(|module| {
        let allowed = if module
            .parent()
            .is_some_and(|parent| parent.kind() == "import_require_clause")
        {
            requires
        } else {
            imports
        };
        let quoted = identifier_text(snapshot, module);
        let Some(package) = quoted.get(1..quoted.len().saturating_sub(1)) else {
            return false;
        };
        !package.starts_with(['.', '#'])
            && !package.contains(['\\', ':'])
            && !package
                .split('/')
                .any(|part| matches!(part, "" | "." | ".."))
            && allowed.iter().any(|name| name == package)
    })
}

/// JDT may return a reference spanning the method name and its argument list.
/// Never shorten a selection belonging to a qualifier, another call or a partial token.
pub fn dispatch_reference(
    snapshot: &BufferSnapshot,
    selection: Range<usize>,
) -> Option<Range<usize>> {
    if snapshot.language()?.name().as_ref() != "Java"
        || selection.is_empty()
        || selection.end > snapshot.len()
    {
        return None;
    }
    let tree = Syntax::from_snapshot(snapshot).ok()?;
    let name = tree
        .root()
        .named_descendant_for_byte_range(selection.start, selection.start + 1)?;
    let call = name.parent()?;
    if call.has_error()
        || call.descendant_count() > calls::MAX_NODES
        || dispatch::instance(call)?.1 != name
        || name.start_byte() != selection.start
        || (name.end_byte() != selection.end && call.end_byte() != selection.end)
    {
        return None;
    }
    Some(name.byte_range())
}

fn enclosing_method(mut node: Node<'_>) -> Option<Node<'_>> {
    while !function(node) {
        node = node.parent()?;
    }
    Some(node)
}

fn syntax_trees(
    documents: &[BufferSnapshot],
    indices: impl Iterator<Item = usize>,
) -> Result<BTreeMap<usize, Syntax<'_>>> {
    let source = documents.first().context("Missing data flow document")?;
    let name = source.language().context("No data flow language")?.name();
    let typescript = matches!(name.as_ref(), "TypeScript" | "TSX");
    ensure!(
        typescript || matches!(name.as_ref(), "Rust" | "Java"),
        "Unsupported data flow language"
    );
    let mut trees = BTreeMap::from([(0, Syntax::from_snapshot(source)?)]);
    for document in indices {
        if let std::collections::btree_map::Entry::Vacant(entry) = trees.entry(document)
            && let Some(snapshot) = documents.get(document)
            && let Some(language) = snapshot.language()
            && (language.name() == name
                || typescript && matches!(language.name().as_ref(), "TypeScript" | "TSX"))
            && let Ok(tree) = Syntax::from_snapshot(snapshot)
        {
            entry.insert(tree);
        }
    }
    Ok(trees)
}

fn dispatch_documents(candidate: &Dispatch) -> [usize; 3] {
    [
        candidate.definition.caller,
        candidate.definition.callee,
        candidate.implementation,
    ]
}

impl<'a> Flow<'a> {
    fn new(document: usize, source: &'a BufferSnapshot, calls: Calls<'a>) -> Self {
        let language = source.language().map(|language| language.name());
        Self {
            document,
            source,
            queries: BTreeMap::new(),
            annotations: BTreeMap::new(),
            rust: language
                .as_ref()
                .is_some_and(|name| name.as_ref() == "Rust"),
            typescript: language
                .as_ref()
                .is_some_and(|name| matches!(name.as_ref(), "TypeScript" | "TSX")),
            state: State::default(),
            vertices: Vec::new(),
            edges: 0,
            owner: None,
            frame: Frame::default(),
            calls,
            sites: Vec::new(),
        }
    }
}

#[derive(Default)]
struct ReadAnnotations {
    methods: BTreeMap<Position, BTreeMap<Position, (Range<usize>, bool)>>,
}

impl ReadAnnotations {
    fn annotation<'a>(
        &mut self,
        source: &BufferSnapshot,
        method: Method<'a>,
        read: Node<'a>,
        receiver: bool,
    ) -> Option<Node<'a>> {
        let document = method.document;
        let key = Position::new(document, method.node.byte_range());
        // A reverse lookup starts inside the implementation. Reuse the evaluator
        // before adding a caller, including its shadowing and method-write rules.
        let reads = self.methods.entry(key).or_insert_with(|| {
            if calls::walk(method.node).any(|(_, depth)| depth > 96) {
                return BTreeMap::new();
            }
            let mut calls = Calls::default();
            calls.dispatch_enabled = true;
            let mut flow = Flow::new(document, source, calls);
            flow.evaluate_method(method.node);
            flow.annotations
                .into_iter()
                .filter_map(|(index, annotation)| {
                    let vertex = flow.vertices.get(index)?;
                    (vertex.kind == Kind::Read).then(|| {
                        (
                            Position::new(document, vertex.range.clone()),
                            (annotation.range, annotation.receiver),
                        )
                    })
                })
                .collect()
        });
        let (range, valid_receiver) = reads.get(&Position::new(document, read.byte_range()))?;
        if receiver && !valid_receiver {
            return None;
        }
        let node = method
            .node
            .named_descendant_for_byte_range(range.start, range.end)?;
        (node.byte_range() == *range).then_some(node)
    }
}

fn resolve_dispatch<'a>(
    trees: &'a BTreeMap<usize, Syntax<'_>>,
    candidate: &'a Dispatch,
    annotations: &mut ReadAnnotations,
    proof: &mut hierarchy::Proof<'a>,
) -> Option<(Method<'a>, dispatch::Candidate<'a>, bool)> {
    let binding = &candidate.definition;
    let reference = trees.get(&binding.caller)?.identifier(&binding.reference)?;
    let declaration = trees
        .get(&binding.callee)?
        .identifier(&binding.declaration)?;
    let implementation = trees
        .get(&candidate.implementation)?
        .identifier(&candidate.method)?;
    let caller = Method {
        document: binding.caller,
        node: enclosing_method(reference)?,
    };
    let source = proof.documents.get(binding.caller)?;
    let target = dispatch::resolve(
        proof,
        candidate,
        caller.node,
        reference,
        declaration,
        implementation,
        |read, receiver| annotations.annotation(source, caller, read, receiver),
    )?;
    let has_default = declaration.parent()?.child_by_field_name("body").is_some();
    Some((caller, target, has_default))
}

/// Returns the next unresolved type references for this call and implementation.
/// Each pair selects a type name in the supplied snapshot, never a method call.
pub fn dispatch_type_queries(
    documents: &[BufferSnapshot],
    candidate: &Dispatch,
    type_bindings: &[Binding],
) -> Result<super::DispatchTypeQueries> {
    if type_bindings.len() > hierarchy::MAX_BINDINGS {
        return Ok(super::DispatchTypeQueries::default());
    }
    let indices = dispatch_documents(candidate)
        .into_iter()
        .chain(type_bindings.iter().map(|binding| binding.callee));
    let trees = syntax_trees(documents, indices)?;
    let mut proof = hierarchy::Proof::new(
        documents,
        trees
            .iter()
            .map(|(&document, syntax)| (document, syntax.root())),
        type_bindings,
    );
    resolve_dispatch(
        &trees,
        candidate,
        &mut ReadAnnotations::default(),
        &mut proof,
    );
    Ok(super::DispatchTypeQueries {
        direct_parent: proof.direct_parent,
        references: proof.queries,
    })
}

/// Document zero owns the selected byte offset. Reuse the document order when
/// adding resolved calls and deduplicate lookups across rounds in the project.
pub fn trace_linked(
    documents: &[BufferSnapshot],
    offset: usize,
    direction: Direction,
    bindings: &[Binding],
) -> Result<(Trace, Vec<Query>)> {
    trace_inner(documents, offset, direction, bindings, None, &[])
}

/// Dispatch candidates must be provided separately from unique direct calls.
/// Pass an empty candidate slice on the first round to discover instance calls.
pub fn trace_with_dispatch(
    documents: &[BufferSnapshot],
    offset: usize,
    direction: Direction,
    bindings: &[Binding],
    dispatches: &[Dispatch],
) -> Result<(Trace, Vec<Query>)> {
    trace_with_dispatch_evidence(documents, offset, direction, bindings, dispatches, &[])
}

/// Type references prove ancestry only. They cannot create calls, return sites
/// or value-flow vertices in intermediate documents.
pub fn trace_with_dispatch_evidence(
    documents: &[BufferSnapshot],
    offset: usize,
    direction: Direction,
    bindings: &[Binding],
    dispatches: &[Dispatch],
    type_bindings: &[Binding],
) -> Result<(Trace, Vec<Query>)> {
    trace_inner(
        documents,
        offset,
        direction,
        bindings,
        Some(dispatches),
        type_bindings,
    )
}

fn trace_inner(
    documents: &[BufferSnapshot],
    offset: usize,
    direction: Direction,
    bindings: &[Binding],
    dispatches: Option<&[Dispatch]>,
    type_bindings: &[Binding],
) -> Result<(Trace, Vec<Query>)> {
    let source = documents.first().context("Missing data flow document")?;
    ensure!(
        offset <= source.len() && source.clip_offset(offset, text::Bias::Left) == offset,
        "Invalid data flow position"
    );
    let mut calls = Calls::default();
    calls.dispatch_enabled = dispatches.is_some();
    let dispatches = dispatches.unwrap_or_default();
    // Never infer uniqueness from the first N of a longer list of definitions.
    let over_limit = bindings.len().saturating_add(dispatches.len()) > calls::MAX_SITES;
    if over_limit {
        calls.reasons.insert(IncompleteReason::TraversalLimit);
    }
    let valid_types = type_bindings.len() <= hierarchy::MAX_BINDINGS;
    let mut indices = Vec::new();
    if !over_limit {
        indices.extend(
            bindings
                .iter()
                .flat_map(|binding| [binding.caller, binding.callee]),
        );
        if valid_types {
            indices.extend(dispatches.iter().flat_map(dispatch_documents));
            indices.extend(type_bindings.iter().map(|binding| binding.callee));
        }
    }
    let trees = syntax_trees(documents, indices.into_iter())?;
    let root = trees.get(&0).context("Missing data flow syntax")?;
    let method = enclosing_method(
        root.root()
            .named_descendant_for_byte_range(offset, offset)
            .context("Select a local variable or parameter")?,
    )
    .context("No enclosing method")?;
    ensure!(!method.has_error(), "Incomplete method syntax");
    ensure!(
        method.child_by_field_name("body").is_some(),
        "Missing method body"
    );
    if !over_limit {
        let mut unique = BTreeMap::new();
        for binding in bindings {
            let key = Position::new(binding.caller, binding.reference.clone());
            let candidate = unique.entry(key).or_insert(Some(binding));
            if *candidate != Some(binding) {
                *candidate = None;
            }
        }
        let mut annotations = ReadAnnotations::default();
        let mut branches = BTreeMap::<_, Vec<&Dispatch>>::new();
        for candidate in dispatches {
            let binding = &candidate.definition;
            let key = Position::new(binding.caller, binding.reference.clone());
            let group = branches.entry(key).or_default();
            if !group.contains(&candidate) {
                group.push(candidate);
            }
        }
        for (key, group) in branches {
            // Validate the entire declaration set before looking at any individual
            // implementation. Filtering invalid results must never remove ambiguity.
            calls.reject(key);
            if unique.remove(&key).is_some()
                || !valid_types
                || group
                    .windows(2)
                    .any(|pair| matches!(pair, [a, b] if a.definition != b.definition))
            {
                calls.reasons.insert(if valid_types {
                    IncompleteReason::AmbiguousDefinition
                } else {
                    IncompleteReason::TraversalLimit
                });
                continue;
            }
            for candidate in group {
                let mut proof = hierarchy::Proof::new(
                    documents,
                    trees
                        .iter()
                        .map(|(&document, syntax)| (document, syntax.root())),
                    type_bindings,
                );
                if let Some((caller, target, has_default)) =
                    resolve_dispatch(&trees, candidate, &mut annotations, &mut proof)
                {
                    // Inherited behavior may run without an override. The declaration
                    // is not itself evidence of a returned implementation.
                    if has_default {
                        calls.reasons.insert(IncompleteReason::OpenDispatch);
                    }
                    if !proof.queries.is_empty() {
                        calls.reasons.insert(IncompleteReason::UnverifiedType);
                    }
                    calls.branch(key, caller, target);
                } else {
                    calls.reasons.insert(proof.failure_reason());
                }
            }
        }
        for (key, candidate) in unique {
            let pair = candidate.and_then(|binding| {
                resolve(
                    binding,
                    documents,
                    trees.get(&binding.caller)?,
                    trees.get(&binding.callee)?,
                    &mut calls,
                )
            });
            if let Some((caller, callee)) = pair {
                calls.link(key, caller, callee);
            } else {
                calls.reject(key);
            }
        }
    }
    let mut flow = Flow::new(0, source, calls);
    flow.build(method, documents);
    if flow.vertices.is_empty() && !flow.calls.reasons.is_empty() {
        return Ok((Trace::new(Vec::new(), flow.calls.reasons), Vec::new()));
    }
    flow.follow(offset, direction)
}

fn resolve<'a>(
    binding: &Binding,
    documents: &'a [BufferSnapshot],
    caller: &'a Syntax<'_>,
    callee: &'a Syntax<'_>,
    calls: &mut Calls<'a>,
) -> Option<(Method<'a>, Method<'a>)> {
    let reference = caller.identifier(&binding.reference)?;
    let declaration = callee.identifier(&binding.declaration)?;
    let program = caller.root();
    let mut call = reference.parent()?;
    if matches!(call.kind(), "scoped_identifier" | "member_expression") {
        call = call.parent()?;
    }
    let caller = enclosing_method(call)?;
    let callee = declaration.parent()?;
    if caller.has_error()
        || callee.has_error()
        || caller.descendant_count() > calls::MAX_NODES
        || callee.descendant_count() > calls::MAX_NODES
        || callee.child_by_field_name("name") != Some(declaration)
        || calls::direct_arity(callee)? != children(call.child_by_field_name("arguments")?).count()
    {
        return None;
    }

    let caller_source = documents.get(binding.caller)?;
    let callee_source = documents.get(binding.callee)?;
    let target = identifier_text(callee_source, declaration);
    if callee.kind() == "function_declaration" {
        let imported = calls
            .typescript_scope(binding.caller, caller_source, program)?
            .call(caller_source, call)?;
        if imported.reference != reference || imported.name != target {
            return None;
        }
    } else if calls::direct_reference(call) != Some(reference) {
        return None;
    } else if callee.kind() == "function_item" {
        if rust_imports::call(caller_source, reference)?.name() != target {
            return None;
        }
    } else if identifier_text(caller_source, reference) != target {
        return None;
    }
    if let Some(object) = call.child_by_field_name("object") {
        let class = callee.parent()?.parent()?.child_by_field_name("name")?;
        if identifier_text(caller_source, object) != identifier_text(callee_source, class) {
            return None;
        }
    }
    Some((
        Method {
            document: binding.caller,
            node: caller,
        },
        Method {
            document: binding.callee,
            node: callee,
        },
    ))
}
