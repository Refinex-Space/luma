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
            container: container.to_owned(),
            kind,
        }
    }
}

// A Java extension is optional. Keep only declaration headers while scanning and skip entire
// method bodies: local calls and anonymous-class implementations have no stable owner here.
pub(super) fn fallback(text: &str) -> Vec<Declaration> {
    let mut declarations = Vec::new();
    let mut container = package(text);
    let mut tokens = tokens(text).peekable();
    let mut types = Vec::new();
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
                if let Some((_, length)) = types.pop() {
                    container.truncate(length);
                }
                header.clear();
                enum_constants = false;
            }
            ";" if enum_constants => enum_constants = false,
            "{" if enum_constants => skip_group(&mut tokens, "{", "}"),
            _ if enum_constants => {
                if token.is_name() {
                    declarations.push(token.declaration(SymbolKind::EnumMember, &container));
                }
            }
            "{" | ";" => {
                if token.text == "{" {
                    if let Some((name, kind)) = type_header(&header) {
                        declarations.push(name.declaration(kind, &container));
                        types.push((name.text, container.len()));
                        append_segment(&mut container, name.text);
                        enum_constants = kind == SymbolKind::Enum;
                        header.clear();
                        continue;
                    }
                    skip_group(&mut tokens, "{", "}");
                    if header.iter().any(|token| token.text == "=") {
                        // A field initializer can contain a lambda, an array, or an anonymous class.
                        continue;
                    }
                }
                if let Some(&(owner, _)) = types.last()
                    && let Some((name, kind)) = member_header(&header, owner, token.text == "{")
                {
                    declarations.push(name.declaration(kind, &container));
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

fn skip_group<'a>(tokens: &mut impl Iterator<Item = Token<'a>>, open: &str, close: &str) {
    let mut depth = 1usize;
    for token in tokens {
        if token.text == open {
            depth += 1;
        } else if token.text == close {
            depth -= 1;
            if depth == 0 {
                break;
            }
        }
    }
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
