use super::{
    BufferSnapshot, Dispatch, DispatchOwners,
    calls::{self, Method, token},
    children, hierarchy, identifier_text,
    substitution::{Environment, Type, parameters},
};
use std::{borrow::Cow, ops::Range};
use tree_sitter::Node;

#[derive(Clone)]
pub(super) struct Candidate<'a> {
    pub(super) dispatch: &'a Dispatch,
    pub(super) owners: DispatchOwners,
    pub(super) method: Method<'a>,
    pub(super) receiver: Range<usize>,
    pub(super) projected_arguments: Option<Vec<Range<usize>>>,
}

// Receiver and member are separate from the positional argument list. Restrict
// receivers to names that the flow evaluator can identify at this exact use.
pub(super) fn instance(call: Node<'_>) -> Option<(Node<'_>, Node<'_>)> {
    let (receiver, reference) = match call.kind() {
        "method_invocation" => (
            call.child_by_field_name("object")?,
            call.child_by_field_name("name")?,
        ),
        "call_expression" if !token(call, "optional_chain") && !token(call, "?.") => {
            let member = call.child_by_field_name("function")?;
            match member.kind() {
                "field_expression" => (
                    member.child_by_field_name("value")?,
                    member.child_by_field_name("field")?,
                ),
                "member_expression" if member.child_by_field_name("optional_chain").is_none() => (
                    member.child_by_field_name("object")?,
                    member.child_by_field_name("property")?,
                ),
                _ => return None,
            }
        }
        _ => return None,
    };
    let arguments = call.child_by_field_name("arguments")?;
    (receiver.kind() == "identifier"
        && matches!(
            reference.kind(),
            "identifier" | "field_identifier" | "property_identifier"
        )
        && call.child_by_field_name("type_arguments").is_none()
        && matches!(arguments.kind(), "arguments" | "argument_list")
        && !children(arguments)
            .any(|node| matches!(node.kind(), "spread_element" | "reference_expression")))
    .then_some((receiver, reference))
}

#[derive(Clone)]
pub(super) struct Annotation<'a> {
    pub(super) name: Cow<'a, str>,
    pub(super) receiver: bool,
    pub(super) range: Range<usize>,
}

pub(super) fn annotation<'a>(source: &'a BufferSnapshot, name: Node<'_>) -> Option<Annotation<'a>> {
    let declaration = name.parent()?;
    let annotation = declaration.child_by_field_name("type").or_else(|| {
        if declaration.kind() == "variable_declarator" {
            declaration.parent()?.child_by_field_name("type")
        } else {
            None
        }
    })?;
    let rust = matches!(declaration.kind(), "parameter" | "let_declaration");
    let (name, receiver) = if rust && annotation.kind() == "reference_type" {
        let object = annotation.child_by_field_name("type")?;
        if object.kind() != "dynamic_type" || token(annotation, "mutable_specifier") {
            return None;
        }
        let name = object.child_by_field_name("trait")?;
        (
            name,
            matches!(name.kind(), "type_identifier" | "generic_type"),
        )
    } else {
        let name = simple_type(annotation)?;
        (
            name,
            !rust && matches!(name.kind(), "type_identifier" | "generic_type"),
        )
    };
    Some(Annotation {
        name: identifier_text(source, name),
        range: name.byte_range(),
        receiver,
    })
}

fn simple_type(node: Node<'_>) -> Option<Node<'_>> {
    let node = if node.kind() == "type_annotation" {
        children(node).next()?
    } else {
        node
    };
    matches!(
        node.kind(),
        "primitive_type"
            | "unit_type"
            | "type_identifier"
            | "generic_type"
            | "scoped_type_identifier"
            | "predefined_type"
            | "integral_type"
            | "floating_point_type"
            | "boolean_type"
            | "void_type"
    )
    .then_some(node)
}

fn modifier(node: Node<'_>, kind: &str) -> bool {
    token(node, kind)
        || children(node).any(|child| match child.kind() {
            "accessibility_modifier" => token(child, kind),
            "modifiers" => {
                token(child, kind)
                    || children(child).any(|nested| {
                        matches!(nested.kind(), "visibility" | "modifier") && token(nested, kind)
                    })
            }
            _ => false,
        })
}

struct Signature<'a> {
    parameters: Vec<Node<'a>>,
    result: Option<Node<'a>>,
}

impl<'a> Signature<'a> {
    fn types(&self) -> impl Iterator<Item = Node<'a>> + '_ {
        self.parameters.iter().copied().chain(self.result)
    }

    fn project(
        &self,
        proof: &mut hierarchy::Proof<'a>,
        document: usize,
        environment: &Environment,
    ) -> Option<Vec<Type>> {
        self.types()
            .map(|node| proof.project(document, node, environment))
            .collect()
    }
}

fn signature(method: Node<'_>, base: bool) -> Option<Signature<'_>> {
    if method.has_error()
        || method.descendant_count() > calls::MAX_NODES
        || method.child_by_field_name("type_parameters").is_some()
        || (!base && method.child_by_field_name("body").is_none())
    {
        return None;
    }
    let owner = method.parent()?.parent()?;
    let mut parameters = children(method.child_by_field_name("parameters")?);
    let result = match (method.kind(), owner.kind(), base) {
        ("function_signature_item" | "function_item", "trait_item", true)
        | ("function_item", "impl_item", false) => {
            let receiver = parameters.next()?;
            if receiver.kind() != "self_parameter"
                || !token(receiver, "&")
                || token(receiver, "mutable_specifier")
                || (!base
                    && (owner.child_by_field_name("type_parameters").is_some()
                        || owner.child_by_field_name("trait").is_none()))
                || children(method)
                    .any(|child| matches!(child.kind(), "function_modifiers" | "where_clause"))
                || method
                    .prev_named_sibling()
                    .is_some_and(|child| child.kind() == "attribute_item")
            {
                return None;
            }
            method
                .child_by_field_name("return_type")
                .filter(|result| result.kind() != "unit_type")
        }
        ("method_declaration", "interface_declaration", true)
        | ("method_declaration", "class_declaration", _) => {
            if modifier(method, "static")
                || modifier(method, "private")
                || base && (modifier(method, "final") || modifier(owner, "final"))
                || !base && modifier(method, "abstract")
                || method.child_by_field_name("dimensions").is_some()
            {
                return None;
            }
            Some(method.child_by_field_name("type")?)
        }
        ("method_signature", "interface_declaration", true)
        | ("abstract_method_signature", "abstract_class_declaration", true)
        | ("method_definition", "class_declaration" | "abstract_class_declaration", _) => {
            if ["static", "private", "async", "get", "set", "*", "?"]
                .into_iter()
                .any(|kind| modifier(method, kind))
                || method.child_by_field_name("name")?.kind() != "property_identifier"
            {
                return None;
            }
            Some(method.child_by_field_name("return_type")?)
        }
        _ => return None,
    };
    let mut types = Vec::new();
    for parameter in parameters {
        let name = parameter
            .child_by_field_name("pattern")
            .or_else(|| parameter.child_by_field_name("name"))?;
        if name.kind() != "identifier"
            || !matches!(
                parameter.kind(),
                "parameter" | "formal_parameter" | "required_parameter"
            )
            || parameter.child_by_field_name("value").is_some()
            || parameter.child_by_field_name("dimensions").is_some()
        {
            return None;
        }
        types.push(simple_type(parameter.child_by_field_name("type")?)?);
    }
    Some(Signature {
        parameters: types,
        result: match result {
            Some(result) => Some(simple_type(result)?),
            None => None,
        },
    })
}

pub(super) fn implementation(method: Node<'_>) -> bool {
    signature(method, false).is_some()
}

pub(super) fn resolve<'a>(
    proof: &mut hierarchy::Proof<'a>,
    dispatch: &'a Dispatch,
    caller: Node<'a>,
    reference: Node<'a>,
    declaration: Node<'a>,
    implementation: Node<'a>,
    mut annotation: impl FnMut(Node<'a>, bool) -> Option<Node<'a>>,
) -> Option<Candidate<'a>> {
    let documents = proof.documents;
    let binding = &dispatch.definition;
    let caller_source = documents.get(binding.caller)?;
    let base_source = documents.get(binding.callee)?;
    let source = documents.get(dispatch.implementation)?;
    let mut call = reference.parent()?;
    if matches!(call.kind(), "field_expression" | "member_expression") {
        call = call.parent()?;
    }
    let base = declaration.parent()?;
    let method = implementation.parent()?;
    let (object, selector) = instance(call)?;
    if caller.has_error()
        || caller.descendant_count() > calls::MAX_NODES
        || selector != reference
        || base.child_by_field_name("name")? != declaration
        || method.child_by_field_name("name")? != implementation
        || identifier_text(caller_source, reference) != identifier_text(base_source, declaration)
        || identifier_text(base_source, declaration) != identifier_text(source, implementation)
    {
        return None;
    }
    let expected = signature(base, true)?;
    let actual = signature(method, false)?;
    let arguments = call.child_by_field_name("arguments")?;
    if expected.parameters.len() != children(arguments).count()
        || expected.parameters.len() != actual.parameters.len()
        || expected.result.is_some() != actual.result.is_some()
    {
        return None;
    }
    let base_owner = base.parent()?.parent()?;
    let owner = method.parent()?.parent()?;
    let declaration_name = base_owner.child_by_field_name("name")?;
    let receiver = annotation(object, true)?;
    let owner_name = if owner.kind() == "impl_item" {
        owner.child_by_field_name("type")?
    } else {
        owner.child_by_field_name("name")?
    };
    if !matches!(owner_name.kind(), "identifier" | "type_identifier") {
        return None;
    }
    let variables = parameters(source, dispatch.implementation, owner)?;
    let specialized = receiver.kind() == "generic_type"
        || base_owner.child_by_field_name("type_parameters").is_some()
        || expected
            .types()
            .chain(actual.types())
            .any(|node| node.kind() == "generic_type")
        || actual.types().any(|node| {
            node.kind() == "type_identifier"
                && variables
                    .iter()
                    .any(|(name, _)| *name == identifier_text(source, node))
        });
    let rust = owner.kind() == "impl_item";
    if !rust {
        proof.verify(dispatch, receiver, base_owner, owner, specialized)?;
    } else if !specialized {
        // A supertrait bound alone does not implement its methods for this type.
        let implemented = owner.child_by_field_name("trait")?;
        let expected = identifier_text(base_source, declaration_name);
        if implemented.kind() != "type_identifier"
            || identifier_text(source, implemented) != expected
            || identifier_text(caller_source, receiver) != expected
        {
            return None;
        }
    }
    let projected_arguments = if specialized {
        let (declaration, implementation) = if rust {
            (
                proof.verify_trait(dispatch, receiver, base_owner, owner)?,
                Environment::new(),
            )
        } else {
            (
                proof.environment(binding.callee, base_owner)?,
                proof.environment(dispatch.implementation, owner)?,
            )
        };
        let formal = expected.project(proof, binding.callee, &declaration)?;
        let concrete = actual.project(proof, dispatch.implementation, &implementation)?;
        if formal != concrete {
            return None;
        }
        let mut annotations = Vec::new();
        for (argument, parameter) in children(arguments).zip(&formal) {
            let node = annotation(argument, false)?;
            if proof.project(binding.caller, node, &Environment::new())? != *parameter {
                return None;
            }
            annotations.push(node.byte_range());
        }
        Some(annotations)
    } else {
        if !expected.types().zip(actual.types()).all(|(left, right)| {
            identifier_text(base_source, left) == identifier_text(source, right)
        }) {
            return None;
        }
        None
    };
    Some(Candidate {
        dispatch,
        owners: DispatchOwners {
            declaration: declaration_name.byte_range(),
            implementation: owner_name.byte_range(),
        },
        receiver: receiver.byte_range(),
        projected_arguments,
        method: Method {
            document: dispatch.implementation,
            node: method,
        },
    })
}
