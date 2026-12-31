use super::{Declaration, SymbolKind, append_segment};
use std::path::Path;

pub(super) fn matches(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("java"))
}

#[derive(Clone, Copy)]
struct Token<'a> {
    text: &'a str,
    start: usize,
}

impl Token<'_> {
    fn is_name(self) -> bool {
        self.text.starts_with(|character: char| {
            character.is_alphabetic() || matches!(character, '_' | '$')
        })
    }

    fn declaration(self, kind: SymbolKind, container: &str) -> Declaration {
        Declaration {
            name: self.text.to_owned(),
            range: self.start..self.start + self.text.len(),
            item_range: None,
            container: container.to_owned(),
            kind,
        }
    }
}

// A Java extension is optional. Keep only declaration headers while scanning and skip entire
// method bodies: local calls and anonymous-class implementations have no stable owner here.
pub(super) fn fallback(text: &str) -> Vec<Declaration> {
    let mut declarations: Vec<Declaration> = Vec::new();
    let mut container = package(text);
    let mut tokens = tokens(text).peekable();
    struct TypeScope<'a> {
        name: &'a str,
        parent_length: usize,
        index: usize,
        start: usize,
    }
    let mut types: Vec<TypeScope<'_>> = Vec::new();
    let mut header = Vec::new();
    let mut enum_constants = false;
    while let Some(token) = tokens.next() {
        match token.text {
            "@" => {
                if tokens.peek().is_some_and(|next| next.text == "interface") {
                    continue;
                }
                tokens.next_if(|next| next.is_name());
                while tokens.next_if(|next| next.text == ".").is_some() {
                    tokens.next_if(|next| next.is_name());
                }
                if tokens.next_if(|next| next.text == "(").is_some() {
                    skip_group(&mut tokens, "(", ")");
                }
            }
            "(" => {
                skip_group(&mut tokens, "(", ")");
                if !enum_constants {
                    header.push(token);
                }
            }
            "}" => {
                if let Some(scope) = types.pop() {
                    container.truncate(scope.parent_length);
                    if let Some(entry) = declarations.get_mut(scope.index) {
                        entry.item_range = Some(scope.start..token.start + token.text.len());
                    }
                }
                header.clear();
                enum_constants = false;
            }
            ";" if enum_constants => enum_constants = false,
            "{" if enum_constants => {
                skip_group(&mut tokens, "{", "}");
            }
            _ if enum_constants => {
                if token.is_name() {
                    let mut item = token.declaration(SymbolKind::EnumMember, &container);
                    item.item_range = Some(item.range.clone());
                    declarations.push(item);
                }
            }
            "{" | ";" => {
                let start = header.first().map(|part| part.start);
                let mut end = Some(token.start + token.text.len());
                if token.text == "{" {
                    if let Some((name, kind)) = type_header(&header) {
                        types.push(TypeScope {
                            name: name.text,
                            parent_length: container.len(),
                            index: declarations.len(),
                            start: start.unwrap_or(name.start),
                        });
                        declarations.push(name.declaration(kind, &container));
                        append_segment(&mut container, name.text);
                        enum_constants = kind == SymbolKind::Enum;
                        header.clear();
                        continue;
                    }
                    end = skip_group(&mut tokens, "{", "}");
                    if header.iter().any(|token| token.text == "=") {
                        // A field initializer can contain a lambda, an array, or an anonymous class.
                        continue;
                    }
                }
                if let Some(owner) = types.last()
                    && let Some((name, kind)) =
                        member_header(&header, owner.name, token.text == "{")
                {
                    let mut item = name.declaration(kind, &container);
                    item.item_range = start.zip(end).map(|(start, end)| start..end);
                    declarations.push(item);
                }
                header.clear();
            }
            _ => header.push(token),
        }
    }
    declarations
}

pub(super) fn package(text: &str) -> String {
    let mut tokens = tokens(text);
    let mut container = String::new();
    if tokens.next().is_some_and(|token| token.text == "package") {
        for token in tokens.take_while(|token| token.text != ";") {
            if token.is_name() {
                append_segment(&mut container, token.text);
            }
        }
    }
    container
}

fn type_header<'a>(header: &[Token<'a>]) -> Option<(Token<'a>, SymbolKind)> {
    for pair in header.windows(2) {
        let [keyword, name] = pair else { continue };
        let kind = match keyword.text {
            "class" | "record" => SymbolKind::Class,
            "interface" => SymbolKind::Interface,
            "enum" => SymbolKind::Enum,
            "=" | "(" | "." => return None,
            _ => continue,
        };
        return name.is_name().then_some((*name, kind));
    }
    None
}

fn member_header<'a>(
    header: &[Token<'a>],
    owner: &str,
    has_body: bool,
) -> Option<(Token<'a>, SymbolKind)> {
    let header = header.split(|token| token.text == "=").next()?;
    let parameters = header.iter().position(|token| token.text == "(");
    let (name, prefix) = header
        .get(..parameters.unwrap_or(header.len()))?
        .split_last()?;
    if !name.is_name() {
        return None;
    }
    if name.text == owner
        && (parameters.is_some() || has_body)
        && prefix
            .iter()
            .all(|token| matches!(token.text, "public" | "protected" | "private"))
    {
        return Some((*name, SymbolKind::Constructor));
    }
    let previous = prefix.last()?;
    if !previous.is_name() && !matches!(previous.text, ">" | "]") {
        return None;
    }
    let kind = if parameters.is_some() {
        SymbolKind::Method
    } else if !has_body {
        SymbolKind::Field
    } else {
        return None;
    };
    Some((*name, kind))
}

fn skip_group<'a>(
    tokens: &mut impl Iterator<Item = Token<'a>>,
    open: &str,
    close: &str,
) -> Option<usize> {
    let mut depth = 1usize;
    for token in tokens {
        if token.text == open {
            depth += 1;
        } else if token.text == close {
            depth -= 1;
            if depth == 0 {
                return Some(token.start + token.text.len());
            }
        }
    }
    None
}

fn tokens(source: &str) -> impl Iterator<Item = Token<'_>> {
    let mut rest = source;
    std::iter::from_fn(move || {
        loop {
            rest = rest.trim_start();
            if let Some(comment) = rest.strip_prefix("//") {
                rest = comment.split_once('\n')?.1;
            } else if let Some(comment) = rest.strip_prefix("/*") {
                rest = comment.split_once("*/")?.1;
            } else if let Some(quote) = ["\"\"\"", "\"", "'"]
                .into_iter()
                .find(|quote| rest.starts_with(quote))
            {
                rest = rest.strip_prefix(quote)?;
                loop {
                    if let Some(after) = rest.strip_prefix(quote) {
                        rest = after;
                        break;
                    }
                    rest = rest.strip_prefix('\\').unwrap_or(rest);
                    rest = rest.get(rest.chars().next()?.len_utf8()..)?;
                }
            } else {
                // Unicode escapes can change the lexical structure before Java tokenization.
                if rest.starts_with(r"\u") {
                    return None;
                }
                let start = source.len() - rest.len();
                let is_word =
                    |character: char| character.is_alphanumeric() || matches!(character, '_' | '$');
                let first = rest.chars().next()?;
                let length = if is_word(first) {
                    rest.find(|character| !is_word(character))
                        .unwrap_or(rest.len())
                } else {
                    first.len_utf8()
                };
                let (text, after) = rest.split_at(length);
                rest = after;
                return Some(Token { text, start });
            }
        }
    })
}

impl Declaration {
    /// Returns the written parameter types, without resolving imports or inferring
    /// runtime bindings. A stale name range or incomplete header yields no evidence.
    pub fn java_constructor_parameters(&self, source: &str) -> Option<Vec<String>> {
        if self.kind != SymbolKind::Constructor || source.get(self.range.clone())? != self.name {
            return None;
        }
        let mut input = tokens(source.get(self.range.end..)?).take(4096).peekable();
        if input.next()?.text != "(" {
            return None;
        }
        let mut types = Vec::new();
        let mut parameter: Vec<Token<'_>> = Vec::new();
        let mut depth = 0usize;
        while let Some(token) = input.next() {
            match token.text {
                "@" => {
                    input.next_if(|token| token.is_name())?;
                    while input.next_if(|token| token.text == ".").is_some() {
                        input.next_if(|token| token.is_name())?;
                    }
                    if input.next_if(|token| token.text == "(").is_some() {
                        skip_group(&mut input, "(", ")");
                    }
                    continue;
                }
                "final" => continue,
                "<" => depth = depth.checked_add(1)?,
                ">" => depth = depth.checked_sub(1)?,
                ")" if parameter.is_empty() && types.is_empty() => return Some(types),
                "," | ")" if depth == 0 => {
                    let name = parameter.iter().rposition(|part| part.is_name())?;
                    if name == 0
                        || parameter
                            .iter()
                            .skip(name + 1)
                            .any(|part| !matches!(part.text, "[" | "]"))
                    {
                        return None;
                    }
                    parameter.remove(name);
                    types.push(parameter.drain(..).map(|part| part.text).collect());
                    if token.text == ")" {
                        return Some(types);
                    }
                    continue;
                }
                "(" | ")" | ";" | "{" | "}" | "=" => return None,
                _ => {}
            }
            parameter.push(token);
        }
        None
    }
}

/// Returns explicit annotation names with their argument-list presence. Only
/// unambiguous single-type imports and qualified names can supply a package.
/// This is lexical evidence for a preview, never a resolved Java reference.
pub fn java_annotation_names(source: &str) -> Vec<(String, bool)> {
    use std::collections::BTreeMap;
    let mut imports = BTreeMap::<&str, Option<String>>::new();
    let mut names = Vec::new();
    let mut input = tokens(source).peekable();
    while let Some(token) = input.next() {
        if token.text != "@" && token.text != "import" {
            continue;
        }
        let Some(first) = input.next_if(|next| next.is_name()) else {
            continue;
        };
        let mut name = first.text.to_owned();
        let mut simple = first.text;
        while input.next_if(|next| next.text == ".").is_some() {
            let Some(segment) = input.next_if(|next| next.is_name()) else {
                break;
            };
            simple = segment.text;
            name.push('.');
            name.push_str(simple);
        }
        if token.text == "import" {
            if input.peek().is_some_and(|next| next.text == ";") {
                imports
                    .entry(simple)
                    .and_modify(|prior| {
                        if prior.as_ref() != Some(&name) {
                            *prior = None;
                        }
                    })
                    .or_insert(Some(name));
            }
        } else if let Some(resolved) = if name.contains('.') {
            Some(name)
        } else {
            imports.get(simple).cloned().flatten()
        } {
            names.push((resolved, input.peek().is_some_and(|next| next.text == "(")));
        }
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn java_annotations_ignore_comments_and_unresolved_names() {
        let source = r#"import demo.Config;
        // @org.other.False
        @Config(a = "@other.False") @Unknown @demo.Plain class App {}"#;
        assert_eq!(
            java_annotation_names(source),
            [
                ("demo.Config".to_string(), true),
                ("demo.Plain".to_string(), false)
            ]
        );
    }

    #[test]
    fn java_constructor_types_preserve_nested_generics_and_skip_literals() {
        let source = r#"class Billing {
            // Billing(int ghost) {}
            String example = "Billing(double ghost)";
            Billing(@Named(value = "a,b") final Map<String, List<Key>> items, boolean enabled, byte[] data, Name... names) {}
            Billing() {}
        }"#;
        let constructors = fallback(source)
            .into_iter()
            .filter(|item| item.kind == SymbolKind::Constructor)
            .collect::<Vec<_>>();
        assert_eq!(constructors.len(), 2);
        assert_eq!(
            constructors
                .first()
                .and_then(|item| item.java_constructor_parameters(source)),
            Some(vec![
                "Map<String,List<Key>>".to_string(),
                "boolean".into(),
                "byte[]".into(),
                "Name...".into()
            ])
        );
        assert_eq!(
            constructors
                .last()
                .and_then(|item| item.java_constructor_parameters(source)),
            Some(vec![])
        );
        assert!(
            constructors
                .first()
                .and_then(|item| item.java_constructor_parameters("unrelated"))
                .is_none()
        );
    }
}

/// An in-memory scheduling hint. Retain the actual declaration text, including
/// annotations, overload parameters and constant initializers, in the hash input.
/// Never use it to authorize an edit or to certify a diagnostic.
pub fn java_declaration_fingerprint(source: &str) -> Option<u64> {
    use std::hash::{DefaultHasher, Hash, Hasher as _};
    if source.contains(r"\u") {
        return None;
    }
    let mut hash = DefaultHasher::new();
    let mut start = 0;
    let mut header = Vec::new();
    let mut owners = Vec::new();
    let mut tokens = tokens(source).peekable();
    while let Some(token) = tokens.next() {
        match token.text {
            "@" if !tokens.peek().is_some_and(|next| next.text == "interface") => {
                tokens.next_if(|next| next.is_name())?;
                while tokens.next_if(|next| next.text == ".").is_some() {
                    tokens.next_if(|next| next.is_name())?;
                }
                if tokens.next_if(|next| next.text == "(").is_some() {
                    skip_group(&mut tokens, "(", ")");
                }
            }
            "(" => {
                skip_group(&mut tokens, "(", ")");
                header.push(token);
            }
            "{" => {
                if let Some((name, _)) = type_header(&header) {
                    owners.push(name.text);
                } else {
                    let method = !header.iter().any(|token| token.text == "=")
                        && member_header(&header, owners.last().copied()?, true).is_some();
                    let mut depth = 1;
                    let end = loop {
                        let next = tokens.next()?;
                        match next.text {
                            "{" => depth += 1,
                            "}" => depth -= 1,
                            _ => {}
                        }
                        if depth == 0 {
                            break next.start;
                        }
                    };
                    if method {
                        source.get(start..token.start + 1)?.hash(&mut hash);
                        start = end;
                    }
                }
                header.clear();
            }
            "}" => {
                owners.pop()?;
                header.clear();
            }
            ";" => header.clear(),
            _ => header.push(token),
        }
    }
    if !owners.is_empty() || !header.is_empty() {
        return None;
    }
    source.get(start..)?.hash(&mut hash);
    Some(hash.finish())
}

#[test]
fn java_declaration_fingerprint_distinguishes_body_edits_and_changed_contracts() {
    let source = r#"class A<T> {
        static final String URL = "/a";
        @GetMapping("/a") T lookup(int key) {
            if (key > 0) { return get("}"); }
            return null;
        }
        class Inner { int f() { return 2; } }
    }"#;
    let previous = java_declaration_fingerprint(source).expect("balanced source");
    for (from, to) in [
        ("get", "getCached"),
        ("return 2;", "return 3;"),
        ("key > 0", "key > 1 /* } */"),
    ] {
        assert_eq!(
            java_declaration_fingerprint(&source.replace(from, to)),
            Some(previous)
        );
    }
    for (from, to) in [
        ("int key", "long key"),
        ("T lookup", "List<T> lookup"),
        ("GetMapping", "PostMapping"),
        ("URL = \"/a\"", "URL = \"/b\""),
        ("class A<T>", "class A<U>"),
    ] {
        assert_ne!(
            java_declaration_fingerprint(&source.replace(from, to)),
            Some(previous)
        );
    }
    assert!(java_declaration_fingerprint("class A { void f() {").is_none());
    assert!(java_declaration_fingerprint(r"class A { int \u0061; }").is_none());
}
