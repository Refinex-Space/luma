use anyhow::{Context as _, Result, ensure};
use quick_xml::{Reader, events::Event};
use std::{
    ops::Range,
    path::{Component, Path},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Sources,
    Tests,
    Resources,
    TestResources,
    Output,
    TestOutput,
}

pub fn module_pom(
    tree: &crate::Worktree,
    folder: &util::rel_path::RelPath,
) -> Option<crate::ProjectPath> {
    for directory in folder.ancestors() {
        for name in ["build.gradle", "build.gradle.kts", "pom.xml"] {
            let path = directory.join(util::rel_path::RelPath::from_unix_str(name).ok()?);
            if let Some(entry) = tree.entry_for_path(&path) {
                return (name == "pom.xml"
                    && directory != folder
                    && entry.is_file()
                    && !entry.is_external
                    && !entry.is_private
                    && !entry.is_ignored
                    && !entry.is_hidden
                    && entry.canonical_path.is_none())
                .then(|| crate::ProjectPath {
                    worktree_id: tree.id(),
                    path: entry.path.clone(),
                });
            }
        }
    }
    None
}

impl Role {
    pub fn label(self) -> &'static str {
        match self {
            Self::Sources => i18n::t("Source directory"),
            Self::Tests => i18n::t("Test source directory"),
            Self::Resources => i18n::t("Resources"),
            Self::TestResources => i18n::t("Test resources"),
            Self::Output => i18n::t("Output directory"),
            Self::TestOutput => i18n::t("Test output directory"),
        }
    }

    fn element(self) -> &'static str {
        match self {
            Self::Sources => "sourceDirectory",
            Self::Tests => "testSourceDirectory",
            Self::Resources => "resources",
            Self::TestResources => "testResources",
            Self::Output => "outputDirectory",
            Self::TestOutput => "testOutputDirectory",
        }
    }
}

#[derive(Debug)]
pub struct Edit {
    pub range: Range<usize>,
    pub replacement: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn update(pom: &str, role: Role, path: &str) -> Result<String> {
        let edit = preview(pom, role, Path::new(path))?;
        let mut result = pom.to_owned();
        result.replace_range(edit.range, &edit.replacement);
        Ok(result)
    }

    #[test]
    fn limits_edits_to_project_build_and_preserves_other_elements() -> Result<()> {
        let profile = "<profiles><profile><build><sourceDirectory>private</sourceDirectory></build></profile></profiles>";
        let original = format!(
            "<project>{profile}<build><sourceDirectory>old</sourceDirectory><!-- keep --></build></project>"
        );
        let result = update(&original, Role::Sources, "src/a & b")?;
        assert_eq!(result, original.replace(">old<", ">src/a &amp; b<"));
        let resources = update("<project>\n</project>", Role::TestResources, "fixtures")?;
        assert!(resources.contains("<testResource>"));
        assert!(resources.contains("<directory>src/test/resources</directory>"));
        let more = update(&resources, Role::TestResources, "test-files")?;
        assert_eq!(more.matches("<testResource>").count(), 3);
        assert!(update(&more, Role::TestResources, "test-files").is_err());
        Ok(())
    }

    #[test]
    fn rejects_ambiguous_or_unsafe_changes() {
        for input in [
            "<project><build/><build/></project>",
            "<project><build><sourceDirectory>${shared}</sourceDirectory></build></project>",
            "<project><build><sourceDirectory>src<!-- x --></sourceDirectory></build></project>",
            "<project><build></project>",
            "<project><build/></project>",
            "<project></project><project></project>",
            "<!DOCTYPE project><project></project>",
        ] {
            assert!(update(input, Role::Sources, "source").is_err(), "{input}");
        }
        for path in ["../outside", ".", "/tmp", "${other}", "a\nb"] {
            assert!(update("<project></project>", Role::Tests, path).is_err());
        }
    }
}

/// Edits are byte ranges in the original editor buffer. A full XML round trip
/// would reformat unrelated plugin settings and discard comments.
pub fn preview(pom: &str, role: Role, directory: &Path) -> Result<Edit> {
    plan(pom, role, directory).map_err(|_| anyhow::anyhow!("Cannot safely edit this Maven directory. Check the POM for existing or inherited paths."))
}

fn plan(pom: &str, role: Role, directory: &Path) -> Result<Edit> {
    ensure!(pom.len() <= 4 * 1024 * 1024 && !directory.as_os_str().is_empty());
    ensure!(
        directory
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
    );
    let path = directory
        .to_str()
        .context("Non-UTF8 directory")?
        .replace(std::path::MAIN_SEPARATOR, "/");
    ensure!(
        path.trim() == path && !path.contains(['$', '\\']) && !path.chars().any(char::is_control)
    );
    let escaped = quick_xml::escape::escape(&path);
    let field = role.element();
    let resource = match role {
        Role::Resources => Some(("resource", "src/main/resources")),
        Role::TestResources => Some(("testResource", "src/test/resources")),
        _ => None,
    };
    let mut reader = Reader::from_str(pom);
    let mut stack: Vec<(String, usize)> = Vec::new();
    let mut project_end = None;
    let mut build_end = None;
    let mut current = None;
    let mut paths = Vec::new();
    loop {
        let start = reader.buffer_position() as usize;
        let event = reader.read_event()?;
        let end = reader.buffer_position() as usize;
        match event {
            Event::Start(tag) | Event::Empty(tag) => {
                let name = std::str::from_utf8(tag.name().as_ref())?.to_owned();
                let empty = pom.get(start..end).is_some_and(|text| text.ends_with("/>"));
                ensure!(stack.len() < 128 && project_end.is_none());
                if stack.is_empty() {
                    ensure!(name == "project" && !empty);
                    for attr in tag.attributes() {
                        let attr = attr?;
                        if attr.key.as_ref() == b"xmlns" {
                            ensure!(matches!(
                                attr.value.as_ref(),
                                b"http://maven.apache.org/POM/4.0.0"
                                    | b"http://maven.apache.org/POM/4.1.0"
                            ));
                        }
                    }
                }
                if (stack.len() == 1 && name == "build")
                    || (stack.len() == 2
                        && stack.get(1).is_some_and(|(parent, _)| parent == "build")
                        && name == field)
                {
                    ensure!(!empty && tag.attributes().next().is_none());
                }
                if !empty {
                    stack.push((name, end));
                }
            }
            Event::End(_) => {
                let (name, from) = stack.pop().context("Unexpected closing tag")?;
                if stack.is_empty() {
                    project_end = Some(start);
                } else if stack.len() == 1 && name == "build" {
                    ensure!(build_end.replace(start).is_none());
                } else if stack.get(1).is_some_and(|(parent, _)| parent == "build") {
                    if stack.len() == 2 && name == field {
                        ensure!(current.replace(from..start).is_none());
                    }
                    if stack.len() == 4
                        && name == "directory"
                        && stack.get(2).is_some_and(|(parent, _)| parent == field)
                    {
                        paths.push(pom.get(from..start).context("Missing directory")?.trim());
                    }
                }
            }
            Event::DocType(_) => anyhow::bail!("Unexpected DTD"),
            Event::Text(text) if stack.is_empty() => ensure!(text.decode()?.trim().is_empty()),
            Event::Eof => break,
            _ => {}
        }
    }
    ensure!(stack.is_empty());
    let project_end = project_end.context("Missing project element")?;
    let value = if let Some((item, default)) = resource {
        let element = |path: &str| format!("<{item}><directory>{path}</directory></{item}>");
        ensure!(!paths.contains(&escaped.as_ref()));
        if let Some(range) = current {
            return Ok(insert(pom, range.end, &element(&escaped)));
        }
        if path == default {
            element(default)
        } else {
            format!("{}\n{}", element(default), element(&escaped))
        }
    } else {
        if let Some(range) = current {
            let old = pom.get(range.clone()).context("Missing directory")?;
            ensure!(
                !old.contains(['<', '$'])
                    && old.trim() != escaped
                    && !old.chars().any(char::is_control)
            );
            return Ok(Edit {
                range,
                replacement: escaped.into_owned(),
            });
        }
        escaped.into_owned()
    };
    let element = if resource.is_some() {
        format!(
            "<{field}>\n    {}\n</{field}>",
            value.replace('\n', "\n    ")
        )
    } else {
        format!("<{field}>{value}</{field}>")
    };
    Ok(if let Some(end) = build_end {
        insert(pom, end, &element)
    } else {
        insert(
            pom,
            project_end,
            &format!("<build>\n    {}\n</build>", element.replace('\n', "\n    ")),
        )
    })
}

fn insert(pom: &str, at: usize, element: &str) -> Edit {
    let prefix = pom.get(..at).unwrap_or_default();
    let line = prefix.rsplit('\n').next().unwrap_or_default();
    let (newline, indent) = if line.trim().is_empty() {
        ("", line)
    } else {
        ("\n", "")
    };
    let content = element.replace('\n', &format!("\n{indent}    "));
    Edit {
        range: at..at,
        replacement: format!("{newline}    {content}\n{indent}"),
    }
}
