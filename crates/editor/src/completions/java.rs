mod arguments;
mod declared_type;

use arguments::{Arguments, arguments};
pub(super) use arguments::{assignment_type, direct_return_type};
use collections::{HashMap, HashSet};
use fuzzy::StringMatch;
use gpui::{App, Entity};
use language::{Buffer, BufferSnapshot};
use lsp::{CompletionItem, CompletionItemKind, LanguageServerId};
use project::{Completion, CompletionSource, Project};
use smallvec::SmallVec;
use std::cmp::Reverse;

pub(crate) fn server(
    project: Option<&Entity<Project>>,
    buffer: &Entity<Buffer>,
    cx: &App,
) -> Option<LanguageServerId> {
    let project = project?.read(cx);
    if !project.is_local() || project.is_shared() {
        return None;
    }
    let store = project.lsp_store().read(cx);
    let mut servers = store
        .relevant_server_ids_for_capability_check(buffer, cx)
        .into_iter()
        .filter(|id| {
            store
                .language_server_for_id(*id)
                .is_some_and(|server| server.name().0 == "jdtls" && server.is_connected())
        });
    let server = servers.next()?;
    servers.next().is_none().then_some(server)
}

#[derive(Debug, PartialEq, Eq)]
struct Parameters<'a> {
    fields: SmallVec<[(&'a str, &'a str); 4]>,
    variadic: bool,
}

#[derive(Default, PartialEq, Eq, PartialOrd, Ord)]
struct Fit {
    wrong_arity: bool,
    conflicts: usize,
    expanded: bool,
    exact: Reverse<usize>,
    widening: Reverse<usize>,
    remaining: usize,
    array: Reverse<bool>,
}

struct Overload<'a> {
    fit: Fit,
    rejected: Option<bool>,
    relevance: &'a str,
    item: StringMatch,
}

impl Parameters<'_> {
    fn accepts(&self, arguments: usize) -> bool {
        arguments == self.fields.len()
            || self.variadic && arguments >= self.fields.len().saturating_sub(1)
    }

    fn add_bindings(&self, bindings: &mut HashMap<String, String>) {
        for (index, &(ty, name)) in self.fields.iter().enumerate() {
            let mut ty = ty.strip_prefix("final ").unwrap_or(ty).to_owned();
            if self.variadic && index + 1 == self.fields.len() {
                ty.push_str("[]");
            }
            bindings.entry(name.to_owned()).or_insert(ty);
        }
    }

    fn fit(&self, arguments: &Arguments, scalar_peer: bool) -> (Fit, Option<bool>) {
        let count = arguments.types.len();
        let remaining = self.fields.len().saturating_sub(count);
        if !self.accepts(count) && (arguments.complete || remaining == 0) {
            return (
                Fit {
                    wrong_arity: true,
                    ..Default::default()
                },
                None,
            );
        }
        let mut fit = Fit {
            remaining,
            expanded: self.variadic && count != self.fields.len(),
            ..Default::default()
        };
        let mut known = arguments.complete && !self.variadic;
        for (index, actual) in arguments.types.iter().enumerate() {
            let Some(mut actual) = actual.as_deref() else {
                known = false;
                continue;
            };
            let last = self.fields.len().saturating_sub(1);
            let Some(&(formal, _)) = self.fields.get(index.min(last)) else {
                break;
            };
            if self.variadic && index >= last {
                // A T vs T... pair gives a structural preference for the
                // array slot, even when JDT hasn't substituted T yet. A
                // primitive array passed to T... can only be a single T.
                if count == self.fields.len()
                    && let Some(element) = actual.strip_suffix("[]")
                    && (element == formal
                        || !primitive(element)
                            && (formal == "Object" || scalar_peer && !primitive(formal)))
                {
                    actual = element;
                    fit.array = Reverse(true);
                } else {
                    fit.expanded = true;
                }
            }
            let compact = |ch: &char| !ch.is_whitespace();
            if actual
                .chars()
                .filter(compact)
                .eq(formal.chars().filter(compact))
            {
                fit.exact.0 += 1;
            } else if widens(actual, formal) {
                fit.widening.0 += 1;
            } else if primitive(formal)
                && (primitive(actual) || actual == "String" || actual.ends_with("[]"))
                || formal.ends_with("[]") && !actual.ends_with("[]")
            {
                fit.conflicts += 1;
            } else if formal != "Object" {
                // Subtyping, boxing and generic inference are JDT's job.
                known = false;
            }
        }
        let rejected = known.then_some(fit.conflicts != 0);
        (fit, rejected)
    }
}

pub(super) fn primitive(ty: &str) -> bool {
    matches!(
        ty,
        "boolean" | "char" | "byte" | "short" | "int" | "long" | "float" | "double"
    )
}

pub(super) fn widens(actual: &str, formal: &str) -> bool {
    match actual {
        "byte" => matches!(formal, "short" | "int" | "long" | "float" | "double"),
        "short" | "char" => matches!(formal, "int" | "long" | "float" | "double"),
        "int" => matches!(formal, "long" | "float" | "double"),
        "long" => matches!(formal, "float" | "double"),
        "float" => formal == "double",
        _ => false,
    }
}

// A signature can contain nested types such as Map<K, List<V>>. Only use
// JDT's structured parameter detail, never the rendered or translated label.
fn parameters(detail: &str) -> Option<Parameters<'_>> {
    let content = detail.trim().strip_prefix('(')?.strip_suffix(')')?.trim();
    let mut result = Parameters {
        fields: SmallVec::new(),
        variadic: false,
    };
    if content.is_empty() {
        return Some(result);
    }
    if content.len() > 4096 {
        return None;
    }
    let mut depth = 0usize;
    let mut start = 0;
    for (offset, ch) in content
        .char_indices()
        .chain(std::iter::once((content.len(), ',')))
    {
        match ch {
            '<' => depth += 1,
            '>' => depth = depth.checked_sub(1)?,
            '(' | ')' | '@' | ';' | '{' | '}' => return None,
            ',' if depth == 0 => {
                let parameter = content.get(start..offset)?.trim();
                let (ty, name) = parameter.rsplit_once(char::is_whitespace)?;
                let mut ty = ty.trim_end();
                if let Some(element) = ty.strip_suffix("...") {
                    if offset != content.len() {
                        return None;
                    }
                    ty = element.trim_end();
                    result.variadic = true;
                }
                if ty.is_empty() || ty.contains("...") || !arguments::identifier(name) {
                    return None;
                }
                result.fields.push((ty, name));
                start = offset + 1;
            }
            _ => {}
        }
    }
    (depth == 0).then_some(result)
}

pub(crate) fn rank<'query>(
    matches: &mut [StringMatch],
    completions: &[Completion],
    snapshot: &BufferSnapshot,
    query_for_start: impl Fn(Option<text::Anchor>) -> &'query str,
    server: LanguageServerId,
) {
    let candidate = |item: &StringMatch| -> Option<(&Completion, &CompletionItem)> {
        let completion = completions.get(item.candidate_id)?;
        let CompletionSource::Lsp {
            server_id,
            lsp_completion,
            ..
        } = &completion.source
        else {
            return None;
        };
        if *server_id != server
            || completion.group.is_some()
            || completion.is_snippet_kind()
            || lsp_completion.preselect == Some(true)
            || lsp_completion
                .sort_text
                .as_ref()
                .is_none_or(String::is_empty)
        {
            return None;
        }
        Some((completion, lsp_completion))
    };
    // Keep provider groups, snippets, an exact typed identifier and explicit
    // preselection in place. For prefix peers JDT's relevance includes expected
    // type and accessibility, which a case-sensitive fuzzy score cannot infer.
    let prefix = |item: &StringMatch| {
        let (completion, lsp) = candidate(item)?;
        let query = query_for_start(completion.match_start);
        let name = lsp.label.get(..query.len())?;
        (name.eq_ignore_ascii_case(query) && query != lsp.label)
            .then_some((completion.match_start, &completion.replace_range))
    };
    for run in matches.chunk_by_mut(|a, b| prefix(a).is_some_and(|key| Some(key) == prefix(b))) {
        if run.len() > 1 {
            run.sort_by_key(|item| candidate(item).and_then(|(_, lsp)| lsp.sort_text.as_deref()));
        }
    }

    let family = |item: &StringMatch| {
        let (completion, lsp) = candidate(item)?;
        let CompletionSource::Lsp { insert_range, .. } = &completion.source else {
            return None;
        };
        (lsp.kind == Some(CompletionItemKind::METHOD) && completion.new_text == lsp.label)
            .then_some((
                &lsp.label,
                &completion.replace_range,
                insert_range,
                completion.match_start,
            ))
    };
    let mut invocation = None;
    let end =
        |item: &StringMatch| candidate(item).map(|(completion, _)| completion.replace_range.end);
    for run in matches.chunk_by_mut(|a, b| end(a).is_some_and(|end_a| Some(end_a) == end(b))) {
        let Some((_, range, _, _)) = run.iter().filter_map(family).nth(1) else {
            continue;
        };
        let (cached_end, arguments) =
            invocation.get_or_insert_with(|| (range.end, arguments(snapshot, range.end)));
        let Some(arguments) = arguments.as_ref().filter(|_| *cached_end == range.end) else {
            continue;
        };
        // JDT may interleave unrelated names between two overloads. Keep
        // those slots, and all explicit selection and group boundaries, fixed.
        let mut families = HashMap::<_, SmallVec<[&mut StringMatch; 2]>>::default();
        for item in run {
            if let Some(key) = family(item) {
                families.entry(key).or_default().push(item);
            }
        }
        for slots in families.into_values() {
            if slots.len() < 2 {
                continue;
            }
            let mut fixed = HashSet::default();
            let Some(signatures) = slots
                .iter()
                .map(|item| {
                    let (_, lsp) = candidate(item)?;
                    let signature = parameters(lsp.label_details.as_ref()?.detail.as_deref()?)?;
                    if !signature.variadic
                        && signature.fields.len() == arguments.types.len()
                        && let Some(&(ty, _)) = signature.fields.last()
                    {
                        fixed.insert((signature.fields.len(), ty));
                    }
                    Some((signature, lsp.sort_text.as_deref()?))
                })
                .collect::<Option<Vec<_>>>()
            else {
                continue;
            };
            let mut ranked = signatures
                .into_iter()
                .zip(&slots)
                .map(|((signature, relevance), item)| {
                    let scalar_peer = signature.variadic
                        && signature
                            .fields
                            .last()
                            .is_some_and(|&(ty, _)| fixed.contains(&(signature.fields.len(), ty)));
                    let (fit, rejected) = signature.fit(arguments, scalar_peer);
                    Overload {
                        fit,
                        rejected,
                        relevance,
                        item: (**item).clone(),
                    }
                })
                .collect::<Vec<_>>();
            for peers in ranked.chunk_by_mut(|a, b| a.relevance == b.relevance) {
                peers.sort_by(|a, b| a.fit.cmp(&b.fit));
            }
            // Only a known conflict and a known applicable alternative can
            // outweigh service relevance. Unresolved types are barriers.
            for peers in ranked.chunk_by_mut(|a, b| a.rejected.is_some() && b.rejected.is_some()) {
                peers.sort_by_key(|item| item.rejected);
            }
            for (slot, overload) in slots.into_iter().zip(ranked) {
                *slot = overload.item;
            }
        }
    }
    declared_type::rank(matches, completions, snapshot, server);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn java_completion_counts_only_unambiguous_arguments() {
        let plain_arguments = |input| {
            let arguments = arguments::scan(input, true, |_| None)?;
            arguments.complete.then_some(arguments.types.len())
        };
        assert_eq!(plain_arguments("()"), Some(0));
        assert_eq!(
            plain_arguments("(1, Map.of(\"a, b\", 3), (a, b) -> a + b, new int[]{1, 2})"),
            Some(4)
        );
        assert_eq!(
            plain_arguments("(\"a,b\", /* selected, */ \"second\")"),
            Some(2)
        );
        assert_eq!(plain_arguments("(x, // nested,\n '\\'')"), Some(2));
        assert_eq!(plain_arguments("(Map.<K,V>of())"), Some(1));
        assert_eq!(plain_arguments("(Map.<K,List<V>>of(), 2)"), Some(2));
        for broken in [
            "(",
            "(x, ",
            "(x,)",
            "(,x)",
            "(a,,b)",
            "(x]",
            "(x, /* unfinished",
            "(x, \"quoted)",
            "(Map.<K,Vof())",
            "(Map.<K,V> + x)",
            "(a < b, c > d)",
        ] {
            assert_eq!(plain_arguments(broken), None, "{broken}");
        }
    }

    #[test]
    fn java_completion_narrowing_keeps_varargs_and_generic_signatures() {
        let generic =
            parameters("(Map<K, List<V>> sources, List<A> values)").expect("generic signature");
        assert!(generic.accepts(2));
        assert!(!generic.accepts(3));
        let variadic = parameters("(String key, Object... arguments)").expect("varargs");
        assert!(variadic.accepts(1) && variadic.accepts(3) && !variadic.accepts(0));
        for invalid in [
            "(Map<K, V arg)",
            "(String key,)",
            "(Object... args, String name)",
            "unknown",
        ] {
            assert_eq!(parameters(invalid), None);
        }
    }

    #[test]
    fn java_completion_separates_array_arguments_from_varargs_expansion() {
        let fixed = parameters("(Object value)").expect("fixed signature");
        let spread = parameters("(String... names)").expect("varargs");
        for (source, use_array) in [
            ("(\"single\")", false),
            ("(new String[]{\"first\", \"second\"})", true),
            ("(new Object[]{\"item\"})", false),
        ] {
            let actual = arguments::scan(source, true, |_| None).expect("argument list");
            assert_eq!(
                spread.fit(&actual, false).0 < fixed.fit(&actual, false).0,
                use_array,
                "{source}"
            );
        }
    }

    #[test]
    fn java_completion_keeps_partial_slots_and_rejects_truncated_input() {
        let input = "(0xFF, -32L, 4.0f, 2e3, true, unknown(), ";
        let arguments = arguments::scan(input, true, |_| None).expect("open call");
        assert!(!arguments.complete);
        assert_eq!(
            arguments
                .types
                .iter()
                .map(Option::as_deref)
                .collect::<Vec<_>>(),
            [
                Some("int"),
                Some("long"),
                Some("float"),
                Some("double"),
                Some("boolean"),
                None,
                None
            ]
        );
        assert!(arguments::scan(input, false, |_| None).is_none());
    }

    #[test]
    fn java_completion_preserves_order_between_equally_inapplicable_methods() {
        let call = arguments::scan("(unknown())", true, |_| None).expect("argument list");
        let two = parameters("(int a, long b)").expect("first overload");
        let none = parameters("()").expect("second overload");
        assert!(two.fit(&call, false) == none.fit(&call, false));
    }
}
