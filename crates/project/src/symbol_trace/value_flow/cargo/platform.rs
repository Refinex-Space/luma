#[derive(Clone, PartialEq, Eq)]
pub(super) struct Platform {
    triple: String,
    architecture: &'static str,
    os: &'static str,
    family: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Condition {
    Enabled,
    Disabled,
    Unknown,
}

impl From<bool> for Condition {
    fn from(value: bool) -> Self {
        if value { Self::Enabled } else { Self::Disabled }
    }
}

impl Condition {
    fn negate(self) -> Self {
        match self {
            Self::Enabled => Self::Disabled,
            Self::Disabled => Self::Enabled,
            Self::Unknown => Self::Unknown,
        }
    }
}

impl Platform {
    pub(super) fn parse(triple: &str) -> Option<Self> {
        // Rust's cfg names are not necessarily components of the target triple.
        // Only accept combinations with known rustc --print cfg results.
        let (cpu, platform) = triple.split_once('-')?;
        let architecture = match cpu {
            "x86_64" => "x86_64",
            "i686" => "x86",
            "aarch64" => "aarch64",
            "armv7" => "arm",
            "riscv64gc" => "riscv64",
            "wasm32" => "wasm32",
            _ => return None,
        };
        let (os, family) = match (cpu, platform) {
            (
                "x86_64" | "i686" | "aarch64" | "riscv64gc",
                "unknown-linux-gnu" | "unknown-linux-musl",
            )
            | ("armv7", "unknown-linux-gnueabihf" | "unknown-linux-musleabihf") => {
                ("linux", "unix")
            }
            ("x86_64" | "i686" | "aarch64", "pc-windows-msvc")
            | ("x86_64" | "i686", "pc-windows-gnu") => ("windows", "windows"),
            ("x86_64" | "aarch64", "apple-darwin") => ("macos", "unix"),
            ("x86_64" | "aarch64", "apple-ios") | ("aarch64", "apple-ios-sim") => ("ios", "unix"),
            ("x86_64" | "i686" | "aarch64", "linux-android") | ("armv7", "linux-androideabi") => {
                ("android", "unix")
            }
            ("x86_64" | "i686" | "aarch64" | "armv7" | "riscv64gc", "unknown-freebsd") => {
                ("freebsd", "unix")
            }
            ("wasm32", "unknown-unknown") => ("unknown", "wasm"),
            ("wasm32", "wasip1" | "wasip2") => ("wasi", "wasm"),
            _ => return None,
        };
        Some(Self {
            triple: triple.to_owned(),
            architecture,
            os,
            family,
        })
    }

    pub(super) fn matches(&self, selector: &str) -> Condition {
        let Some(mut expression) = selector
            .strip_prefix("cfg(")
            .and_then(|text| text.strip_suffix(')'))
        else {
            if selector.is_empty()
                || !selector
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
            {
                return Condition::Unknown;
            }
            return (selector == self.triple).into();
        };
        if expression.len() > 4096 {
            return Condition::Unknown;
        }
        self.predicate(&mut expression, 0)
            .filter(|_| expression.trim_matches(' ').is_empty())
            .unwrap_or(Condition::Unknown)
    }

    // A well-formed but unknown predicate can be outweighed by another
    // operand. A syntax error must invalidate the entire expression.
    fn predicate(&self, input: &mut &str, depth: usize) -> Option<Condition> {
        if depth >= 16 {
            return None;
        }
        let text = input.trim_start_matches(' ');
        let end = text
            .find(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_')
            .unwrap_or(text.len());
        let (key, rest) = text.split_at(end);
        if key.as_bytes().first()?.is_ascii_digit() {
            return None;
        }
        *input = rest.trim_start_matches(' ');
        match key {
            "not" => {
                *input = input.strip_prefix('(')?;
                let value = self.predicate(input, depth + 1)?;
                *input = input.trim_start_matches(' ').strip_prefix(')')?;
                Some(value.negate())
            }
            "all" | "any" => {
                *input = input.strip_prefix('(')?.trim_start_matches(' ');
                let decisive = Condition::from(key == "any");
                let mut result = decisive.negate();
                while !input.starts_with(')') {
                    let operand = self.predicate(input, depth + 1)?;
                    if result != decisive && (operand == decisive || operand == Condition::Unknown)
                    {
                        result = operand;
                    }
                    let Some(rest) = input.trim_start_matches(' ').strip_prefix(',') else {
                        break;
                    };
                    *input = rest.trim_start_matches(' ');
                }
                *input = input.trim_start_matches(' ').strip_prefix(')')?;
                Some(result)
            }
            _ if input.starts_with('=') => {
                let (value, rest) = input
                    .strip_prefix('=')?
                    .trim_start_matches(' ')
                    .strip_prefix('"')?
                    .split_once('"')?;
                *input = rest;
                let expected = match key {
                    "target_os" => self.os,
                    "target_arch" => self.architecture,
                    "target_family" => self.family,
                    _ => return Some(Condition::Unknown),
                };
                Some((expected == value).into())
            }
            "unix" | "windows" => Some((self.family == key).into()),
            _ => Some(Condition::Unknown),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Condition::*, Platform};

    #[test]
    fn target_facts_follow_rustc_cfg_names() {
        for (triple, expression) in [
            (
                "aarch64-apple-darwin",
                r#"cfg(all(unix, target_os = "macos", target_arch="aarch64"))"#,
            ),
            (
                "i686-pc-windows-gnu",
                r#"cfg(all(windows, target_family="windows", target_arch="x86"))"#,
            ),
            (
                "wasm32-unknown-unknown",
                r#"cfg(all(not(unix), not(windows), target_family="wasm"))"#,
            ),
            (
                "armv7-linux-androideabi",
                r#"cfg(all(target_arch="arm", target_os="android"))"#,
            ),
        ] {
            let platform = Platform::parse(triple).expect("supported triple");
            assert_eq!(platform.matches(triple), Enabled);
            assert_eq!(platform.matches("x86_64-unknown-linux-gnu"), Disabled);
            assert_eq!(platform.matches(expression), Enabled, "{triple}");
        }
    }

    #[test]
    fn nested_predicates_preserve_unknowns_and_reject_invalid_syntax() {
        let platform = Platform::parse("x86_64-unknown-linux-gnu").expect("supported triple");
        for (expression, expected) in [
            ("cfg(all())", Enabled),
            ("cfg(any())", Disabled),
            ("cfg(any(unknown, unix, ))", Enabled),
            ("cfg(all(unknown,windows))", Disabled),
            ("cfg(not(any(unknown,windows)))", Unknown),
            ("cfg(not(all(unknown,unix)))", Unknown),
            ("cfg(any(windows,all(unix, not(windows))))", Enabled),
            (r#"cfg(not(feature="codec"))"#, Unknown),
            ("cfg(not(test))", Unknown),
            ("cfg(any(unix, not()))", Unknown),
            ("cfg(any(unix,,windows))", Unknown),
            ("cfg(any(unix, windows) junk)", Unknown),
            ("cfg(not(windows,unix))", Unknown),
            ("cfg(not(not(unix))", Unknown),
            ("cfg(not(target_os=macos))", Unknown),
            ("cfg(unix", Unknown),
            ("cfg (unix)", Unknown),
        ] {
            assert_eq!(platform.matches(expression), expected, "{expression}");
        }
        let deep = format!("cfg({}unix{})", "not(".repeat(512), ")".repeat(512));
        assert_eq!(platform.matches(&deep), Unknown);
    }
}
