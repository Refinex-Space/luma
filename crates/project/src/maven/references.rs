use super::{MavenModel, MavenStore};
use crate::{
    java_project::{JavaUsageKind, JavaUsages, parse_java_uri},
    project_settings::ProjectSettings,
};
use anyhow::{Context as _, Result, ensure};
use gpui::{AsyncApp, Context, Task};
use language::{BufferSnapshot, point_from_lsp};
use lsp::{SymbolKind, Uri};
use percent_encoding::percent_decode_str;
use serde::{Deserialize, Serialize};
use settings::Settings as _;
use std::{
    path::{Component, Path, PathBuf},
    sync::Arc,
};
use text::Bias;

// Workspace searches normally fan out to every language server. Send the selected
// dependency only to the importing JDT instance, preserving URIs before normalization.
struct ClassSymbols;

impl lsp::request::Request for ClassSymbols {
    type Params = lsp::WorkspaceSymbolParams;
    type Result = Option<Vec<ClassSymbol>>;
    const METHOD: &'static str = lsp::request::WorkspaceSymbolRequest::METHOD;
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct ClassSymbol {
    name: String,
    kind: SymbolKind,
    container_name: Option<String>,
    location: ClassLocation,
}

#[derive(Deserialize, Serialize)]
struct ClassLocation {
    uri: String,
    range: Option<lsp::Range>,
}

struct ClassName<'a> {
    package: &'a str,
    binary_name: &'a str,
    simple: &'a str,
}

impl<'a> ClassName<'a> {
    fn parse(class: &'a str) -> Result<Self> {
        let (package, binary_name) = class.rsplit_once('.').unwrap_or(("", class));
        let identifier = |part: &str| {
            let mut chars = part.chars();
            chars
                .next()
                .is_some_and(|first| first == '_' || first.is_alphabetic())
                && chars.all(|ch| ch == '_' || ch.is_alphanumeric())
        };
        ensure!(
            class.len() <= 4096
                && !class.starts_with('.')
                && (package.is_empty() || package.split('.').all(identifier))
                && binary_name.split('$').all(identifier),
            "Expected a named Java class"
        );
        Ok(Self {
            package,
            binary_name,
            simple: binary_name
                .rsplit('$')
                .next()
                .context("Missing Java class")?,
        })
    }

    fn select(
        &self,
        binary: &Path,
        symbols: Vec<ClassSymbol>,
    ) -> Result<(Uri, Option<lsp::Range>)> {
        let archive = binary
            .file_name()
            .and_then(|name| name.to_str())
            .context("Invalid JAR name")?;
        let container = match self.binary_name.rsplit_once('$') {
            Some((parents, _)) if self.package.is_empty() => parents.replace('$', "."),
            Some((parents, _)) => format!("{}.{}", self.package, parents.replace('$', ".")),
            None => self.package.to_owned(),
        };
        let mut selected = None;
        for symbol in symbols {
            if symbol.name != self.simple
                || symbol.container_name.as_deref().unwrap_or_default() != container
                || !matches!(
                    symbol.kind,
                    SymbolKind::CLASS
                        | SymbolKind::INTERFACE
                        | SymbolKind::ENUM
                        | SymbolKind::STRUCT
                )
            {
                continue;
            }
            let Some(uri) =
                parse_java_uri(&symbol.location.uri).filter(|uri| uri.scheme() == "jdt")
            else {
                continue;
            };
            let path = percent_decode_str(uri.path()).decode_utf8()?;
            let Some((file, tail)) = path.strip_prefix('/').and_then(|path| path.split_once('/'))
            else {
                continue;
            };
            let (package, entry) = tail.rsplit_once('/').unwrap_or(("", tail));
            let outer = self
                .binary_name
                .split_once('$')
                .map_or(self.binary_name, |(name, _)| name);
            if file != archive
                || package != self.package
                || !(entry.strip_suffix(".class") == Some(self.binary_name)
                    || entry
                        .strip_suffix(".java")
                        .is_some_and(|name| name == outer || name == self.binary_name))
            {
                continue;
            }
            ensure!(
                symbol
                    .location
                    .range
                    .is_none_or(|range| range.start <= range.end),
                "Invalid JDT class range"
            );
            ensure!(selected.is_none(), "Ambiguous JDT class");
            selected = Some((uri, symbol.location.range));
        }
        selected.context("JDT could not identify this class in the selected JAR")
    }

    fn declaration(
        &self,
        source: &BufferSnapshot,
        range: Option<lsp::Range>,
    ) -> Result<text::Anchor> {
        if let Some(range) = range.filter(|range| range.start < range.end) {
            let start = source.clip_point_utf16(point_from_lsp(range.start), Bias::Left);
            let end = source.clip_point_utf16(point_from_lsp(range.end), Bias::Right);
            ensure!(
                start == point_from_lsp(range.start).0
                    && end == point_from_lsp(range.end).0
                    && source.text_for_range(start..end).collect::<String>() == self.simple,
                "JDT class location changed"
            );
            return Ok(source.anchor_after(start));
        }
        // JDT may return a zero range for binaries. Only a named declaration
        // in the attached syntax tree can supply the missing position.
        let mut scope = source
            .syntax_layers()
            .next()
            .context("Missing Java syntax tree")?
            .node();
        let mut names = self.binary_name.split('$').peekable();
        while let Some(name) = names.next() {
            let mut cursor = scope.walk();
            let mut matches = scope.named_children(&mut cursor).filter_map(|item| {
                if !matches!(
                    item.kind(),
                    "class_declaration"
                        | "interface_declaration"
                        | "enum_declaration"
                        | "annotation_type_declaration"
                        | "record_declaration"
                ) {
                    return None;
                }
                let identifier = item.child_by_field_name("name")?;
                (source
                    .text_for_range(identifier.byte_range())
                    .collect::<String>()
                    == name)
                    .then_some((item, identifier))
            });
            let (item, identifier) = matches.next().context("Missing Java class declaration")?;
            ensure!(matches.next().is_none(), "Ambiguous Java class declaration");
            if names.peek().is_none() {
                return Ok(source.anchor_after(identifier.start_byte()));
            }
            scope = item
                .child_by_field_name("body")
                .context("Missing Java class body")?;
        }
        anyhow::bail!("Missing Java class name")
    }
}

impl MavenStore {
    pub fn class_references(
        &self,
        directory: &Path,
        model: &Arc<MavenModel>,
        module: usize,
        binary: PathBuf,
        class: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<JavaUsages>> {
        let directory = directory.to_owned();
        let model = model.clone();
        let timeout = ProjectSettings::get_global(cx)
            .global_lsp_settings
            .get_request_timeout();
        cx.spawn(async move |store, cx| {
            let class = ClassName::parse(&class)?;
            let module = model
                .modules
                .get(module)
                .and_then(|module| module.directory())
                .context("Unknown Maven module")?;
            let current = |cx: &mut AsyncApp| {
                store.update(cx, |store, cx| {
                    let repository = store
                        .analyzer_repository(&directory, &model, cx)
                        .context("Maven analysis is out of date or restricted")?;
                    ensure!(
                        binary.is_absolute()
                            && binary.starts_with(repository)
                            && !binary.components().any(|part| part == Component::ParentDir)
                            && binary.extension().is_some_and(|ext| ext == "jar"),
                        "Invalid local Maven JAR"
                    );
                    let reactor = store.get(&directory).context("Missing Maven reactor")?;
                    let snapshot = store
                        .java_snapshot(reactor, cx)
                        .context("Missing or ambiguous JDT import")?;
                    ensure!(
                        snapshot.module(module).is_some_and(|module| module
                            .libraries
                            .iter()
                            .any(|library| library.binary == binary)),
                        "JAR is not on this module's classpath"
                    );
                    let project = store.project.upgrade().context("Project closed")?;
                    let tree = reactor.worktree;
                    let server_id = project
                        .read(cx)
                        .java_projects_for_worktree(tree)
                        .next()
                        .context("Missing JDT LS")?
                        .0;
                    let server = project
                        .read(cx)
                        .lsp_store()
                        .update(cx, |store, cx| store.trusted_jdt(server_id, tree, cx))?;
                    Ok::<_, anyhow::Error>((
                        project,
                        tree,
                        server,
                        snapshot.revision,
                        reactor.revision,
                    ))
                })?
            };
            let (project, tree, server, revision, reactor_revision) = current(cx)?;
            let check = |cx: &mut AsyncApp| -> Result<()> {
                let (_, current_tree, current_server, java_revision, maven_revision) = current(cx)?;
                ensure!(
                    tree == current_tree
                        && Arc::ptr_eq(&server, &current_server)
                        && revision == java_revision
                        && reactor_revision == maven_revision,
                    "Java or Maven project changed"
                );
                Ok(())
            };
            let symbols = server
                .request::<ClassSymbols>(
                    lsp::WorkspaceSymbolParams {
                        query: class.simple.to_owned(),
                        ..Default::default()
                    },
                    timeout,
                )
                .await
                .into_response()?
                .context("JDT class search unavailable")?;
            let (uri, range) = class.select(&binary, symbols)?;
            check(cx)?;
            let library = project
                .update(cx, |project, cx| {
                    project.resolve_java_class(tree, module.to_owned(), uri.as_str().to_owned(), cx)
                })
                .await?;
            ensure!(library.binary == binary, "JDT class belongs to another JAR");
            check(cx)?;
            let source = project
                .update(cx, |project, cx| {
                    project.open_local_buffer_via_lsp(uri.clone(), server.server_id(), cx)
                })
                .await?;
            source
                .read_with(cx, |source, _| source.parsing_idle())
                .await;
            check(cx)?;
            let usages = project
                .update(cx, |project, cx| {
                    let anchor = class.declaration(&source.read(cx).snapshot(), range)?;
                    let symbol = project.java_symbol(source, anchor, cx)?;
                    ensure!(
                        symbol.server_id() == server.server_id()
                            && symbol.worktree_id() == tree
                            && symbol.uri() == &uri
                            && symbol.spelling() == class.simple,
                        "JDT class changed"
                    );
                    Ok::<_, anyhow::Error>(project.java_usages(
                        &symbol,
                        JavaUsageKind::References,
                        cx,
                    ))
                })?
                .await?;
            check(cx)?;
            Ok(usages)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(uri: &str) -> ClassSymbol {
        ClassSymbol {
            name: "Factory".into(),
            kind: SymbolKind::INTERFACE,
            container_name: Some("org.example".into()),
            location: ClassLocation {
                uri: uri.into(),
                range: None,
            },
        }
    }

    #[test]
    fn maven_class_references_validate_named_classes() -> Result<()> {
        for invalid in [
            "",
            ".Factory",
            "org..Factory",
            "org.example.",
            "org/Factory",
            "X$1",
            "A$$B",
            "a.*",
            "foo?bar",
        ] {
            assert!(ClassName::parse(invalid).is_err(), "{invalid}");
        }
        let nested = ClassName::parse("org.example.Outer$Factory")?;
        let uri = "jdt://contents/classes.jar/org.example/Outer.java?=app";
        let mut symbol = candidate(uri);
        symbol.container_name = Some("org.example.Outer".into());
        assert_eq!(
            nested
                .select(Path::new("classes.jar"), vec![symbol])?
                .0
                .as_str(),
            uri
        );
        Ok(())
    }

    #[test]
    fn maven_class_references_reject_wrong_archives_packages_and_ambiguous_handles() -> Result<()> {
        let class = ClassName::parse("org.example.Factory")?;
        let binary = Path::new("classes.jar");
        let uri = "jdt://contents/classes.jar/org.example/Factory.java?=app";
        for wrong in [
            "file:///project/Factory.java",
            "jdt://contents/other.jar/org.example/Factory.java?=app",
            "jdt://contents/classes.jar/other/Factory.java?=app",
            "jdt://contents/classes.jar/org.example/Another.class?=app",
            "jdt://contents/classes.jar/../classes.jar/org.example/Factory.java?=app",
        ] {
            assert!(
                class.select(binary, vec![candidate(wrong)]).is_err(),
                "{wrong}"
            );
        }
        let mut wrong_container = candidate(uri);
        wrong_container.container_name = Some("org.other".into());
        let mut wrong_kind = candidate(uri);
        wrong_kind.kind = SymbolKind::METHOD;
        assert_eq!(
            class
                .select(binary, vec![wrong_container, wrong_kind, candidate(uri)])?
                .0
                .as_str(),
            uri
        );
        let duplicate = "jdt://contents/classes.jar/org.example/Factory.java?=another";
        assert!(
            class
                .select(binary, vec![candidate(uri), candidate(duplicate)])
                .is_err()
        );
        Ok(())
    }
}
