use super::{
    BufferSnapshot, Edge, Flow, IncompleteReason, Kind, Query, State, children, dispatch, function,
    identifier_text, rust_imports, typescript_imports,
};
use std::{
    cell::OnceCell,
    collections::{BTreeMap, BTreeSet, VecDeque},
    ops::Range,
};
use tree_sitter::Node;

pub(super) const MAX_DEPTH: usize = 6;
pub(super) const MAX_SITES: usize = 64;
pub(super) const MAX_NODES: usize = 16_384;

pub(super) fn walk(node: Node<'_>) -> impl Iterator<Item = (Node<'_>, usize)> {
    let mut cursor = node.walk();
    let mut depth = 0;
    let mut more = true;
    std::iter::from_fn(move || {
        if !more {
            return None;
        }
        let item = (cursor.node(), depth);
        if cursor.goto_first_child() {
            depth += 1;
        } else {
            while !cursor.goto_next_sibling() {
                if !cursor.goto_parent() {
                    more = false;
                    break;
                }
                depth -= 1;
            }
        }
        Some(item)
    })
}

pub(super) fn token(node: Node<'_>, kind: &str) -> bool {
    let mut cursor = node.walk();
    node.children(&mut cursor).any(|child| child.kind() == kind)
}

fn method_scope(method: Node<'_>) -> Option<Node<'_>> {
    let mut scope = method.parent()?;
    if scope.kind() == "export_statement" {
        scope = scope.parent()?;
    }
    match (scope.kind(), method.kind()) {
        ("source_file", "function_item") | ("program", "function_declaration") => Some(scope),
        ("declaration_list", "function_item") if scope.parent()?.kind() == "mod_item" => {
            Some(scope)
        }
        ("class_body", "method_declaration" | "constructor_declaration")
            if scope.parent()?.kind() == "class_declaration" =>
        {
            Some(scope)
        }
        _ => None,
    }
}

pub(super) fn direct_reference(call: Node<'_>) -> Option<Node<'_>> {
    let name = match call.kind() {
        "call_expression" if !token(call, "optional_chain") && !token(call, "?.") => {
            let function = call.child_by_field_name("function")?;
            if function.kind() == "scoped_identifier" {
                function.child_by_field_name("name")?
            } else {
                function
            }
        }
        "method_invocation"
            if call
                .child_by_field_name("object")
                .is_none_or(|object| object.kind() == "identifier") =>
        {
            call.child_by_field_name("name")?
        }
        _ => return None,
    };
    let arguments = call.child_by_field_name("arguments")?;
    (name.kind() == "identifier"
        && call.child_by_field_name("type_arguments").is_none()
        && matches!(arguments.kind(), "arguments" | "argument_list")
        && !children(arguments)
            .any(|node| matches!(node.kind(), "spread_element" | "reference_expression")))
    .then_some(name)
}

pub(super) fn direct_arity(method: Node<'_>) -> Option<usize> {
    method_scope(method)?;
    if method.child_by_field_name("body").is_none()
        || method.child_by_field_name("type_parameters").is_some()
    {
        return None;
    }
    let direct = match method.kind() {
        "function_item" => {
            !method
                .prev_named_sibling()
                .is_some_and(|item| item.kind() == "attribute_item")
                && !children(method)
                    .any(|item| item.kind() == "function_modifiers" && token(item, "async"))
        }
        "function_declaration" => !token(method, "async"),
        "method_declaration" => children(method).any(|item| {
            item.kind() == "modifiers"
                && (token(item, "static")
                    || children(item)
                        .any(|modifier| modifier.kind() == "modifier" && token(modifier, "static")))
        }),
        _ => false,
    };
    if !direct {
        return None;
    }
    let mut arity = 0;
    for parameter in children(method.child_by_field_name("parameters")?) {
        let name = parameter
            .child_by_field_name("pattern")
            .or_else(|| parameter.child_by_field_name("name"))?;
        if !matches!(
            parameter.kind(),
            "parameter" | "required_parameter" | "formal_parameter"
        ) || parameter.child_by_field_name("value").is_some()
            || name.kind() != "identifier"
            || walk(parameter)
                .any(|(node, _)| matches!(node.kind(), "reference_type" | "pointer_type"))
        {
            return None;
        }
        arity += 1;
    }
    Some(arity)
}

// A unique location alone can still point at an incompatible overload in
// incomplete code. Only veto contradictions visible without type inference.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Primitive {
    Boolean,
    Character,
    Number,
    String,
}

impl Primitive {
    pub(super) fn of(source: &BufferSnapshot, node: Node<'_>, kind: Kind) -> Option<Self> {
        if kind == Kind::Expression {
            return match node.kind() {
                "true" | "false" | "boolean_literal" => Some(Self::Boolean),
                "character_literal" | "char_literal" => Some(Self::Character),
                "string_literal" | "string" | "raw_string_literal" => Some(Self::String),
                "decimal_integer_literal" | "integer_literal" | "number" | "float_literal" => {
                    Some(Self::Number)
                }
                _ => None,
            };
        }
        if !matches!(kind, Kind::Parameter | Kind::Binding) {
            return None;
        }
        let parent = node.parent()?;
        let mut annotation = parent
            .child_by_field_name("type")
            .or_else(|| parent.parent()?.child_by_field_name("type"))?;
        if annotation.kind() == "type_annotation" {
            annotation = children(annotation).next()?;
        }
        match identifier_text(source, annotation).as_ref() {
            "boolean" | "bool" => Some(Self::Boolean),
            "char" => Some(Self::Character),
            "string" | "String" | "str" => Some(Self::String),
            "number" | "int" | "long" | "byte" | "short" | "float" | "double" | "u8" | "u16"
            | "u32" | "u64" | "u128" | "usize" | "i8" | "i16" | "i32" | "i64" | "i128"
            | "isize" | "f32" | "f64" => Some(Self::Number),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
pub(super) struct Position {
    document: usize,
    start: usize,
    end: usize,
}

impl Position {
    pub(super) fn new(document: usize, range: Range<usize>) -> Self {
        Self {
            document,
            start: range.start,
            end: range.end,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Method<'a> {
    pub(super) document: usize,
    pub(super) node: Node<'a>,
}

impl Method<'_> {
    fn key(self) -> Position {
        Position::new(self.document, self.node.byte_range())
    }
}

#[derive(Default)]
pub(super) struct Calls<'a> {
    targets: BTreeMap<Position, Option<Method<'a>>>,
    branches: BTreeMap<Position, Vec<dispatch::Candidate<'a>>>,
    pub(super) dispatch_enabled: bool,
    callers: BTreeMap<Position, Vec<Method<'a>>>,
    scopes: BTreeSet<Position>,
    indexed_nodes: usize,
    typescript: BTreeMap<usize, typescript_imports::Scope<'a>>,
    pub(super) reasons: BTreeSet<IncompleteReason>,
}

impl<'a> Calls<'a> {
    pub(super) fn typescript_scope(
        &mut self,
        document: usize,
        source: &'a BufferSnapshot,
        program: Node<'a>,
    ) -> Option<&typescript_imports::Scope<'a>> {
        use std::collections::btree_map::Entry;
        Some(match self.typescript.entry(document) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => entry.insert(typescript_imports::Scope::read(source, program)?),
        })
    }

    pub(super) fn reject(&mut self, reference: Position) {
        self.targets.insert(reference, None);
    }

    pub(super) fn link(&mut self, reference: Position, caller: Method<'a>, target: Method<'a>) {
        // A rejected or ambiguous definition must not fall back to name matching.
        if self.targets.contains_key(&reference) {
            return;
        }
        self.targets.insert(reference, Some(target));
        self.add_caller(caller, target);
    }

    pub(super) fn branch(
        &mut self,
        reference: Position,
        caller: Method<'a>,
        target: dispatch::Candidate<'a>,
    ) {
        self.add_caller(caller, target.method);
        self.branches.entry(reference).or_default().push(target);
    }

    fn add_caller(&mut self, caller: Method<'a>, target: Method<'a>) {
        let callers = self.callers.entry(target.key()).or_default();
        if callers.last().is_none_or(|last| last.key() != caller.key()) {
            callers.push(caller);
        }
    }

    fn index(&mut self, method: Method<'a>, source: &'a BufferSnapshot) {
        let document = method.document;
        let Some(scope) = method_scope(method.node) else {
            return;
        };
        let key = Position::new(document, scope.byte_range());
        if !self.scopes.insert(key) {
            return;
        }
        let text = |node: Node<'_>| identifier_text(source, node);
        let mut class_name = None;
        if scope.kind() == "class_body"
            && let Some(class) = scope.parent()
        {
            if class.child_by_field_name("superclass").is_some() {
                return;
            }
            class_name = class.child_by_field_name("name").map(text);
        }
        // An incomplete index cannot prove uniqueness. Explicit definitions
        // still identify the exact method without scanning its siblings.
        if self.indexed_nodes + scope.descendant_count() > MAX_NODES * 4 {
            self.reasons.insert(IncompleteReason::TraversalLimit);
            return;
        }
        if scope.has_error() {
            return;
        }
        let mut methods = Vec::new();
        let mut fields = BTreeSet::new();
        let mut candidates = BTreeMap::new();
        let mut blocked = BTreeSet::new();
        for declaration in children(scope) {
            let item = if declaration.kind() == "export_statement" {
                declaration
                    .child_by_field_name("declaration")
                    .unwrap_or(declaration)
            } else {
                declaration
            };
            if function(item) {
                methods.push(item);
                let Some(name) = item.child_by_field_name("name").map(text) else {
                    continue;
                };
                if candidates
                    .insert(name.clone(), (item, OnceCell::new()))
                    .is_some()
                {
                    blocked.insert(name);
                }
            } else if item.kind() == "field_declaration" {
                fields.extend(
                    children(item).filter_map(|field| field.child_by_field_name("name").map(text)),
                );
            } else if matches!(item.kind(), "lexical_declaration" | "variable_declaration") {
                for pattern in children(item).filter_map(|child| child.child_by_field_name("name"))
                {
                    for (node, _) in walk(pattern) {
                        if matches!(
                            node.kind(),
                            "identifier" | "shorthand_property_identifier_pattern"
                        ) {
                            blocked.insert(text(node));
                        }
                    }
                }
            } else if matches!(
                item.kind(),
                "import_statement" | "use_declaration" | "ambient_declaration"
            ) {
                for (node, _) in walk(item) {
                    if node.kind() == "identifier" {
                        blocked.insert(text(node));
                    }
                }
            } else if let Some(name) = item.child_by_field_name("name") {
                blocked.insert(text(name));
            }
        }

        // Local name matching cannot resolve callers of overloads or instance
        // methods. Only inspect their own outgoing calls until another method in
        // the class is reached. Explicitly bound incoming calls are already known.
        if scope.kind() == "class_body"
            && (direct_arity(method.node).is_none()
                || method
                    .node
                    .child_by_field_name("name")
                    .is_some_and(|name| blocked.contains(&text(name))))
        {
            self.scopes.remove(&key);
            methods.clear();
            methods.push(method.node);
            self.indexed_nodes += scope.child_count() as usize + method.node.descendant_count();
        } else {
            self.indexed_nodes += scope.descendant_count();
        }

        if scope.kind() == "program" {
            let Some(typescript) = self.typescript_scope(document, source, scope) else {
                return;
            };
            blocked.extend(typescript.mutable.iter().cloned());
        }

        for caller in methods {
            for (call, _) in walk(caller) {
                let Some(name) = direct_reference(call) else {
                    continue;
                };
                if call
                    .child_by_field_name("object")
                    .is_some_and(|object| fields.contains(&text(object)))
                {
                    self.reject(Position::new(document, name.byte_range()));
                    continue;
                }
                if call
                    .child_by_field_name("function")
                    .is_some_and(|function| function != name)
                    || call
                        .child_by_field_name("object")
                        .is_some_and(|object| Some(text(object)) != class_name)
                {
                    continue;
                }
                let word = text(name);
                let Some((target, arity)) = candidates.get(&word) else {
                    continue;
                };
                if blocked.contains(&word) {
                    continue;
                }
                let Some(required) = *arity.get_or_init(|| direct_arity(*target)) else {
                    continue;
                };
                if call
                    .child_by_field_name("arguments")
                    .is_none_or(|arguments| children(arguments).count() != required)
                {
                    continue;
                }
                self.link(
                    Position::new(document, name.byte_range()),
                    Method {
                        document,
                        node: caller,
                    },
                    Method {
                        document,
                        node: *target,
                    },
                );
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Frame {
    method: Position,
    direct: bool,
    pub(super) parameters: Vec<usize>,
    pub(super) returns: Vec<usize>,
}

pub(super) struct CallSite<'a> {
    caller: Position,
    target: Method<'a>,
    arguments: Vec<usize>,
    result: usize,
    pub(super) dispatch: Option<dispatch::Candidate<'a>>,
}

impl<'a> Flow<'a> {
    fn compatible(
        &self,
        argument: usize,
        parameter: usize,
        dispatch: Option<&dispatch::Candidate<'_>>,
        slot: usize,
    ) -> bool {
        // A generic implementation shares its frame with other instantiations.
        // Check the call-site evidence instead of comparing its raw slot name.
        if let Some(types) = dispatch.and_then(|candidate| candidate.projected_arguments.as_ref()) {
            return self
                .annotations
                .get(&argument)
                .is_some_and(|actual| types.get(slot) == Some(&actual.range));
        }
        if dispatch.is_some()
            && let Some(actual) = self.annotations.get(&argument)
            && let Some(expected) = self.annotations.get(&parameter)
            && actual.name != expected.name
        {
            return false;
        }
        let primitive = |index: usize| self.vertices.get(index).and_then(|value| value.primitive);
        match (primitive(argument), primitive(parameter)) {
            (Some(Primitive::Character), Some(Primitive::Number)) => !self.rust,
            (Some(actual), Some(expected)) => actual == expected,
            _ => true,
        }
    }

    pub(super) fn build(&mut self, node: Node<'a>, documents: &'a [BufferSnapshot]) {
        let method = Method { document: 0, node };
        let mut remaining = MAX_NODES;
        let mut frames = BTreeMap::new();
        let mut scheduled = BTreeSet::from([method.key()]);
        let mut queue = VecDeque::from([(method, 0)]);
        while let Some((method, depth)) = queue.pop_front() {
            if depth > MAX_DEPTH
                || frames.len() > MAX_SITES
                || method.node.descendant_count() > remaining
                || walk(method.node).any(|(_, depth)| depth > 96)
            {
                self.calls.reasons.insert(IncompleteReason::TraversalLimit);
                continue;
            }
            let Some(source) = documents.get(method.document) else {
                self.calls.reasons.insert(IncompleteReason::UnresolvedCall);
                continue;
            };
            self.document = method.document;
            self.source = source;
            self.calls.index(method, source);
            remaining -= method.node.descendant_count();
            let start = self.sites.len();
            self.frame.method = method.key();
            self.evaluate_method(method.node);
            let query = method.node.child_by_field_name("name").and_then(|name| {
                if direct_arity(method.node).is_some() && self.stable_name(name) {
                    self.frame.direct = true;
                    Some(Query::References {
                        document: method.document,
                        declaration: name.byte_range(),
                    })
                } else if self.calls.dispatch_enabled && dispatch::implementation(method.node) {
                    Some(Query::DispatchReferences {
                        document: method.document,
                        declaration: name.byte_range(),
                    })
                } else {
                    None
                }
            });
            if let Some(query) = query {
                for &index in self.frame.parameters.iter().chain(&self.frame.returns) {
                    self.queries.insert(index, query.clone());
                }
            }
            frames.insert(method.key(), std::mem::take(&mut self.frame));
            let targets = self.sites.iter().skip(start).map(|site| site.target);
            let callers = self
                .calls
                .callers
                .get(&method.key())
                .into_iter()
                .flatten()
                .copied();
            for target in targets.chain(callers) {
                if scheduled.insert(target.key()) {
                    queue.push_back((target, depth + 1));
                }
            }
        }
        let sites = std::mem::take(&mut self.sites);
        let mut failed = BTreeMap::new();
        for (site_id, site) in sites.iter().enumerate() {
            let Some(frame) = frames.get(&site.target.key()).filter(|frame| {
                (frame.direct || site.dispatch.is_some())
                    && frame.parameters.len() == site.arguments.len()
                    && site
                        .arguments
                        .iter()
                        .zip(&frame.parameters)
                        .enumerate()
                        .all(|(slot, (&argument, &parameter))| {
                            self.compatible(argument, parameter, site.dispatch.as_ref(), slot)
                        })
                    && !site.recursive(&sites)
            }) else {
                if site.dispatch.is_some() {
                    self.calls.reasons.insert(IncompleteReason::UnverifiedType);
                }
                failed.insert(site.result, &site.arguments);
                continue;
            };
            if let Some(result) = self.vertices.get_mut(site.result) {
                result.kind = Kind::Invocation;
            }
            for (&argument, &parameter) in site.arguments.iter().zip(&frame.parameters) {
                self.link(
                    argument,
                    parameter,
                    Edge::Enter {
                        site: site_id,
                        target: parameter,
                    },
                    Edge::Leave {
                        site: site_id,
                        target: argument,
                    },
                );
            }
            for &returned in &frame.returns {
                self.link(
                    returned,
                    site.result,
                    Edge::Leave {
                        site: site_id,
                        target: site.result,
                    },
                    Edge::Enter {
                        site: site_id,
                        target: returned,
                    },
                );
            }
        }
        // A rejected alternative must not bypass the returns of a valid one by
        // connecting all arguments to the shared result.
        for (result, arguments) in failed {
            if self
                .vertices
                .get(result)
                .is_some_and(|vertex| vertex.kind == Kind::Call)
            {
                for argument in arguments {
                    self.connect(*argument, result);
                }
            }
        }
        self.sites = sites;
    }

    pub(super) fn evaluate_method(&mut self, method: Node<'_>) {
        let Some(body) = method.child_by_field_name("body") else {
            return;
        };
        self.state = State::default();
        self.state.scopes.push(BTreeMap::new());
        self.owner = method
            .child_by_field_name("name")
            .map(|name| name.byte_range());
        if let Some(parameters) = method
            .child_by_field_name("parameters")
            .or_else(|| method.child_by_field_name("parameter"))
        {
            if parameters.kind() == "identifier" {
                self.bind(parameters, Kind::Parameter, None);
            } else {
                for parameter in children(parameters) {
                    if let Some(name) = parameter
                        .child_by_field_name("pattern")
                        .or_else(|| parameter.child_by_field_name("name"))
                        .or_else(|| (parameter.kind() == "identifier").then_some(parameter))
                    {
                        let default = parameter
                            .child_by_field_name("value")
                            .and_then(|value| self.eval(value));
                        self.bind(name, Kind::Parameter, default);
                    }
                }
            }
        }
        if self.typescript {
            self.hoist_variables(body);
        }
        if let Some(value) = self.eval(body)
            && !self.state.terminated
            && (self.rust || matches!(method.kind(), "arrow_function" | "lambda_expression"))
        {
            let tail = if body.kind() == "block" {
                children(body).last().unwrap_or(body)
            } else {
                body
            };
            self.vertex(tail, Kind::Return, [value]);
        }
    }

    fn stable_name(&self, name: Node<'_>) -> bool {
        !self.typescript
            || self
                .calls
                .typescript
                .get(&self.document)
                .is_some_and(|scope| !scope.mutable.contains(&self.text(name)))
    }

    pub(super) fn call(&mut self, node: Node<'_>) -> usize {
        let mut branches = None;
        let mut pending = None;
        if self.calls.dispatch_enabled
            && let Some((receiver, name)) = dispatch::instance(node)
        {
            let key = Position::new(self.document, name.byte_range());
            let annotation = self
                .state
                .binding(&self.text(receiver))
                .and_then(|binding| self.annotations.get(&binding))
                .filter(|annotation| annotation.receiver);
            match (self.calls.branches.get(&key), annotation) {
                (Some(targets), Some(annotation)) => {
                    let matched: Vec<_> = targets
                        .iter()
                        .filter(|candidate| candidate.receiver == annotation.range)
                        .cloned()
                        .collect();
                    if matched.len() != targets.len() {
                        self.calls.reasons.insert(IncompleteReason::UnverifiedType);
                    }
                    branches = (!matched.is_empty()).then_some(matched);
                }
                (Some(_), _) => {
                    self.calls.reasons.insert(IncompleteReason::UnverifiedType);
                }
                (None, Some(_)) if !self.calls.targets.contains_key(&key) => pending = Some(name),
                _ => {}
            }
        }
        let receiver = node
            .child_by_field_name("object")
            .or_else(|| node.child_by_field_name("function"));
        let mut block_import = false;
        let reference = if self.typescript {
            self.calls
                .typescript
                .get(&self.document)
                .and_then(|scope| scope.call(self.source, node))
                .map(|target| target.reference)
        } else {
            direct_reference(node)
        };
        let reference = reference.filter(|name| {
            if self.state.wildcard_import {
                return false;
            }
            let Some(receiver) = receiver else {
                return true;
            };
            let receiver = receiver.child_by_field_name("object").unwrap_or(receiver);
            let word = self.text(receiver);
            let Some(binding) = self
                .state
                .scopes
                .iter()
                .rev()
                .find_map(|scope| scope.get(&word))
            else {
                return true;
            };
            // Block imports mask local functions too. Only a verified cross-file
            // binding may lift that mask, never the local index's name match.
            block_import = self.rust
                && binding.is_none()
                && receiver == *name
                && rust_imports::call(self.source, *name).is_some_and(|path| path.member.is_some());
            block_import
        });
        let resolved = reference.and_then(|name| {
            self.calls
                .targets
                .get(&Position::new(self.document, name.byte_range()))
                .copied()
                .filter(|target| {
                    !block_import || target.is_none_or(|method| method.document != self.document)
                })
        });
        let target = resolved.flatten();
        let receiver = receiver.filter(|_| target.is_none()).and_then(|receiver| {
            let receiver = match receiver.kind() {
                "field_expression" => receiver.child_by_field_name("value"),
                "member_expression" => receiver.child_by_field_name("object"),
                _ => Some(receiver),
            };
            receiver.and_then(|receiver| self.eval(receiver))
        });
        let mut arguments = Vec::new();
        let mut borrowed = Vec::new();
        for argument in node
            .child_by_field_name("arguments")
            .into_iter()
            .flat_map(children)
        {
            if argument.kind() == "reference_expression"
                && token(argument, "mutable_specifier")
                && let Some(value) = argument.child_by_field_name("value")
                && value.kind() == "identifier"
                && let Some(binding) = self.state.binding(&self.text(value))
            {
                borrowed.push(binding);
            }
            arguments.push(self.eval(argument));
        }
        let complete = arguments.iter().all(Option::is_some);
        if branches.is_some() && !complete {
            self.calls.reasons.insert(IncompleteReason::UnresolvedValue);
        }
        if (target.is_some() || branches.is_some()) && complete {
            if self.sites.len() + branches.as_ref().map_or(1, Vec::len) <= MAX_SITES {
                let result = self.vertex(node, Kind::Call, []);
                let arguments = arguments.into_iter().flatten().collect::<Vec<_>>();
                if let Some(target) = target {
                    self.sites.push(CallSite {
                        caller: self.frame.method,
                        target,
                        arguments,
                        result,
                        dispatch: None,
                    });
                } else if let Some(branches) = branches {
                    if let Some(receiver) = receiver {
                        // The receiver is not an argument to the implementation.
                        self.vertex(node, Kind::Call, [receiver]);
                    }
                    for branch in branches {
                        self.sites.push(CallSite {
                            caller: self.frame.method,
                            target: branch.method,
                            arguments: arguments.clone(),
                            result,
                            dispatch: Some(branch),
                        });
                    }
                }
                return result;
            }
            self.calls.reasons.insert(IncompleteReason::TraversalLimit);
        }
        let boundary = self.vertex(
            node,
            Kind::Call,
            receiver.into_iter().chain(arguments.into_iter().flatten()),
        );
        if let Some(name) = pending {
            self.queries.insert(
                boundary,
                Query::Dispatch {
                    document: self.document,
                    reference: name.byte_range(),
                },
            );
        } else if let Some(name) = reference
            && resolved.is_none()
        {
            self.queries.insert(
                boundary,
                Query::Definition {
                    document: self.document,
                    reference: name.byte_range(),
                },
            );
        }
        // A callee can change a mutably borrowed local even when the caller
        // discards its result. Preserve the previous value as another possibility.
        for binding in borrowed {
            if let Some(definitions) = self.state.definitions.get_mut(&binding) {
                definitions.push(boundary);
            }
        }
        boundary
    }
}

impl CallSite<'_> {
    fn recursive(&self, sites: &[Self]) -> bool {
        let mut pending = vec![self.target.key()];
        let mut seen = BTreeSet::new();
        while let Some(method) = pending.pop() {
            if method == self.caller {
                return true;
            }
            if seen.insert(method) {
                pending.extend(
                    sites
                        .iter()
                        .filter(|site| site.caller == method)
                        .map(|site| site.target.key()),
                );
            }
        }
        false
    }
}
