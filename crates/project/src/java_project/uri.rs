use lsp::Uri;
use percent_encoding::percent_decode_str;

use crate::lsp_store::java::class_title;

/// Parses a Java document location before URL normalization. Callers must still verify
/// the issuing JDT LS instance, worktree trust and canonical file containment.
pub fn parse_java_uri(raw: &str) -> Option<Uri> {
    if raw.trim() != raw || raw.chars().any(char::is_control) {
        return None;
    }

    // URL parsing can collapse file:////host into file:///host, turn backslashes into
    // separators and resolve encoded dot segments. Check the wire path first. The JDT
    // query is an opaque class handle and may legitimately contain encoded separators.
    let (_, location) = raw.split_once(':')?;
    let path = location.split(['?', '#']).next()?;
    for segment in path.split('/') {
        let decoded = percent_decode_str(segment).decode_utf8().ok()?;
        if matches!(decoded.as_ref(), "." | "..")
            || decoded.contains(['/', '\\'])
            || decoded.chars().any(char::is_control)
        {
            return None;
        }
    }

    let uri: Uri = raw.parse().ok()?;
    match uri.scheme() {
        "file" => {
            let path = path.strip_prefix("//").unwrap_or(path);
            if !path.starts_with('/')
                || path.starts_with("//")
                || uri.host().is_some()
                || uri.query().is_some()
                || uri.fragment().is_some()
            {
                return None;
            }
            let file = uri.to_file_path().ok()?;
            if !file.is_absolute() || file.extension()? != "java" {
                return None;
            }
        }
        "jdt" => {
            class_title(&uri).ok()?;
        }
        _ => return None,
    }
    Some(uri)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn java_uri_accepts_local_sources_and_opaque_class_handles() {
        let file = Uri::from_file_path(util::path!("/app/src/Outer class.java")).expect("file URI");
        assert_eq!(parse_java_uri(file.as_str()).as_ref(), Some(&file));
        let short = file.as_str().replacen("file:///", "file:/", 1);
        assert_eq!(parse_java_uri(&short).as_ref(), Some(&file));

        for suffix in ["java", "class"] {
            let raw = format!(
                "jdt://contents/classes.jar/demo/Base.{suffix}?=app%2Fclasses.jar%3Cdemo%28Base.class"
            );
            let uri = parse_java_uri(&raw).expect("JDT class URI");
            assert_eq!(uri.as_str(), raw);
        }
    }

    #[test]
    fn java_uri_rejects_network_locations_and_normalization_aliases() {
        for raw in [
            "file://server/project/Root.java",
            "file:////server/project/Root.java",
            "file:///\\server/project/Root.java",
            "file:///%2Fserver/project/Root.java",
            "file:///%5cserver/project/Root.java",
            "file:///project/../Root.java",
            "file:///project/%2e%2E/Root.java",
            "file:///project/Root%00.java",
            "file:///project/Root.java?source=remote",
            "file:///project/Root.class",
            "jar:file:///project/archive.jar!/Root.java",
            "jdt://server/classes.jar/Root.class?=app",
            "jdt://contents/classes.jar/Root.class",
            "jdt://contents/classes.jar/Root.class?=app#fragment",
            "jdt://contents/classes.jar/../Root.class?=app",
        ] {
            assert!(parse_java_uri(raw).is_none(), "{raw}");
        }
    }
}
