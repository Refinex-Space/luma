use super::{
    BufferSnapshot, Dispatch, DispatchOwners,
    calls::{self, Method, token},
    children, identifier_text,
};
use std::borrow::Cow;
use tree_sitter::Node;

#[derive(Clone)]
pub(super) struct Candidate<'a> {
    pub(super) dispatch: &'a Dispatch,
    pub(super) owners: DispatchOwners,
    pub(super) method: Method<'a>,
    pub(super) receiver: Cow<'a, str>,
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
        (name, name.kind() == "type_identifier")
    } else {
        let name = simple_type(annotation)?;
        (name, !rust && name.kind() == "type_identifier")
    };
    Some(Annotation {
        name: identifier_text(source, name),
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

#[derive(PartialEq)]
struct Signature<'a> {
    parameters: Vec<Cow<'a, str>>,
    result: Cow<'a, str>,
}

fn signature<'a>(
    source: &'a BufferSnapshot,
    method: Node<'_>,
    base: bool,
) -> Option<Signature<'a>> {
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
                || owner.child_by_field_name("type_parameters").is_some()
                || (!base && owner.child_by_field_name("trait").is_none())
                || children(method)
                    .any(|child| matches!(child.kind(), "function_modifiers" | "where_clause"))
                || method
                    .prev_named_sibling()
                    .is_some_and(|child| child.kind() == "attribute_item")
            {
                return None;
            }
            method.child_by_field_name("return_type")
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
        types.push(identifier_text(
            source,
            simple_type(parameter.child_by_field_name("type")?)?,
        ));
    }
    Some(Signature {
        parameters: types,
        result: match result {
            Some(result) => identifier_text(source, simple_type(result)?),
            None => Cow::Borrowed("()"),
        },
    })
}

pub(super) fn implementation(source: &BufferSnapshot, method: Node<'_>) -> bool {
    signature(source, method, false).is_some()
}

fn overrides(source: &BufferSnapshot, owner: Node<'_>, base: Node<'_>, expected: &str) -> bool {
    let matches = |node: Node<'_>| {
        matches!(node.kind(), "type_identifier" | "identifier")
            && identifier_text(source, node) == expected
    };
    match (owner.kind(), base.kind()) {
        ("impl_item", "trait_item") => owner.child_by_field_name("trait").is_some_and(matches),
        ("class_declaration" | "abstract_class_declaration", "interface_declaration") => {
            owner
                .child_by_field_name("interfaces")
                .into_iter()
                .flat_map(children)
                .filter(|list| list.kind() == "type_list")
                .flat_map(children)
                .any(matches)
                || children(owner)
                    .filter(|item| item.kind() == "class_heritage")
                    .flat_map(children)
                    .filter(|item| item.kind() == "implements_clause")
                    .flat_map(children)
                    .any(matches)
        }
        (
            "class_declaration" | "abstract_class_declaration",
            "class_declaration" | "abstract_class_declaration",
        ) => {
            owner
                .child_by_field_name("superclass")
                .into_iter()
                .flat_map(children)
                .any(matches)
                || children(owner)
                    .filter(|item| item.kind() == "class_heritage")
                    .flat_map(children)
                    .filter(|item| item.kind() == "extends_clause")
                    .filter_map(|item| item.child_by_field_name("value"))
                    .any(matches)
        }
        _ => false,
    }
}

pub(super) fn resolve<'a>(
    documents: &'a [BufferSnapshot],
    dispatch: &'a Dispatch,
    caller: Node<'a>,
    reference: Node<'a>,
    declaration: Node<'a>,
    implementation: Node<'a>,
) -> Option<(Method<'a>, Candidate<'a>)> {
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
    if caller.has_error()
        || caller.descendant_count() > calls::MAX_NODES
        || instance(call)?.1 != reference
        || base.child_by_field_name("name")? != declaration
        || method.child_by_field_name("name")? != implementation
        || identifier_text(caller_source, reference) != identifier_text(base_source, declaration)
        || identifier_text(base_source, declaration) != identifier_text(source, implementation)
    {
        return None;
    }
    let expected = signature(base_source, base, true)?;
    if expected.parameters.len() != children(call.child_by_field_name("arguments")?).count()
        || expected != signature(source, method, false)?
    {
        return None;
    }
    let base_owner = base.parent()?.parent()?;
    let owner = method.parent()?.parent()?;
    let declaration_name = base_owner.child_by_field_name("name")?;
    let receiver = identifier_text(base_source, declaration_name);
    let owner_name = if owner.kind() == "impl_item" {
        owner.child_by_field_name("type")?
    } else {
        owner.child_by_field_name("name")?
    };
    if !matches!(owner_name.kind(), "identifier" | "type_identifier")
        || !overrides(source, owner, base_owner, &receiver)
    {
        return None;
    }
    Some((
        Method {
            document: binding.caller,
            node: caller,
        },
        Candidate {
            dispatch,
            owners: DispatchOwners {
                declaration: declaration_name.byte_range(),
                implementation: owner_name.byte_range(),
            },
            receiver,
            method: Method {
                document: dispatch.implementation,
                node: method,
            },
        },
    ))
}
