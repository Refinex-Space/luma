use super::{BufferSnapshot, calls::Position, children, identifier_text};
use std::collections::BTreeMap;
use tree_sitter::Node;

const MAX_ARGUMENTS: usize = 32;
const MAX_DEPTH: usize = 12;
const MAX_NODES: usize = 512;

#[derive(Clone, Copy)]
pub(super) struct Reference<'a> {
    pub(super) name: Node<'a>,
    pub(super) arguments: Option<Node<'a>>,
}

impl<'a> Reference<'a> {
    pub(super) fn parse(node: Node<'a>) -> Option<Self> {
        let (name, arguments) = match node.kind() {
            "generic_type" => {
                let mut parts = children(node);
                let name = parts.next()?;
                let arguments = parts.next()?;
                if parts.next().is_some() {
                    return None;
                }
                (name, Some(arguments))
            }
            // TypeScript keeps the arguments beside the expression being extended.
            "extends_clause" => {
                let name = node.child_by_field_name("value")?;
                let arguments = node.child_by_field_name("type_arguments");
                if children(node).count() != 1 + usize::from(arguments.is_some()) {
                    return None;
                }
                (name, arguments)
            }
            _ => (node, None),
        };
        if name.is_missing()
            || !matches!(name.kind(), "identifier" | "type_identifier")
            || arguments.is_some_and(|list| {
                list.kind() != "type_arguments"
                    || list.has_error()
                    || list.named_child_count() == 0
                    || list.named_child_count() > MAX_ARGUMENTS
            })
        {
            return None;
        }
        Some(Self { name, arguments })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Type {
    Variable(Position),
    Nominal(Position, Vec<Type>),
    Builtin(String, Vec<Type>),
}

pub(super) type Environment = BTreeMap<String, Type>;

pub(super) fn parameters(
    source: &BufferSnapshot,
    document: usize,
    owner: Node<'_>,
) -> Option<Vec<(String, Position)>> {
    let Some(list) = owner.child_by_field_name("type_parameters") else {
        return Some(Vec::new());
    };
    if list.has_error() || list.named_child_count() > MAX_ARGUMENTS {
        return None;
    }
    let mut parameters = Vec::new();
    for parameter in children(list) {
        let mut parts = children(parameter);
        let name = parts.next()?;
        if parameter.kind() != "type_parameter"
            || name.kind() != "type_identifier"
            || parts.next().is_some()
        {
            return None;
        }
        let spelling = identifier_text(source, name).into_owned();
        if parameters.iter().any(|(other, _)| *other == spelling) {
            return None;
        }
        parameters.push((spelling, Position::new(document, name.byte_range())));
    }
    (!parameters.is_empty()).then_some(parameters)
}

#[derive(Default)]
pub(super) struct Substitution {
    solutions: BTreeMap<Position, Type>,
    nodes: usize,
    pub(super) exhausted: bool,
}

impl Substitution {
    pub(super) fn charge(&mut self, depth: usize) -> Option<()> {
        self.nodes += 1;
        self.exhausted |= self.nodes > MAX_NODES || depth > MAX_DEPTH;
        (!self.exhausted).then_some(())
    }

    // Only the implementation's slots can be unknown. Actual receiver
    // arguments are concrete, so unification cannot introduce recursive types.
    pub(super) fn unify(&mut self, pattern: &[Type], actual: &[Type]) -> Option<()> {
        if pattern.len() != actual.len() {
            return None;
        }
        for (pattern, actual) in pattern.iter().zip(actual) {
            match (pattern, actual) {
                (Type::Variable(slot), value) => {
                    if self.solutions.get(slot).is_some_and(|known| known != value) {
                        return None;
                    }
                    self.solutions.entry(*slot).or_insert_with(|| value.clone());
                }
                (Type::Nominal(left, nested), Type::Nominal(right, values)) if left == right => {
                    self.unify(nested, values)?;
                }
                (Type::Builtin(left, nested), Type::Builtin(right, values)) if left == right => {
                    self.unify(nested, values)?;
                }
                _ => return None,
            }
        }
        Some(())
    }

    // Charge before copying each node. Edges such as A<T> extends B<Pair<T,T>>
    // can expand exponentially even when the number of declarations is small.
    pub(super) fn expand(&mut self, term: &Type, depth: usize, concrete: bool) -> Option<Type> {
        self.charge(depth)?;
        let term = match term {
            Type::Variable(slot) if concrete => self.solutions.get(slot)?.clone(),
            Type::Variable(slot) => return Some(Type::Variable(*slot)),
            Type::Nominal(name, arguments) => {
                return Some(Type::Nominal(
                    *name,
                    self.expand_all(arguments, depth, concrete)?,
                ));
            }
            Type::Builtin(name, arguments) => {
                return Some(Type::Builtin(
                    name.clone(),
                    self.expand_all(arguments, depth, concrete)?,
                ));
            }
        };
        self.expand(&term, depth, false)
    }

    fn expand_all(&mut self, terms: &[Type], depth: usize, concrete: bool) -> Option<Vec<Type>> {
        terms
            .iter()
            .map(|term| self.expand(term, depth + 1, concrete))
            .collect()
    }
}
