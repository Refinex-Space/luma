use fuzzy::StringMatch;
use gpui::{App, Entity};
use language::{Buffer, BufferSnapshot, ToOffset};
use lsp::{CompletionItem, CompletionItemKind, LanguageServerId};
use project::{Completion, CompletionSource, Project};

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

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
struct Parameters {
    count: usize,
    variadic: bool,
}

impl Parameters {
    fn accepts(self, arguments: usize) -> bool {
        arguments == self.count || self.variadic && arguments >= self.count.saturating_sub(1)
    }
}

// A signature can contain nested types such as Map<K, List<V>>. Only use
// JDT's structured parameter detail, never the rendered or translated label.
fn parameters(detail: &str) -> Option<Parameters> {
    let content = detail.trim().strip_prefix('(')?.strip_suffix(')')?.trim();
    if content.is_empty() {
        return Some(Parameters {
            count: 0,
            variadic: false,
        });
    }
    let mut depth = 0usize;
    let mut count = 1;
    let mut start = 0;
    for (offset, ch) in content.char_indices() {
        match ch {
            '<' => depth += 1,
            '>' => depth = depth.checked_sub(1)?,
            '(' | ')' | '@' | ';' | '{' | '}' => return None,
            ',' if depth == 0 => {
                let parameter = content.get(start..offset)?.trim();
                if parameter.is_empty() || parameter.contains("...") {
                    return None;
                }
                start = offset + 1;
                count += 1;
            }
            _ => {}
        }
    }
    let last = content.get(start..)?.trim();
    (depth == 0 && !last.is_empty()).then_some(Parameters {
        count,
        variadic: last.contains("..."),
    })
}

// A plain Java buffer can have a running JDT before its grammar is available.
// Restrict this fallback to balanced, unambiguous argument lists. In particular
// '<' could be a comparison or open generic arguments, and a text block can
// contain arbitrary delimiters.
fn plain_arguments(input: &str) -> Option<usize> {
    let mut input = input.strip_prefix('(')?.chars().peekable();
    let mut stack = vec![')'];
    let mut count = 0;
    let mut argument = false;
    while let Some(ch) = input.next() {
        match ch {
            ch if ch.is_whitespace() => continue,
            '/' if input.next_if_eq(&'/').is_some() => {
                input.find(|ch| *ch == '\n')?;
                continue;
            }
            '/' if input.next_if_eq(&'*').is_some() => {
                loop {
                    if input.next()? == '*' && input.next_if_eq(&'/').is_some() {
                        break;
                    }
                }
                continue;
            }
            '"' | '\'' => {
                if ch == '"' && input.peek() == Some(&'"') && input.clone().nth(1) == Some('"') {
                    return None;
                }
                loop {
                    match input.next()? {
                        '\\' => {
                            input.next()?;
                        }
                        '\n' | '\r' => return None,
                        quote if quote == ch => break,
                        _ => {}
                    }
                }
            }
            '(' => stack.push(')'),
            '[' => stack.push(']'),
            '{' => stack.push('}'),
            ')' | ']' | '}' => {
                if stack.pop()? != ch {
                    return None;
                }
                if stack.is_empty() {
                    return (argument || count == 0).then_some(count + usize::from(argument));
                }
            }
            ',' if stack.len() == 1 => {
                if !argument {
                    return None;
                }
                count += 1;
                argument = false;
                continue;
            }
            '-' if input.next_if_eq(&'>').is_some() => {}
            ';' | '<' | '>' if stack.len() == 1 => return None,
            '\\' => return None,
            _ => {}
        }
        argument = true;
    }
    None
}

fn arguments(snapshot: &BufferSnapshot, end: text::Anchor) -> Option<usize> {
    if !end.is_valid(snapshot) {
        return None;
    }
    let offset = end.to_offset(snapshot);
    let suffix = snapshot.chars_at(offset).take(4096).collect::<String>();
    let input = suffix.trim_start();
    if !input.starts_with('(') {
        return None;
    }
    let open = offset + suffix.len() - input.len();
    if let Some(mut node) = snapshot.syntax_ancestor(open..open + 1) {
        if node.kind() == "(" {
            node = node.parent()?;
        }
        if node.kind() != "argument_list"
            || node.has_error()
            || node.start_byte() != open
            || node.parent()?.kind() != "method_invocation"
        {
            return None;
        }
        let mut cursor = node.walk();
        return Some(
            node.named_children(&mut cursor)
                .filter(|argument| !argument.is_extra())
                .count(),
        );
    }
    plain_arguments(input)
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
                &lsp.sort_text,
                &completion.replace_range,
                insert_range,
                completion.match_start,
            ))
    };
    let mut invocation = None;
    for overloaded in
        matches.chunk_by_mut(|a, b| family(a).is_some_and(|key| Some(key) == family(b)))
    {
        let [first, _, ..] = overloaded else { continue };
        let Some((completion, _)) = candidate(first) else {
            continue;
        };
        let end = completion.replace_range.end;
        let (cached_end, arity) =
            *invocation.get_or_insert_with(|| (end, arguments(snapshot, end)));
        let Some(arity) = arity.filter(|_| cached_end == end) else {
            continue;
        };
        let signature = |item: &StringMatch| {
            parameters(
                candidate(item)?
                    .1
                    .label_details
                    .as_ref()?
                    .detail
                    .as_deref()?,
            )
        };
        if overloaded.iter().all(|item| signature(item).is_some()) {
            // One argument may be an array or a vararg. Preserve the original
            // order of every compatible overload and leave resolution to JDT.
            overloaded.sort_by_cached_key(|item| {
                signature(item).is_some_and(|params| !params.accepts(arity))
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn java_completion_counts_only_unambiguous_arguments() {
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
        for broken in [
            "(",
            "(x, ",
            "(x,)",
            "(,x)",
            "(a,,b)",
            "(x]",
            "(x, /* unfinished",
            "(x, \"quoted)",
            "(Map.<K,V>of())",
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
}
