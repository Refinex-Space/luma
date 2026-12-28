mod calls;
mod dispatch;
mod hierarchy;
mod linked;
#[cfg(test)]
mod linked_tests;
mod rust_imports;
mod substitution;
mod typescript_imports;

use crate::BufferSnapshot;
use anyhow::{Context as _, Result};
use calls::{CallSite, Calls, Frame, Primitive};
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, VecDeque},
    ops::Range,
};
use tree_sitter::Node;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Sources,
    Sinks,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Parameter,
    Binding,
    Assignment,
    Read,
    Expression,
    Return,
    Invocation,
    Call,
    Field,
    Loop,
    Unknown,
}

#[derive(Clone, Debug)]
pub struct Step {
    pub document: usize,
    pub range: Range<usize>,
    pub owner: Option<Range<usize>>,
    pub depth: usize,
    pub kind: Kind,
    pub conditional: bool,
    /// Even a single implementation reported by the service is only a possibility.
    pub dispatch: Option<Dispatch>,
    pub dispatch_owners: Option<DispatchOwners>,
}

impl Step {
    /// A step can depend on control flow, the runtime receiver, or both.
    /// `conditional` describes only control flow, even with a single candidate.
    pub fn is_possible(&self) -> bool {
        self.conditional || self.dispatch.is_some()
    }
}

/// Ordered by the explanation to show first in a compact result. Reasons may
/// survive filtering, so they must not carry source names, paths or LSP text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum IncompleteReason {
    Timeout,
    RequestLimit,
    DocumentLimit,
    ByteLimit,
    TraversalLimit,
    CyclicInheritance,
    AmbiguousDefinition,
    InaccessibleDeclaration,
    ConflictingTypeArguments,
    UnverifiedType,
    ServiceUnavailable,
    OpenDispatch,
    UnresolvedCall,
    UnresolvedValue,
}

#[derive(Clone, Debug)]
pub struct Trace {
    pub steps: Vec<Step>,
    pub incomplete: bool,
    reasons: BTreeSet<IncompleteReason>,
}

impl Trace {
    fn new(steps: Vec<Step>, reasons: BTreeSet<IncompleteReason>) -> Self {
        Self {
            steps,
            incomplete: !reasons.is_empty(),
            reasons,
        }
    }

    pub fn reasons(&self) -> &BTreeSet<IncompleteReason> {
        &self.reasons
    }

    pub fn extend_reasons(&mut self, reasons: impl IntoIterator<Item = IncompleteReason>) {
        self.reasons.extend(reasons);
        self.incomplete = !self.reasons.is_empty();
    }
}

/// A unique definition verified by the project for these exact document snapshots.
/// Both UTF-8 ranges cover just the identifier, excluding qualifiers and arguments.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Binding {
    pub caller: usize,
    pub reference: Range<usize>,
    pub callee: usize,
    pub declaration: Range<usize>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Dispatch {
    pub definition: Binding,
    pub implementation: usize,
    pub method: Range<usize>,
}

#[derive(Default)]
pub struct DispatchTypeQueries {
    /// The service resolves the method pair without an explicit type query.
    /// This edge still requires an implementation-to-declaration access check.
    pub direct_parent: bool,
    pub references: Vec<(usize, Range<usize>)>,
}

/// Type names in the declaration and implementation documents of the same dispatch.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DispatchOwners {
    pub declaration: Range<usize>,
    pub implementation: Range<usize>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Query {
    Definition {
        document: usize,
        reference: Range<usize>,
    },
    References {
        document: usize,
        declaration: Range<usize>,
    },
    Dispatch {
        document: usize,
        reference: Range<usize>,
    },
    DispatchReferences {
        document: usize,
        declaration: Range<usize>,
    },
}

pub use linked::{
    dispatch_reference, dispatch_type_queries, rust_call_import, trace_linked, trace_with_dispatch,
    trace_with_dispatch_evidence, typescript_call_import, typescript_call_imports,
};

fn function(node: Node<'_>) -> bool {
    matches!(
        node.kind(),
        "function_item"
            | "closure_expression"
            | "function_declaration"
            | "function_expression"
            | "generator_function"
            | "generator_function_declaration"
            | "arrow_function"
            | "method_definition"
            | "method_declaration"
            | "constructor_declaration"
            | "lambda_expression"
    )
}

fn children(node: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    let mut cursor = node.walk();
    let mut more = cursor.goto_first_child();
    std::iter::from_fn(move || {
        while more {
            let child = cursor.node();
            more = cursor.goto_next_sibling();
            if child.is_named() && !child.is_extra() {
                return Some(child);
            }
        }
        None
    })
}

fn identifier_text<'a>(source: &'a BufferSnapshot, node: Node<'_>) -> Cow<'a, str> {
    let mut chunks = source.text_for_range(node.byte_range());
    let spelling = chunks.next().unwrap_or_default();
    // Rust raw identifiers introduce the same binding as the unprefixed spelling.
    if spelling.len() == node.end_byte() - node.start_byte() {
        Cow::Borrowed(spelling.strip_prefix("r#").unwrap_or(spelling))
    } else {
        let mut spelling = std::iter::once(spelling).chain(chunks).collect::<String>();
        if spelling.starts_with("r#") {
            spelling.drain(..2);
        }
        Cow::Owned(spelling)
    }
}

/// Byte ranges refer to the exact snapshot supplied by the caller. A trace is
/// anchored to a single definition or use, so a later write can kill its flow.
pub fn trace(snapshot: &BufferSnapshot, offset: usize, direction: Direction) -> Result<Trace> {
    trace_linked(std::slice::from_ref(snapshot), offset, direction, &[]).map(|(trace, _)| trace)
}

#[derive(Default, Clone)]
struct State<'a> {
    // The first definition identifies a binding, independent of its spelling.
    // A masked name prevents a read from falling through to a shadowed binding.
    scopes: Vec<BTreeMap<Cow<'a, str>, Option<usize>>>,
    definitions: BTreeMap<usize, Vec<usize>>,
    wildcard_import: bool,
    conditional: bool,
    terminated: bool,
}

impl State<'_> {
    fn binding(&self, name: &str) -> Option<usize> {
        self.scopes
            .iter()
            .rev()
            .find_map(|scope| scope.get(name))
            .copied()
            .flatten()
    }

    fn leave_scope(&mut self) {
        if let Some(scope) = self.scopes.pop() {
            for binding in scope.into_values().flatten() {
                self.definitions.remove(&binding);
            }
        }
    }

    fn join(&mut self, other: Self, conditional: bool) {
        if self.terminated {
            *self = other;
            return;
        }
        if other.terminated {
            return;
        }
        self.conditional = conditional;
        for (binding, sources) in &mut self.definitions {
            if let Some(alternatives) = other.definitions.get(binding) {
                sources.extend(alternatives);
                sources.sort_unstable();
                sources.dedup();
            }
        }
    }
}

struct Vertex {
    document: usize,
    primitive: Option<Primitive>,
    range: Range<usize>,
    owner: Option<Range<usize>>,
    kind: Kind,
    conditional: bool,
    sources: Vec<Edge>,
    sinks: Vec<Edge>,
}

#[derive(Clone, Copy)]
enum Edge {
    Local(usize),
    Enter { site: usize, target: usize },
    Leave { site: usize, target: usize },
}

struct Flow<'a> {
    document: usize,
    source: &'a BufferSnapshot,
    queries: BTreeMap<usize, Query>,
    annotations: BTreeMap<usize, dispatch::Annotation<'a>>,
    rust: bool,
    typescript: bool,
    state: State<'a>,
    vertices: Vec<Vertex>,
    edges: usize,
    owner: Option<Range<usize>>,
    frame: Frame,
    calls: Calls<'a>,
    sites: Vec<CallSite<'a>>,
}

impl<'a> Flow<'a> {
    fn vertex(
        &mut self,
        node: Node<'_>,
        kind: Kind,
        inputs: impl IntoIterator<Item = usize>,
    ) -> usize {
        let id = self.vertices.len();
        match kind {
            Kind::Return => self.frame.returns.push(id),
            Kind::Parameter => self.frame.parameters.push(id),
            _ => {}
        }
        self.vertices.push(Vertex {
            document: self.document,
            primitive: Primitive::of(self.source, node, kind),
            range: node.byte_range(),
            owner: self.owner.clone(),
            kind,
            conditional: self.state.conditional,
            sources: Vec::new(),
            sinks: Vec::new(),
        });
        for input in inputs {
            self.connect(input, id);
        }
        id
    }

    fn connect(&mut self, input: usize, output: usize) {
        self.link(input, output, Edge::Local(output), Edge::Local(input));
    }

    fn link(&mut self, input: usize, output: usize, forward: Edge, reverse: Edge) {
        self.edges += 1;
        if self.edges <= 65_536 {
            if let Some(source) = self.vertices.get_mut(input) {
                source.sinks.push(forward);
            }
            if let Some(sink) = self.vertices.get_mut(output) {
                sink.sources.push(reverse);
            }
        } else {
            self.calls.reasons.insert(IncompleteReason::TraversalLimit);
        }
    }

    fn follow(&self, offset: usize, direction: Direction) -> Result<(Trace, Vec<Query>)> {
        const MAX_STEPS: usize = 256;
        let start = self
            .vertices
            .iter()
            .enumerate()
            .filter(|(_, vertex)| {
                vertex.document == 0
                    && matches!(
                        vertex.kind,
                        Kind::Parameter | Kind::Binding | Kind::Assignment | Kind::Read
                    )
                    && vertex.range.start <= offset
                    && offset <= vertex.range.end
            })
            .min_by_key(|(_, vertex)| vertex.range.end == offset)
            .map(|(index, _)| index)
            .context("Select a local variable or parameter")?;
        let mut steps = Vec::new();
        let mut queries = Vec::new();
        let mut reasons = self.calls.reasons.clone();
        let mut seen = BTreeSet::from([(start, Vec::new(), Vec::new())]);
        let mut queue = VecDeque::from([(start, Vec::new(), Vec::new(), 0, false)]);
        while let Some((index, stack, branches, depth, conditional)) = queue.pop_front() {
            if depth > 32 {
                reasons.insert(IncompleteReason::TraversalLimit);
                break;
            }
            let vertex = self.vertices.get(index).context("Invalid data flow edge")?;
            let conditional = conditional || vertex.conditional;
            let dispatch = stack
                .iter()
                .rev()
                .chain(branches.iter().rev())
                .find_map(|&site: &usize| self.sites.get(site)?.dispatch.as_ref());
            steps.push(Step {
                document: vertex.document,
                range: vertex.range.clone(),
                owner: vertex.owner.clone(),
                depth,
                kind: vertex.kind,
                conditional,
                dispatch: dispatch.map(|candidate| candidate.dispatch.clone()),
                dispatch_owners: dispatch.map(|candidate| candidate.owners.clone()),
            });
            if let Some(query) = self.queries.get(&index)
                && (vertex.kind == Kind::Call
                    || stack.is_empty()
                        && matches!(
                            (direction, vertex.kind),
                            (Direction::Sources, Kind::Parameter)
                                | (Direction::Sinks, Kind::Return)
                        ))
                && !queries.contains(query)
            {
                if queries.len() < calls::MAX_SITES {
                    queries.push(query.clone());
                } else {
                    reasons.insert(IncompleteReason::TraversalLimit);
                }
            }
            if matches!(
                vertex.kind,
                Kind::Call | Kind::Field | Kind::Loop | Kind::Unknown
            ) {
                reasons.insert(if vertex.kind == Kind::Call {
                    IncompleteReason::UnresolvedCall
                } else {
                    IncompleteReason::UnresolvedValue
                });
                continue;
            }
            let links = match direction {
                Direction::Sources => &vertex.sources,
                Direction::Sinks => &vertex.sinks,
            };
            for &edge in links {
                let mut path = stack.clone();
                let mut branches = branches.clone();
                let next = match edge {
                    Edge::Local(next) => next,
                    Edge::Enter { site, target } => {
                        if path.len() >= calls::MAX_DEPTH {
                            reasons.insert(IncompleteReason::TraversalLimit);
                            continue;
                        }
                        path.push(site);
                        target
                    }
                    Edge::Leave { site, target } => {
                        // An anchor inside a callee can have several callers. Once we
                        // entered through a known call, only its matching exit is valid.
                        if path.pop().is_some_and(|entered| entered != site) {
                            continue;
                        }
                        target
                    }
                };
                // The call stack pairs returns, but it is empty again after a call.
                // Keep the crossed alternatives in the visited key so two results
                // reaching the same local still carry their own candidate history.
                if let Edge::Enter { site, .. } | Edge::Leave { site, .. } = edge
                    && self
                        .sites
                        .get(site)
                        .is_some_and(|site| site.dispatch.is_some())
                    && branches.last() != Some(&site)
                {
                    branches.push(site);
                }
                if seen.len() >= MAX_STEPS {
                    if !seen.contains(&(next, path, branches)) {
                        reasons.insert(IncompleteReason::TraversalLimit);
                    }
                } else if seen.insert((next, path.clone(), branches.clone())) {
                    queue.push_back((next, path, branches, depth + 1, conditional));
                }
            }
        }
        Ok((Trace::new(steps, reasons), queries))
    }

    fn text(&self, node: Node<'_>) -> Cow<'a, str> {
        identifier_text(self.source, node)
    }

    fn bind(&mut self, name: Node<'_>, kind: Kind, input: Option<usize>) {
        if name.kind() != "identifier" {
            self.mask(name);
            return;
        }
        let word = self.text(name);
        let id = self.vertex(name, kind, input);
        if self.calls.dispatch_enabled
            && let Some(annotation) = dispatch::annotation(self.source, name)
        {
            self.annotations.insert(id, annotation);
        }
        if let Some(scope) = self.state.scopes.last_mut()
            && let Some(Some(old)) = scope.insert(word, Some(id))
        {
            self.state.definitions.remove(&old);
        }
        self.state.definitions.insert(id, vec![id]);
    }

    fn mask(&mut self, pattern: Node<'_>) {
        if pattern.kind() == "use_wildcard" {
            self.state.wildcard_import = true;
        } else if matches!(
            pattern.kind(),
            "identifier" | "type_identifier" | "shorthand_property_identifier_pattern"
        ) {
            let name = self.text(pattern);
            if let Some(scope) = self.state.scopes.last_mut() {
                scope.insert(name, None);
            }
        } else {
            for child in children(pattern) {
                self.mask(child);
            }
        }
    }

    fn read(&mut self, node: Node<'_>, binding: usize) -> usize {
        let sources = self
            .state
            .definitions
            .get(&binding)
            .cloned()
            .unwrap_or_default();
        let conditional = sources.len() > 1;
        let id = self.vertex(node, Kind::Read, sources);
        if let Some(annotation) = self.annotations.get(&binding).cloned() {
            self.annotations.insert(id, annotation);
        }
        let primitive = self.vertices.get(binding).and_then(|value| value.primitive);
        if let Some(vertex) = self.vertices.get_mut(id) {
            vertex.conditional |= conditional;
            vertex.primitive = primitive;
        }
        id
    }

    fn hoist_variables(&mut self, node: Node<'_>) {
        if function(node) {
            return;
        }
        // A TypeScript `var` in a nested block has function scope. Give each
        // branch the same binding even if the initializer is never reached.
        if node.kind() == "variable_declaration" {
            for declarator in children(node) {
                let Some(name) = declarator.child_by_field_name("name") else {
                    continue;
                };
                if name.kind() != "identifier" {
                    self.mask(name);
                } else if self.state.binding(&self.text(name)).is_none() {
                    let word = self.text(name);
                    let id = self.vertex(name, Kind::Unknown, []);
                    if let Some(parameters) = self.state.scopes.first_mut() {
                        parameters.insert(word, Some(id));
                        self.state.definitions.insert(id, vec![id]);
                    }
                }
            }
        } else {
            for child in children(node) {
                self.hoist_variables(child);
            }
        }
    }

    fn declaration(&mut self, node: Node<'_>) {
        if let Some(name) = node
            .child_by_field_name("pattern")
            .or_else(|| node.child_by_field_name("name"))
        {
            // Rust makes a shadowing name visible after the initializer. In
            // TypeScript the entire block is already in its temporal dead zone.
            let input = node
                .child_by_field_name("value")
                .and_then(|value| self.eval(value));
            if self.typescript
                && node
                    .parent()
                    .is_some_and(|parent| parent.kind() == "variable_declaration")
                && let Some(binding) = self.state.binding(&self.text(name))
            {
                if let Some(input) = input {
                    let id = self.vertex(name, Kind::Binding, [input]);
                    self.state.definitions.insert(binding, vec![id]);
                }
            } else {
                let input = input.unwrap_or_else(|| self.vertex(name, Kind::Unknown, []));
                self.bind(name, Kind::Binding, Some(input));
            }
        }
    }

    fn assignment(&mut self, node: Node<'_>) -> Option<usize> {
        let left = node
            .child_by_field_name("left")
            .or_else(|| node.child_by_field_name("argument"))
            .or_else(|| children(node).next())?;
        let binding = (left.kind() == "identifier")
            .then(|| self.state.binding(&self.text(left)))
            .flatten();
        // TypeScript permits replacing an instance method at runtime. After a
        // visible write, an implements clause no longer describes that object.
        let receiver = left.child_by_field_name("object").unwrap_or(left);
        if self.typescript
            && self.calls.dispatch_enabled
            && receiver.kind() == "identifier"
            && let Some(binding) = self.state.binding(&self.text(receiver))
            && let Some(annotation) = self.annotations.get_mut(&binding)
        {
            annotation.receiver = false;
        }
        let compound = node.kind() != "assignment_expression"
            || node
                .child_by_field_name("operator")
                .is_some_and(|operator| operator.kind() != "=");
        let mut sources = Vec::new();
        if compound && let Some(binding) = binding {
            sources.extend(
                self.state
                    .definitions
                    .get(&binding)
                    .into_iter()
                    .flatten()
                    .copied(),
            );
        }
        if let Some(value) = node
            .child_by_field_name("right")
            .and_then(|right| self.eval(right))
        {
            sources.push(value);
        }
        if let Some(binding) = binding {
            let id = self.vertex(left, Kind::Assignment, sources);
            self.state.definitions.insert(binding, vec![id]);
            Some(id)
        } else {
            let target = self.eval(left)?;
            for value in sources {
                self.connect(value, target);
            }
            Some(target)
        }
    }

    fn block(&mut self, block: Node<'_>) -> Option<usize> {
        self.state.scopes.push(BTreeMap::new());
        let wildcard_import = self.state.wildcard_import;
        if self.rust {
            // Block items, unlike let bindings, are visible from the start of the block.
            for item in children(block) {
                match item.kind() {
                    "use_declaration" => self.mask(item),
                    "function_item" | "const_item" | "static_item" | "struct_item" => {
                        if let Some(name) = item.child_by_field_name("name") {
                            self.mask(name);
                        }
                    }
                    _ => {}
                }
            }
        } else if self.typescript {
            for statement in children(block) {
                match statement.kind() {
                    "lexical_declaration" => {
                        for declarator in children(statement) {
                            if let Some(name) = declarator.child_by_field_name("name") {
                                self.mask(name);
                            }
                        }
                    }
                    "function_declaration"
                    | "generator_function_declaration"
                    | "class_declaration"
                    | "enum_declaration" => {
                        if let Some(name) = statement.child_by_field_name("name") {
                            self.mask(name);
                        }
                    }
                    _ => {}
                }
            }
        }
        let mut tail = None;
        for statement in children(block) {
            if self.state.terminated {
                break;
            }
            tail = self.eval(statement);
        }
        self.state.leave_scope();
        self.state.wildcard_import = wildcard_import;
        tail.filter(|_| self.rust)
    }

    fn branch(&mut self, node: Node<'_>) -> Option<usize> {
        let condition = node.child_by_field_name("condition")?;
        self.eval(condition);
        let entry = self.state.clone();
        self.state.conditional = true;
        self.state.scopes.push(BTreeMap::new());
        if condition.kind() == "let_condition"
            && let Some(pattern) = condition.child_by_field_name("pattern")
        {
            self.mask(pattern);
        }
        let yes = self.eval(node.child_by_field_name("consequence")?);
        self.state.leave_scope();
        let yes = yes.filter(|_| !self.state.terminated);
        let conditional = entry.conditional;
        let positive = std::mem::replace(&mut self.state, entry);
        self.state.conditional = true;
        let no = node
            .child_by_field_name("alternative")
            .and_then(|other| self.eval(other));
        let no = no.filter(|_| !self.state.terminated);
        let result = (node.kind() != "if_statement" && (yes.is_some() || no.is_some()))
            .then(|| self.vertex(node, Kind::Expression, yes.into_iter().chain(no)));
        self.state.join(positive, conditional);
        result
    }

    fn loop_body(&mut self, node: Node<'_>) -> Option<usize> {
        self.state.scopes.push(BTreeMap::new());
        if let Some(initializer) = node
            .child_by_field_name("initializer")
            .or_else(|| node.child_by_field_name("init"))
        {
            self.eval(initializer);
        }
        let entry = self.state.clone();
        let start = self.vertices.len();
        self.state.conditional = true;
        let boundary = self.vertex(node, Kind::Loop, []);
        if let Some(condition) = node
            .child_by_field_name("condition")
            .and_then(|condition| self.eval(condition))
        {
            self.connect(condition, boundary);
        }
        if let Some(sequence) = node
            .child_by_field_name("right")
            .or_else(|| node.child_by_field_name("value"))
            .and_then(|sequence| self.eval(sequence))
        {
            self.connect(sequence, boundary);
        }
        if let Some(name) = node
            .child_by_field_name("pattern")
            .or_else(|| node.child_by_field_name("left"))
            .or_else(|| node.child_by_field_name("name"))
        {
            self.bind(name, Kind::Binding, Some(boundary));
        }
        if let Some(body) = node.child_by_field_name("body") {
            self.eval(body);
        }
        if let Some(update) = node
            .child_by_field_name("increment")
            .or_else(|| node.child_by_field_name("update"))
        {
            self.eval(update);
        }
        // One pass establishes the possible writes. A loop-carried dependency
        // must not be presented as a definite first-iteration value.
        for (binding, before) in &entry.definitions {
            let Some(after) = self.state.definitions.get(binding).cloned() else {
                continue;
            };
            if *before == after {
                continue;
            }
            let mut reads = Vec::new();
            for id in before.iter().chain(&after) {
                if let Some(vertex) = self.vertices.get(*id) {
                    reads.extend(vertex.sinks.iter().filter_map(|edge| match *edge {
                        Edge::Local(sink) if sink >= start => Some(sink),
                        _ => None,
                    }));
                }
                self.connect(*id, boundary);
            }
            for read in reads {
                if read != boundary {
                    self.connect(boundary, read);
                }
            }
            if let Some(writes) = self.state.definitions.get_mut(binding) {
                writes.push(boundary);
            }
        }
        self.state.terminated = false;
        let conditional = entry.conditional;
        self.state.join(entry, conditional);
        self.state.leave_scope();
        Some(boundary)
    }

    fn opaque(&mut self, node: Node<'_>) -> usize {
        let boundary = self.vertex(node, Kind::Unknown, []);
        let mut cursor = node.walk();
        let mut writes = BTreeSet::new();
        let mut may_return = false;
        'walk: loop {
            let child = cursor.node();
            may_return |= matches!(child.kind(), "return_statement" | "return_expression");
            if child.kind() == "identifier"
                && let Some(binding) = self.state.binding(&self.text(child))
            {
                let inputs = self
                    .state
                    .definitions
                    .get(&binding)
                    .cloned()
                    .unwrap_or_default();
                for input in inputs {
                    self.connect(input, boundary);
                }
                if node.kind() == "macro_invocation"
                    || child.parent().is_some_and(|parent| {
                        parent.kind() == "update_expression"
                            || parent.child_by_field_name("left") == Some(child)
                                && matches!(
                                    parent.kind(),
                                    "assignment_expression"
                                        | "augmented_assignment_expression"
                                        | "compound_assignment_expr"
                                )
                    })
                {
                    writes.insert(binding);
                }
            }
            if !function(child) && !child.is_extra() && cursor.goto_first_child() {
                continue;
            }
            while !cursor.goto_next_sibling() {
                if !cursor.goto_parent() {
                    break 'walk;
                }
            }
        }
        if may_return {
            self.frame.returns.push(boundary);
        }
        for binding in writes {
            if let Some(definitions) = self.state.definitions.get_mut(&binding) {
                definitions.push(boundary);
            }
        }
        boundary
    }

    fn expression(&mut self, node: Node<'_>, kind: Kind) -> usize {
        let mut inputs = Vec::new();
        for child in children(node) {
            if matches!(
                child.kind(),
                "property_identifier"
                    | "field_identifier"
                    | "type_identifier"
                    | "type_arguments"
                    | "type_annotation"
            ) || node.child_by_field_name("field") == Some(child)
            {
                continue;
            }
            if let Some(input) = self.eval(child) {
                inputs.push(input);
            }
        }
        self.vertex(node, kind, inputs)
    }

    fn eval(&mut self, node: Node<'_>) -> Option<usize> {
        match node.kind() {
            "identifier" | "shorthand_property_identifier" => Some(
                if let Some(binding) = self.state.binding(&self.text(node)) {
                    self.read(node, binding)
                } else {
                    self.vertex(node, Kind::Unknown, [])
                },
            ),
            "block" | "statement_block" | "constructor_body" => self.block(node),
            "let_declaration" | "variable_declarator" => {
                self.declaration(node);
                None
            }
            "lexical_declaration" | "local_variable_declaration" | "variable_declaration" => {
                for child in children(node).filter(|child| child.kind() == "variable_declarator") {
                    self.declaration(child);
                }
                None
            }
            "assignment_expression"
            | "compound_assignment_expr"
            | "augmented_assignment_expression"
            | "update_expression" => self.assignment(node),
            "return_expression" | "return_statement" | "throw_statement" => {
                let kind = if node.kind() == "throw_statement" {
                    Kind::Unknown
                } else {
                    Kind::Return
                };
                self.expression(node, kind);
                self.state.terminated = true;
                None
            }
            "expression_statement" => {
                let result = self.eval(children(node).next()?);
                let mut cursor = node.walk();
                result.filter(|_| {
                    self.rust && !node.children(&mut cursor).any(|child| child.kind() == ";")
                })
            }
            "parenthesized_expression" | "else_clause" => self.eval(children(node).next()?),
            "if_statement" | "if_expression" | "ternary_expression" => self.branch(node),
            "for_statement"
            | "for_in_statement"
            | "for_expression"
            | "enhanced_for_statement"
            | "while_statement"
            | "while_expression"
            | "do_statement"
            | "loop_expression" => self.loop_body(node),
            "call_expression"
            | "method_invocation"
            | "new_expression"
            | "object_creation_expression" => Some(self.call(node)),
            "member_expression"
            | "subscript_expression"
            | "field_expression"
            | "field_access"
            | "array_access"
            | "index_expression" => Some(self.expression(node, Kind::Field)),
            "as_expression"
            | "type_cast_expression"
            | "cast_expression"
            | "satisfies_expression" => {
                let argument = node
                    .child_by_field_name("value")
                    .or_else(|| children(node).next())?;
                let value = self.eval(argument);
                Some(self.vertex(node, Kind::Expression, value))
            }
            "binary_expression"
                if node
                    .child_by_field_name("operator")
                    .is_some_and(|operator| matches!(operator.kind(), "&&" | "||" | "??")) =>
            {
                let left = self.eval(node.child_by_field_name("left")?);
                let skipped = self.state.clone();
                self.state.conditional = true;
                let right = self.eval(node.child_by_field_name("right")?);
                let conditional = skipped.conditional;
                self.state.join(skipped, conditional);
                Some(self.vertex(node, Kind::Expression, left.into_iter().chain(right)))
            }
            "binary_expression"
            | "unary_expression"
            | "reference_expression"
            | "tuple_expression"
            | "array_expression"
            | "array"
            | "array_initializer"
            | "non_null_expression"
            | "template_string"
            | "template_substitution"
            | "string_fragment" => Some(self.expression(node, Kind::Expression)),
            "string"
            | "number"
            | "true"
            | "false"
            | "null"
            | "undefined"
            | "unit_expression"
            | "char_literal"
            | "character_literal"
            | "string_literal"
            | "raw_string_literal"
            | "boolean_literal"
            | "integer_literal"
            | "float_literal"
            | "null_literal"
            | "decimal_integer_literal"
            | "hex_integer_literal"
            | "binary_integer_literal"
            | "octal_integer_literal"
            | "decimal_floating_point_literal"
            | "hex_floating_point_literal" => Some(self.vertex(node, Kind::Expression, [])),
            "empty_statement" => None,
            _ => Some(self.opaque(node)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Buffer, Language, LanguageConfig, rust_lang};
    use gpui::{AppContext as _, TestAppContext};
    use settings::SettingsStore;
    use std::sync::Arc;

    pub(super) fn typescript() -> Arc<Language> {
        Arc::new(Language::new(
            LanguageConfig {
                name: "TypeScript".into(),
                ..Default::default()
            },
            Some(tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into()),
        ))
    }

    pub(super) fn document(
        language: Arc<Language>,
        source: &str,
        cx: &mut TestAppContext,
    ) -> BufferSnapshot {
        cx.update(|cx| {
            if !cx.has_global::<SettingsStore>() {
                let store = SettingsStore::test(cx);
                cx.set_global(store);
            }
        });
        let buffer = cx.new(|cx| Buffer::local(source, cx).with_language(language, cx));
        buffer.read_with(cx, |buffer, _| buffer.snapshot())
    }

    fn includes(trace: &Trace, source: &str, kind: Kind, name: &str) -> bool {
        trace
            .steps
            .iter()
            .any(|step| step.kind == kind && source.get(step.range.clone()) == Some(name))
    }

    fn at(current: &BufferSnapshot, marker: &str, direction: Direction) -> Trace {
        let offset = current.text().find(marker).expect("trace marker");
        trace(current, offset, direction).expect("local value")
    }

    #[gpui::test]
    fn data_flow_rust_direct_calls_preserve_slots_and_context(cx: &mut TestAppContext) {
        let source = "fn second(discard: i32, keep: i32) -> i32 { keep }
            fn relay(input: i32) -> i32 { second(0, input) }
            fn caller(first: i32, other: i32) -> i32 {
                let left = relay(first);
                let right = relay(other);
                left + right
            }";
        let current = document(rust_lang(), source, cx);
        let sources = at(&current, "left +", Direction::Sources);
        assert!(!sources.incomplete, "{sources:?}");
        assert!(includes(&sources, source, Kind::Invocation, "relay(first)"));
        assert!(!includes(
            &sources,
            source,
            Kind::Invocation,
            "relay(other)"
        ));
        assert!(sources.steps.iter().any(|step| {
            step.kind == Kind::Parameter
                && step.owner.clone().and_then(|range| source.get(range)) == Some("second")
        }));
        for name in ["keep", "input", "first"] {
            assert!(includes(&sources, source, Kind::Parameter, name));
        }
        for name in ["discard", "other"] {
            assert!(!includes(&sources, source, Kind::Parameter, name));
        }
        assert!(!includes(&sources, source, Kind::Expression, "0"));
        let sinks = at(&current, "first:", Direction::Sinks);
        assert!(!sinks.incomplete, "{sinks:?}");
        assert!(includes(&sinks, source, Kind::Binding, "left"));
        assert!(!includes(&sinks, source, Kind::Binding, "right"));
        let callers = at(&current, "keep }", Direction::Sources);
        assert!(includes(&callers, source, Kind::Parameter, "first"));
        assert!(includes(&callers, source, Kind::Parameter, "other"));
        let results = at(&current, "keep:", Direction::Sinks);
        assert!(includes(&results, source, Kind::Binding, "left"));
        assert!(includes(&results, source, Kind::Binding, "right"));
        let constant = at(&current, "discard:", Direction::Sources);
        assert!(includes(&constant, source, Kind::Expression, "0"));
    }

    fn assert_call_boundary(language: Arc<Language>, source: &str, cx: &mut TestAppContext) {
        let current = document(language, source, cx);
        let sources = at(&current, "result;", Direction::Sources);
        assert!(sources.incomplete, "{source}\n{sources:?}");
        assert!(
            sources.steps.iter().any(|step| step.kind == Kind::Call),
            "{source}\n{sources:?}"
        );
        assert!(
            !sources
                .steps
                .iter()
                .any(|step| step.kind == Kind::Parameter),
            "{source}\n{sources:?}"
        );
    }

    #[gpui::test]
    fn data_flow_rust_rejects_shadowed_unresolved_and_recursive_calls(cx: &mut TestAppContext) {
        for body in [
            "let pick = |x| x; let result = pick(value);",
            "let r#pick = |x| x; let result = pick(value);",
            "let result = pick(value); fn pick(x: i32) -> i32 { 0 }",
            "let result = pick(value); use foreign::other as pick;",
            "let result = pick(value); use foreign::*;",
            "let alias = pick; let result = alias(value);",
            "let result = foreign::pick(value);",
            "let result = value.pick();",
            "let result = pick(value, value);",
        ] {
            let source = format!(
                "fn pick(x: i32) -> i32 {{ x }}
                fn run(value: i32) -> i32 {{ {body} return result; }}"
            );
            assert_call_boundary(rust_lang(), &source, cx);
        }
        for source in [
            "fn pick(x: &mut i32) -> i32 { *x }
             fn run(mut value: i32) -> i32 { let result = pick(&mut value); return result; }",
            "fn pick(x: i32) -> i32 { x }
             fn pick(y: i32) -> i32 { y }
             fn run(value: i32) -> i32 { let result = pick(value); return result; }",
            "fn pick(x: i32) -> i32 { let result = pick(x); return result; }",
            "fn pick(x: i32) -> i32 { let result = other(x); return result; }
             fn other(y: i32) -> i32 { pick(y) }",
        ] {
            assert_call_boundary(rust_lang(), source, cx);
        }
    }

    #[gpui::test]
    fn data_flow_rust_mutable_borrow_is_a_possible_write(cx: &mut TestAppContext) {
        let source = "fn update(x: &mut i32) { *x = 1; }
            fn run(input: i32) -> i32 {
                let mut value = input;
                update(&mut value);
                value
            }";
        let current = document(rust_lang(), source, cx);
        let sources = at(&current, "value\n", Direction::Sources);
        assert!(sources.incomplete, "{sources:?}");
        assert!(includes(&sources, source, Kind::Call, "update(&mut value)"));
        assert!(!includes(&sources, source, Kind::Parameter, "x"));
    }

    #[gpui::test]
    fn data_flow_typescript_alias_does_not_disable_direct_reference(cx: &mut TestAppContext) {
        let source = "function pick(x: number) { return x; }
            const alias = pick;
            function run(input: number) {
                let direct = pick(input);
                let indirect = alias(input);
                return direct + indirect;
            }";
        let current = document(typescript(), source, cx);
        let direct = at(&current, "direct +", Direction::Sources);
        assert!(!direct.incomplete, "{direct:?}");
        assert!(includes(&direct, source, Kind::Invocation, "pick(input)"));
        let indirect = at(&current, "indirect;", Direction::Sources);
        assert!(indirect.incomplete);
        assert!(includes(&indirect, source, Kind::Call, "alias(input)"));
    }

    #[gpui::test]
    fn data_flow_typescript_rejects_dynamic_arguments_shadowing_and_writes(
        cx: &mut TestAppContext,
    ) {
        for body in [
            "let result = pick(value); const pick = (x: number) => x;",
            "let result = pick(value); if (value) { var pick = (x: number) => x; }",
            "let result = pick(value); if (value) { var {pick} = other; }",
            "let result = pick(value); function pick(x: number) { return 0; }",
            "let result = pick(...value);",
            "let result = pick?.(value);",
            "let result = pick.call(null, value);",
            "let result = new pick(value);",
            "pick = (x: number) => 0; let result = pick(value);",
        ] {
            let source = format!(
                "function pick(x: number) {{ return x; }}
                function run(value: any) {{ {body} return result; }}"
            );
            assert_call_boundary(typescript(), &source, cx);
        }
        for declaration in [
            "function pick(x: number): number; function pick(x: any) { return x; }",
            "function pick(...args: number[]) { return args; }",
            "function pick(x = 0) { return x; }",
            "async function pick(x: number) { return x; }",
            "function pick(x: number) { return x; } function update() { pick = other; }",
        ] {
            let source = format!(
                "{declaration}
                function run(value: number) {{ let result = pick(value); return result; }}"
            );
            assert_call_boundary(typescript(), &source, cx);
        }
    }

    #[gpui::test]
    fn data_flow_nested_invocations_keep_context_after_return(cx: &mut TestAppContext) {
        let source = "fn id(x: i32) -> i32 { x }
            fn run(first: i32, other: i32) -> i32 {
                let result = id(id(first));
                let ignored = id(other);
                result + ignored
            }";
        let current = document(rust_lang(), source, cx);
        let sources = at(&current, "result +", Direction::Sources);
        assert!(!sources.incomplete, "{sources:?}");
        assert!(includes(
            &sources,
            source,
            Kind::Invocation,
            "id(id(first))"
        ));
        assert!(includes(&sources, source, Kind::Invocation, "id(first)"));
        assert!(!includes(&sources, source, Kind::Invocation, "id(other)"));
        let sinks = at(&current, "first:", Direction::Sinks);
        assert!(!sinks.incomplete, "{sinks:?}");
        assert!(includes(&sinks, source, Kind::Binding, "result"));
        assert!(!includes(&sinks, source, Kind::Binding, "ignored"));
    }

    #[gpui::test]
    fn data_flow_cross_call_loop_and_unresolved_return(cx: &mut TestAppContext) {
        let source = "fn bump(mut x: i32) -> i32 { while x < 20 { x += 1; } x }
            fn run(base: i32) -> i32 { let result = bump(base); return result; }";
        let current = document(rust_lang(), source, cx);
        let sources = at(&current, "result;", Direction::Sources);
        assert!(sources.incomplete);
        assert!(sources.steps.iter().any(|step| step.kind == Kind::Loop));
        assert!(includes(&sources, source, Kind::Invocation, "bump(base)"));
        assert!(includes(&sources, source, Kind::Parameter, "base"));

        let source = "function choose(x: number) {
                try { return x; } finally { save(); }
            }
            function run(base: number) { const result = choose(base); return result; }";
        let current = document(typescript(), source, cx);
        let sources = at(&current, "result;", Direction::Sources);
        assert!(sources.incomplete, "{sources:?}");
        assert!(!includes(&sources, source, Kind::Parameter, "base"));
    }

    #[gpui::test]
    fn data_flow_call_budgets_keep_partial_results(cx: &mut TestAppContext) {
        let wide = "fn pick(x: i32) -> i32 { x }
            fn run(value: i32) -> i32 { "
            .to_string()
            + &"pick(value); ".repeat(80)
            + "let result = pick(value); return result; }";
        assert_call_boundary(rust_lang(), &wide, cx);
        let mut deep =
            "fn run(value: i32) -> i32 { let result = f0(value); return result; }".to_string();
        for index in 0..10 {
            deep.push_str(&format!(
                "fn f{index}(v: i32) -> i32 {{ f{}(v) }}",
                index + 1
            ));
        }
        deep.push_str("fn f10(v: i32) -> i32 { v }");
        assert_call_boundary(rust_lang(), &deep, cx);
        let huge = "fn run(value: i32) -> i32 { let result = pick(value); return result; }
            fn pick(x: i32) -> i32 { "
            .to_string()
            + &"let y = 0; ".repeat(3000)
            + "x }";
        assert_call_boundary(rust_lang(), &huge, cx);
        let current = document(rust_lang(), &huge, cx);
        let partial = at(&current, "x:", Direction::Sinks);
        assert!(partial.incomplete && partial.steps.is_empty());

        let dense = "fn run(flag: bool, input: i32) -> i32 { let mut value = 0; ".to_string()
            + &"if flag { value = input; } ".repeat(210)
            + &"let copy = value; ".repeat(320)
            + "let result = value; result }";
        let current = document(rust_lang(), &dense, cx);
        let partial = at(&current, "result }", Direction::Sources);
        assert!(partial.incomplete && !partial.steps.is_empty());
    }

    #[gpui::test]
    fn data_flow_typescript_direct_returns_follow_reachable_branches(cx: &mut TestAppContext) {
        let source = "export function choose(flag: boolean, first: number, second: number) {
                if (flag) return first;
                return second;
                return 99;
            }
            function run(active: boolean, amount: number) {
                const result = choose(active, 42, amount);
                return result;
            }";
        let current = document(typescript(), source, cx);
        let sources = at(&current, "result;", Direction::Sources);
        assert!(!sources.incomplete, "{sources:?}");
        assert!(includes(&sources, source, Kind::Expression, "42"));
        assert!(includes(&sources, source, Kind::Parameter, "amount"));
        assert!(!includes(&sources, source, Kind::Expression, "99"));
        assert!(!includes(&sources, source, Kind::Parameter, "active"));
        assert_eq!(
            sources
                .steps
                .iter()
                .filter(|step| step.kind == Kind::Return && step.conditional)
                .count(),
            2
        );
        let sinks = at(&current, "active:", Direction::Sinks);
        assert!(includes(&sinks, source, Kind::Parameter, "flag"));
        assert!(!includes(&sinks, source, Kind::Binding, "result"));
    }

    #[gpui::test]
    fn data_flow_rust_parameter_in_method_comparison(cx: &mut TestAppContext) {
        let source = "impl Inventory {
            fn reserve(&mut self, quantity: u32) -> bool {
                if self.available < quantity {
                    return false;
                }
                self.available -= quantity;
                self.reserved += quantity;
                true
            }
            fn release(&mut self, quantity: u32) { self.available += quantity; }
        }";
        let current = document(rust_lang(), source, cx);
        let offset = source.find("< quantity").expect("comparison") + 2;
        let sources = trace(&current, offset, Direction::Sources).expect("parameter");
        assert!(!sources.incomplete, "{sources:?}");
        assert!(includes(&sources, source, Kind::Parameter, "quantity"));
        assert_eq!(sources.steps.len(), 2);
        let sinks = trace(&current, offset, Direction::Sinks).expect("comparison");
        assert!(includes(
            &sinks,
            source,
            Kind::Expression,
            "self.available < quantity"
        ));
        assert_eq!(sinks.steps.len(), 2);
        let parameter = source.find("quantity:").expect("parameter");
        let writes = trace(&current, parameter, Direction::Sinks).expect("uses");
        assert!(writes.incomplete);
        assert!(includes(&writes, source, Kind::Field, "self.available"));
        assert!(includes(&writes, source, Kind::Field, "self.reserved"));
        let other = source.find("fn release").expect("other method");
        assert!(writes.steps.iter().all(|step| step.range.end <= other));
    }

    fn java_language(grammar: Option<tree_sitter::Language>) -> Arc<Language> {
        Arc::new(Language::new(
            LanguageConfig {
                name: "Java".into(),
                ..Default::default()
            },
            grammar,
        ))
    }

    pub(super) fn java() -> Option<Arc<Language>> {
        let path = std::env::var_os("LUMA_JAVA_TEST_GRAMMAR")?;
        let path = std::path::Path::new(&path);
        let name = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .expect("grammar name");
        let name = name.strip_prefix("tree-sitter-").unwrap_or(name);
        let bytes = std::fs::read(path).expect("Java extension grammar");
        let grammar = crate::with_parser(|parser| {
            let mut store = parser.take_wasm_store().expect("WASM store");
            let grammar = store.load_language(name, &bytes);
            parser.set_wasm_store(store).expect("restore WASM store");
            grammar.expect("Java grammar")
        });
        Some(java_language(Some(grammar)))
    }

    #[gpui::test]
    fn data_flow_java_uses_extension_grammar(cx: &mut TestAppContext) {
        let source = "class Stock {
            int reserve(int quantity, boolean urgent) {
                int amount = quantity;
                if (urgent) amount = quantity + 1;
                return amount;
            }
        }";
        let offset = source.rfind("amount").expect("return");
        let missing = document(java_language(None), source, cx);
        assert!(trace(&missing, offset, Direction::Sources).is_err());

        // Java is supplied by an extension, so a checkout without extensions
        // can only exercise the missing-grammar path.
        if let Some(java) = java() {
            let current = document(java.clone(), source, cx);
            let sources = trace(&current, offset, Direction::Sources).expect("sources");
            assert!(!sources.incomplete, "{sources:?}");
            assert!(includes(&sources, source, Kind::Parameter, "quantity"));
            assert!(includes(&sources, source, Kind::Binding, "amount"));
            assert!(includes(&sources, source, Kind::Assignment, "amount"));
            let sinks = trace(
                &current,
                source.find("quantity").expect("parameter"),
                Direction::Sinks,
            )
            .expect("sinks");
            assert!(sinks.steps.iter().any(|step| step.kind == Kind::Return));
            let pattern = crate::structural::Pattern::compile(java, "amount = $x:identifier$ + 1")
                .expect("Java assignment");
            let hits = pattern.matches(&current, 10).expect("assignment search");
            assert_eq!(hits.len(), 1);
            let changes = pattern
                .replacements(&current, &hits, "amount = $x$ + 2")
                .expect("Java replacement");
            assert_eq!(
                changes.first().map(AsRef::as_ref),
                Some("amount = quantity + 2")
            );

            let source = "class Stock {
                static int second(int unused, int amount) { return amount; }
                int run(int left, int right) {
                    int first = second(0, left);
                    int other = Stock.second(1, right);
                    return first + other;
                }
            }
            class Other { static int second(int x, int y) { return x; } }";
            let java = current.language().expect("Java").clone();
            let current = document(java, source, cx);
            let sources = at(&current, "first +", Direction::Sources);
            assert!(!sources.incomplete, "{sources:?}");
            assert!(includes(&sources, source, Kind::Parameter, "left"));
            assert!(!includes(&sources, source, Kind::Parameter, "right"));
            assert!(!includes(&sources, source, Kind::Parameter, "x"));
            let sinks = at(&current, "right)", Direction::Sinks);
            assert!(!sinks.incomplete, "{sinks:?}");
            assert!(includes(&sinks, source, Kind::Binding, "other"));
            assert!(!includes(&sinks, source, Kind::Binding, "first"));
            for declaration in [
                "int pick(int x) { return x; }",
                "static int pick(int x) { return x; } static int pick(long x) { return 0; }",
                "static int pick(int... values) { return 0; }",
            ] {
                let source = format!(
                    "class Stock {{ {declaration}
                    int run(int input) {{ int result = pick(input); return result; }} }}"
                );
                assert_call_boundary(current.language().expect("Java").clone(), &source, cx);
            }
            for call in [
                "other.pick(input)",
                "Other.pick(input)",
                "Stock.pick(input)",
            ] {
                let source = format!("class Stock {{
                    static int pick(int x) {{ return x; }}
                    int run(int input, Other other, Other Stock) {{ int result = {call}; return result; }} }}
                    class Other {{ static int pick(int x) {{ return 0; }} }}");
                assert_call_boundary(current.language().expect("Java").clone(), &source, cx);
            }
        }
    }

    #[gpui::test]
    fn data_flow_rust_shadowing_reassignment_and_return(cx: &mut TestAppContext) {
        let source = "fn cost(original: i32, discount: i32) -> i32 {
            let mut price = original;
            { let price = discount; inspect(price); }
            price = discount + 1;
            price
        }";
        let current = document(rust_lang(), source, cx);
        let sources = trace(
            &current,
            source.rfind("price").expect("use"),
            Direction::Sources,
        )
        .expect("sources");
        assert!(!sources.incomplete, "{sources:?}");
        assert!(includes(&sources, source, Kind::Assignment, "price"));
        assert!(includes(&sources, source, Kind::Expression, "discount + 1"));
        assert!(includes(&sources, source, Kind::Parameter, "discount"));
        assert!(!includes(&sources, source, Kind::Parameter, "original"));
        assert!(!includes(&sources, source, Kind::Binding, "price"));

        let sinks = trace(
            &current,
            source.find("original").expect("parameter"),
            Direction::Sinks,
        )
        .expect("sinks");
        assert!(includes(&sinks, source, Kind::Binding, "price"));
        assert_eq!(sinks.steps.len(), 3, "{sinks:?}");
        let updated = trace(
            &current,
            source.find("price = discount +").expect("assignment"),
            Direction::Sinks,
        )
        .expect("sinks");
        assert!(updated.steps.iter().any(|step| step.kind == Kind::Return));
    }

    #[gpui::test]
    fn data_flow_typescript_joins_only_reachable_writes(cx: &mut TestAppContext) {
        let source = "function choose(flag: boolean, left: number, right: number) {
            let value = 42;
            if (flag) { value = left; } else { value = right; }
            if (!flag) { value = 0; return value; }
            return value;
        }";
        let current = document(typescript(), source, cx);
        let sources = trace(
            &current,
            source.rfind("value").expect("return"),
            Direction::Sources,
        )
        .expect("sources");
        assert!(!sources.incomplete, "{sources:?}");
        assert!(includes(&sources, source, Kind::Parameter, "left"));
        assert!(includes(&sources, source, Kind::Parameter, "right"));
        assert!(!includes(&sources, source, Kind::Parameter, "flag"));
        assert!(!includes(&sources, source, Kind::Expression, "0"));
        assert!(!includes(&sources, source, Kind::Expression, "42"));
        assert!(sources.steps.iter().all(|step| step.conditional));
    }

    #[gpui::test]
    fn data_flow_rust_expression_and_loop_uncertainty(cx: &mut TestAppContext) {
        let source = "fn calculate(flag: bool, start: i32) -> i32 {
            let start = if flag { start + 1 } else { 9 };
            let mut value = start;
            while value < 10 { value += 2; }
            value
        }";
        let current = document(rust_lang(), source, cx);
        let sources = trace(
            &current,
            source.rfind("value").expect("tail"),
            Direction::Sources,
        )
        .expect("sources");
        assert!(sources.incomplete);
        assert!(
            sources
                .steps
                .iter()
                .any(|step| step.conditional && step.kind == Kind::Loop)
        );
        assert!(includes(&sources, source, Kind::Expression, "2"));
        assert!(includes(&sources, source, Kind::Expression, "9"));
        assert!(includes(&sources, source, Kind::Parameter, "start"));
        assert!(!includes(&sources, source, Kind::Parameter, "flag"));
        let sinks = trace(
            &current,
            source.find("start:").expect("parameter"),
            Direction::Sinks,
        )
        .expect("sinks");
        assert!(sinks.incomplete);
        assert!(sinks.steps.iter().any(|step| step.kind == Kind::Return));
    }

    #[gpui::test]
    fn data_flow_typescript_stops_at_calls_fields_and_other_methods(cx: &mut TestAppContext) {
        let source = "function map(source: {id: number}) {
            const result = fetch(source.id);
            function inner(source: number) { return source; }
            return result;
        }";
        let current = document(typescript(), source, cx);
        let sources = trace(
            &current,
            source.rfind("result").expect("return"),
            Direction::Sources,
        )
        .expect("sources");
        assert!(sources.incomplete);
        assert!(includes(&sources, source, Kind::Call, "fetch(source.id)"));
        assert!(!includes(&sources, source, Kind::Parameter, "source"));
        let sinks = trace(
            &current,
            source.find("source").expect("parameter"),
            Direction::Sinks,
        )
        .expect("sinks");
        assert!(sinks.incomplete);
        assert!(includes(&sinks, source, Kind::Field, "source.id"));
        assert!(!sinks.steps.iter().any(|step| step.kind == Kind::Return));
        let inner = trace(
            &current,
            source.rfind("source").expect("inner"),
            Direction::Sources,
        )
        .expect("inner sources");
        assert!(!inner.incomplete);
        assert!(
            inner
                .steps
                .iter()
                .all(|step| step.range.start > source.find("inner").expect("inner function"))
        );
        assert!(
            trace(
                &current,
                source.find("id)").expect("property"),
                Direction::Sources
            )
            .is_err()
        );
    }

    #[gpui::test]
    fn data_flow_rust_macros_and_invalid_anchors(cx: &mut TestAppContext) {
        let source = r#"fn debug(value: i32) { let text = "value"; log!("{}", value); }"#;
        let current = document(rust_lang(), source, cx);
        let sinks = trace(
            &current,
            source.find("value").expect("parameter"),
            Direction::Sinks,
        )
        .expect("sinks");
        assert!(sinks.incomplete);
        assert!(includes(
            &sinks,
            source,
            Kind::Unknown,
            r#"log!("{}", value)"#
        ));
        assert!(
            trace(
                &current,
                source.find("value\"").expect("string"),
                Direction::Sources
            )
            .is_err()
        );
        assert!(trace(&current, usize::MAX, Direction::Sinks).is_err());
    }
}
