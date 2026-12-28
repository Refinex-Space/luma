use crate::{BufferSnapshot, Grammar, HighlightSource, Language};
use anyhow::{Context as _, Result, bail, ensure};
use std::{collections::BTreeMap, ops::Range, sync::Arc};
use tree_sitter::Node;

const TEMPLATE_LIMIT: usize = 4096;
const MAX_DEPTH: usize = 128;

pub struct Pattern {
    language: Arc<Language>,
    root: Shape,
    variables: Vec<Variable>,
    seed: String,
}

struct Variable {
    name: String,
    kind: Option<String>,
}

struct Hole<'a> {
    range: Range<usize>,
    name: &'a str,
    kind: Option<&'a str>,
}

fn word(text: &str) -> bool {
    text.starts_with(|ch: char| ch.is_ascii_alphabetic() || ch == '_')
        && text
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == b'_')
}

fn holes(text: &str) -> Result<Vec<Hole<'_>>> {
    ensure!(
        text.len() <= TEMPLATE_LIMIT,
        "Structural template exceeds 4 KiB"
    );
    let mut result = Vec::new();
    let mut offset = 0;
    while let Some(start) = text.get(offset..).and_then(|tail| tail.find('$')) {
        let start = start + offset;
        let rest = text.get(start + 1..).context("Invalid placeholder")?;
        if !rest.starts_with(|ch: char| ch.is_ascii_alphabetic() || ch == '_') {
            offset = start + 1;
            continue;
        }
        let (body, _) = rest
            .split_once('$')
            .context("Unclosed structural placeholder")?;
        let (name, kind) = body
            .split_once(':')
            .map_or((body, None), |(name, kind)| (name, Some(kind)));
        ensure!(
            word(name) && kind.is_none_or(word),
            "Invalid structural placeholder"
        );
        offset = start + body.len() + 2;
        result.push(Hole {
            range: start..offset,
            name,
            kind,
        });
    }
    Ok(result)
}

struct Template {
    text: String,
    variables: Vec<Variable>,
    markers: BTreeMap<usize, (usize, usize)>,
}

impl Template {
    fn parse(input: &str, grammar: &Grammar) -> Result<Self> {
        let mut variables = Vec::<Variable>::new();
        let mut markers = BTreeMap::new();
        let mut text = String::new();
        let mut offset = 0;
        for hole in holes(input)? {
            text.push_str(
                input
                    .get(offset..hole.range.start)
                    .context("Invalid placeholder boundary")?,
            );
            if let Some(kind) = hole.kind {
                let symbol = grammar.ts_language.id_for_node_kind(kind, true);
                ensure!(
                    grammar.ts_language.node_kind_for_id(symbol) == Some(kind)
                        && grammar.ts_language.node_kind_is_named(symbol),
                    "Unknown structural node kind"
                );
            }
            let index = if let Some(index) = variables
                .iter()
                .position(|variable| variable.name == hole.name)
            {
                let variable = variables
                    .get_mut(index)
                    .context("Missing structural variable")?;
                if let Some(kind) = hole.kind {
                    ensure!(
                        variable
                            .kind
                            .as_deref()
                            .is_none_or(|previous| previous == kind),
                        "Conflicting structural variable constraints"
                    );
                    variable.kind = Some(kind.to_owned());
                }
                index
            } else {
                variables.push(Variable {
                    name: hole.name.to_owned(),
                    kind: hole.kind.map(str::to_owned),
                });
                variables.len() - 1
            };
            // Byte ranges, not marker spelling, distinguish a hole from an
            // actual identifier in the user's template.
            let start = text.len();
            text.push_str("__v");
            markers.insert(start, (text.len(), index));
            offset = hole.range.end;
        }
        text.push_str(input.get(offset..).context("Invalid structural suffix")?);
        Ok(Self {
            text,
            variables,
            markers,
        })
    }
}

fn skip(node: Node<'_>) -> bool {
    node.is_extra()
        || node.is_error()
        || node.is_missing()
        || matches!(
            node.kind(),
            "comment" | "line_comment" | "block_comment" | "doc_comment"
        )
}

fn opaque(node: Node<'_>) -> bool {
    matches!(
        node.kind(),
        "string"
            | "string_literal"
            | "raw_string_literal"
            | "character_literal"
            | "char_literal"
            | "byte_string_literal"
            | "raw_byte_string_literal"
            | "text_block"
            | "template_string"
            | "regex"
            | "jsx_text"
    )
}

enum Shape {
    Variable(usize),
    Token(u16, String),
    Branch(u16, Vec<Shape>),
}

impl Shape {
    fn can_start_at(&self, node: Node<'_>) -> bool {
        match self {
            Self::Variable(_) => false,
            Self::Token(kind, _) | Self::Branch(kind, _) => *kind == node.kind_id(),
        }
    }

    fn compile(
        node: Node<'_>,
        source: &str,
        prefix: usize,
        template: &Template,
        used: &mut usize,
        seed: &mut String,
        depth: usize,
    ) -> Result<Self> {
        ensure!(
            depth <= MAX_DEPTH,
            "Structural pattern is too deeply nested"
        );
        if let Some((end, slot)) = template.markers.get(&(node.start_byte() - prefix))
            && *end + prefix == node.end_byte()
            && node.is_named()
            && node.kind().ends_with("identifier")
        {
            *used += 1;
            return Ok(Self::Variable(*slot));
        }
        if node.child_count() == 0 || opaque(node) {
            let literal = source
                .get(node.byte_range())
                .context("Invalid grammar span")?;
            if node.kind().ends_with("identifier") && literal.len() > seed.len() {
                literal.clone_into(seed);
            }
            return Ok(Self::Token(node.kind_id(), literal.to_owned()));
        }
        let mut cursor = node.walk();
        let mut children = Vec::new();
        for child in node.children(&mut cursor).filter(|child| !skip(*child)) {
            children.push(Self::compile(
                child,
                source,
                prefix,
                template,
                used,
                seed,
                depth + 1,
            )?);
        }
        Ok(Self::Branch(node.kind_id(), children))
    }

    fn accepts<'tree>(
        &self,
        node: Node<'tree>,
        source: &str,
        variables: &[Variable],
        bindings: &mut [Option<Node<'tree>>],
    ) -> bool {
        match self {
            Self::Variable(index) => {
                let (Some(variable), Some(binding)) =
                    (variables.get(*index), bindings.get_mut(*index))
                else {
                    return false;
                };
                if !node.is_named()
                    || variable
                        .kind
                        .as_deref()
                        .is_some_and(|kind| node.kind() != kind)
                {
                    return false;
                }
                if let Some(previous) = binding {
                    equivalent(*previous, node, source, 0)
                } else {
                    *binding = Some(node);
                    true
                }
            }
            Self::Token(kind, literal) => {
                node.kind_id() == *kind && source.get(node.byte_range()) == Some(literal.as_str())
            }
            Self::Branch(kind, parts) => {
                if node.kind_id() != *kind {
                    return false;
                }
                let mut cursor = node.walk();
                let mut children = node.children(&mut cursor).filter(|child| !skip(*child));
                parts.iter().all(|part| {
                    children
                        .next()
                        .is_some_and(|child| part.accepts(child, source, variables, bindings))
                }) && children.next().is_none()
            }
        }
    }
}

fn equivalent(left: Node<'_>, right: Node<'_>, source: &str, depth: usize) -> bool {
    if left.kind_id() != right.kind_id() || depth > MAX_DEPTH {
        return false;
    }
    if left.child_count() == 0 || opaque(left) {
        return source.get(left.byte_range()) == source.get(right.byte_range());
    }
    let mut left_cursor = left.walk();
    let mut right_cursor = right.walk();
    let mut right_children = right
        .children(&mut right_cursor)
        .filter(|child| !skip(*child));
    for child in left
        .children(&mut left_cursor)
        .filter(|child| !skip(*child))
    {
        if !right_children
            .next()
            .is_some_and(|other| equivalent(child, other, source, depth + 1))
        {
            return false;
        }
    }
    right_children.next().is_none()
}

fn wrappers(language: &Language) -> Result<&'static [(&'static str, &'static str)]> {
    match language.name().as_ref() {
        "Rust" => Ok(&[
            ("fn __f(){let _ = (", ");}"),
            ("fn __f(){", "\n}"),
            ("", ""),
        ]),
        "TypeScript" | "TSX" => Ok(&[
            ("const __v = (", ");"),
            ("function __f(){", "\n}"),
            ("", ""),
        ]),
        "Java" => Ok(&[
            ("class __C{Object __f(){return ", ";}}"),
            ("class __C{void __f(){", "\n}}"),
            ("class __C{", "\n}"),
            ("", ""),
        ]),
        _ => bail!("No structural grammar wrapper for this language"),
    }
}

impl Pattern {
    pub fn compile(language: Arc<Language>, pattern: &str) -> Result<Self> {
        ensure!(
            !pattern.trim().is_empty() && pattern.len() <= TEMPLATE_LIMIT,
            "Expected a structural pattern of at most 4 KiB"
        );
        let grammar = language.grammar().context("Missing structural grammar")?;
        let template = Template::parse(pattern.trim(), grammar)?;
        for &(before, after) in wrappers(&language)? {
            let source = format!("{before}{}{after}", template.text);
            let tree = HighlightSource::parse(source.as_str(), grammar)?;
            let root = tree.root_node();
            if root.has_error() {
                continue;
            }
            let range = before.len()..before.len() + template.text.len();
            let Some(node) = root.named_descendant_for_byte_range(range.start, range.end) else {
                continue;
            };
            if node.byte_range() != range || skip(node) || node == root {
                continue;
            }
            let mut used = 0;
            let mut seed = String::new();
            let shape = Shape::compile(
                node,
                &source,
                before.len(),
                &template,
                &mut used,
                &mut seed,
                0,
            )?;
            ensure!(
                used == template.markers.len(),
                "A placeholder must occupy a complete syntax node"
            );
            ensure!(
                !seed.is_empty(),
                "A fixed identifier is required for structural search"
            );
            return Ok(Self {
                language,
                root: shape,
                variables: template.variables,
                seed,
            });
        }
        bail!("Expected one complete expression, statement or declaration")
    }

    pub fn seed(&self) -> &str {
        &self.seed
    }

    pub fn language(&self) -> &Arc<Language> {
        &self.language
    }

    fn visit<'tree>(
        &self,
        root: Node<'tree>,
        source: &str,
        mut matched: impl FnMut(Range<usize>, &[Option<Node<'tree>>]) -> Result<bool>,
    ) -> Result<()> {
        let mut cursor = root.walk();
        let mut bindings = vec![None; self.variables.len()];
        loop {
            let node = cursor.node();
            if !skip(node) {
                if self.root.can_start_at(node) && node.is_named() && !node.has_error() {
                    bindings.fill(None);
                    if self
                        .root
                        .accepts(node, source, &self.variables, &mut bindings)
                        && matched(node.byte_range(), &bindings)?
                    {
                        return Ok(());
                    }
                }
                if !opaque(node) && cursor.goto_first_child() {
                    continue;
                }
            }
            while !cursor.goto_next_sibling() {
                if !cursor.goto_parent() {
                    return Ok(());
                }
            }
        }
    }

    pub fn matches(&self, snapshot: &BufferSnapshot, limit: usize) -> Result<Vec<Range<usize>>> {
        if limit == 0 || snapshot.language() != Some(&self.language) {
            return Ok(Vec::new());
        }
        let source = snapshot.text();
        if !source.contains(&self.seed) {
            return Ok(Vec::new());
        }
        let tree = HighlightSource::parse(
            source.as_str(),
            self.language
                .grammar()
                .context("Missing structural grammar")?,
        )?;
        let mut ranges = Vec::new();
        self.visit(tree.root_node(), &source, |range, _| {
            ranges.push(range);
            Ok(ranges.len() >= limit)
        })?;
        Ok(ranges)
    }

    pub fn replacements(
        &self,
        snapshot: &BufferSnapshot,
        ranges: &[Range<usize>],
        replacement: &str,
    ) -> Result<Vec<Arc<str>>> {
        ensure!(
            snapshot.language() == Some(&self.language),
            "Structural search language changed"
        );
        let fields = holes(replacement)?
            .into_iter()
            .map(|hole| {
                let slot = self
                    .variables
                    .iter()
                    .position(|variable| variable.name == hole.name)
                    .context("Replacement refers to an unknown capture")?;
                if let Some(kind) = hole.kind {
                    ensure!(
                        self.variables.get(slot).and_then(|var| var.kind.as_deref()) == Some(kind),
                        "Replacement changed a capture constraint"
                    );
                }
                anyhow::Ok((hole.range, slot))
            })
            .collect::<Result<Vec<_>>>()?;
        let mut ordered = ranges.iter().enumerate().collect::<Vec<_>>();
        ordered.sort_unstable_by_key(|(_, range)| range.start);
        ensure!(
            ordered
                .iter()
                .all(|(_, range)| !range.is_empty() && range.end <= snapshot.len())
                && ordered
                    .windows(2)
                    .all(|pair| matches!(pair,[(_,left),(_,right)] if left.end <= right.start)),
            "Invalid or overlapping structural replacement ranges"
        );
        let source = snapshot.text();
        let grammar = self
            .language
            .grammar()
            .context("Missing structural grammar")?;
        let tree = HighlightSource::parse(source.as_str(), grammar)?;
        ensure!(
            !tree.root_node().has_error(),
            "The current document contains syntax errors"
        );
        let mut replacements = vec![Arc::<str>::from(""); ranges.len()];
        let mut next = ordered.iter().peekable();
        let mut output = String::new();
        let mut copied = 0;
        // A short template can repeat a large subtree hundreds of times.
        let mut budget = 32usize * 1024 * 1024;
        self.visit(tree.root_node(), &source, |range, bindings| {
            let Some(&&(index, wanted)) = next.peek() else {
                return Ok(true);
            };
            if *wanted != range {
                return Ok(false);
            }
            let mut text = String::new();
            let mut literal = 0;
            for (span, slot) in &fields {
                let prefix = replacement
                    .get(literal..span.start)
                    .context("Invalid replacement span")?;
                let node = bindings
                    .get(*slot)
                    .and_then(|node| *node)
                    .context("Missing structural capture")?;
                let capture = source
                    .get(node.byte_range())
                    .context("Invalid capture boundary")?;
                budget = budget
                    .checked_sub(prefix.len())
                    .and_then(|left| left.checked_sub(capture.len()))
                    .context("Structural edits exceed 32 MiB")?;
                text.push_str(prefix);
                text.push_str(capture);
                literal = span.end;
            }
            let suffix = replacement
                .get(literal..)
                .context("Invalid replacement suffix")?;
            budget = budget
                .checked_sub(suffix.len())
                .context("Structural edits exceed 32 MiB")?;
            text.push_str(suffix);
            output.push_str(
                source
                    .get(copied..range.start)
                    .context("Invalid document boundary")?,
            );
            output.push_str(&text);
            *replacements.get_mut(index).context("Invalid selection")? = text.into();
            copied = range.end;
            next.next();
            Ok(next.peek().is_none())
        })?;
        ensure!(next.next().is_none(), "A selected structural match changed");
        output.push_str(source.get(copied..).context("Invalid document suffix")?);
        let updated = HighlightSource::parse(output.as_str(), grammar)?;
        ensure!(
            !updated.root_node().has_error(),
            "Replacement introduces a syntax error"
        );
        Ok(replacements)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Buffer, LanguageConfig, rust_lang};
    use gpui::{AppContext as _, TestAppContext};
    use settings::SettingsStore;

    fn typescript() -> Arc<Language> {
        Arc::new(Language::new(
            LanguageConfig {
                name: "TypeScript".into(),
                ..Default::default()
            },
            Some(tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into()),
        ))
    }

    fn document(language: &Arc<Language>, source: &str, cx: &mut TestAppContext) -> BufferSnapshot {
        cx.update(|cx| {
            if !cx.has_global::<SettingsStore>() {
                let store = SettingsStore::test(cx);
                cx.set_global(store);
            }
        });
        let buffer = cx.new(|cx| Buffer::local(source, cx).with_language(language.clone(), cx));
        buffer.read_with(cx, |buffer, _| buffer.snapshot())
    }

    #[gpui::test]
    fn structural_rust_repeated_identifiers_skip_comments_and_strings(cx: &mut TestAppContext) {
        let language = rust_lang();
        let source = r##"fn run() {
            // billing::charge(a, a)
            let ignored = r#"billing::charge(b,b)"#;
            let _ = billing::charge(user, /* code */ user);
            billing::charge(x, y);
            billing::charge(1, 1);
        }"##;
        let current = document(&language, source, cx);
        let pattern =
            Pattern::compile(language, "billing::charge($arg:identifier$, $arg$)").expect("call");
        assert_eq!(pattern.seed(), "billing");
        let hits = pattern.matches(&current, 10).expect("matches");
        assert_eq!(hits.len(), 1);
        assert_eq!(
            source.get(hits.first().expect("call").clone()),
            Some("billing::charge(user, /* code */ user)")
        );
        let replacements = pattern
            .replacements(&current, &hits, "billing::fee($arg$)")
            .expect("replacement");
        assert_eq!(
            replacements.first().map(AsRef::as_ref),
            Some("billing::fee(user)")
        );
        assert!(
            pattern
                .replacements(&current, &hits, "fee($other$)")
                .is_err()
        );
        assert!(pattern.replacements(&current, &hits, "fee(").is_err());
    }

    #[gpui::test]
    fn structural_rust_repeated_subtrees_compare_operators_and_values(cx: &mut TestAppContext) {
        let language = rust_lang();
        let source = "fn run(){ emit(a + b, a+b); emit(a-b, a+b); emit(calc(1),calc(2)); }";
        let current = document(&language, source, cx);
        let pattern = Pattern::compile(language.clone(), "emit($x$, $x$)").expect("pattern");
        let ranges = pattern.matches(&current, 10).expect("matches");
        assert_eq!(ranges.len(), 1);
        assert_eq!(
            source.get(ranges.first().expect("hit").clone()),
            Some("emit(a + b, a+b)")
        );
        let broken = document(&language, "fn run(){ emit(a,a); let missing = ; }", cx);
        let matches = pattern.matches(&broken, 10).expect("readable part");
        assert_eq!(matches.len(), 1);
        assert!(
            pattern
                .replacements(&broken, &matches, "emit($x$)")
                .is_err()
        );
    }

    #[gpui::test]
    fn structural_typescript_nested_overlaps_and_forged_ranges_are_rejected(
        cx: &mut TestAppContext,
    ) {
        let language = typescript();
        let source = "const value = save(save(order)); const s = 'save(fake)'; /* save(fake) */";
        let current = document(&language, source, cx);
        let pattern = Pattern::compile(language.clone(), "save($arg$)").expect("call");
        let ranges = pattern.matches(&current, 10).expect("nested calls");
        assert_eq!(ranges.len(), 2);
        assert!(pattern.matches(&current, 0).expect("zero limit").is_empty());
        assert_eq!(pattern.matches(&current, 1).expect("limit").len(), 1);
        assert!(
            pattern
                .replacements(&current, &ranges, "store($arg$)")
                .is_err()
        );
        let fake = source.find("save(fake)").expect("string");
        assert!(
            pattern
                .replacements(&current, &[fake..fake + "save(fake)".len()], "other($arg$)")
                .is_err()
        );
        let typed = Pattern::compile(language, "save($arg:identifier$)").expect("typed");
        let inner = typed.matches(&current, 10).expect("matches");
        assert_eq!(inner.len(), 1);
        let replacement = typed
            .replacements(&current, &inner, "store($arg$)")
            .expect("valid edit");
        assert_eq!(replacement.first().map(AsRef::as_ref), Some("store(order)"));
    }

    #[gpui::test]
    fn structural_typescript_statements_keep_selection_order_and_capture_utf8(
        cx: &mut TestAppContext,
    ) {
        let language = typescript();
        let source = "const first = legacy(订单); const second = legacy(cart.total);";
        let current = document(&language, source, cx);
        let pattern = Pattern::compile(
            language.clone(),
            "const $name:identifier$ = legacy($value$);",
        )
        .expect("statement");
        let mut ranges = pattern.matches(&current, 10).expect("two assignments");
        assert_eq!(ranges.len(), 2);
        ranges.reverse();
        let replacements = pattern
            .replacements(&current, &ranges, "const $name$ = convert($value$);")
            .expect("rewrite");
        assert_eq!(
            replacements
                .iter()
                .map(AsRef::as_ref)
                .collect::<Vec<&str>>(),
            [
                "const second = convert(cart.total);",
                "const first = convert(订单);"
            ]
        );
        let stale = document(&language, &source.replace("legacy", "obscure"), cx);
        assert!(
            pattern
                .replacements(&stale, &ranges, "const $name$ = convert($value$);")
                .is_err()
        );
        let rust = document(&rust_lang(), "fn run() { legacy(item); }", cx);
        assert!(
            pattern
                .matches(&rust, 10)
                .expect("different language")
                .is_empty()
        );
        assert!(
            pattern
                .replacements(&rust, &ranges, "convert($value$)")
                .is_err()
        );
    }

    #[test]
    fn structural_patterns_require_fixed_code_and_known_node_kinds() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Pattern>();
        let language = typescript();
        for pattern in [
            "",
            "$x$",
            "$f$($arg$)",
            "foo($x:impossible_kind$)",
            "foo($x:identifier$, $x:call_expression$)",
            "foo(",
            "log(\"$name$\")",
            "foo(); bar();",
            "foo($x",
        ] {
            assert!(
                Pattern::compile(language.clone(), pattern).is_err(),
                "{pattern}"
            );
        }
        assert!(Pattern::compile(language, &"x".repeat(4097)).is_err());
        let unavailable = Arc::new(Language::new(
            LanguageConfig {
                name: "Java".into(),
                ..Default::default()
            },
            None,
        ));
        assert!(Pattern::compile(unavailable, "fee($x$)").is_err());
    }
}
