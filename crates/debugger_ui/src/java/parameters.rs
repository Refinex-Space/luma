use anyhow::{Result, ensure};

// Java launches pass an argv directly to the VM on every platform. Backslashes
// in Windows paths are literal except when escaping a double quote.
pub(crate) fn parse(text: &str) -> Result<Vec<String>> {
    let mut parts = Vec::new();
    let mut token = String::new();
    let mut quoted = false;
    let mut started = false;
    let mut chars = text.chars().peekable();
    while let Some(character) = chars.next() {
        match character {
            '\r' | '\n' | '\0' => anyhow::bail!(ui::t("Keep Java arguments on a single line.")),
            '"' => {
                quoted = !quoted;
                started = true;
            }
            '\\' if chars.peek() == Some(&'"') => {
                chars.next();
                token.push('"');
                started = true;
            }
            space if !quoted && space.is_whitespace() => {
                if started {
                    parts.push(std::mem::take(&mut token));
                    started = false;
                }
            }
            literal => {
                token.push(literal);
                started = true;
            }
        }
    }
    ensure!(
        !quoted,
        "{}",
        ui::t("Close the double quote in the argument list.")
    );
    if started {
        parts.push(token);
    }
    Ok(parts)
}

pub(crate) fn display(values: &[String]) -> String {
    let mut text = String::new();
    for (index, argument) in values.iter().enumerate() {
        if index > 0 {
            text.push(' ');
        }
        let wrap =
            argument.is_empty() || argument.contains(char::is_whitespace) || argument.contains('|');
        // Trailing backslashes belong to the argument, outside the closing quote.
        let content = argument.trim_end_matches('\\');
        if wrap {
            text.push('"');
        }
        for ch in content.chars() {
            if ch == '"' {
                text.push('\\');
            }
            text.push(ch);
        }
        if wrap {
            text.push('"');
        }
        text.extend(std::iter::repeat_n('\\', argument.len() - content.len()));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn java_application_arguments_preserve_boundaries_without_a_shell() -> Result<()> {
        assert_eq!(
            parse(r#" --flag="two words" "" x;y * <in ! 'a' "\"引号\"" "#)?,
            [
                "--flag=two words",
                "",
                "x;y",
                "*",
                "<in",
                "!",
                "'a'",
                "\"引号\""
            ]
        );
        let parameters: Vec<_> = [
            "",
            " ",
            " hello world ",
            "a\tb",
            "a|b",
            "中文",
            r#"a"b"#,
            r#"\""#,
            r"A:\\",
            r"C:\Program Files\Java\",
            r"\\share\one two\\",
            "-Dfoo=a=b",
            "$value",
        ]
        .map(str::to_owned)
        .to_vec();
        assert_eq!(parse(&display(&parameters))?, parameters);
        assert!(parse("  ").is_ok_and(|values| values.is_empty()));
        for invalid in ["foo \"a", "argument\nfoo", "foo\0", "foo\r"] {
            assert!(parse(invalid).is_err());
        }
        Ok(())
    }
}
