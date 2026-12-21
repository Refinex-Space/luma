use super::*;
use crate::java_project::{JavaModule, JavaRootKind, JavaSourceRoot};
use sha2::{Digest, Sha256};
use std::{io::Read, time::Duration};

const MAX_CLASS: usize = 16 * 1024 * 1024;
const MAX_SOURCE: usize = 4 * 1024 * 1024;

#[derive(Debug)]
pub(super) struct Origin {
    tree: WorktreeId,
    model: std::sync::Weak<JavaProjectSnapshot>,
    path: PathBuf,
    class: PathBuf,
    class_digest: [u8; 32],
    source_digest: [u8; 32],
}

#[derive(Deserialize)]
pub(super) struct Decoded {
    name: String,
    source: Option<String>,
    major: u16,
    minor: u16,
    sections: Vec<Section>,
    omitted: usize,
}

pub(super) fn dirty(project: &Project, path: &Path, cx: &App) -> bool {
    project.opened_buffers(cx).iter().any(|buffer| {
        let buffer = buffer.read(cx);
        (buffer.is_dirty() || buffer.has_conflict())
            && buffer
                .file()
                .and_then(|f| f.as_local())
                .is_some_and(|f| f.abs_path(cx) == path)
    })
}

fn identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_alphabetic() || matches!(c, '_' | '$'))
        && chars.all(|c| c.is_alphanumeric() || matches!(c, '_' | '$'))
        && name.len() <= 512
}

fn enclosing(
    symbols: &[lsp::DocumentSymbol],
    cursor: lsp::Position,
    depth: usize,
) -> Result<Option<String>> {
    ensure!(depth < 64, "Invalid Java symbol hierarchy");
    let mut matches = symbols.iter().filter(|symbol| {
        matches!(
            symbol.kind,
            lsp::SymbolKind::CLASS
                | lsp::SymbolKind::ENUM
                | lsp::SymbolKind::INTERFACE
                | lsp::SymbolKind::STRUCT
        ) && symbol.range.start <= cursor
            && cursor < symbol.range.end
    });
    let Some(found) = matches.next() else {
        return Ok(None);
    };
    ensure!(
        matches.next().is_none(),
        "{}",
        i18n::t("More than one Java type is declared at the cursor.")
    );
    let name = found.name.split('<').next().unwrap_or_default();
    ensure!(identifier(name), "Invalid Java symbol name");
    if let Some(children) = &found.children
        && let Some(inner) = enclosing(children, cursor, depth + 1)?
    {
        return Ok(Some(format!("{name}${inner}")));
    }
    Ok(Some(name.to_owned()))
}

pub(super) fn request(
    project: &Project,
    scope: &Scope,
    input: &Input,
    cx: &mut Context<Project>,
) -> Result<Option<Task<Result<Option<String>>>>> {
    let Input::Source { path, position } = input else {
        return Ok(None);
    };
    ensure!(
        path.extension().is_some_and(|s| s == "java") && !dirty(project, path, cx),
        "{}",
        i18n::t("Save this Java source before inspecting bytecode.")
    );
    let cursor = language::point_to_lsp(*position);
    let (jdt, _) = project
        .java_projects_for_worktree(scope.tree)
        .next()
        .filter(|_| scope.model.is_some())
        .context(i18n::t(
            "Wait for Java project import before opening bytecode.",
        ))?;
    let server = project
        .lsp_store()
        .update(cx, |store, cx| store.trusted_jdt(jdt, scope.tree, cx))?;
    let uri = lsp::Uri::from_file_path(path)
        .ok()
        .context("Invalid Java source path")?;
    let params = serde_json::from_value(serde_json::json!({"textDocument":{"uri":uri}}))?;
    let response =
        server.request::<lsp::request::DocumentSymbolRequest>(params, Duration::from_secs(5));
    Ok(Some(cx.background_spawn(async move {
        let message = i18n::t("Place the cursor inside a Java type recognized by JDT.");
        let Some(lsp::DocumentSymbolResponse::Nested(symbols)) =
            response.await.into_response().context(message)?
        else {
            anyhow::bail!(message);
        };
        Ok(Some(enclosing(&symbols, cursor, 0)?.context(message)?))
    })))
}

fn target(module: &JavaModule) -> Option<u16> {
    let value = module.compiler.target.as_deref()?;
    value.strip_prefix("1.").unwrap_or(value).parse().ok()
}

fn binary_path(name: &str) -> Option<PathBuf> {
    let mut parts = name.split('.').peekable();
    let mut result = PathBuf::new();
    while let Some(part) = parts.next() {
        if !identifier(part) {
            return None;
        }
        if parts.peek().is_some() {
            result.push(part);
        } else {
            result.push(format!("{part}.class"));
        }
    }
    Some(result)
}

fn source_output<'a>(
    roots: &'a [JavaSourceRoot],
    fallback: Option<&'a Path>,
    path: &Path,
) -> Option<&'a Path> {
    let matching = roots
        .iter()
        .filter(|root| root.kind == JavaRootKind::Source && path.starts_with(&root.path));
    let deepest = matching
        .clone()
        .max_by_key(|root| root.path.components().count())?;
    let output = deepest.output.as_deref().or(fallback)?;
    // JDT may repeat one path with different source-set settings. The owner
    // index intentionally collapses those entries, so check outputs here.
    matching
        .filter(|root| root.path == deepest.path)
        .all(|root| root.output.as_deref().or(fallback) == Some(output))
        .then_some(output)
}

fn from_source(
    model: &JavaProjectSnapshot,
    path: &Path,
    symbol: Option<String>,
) -> Result<(PathBuf, String)> {
    let message = i18n::t("No unique Java source root and compiler output were found.");
    let [owner] = model.owners(path) else {
        anyhow::bail!(message)
    };
    ensure!(
        owner.kind == JavaPathKind::Root(JavaRootKind::Source),
        "{message}"
    );
    let module = model.module(&owner.module).context(message)?;
    let output = source_output(&module.roots, module.output.as_deref(), path).context(message)?;
    let package = model
        .package_for_directory(path.parent().context(message)?)
        .context(message)?;
    let name = symbol
        .as_deref()
        .filter(|s| identifier(s))
        .context(message)?;
    let binary = if package.is_empty() {
        name.to_owned()
    } else {
        format!("{package}.{name}")
    };
    let file = output.join(binary_path(&binary).context(message)?);
    ensure!(
        matches!(model.owners(&file),[entry] if entry.module==owner.module && entry.kind==JavaPathKind::Classes),
        "{message}"
    );
    Ok((file, binary))
}

fn matching_source(
    model: &JavaProjectSnapshot,
    class: &Path,
    decoded: &Decoded,
) -> Option<PathBuf> {
    let [owner] = model.owners(class) else {
        return None;
    };
    if owner.kind != JavaPathKind::Classes {
        return None;
    }
    let module = model.module(&owner.module)?;
    let relative = binary_path(&decoded.name)?;
    let source_name = decoded.source.as_deref()?;
    let stem = source_name.strip_suffix(".java")?;
    let (package, ty) = decoded.name.rsplit_once('.').unwrap_or(("", &decoded.name));
    if !identifier(stem)
        || !(ty == stem
            || ty
                .strip_prefix(stem)
                .is_some_and(|tail| tail.starts_with('$')))
    {
        return None;
    }
    // SourceFile alone is not evidence of module ownership. Require the exact
    // binary name under the same JDT source set's output, including nested types.
    let mut sources = module.roots.iter().filter_map(|root| {
        let output = root.output.as_ref().or(module.output.as_ref())?;
        if root.kind != JavaRootKind::Source || output.join(&relative) != class {
            return None;
        }
        let parent = root.path.join(relative.parent()?);
        if model.package_for_directory(&parent).as_deref() != Some(package) {
            return None;
        }
        let path = parent.join(source_name);
        let [target] = model.owners(&path) else {
            return None;
        };
        (target.module == owner.module
            && target.kind == JavaPathKind::Root(JavaRootKind::Source)
            && path.is_file())
        .then_some(path)
    });
    let source = sources.next()?;
    if sources.any(|other| other != source) {
        return None;
    }
    let output = source_output(&module.roots, module.output.as_deref(), &source)?;
    (output.join(relative) == class).then_some(source)
}

fn read(scope: &Scope, path: &Path, max: usize) -> Result<(Vec<u8>, Stamp)> {
    let file = scope.open(path)?;
    let stamp = Stamp::read(&file)?;
    ensure!(
        stamp.size > 0 && stamp.size <= max as u64,
        "{}",
        i18n::t("Class or source file is empty or too large.")
    );
    let mut bytes = Vec::with_capacity(stamp.size as usize);
    file.take(max as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 == stamp.size && stamp == Stamp::read(&scope.open(path)?)?,
        "{}",
        i18n::t("JVM file changed during analysis")
    );
    Ok((bytes, stamp))
}

fn compatible(major: u16, minor: u16, release: u16) -> bool {
    major >= 45
        && major <= release.saturating_add(44)
        && (major < 56 || minor == 0 || minor == u16::MAX && major == release.saturating_add(44))
}

pub(super) async fn inspect(
    scope: &Scope,
    input: Input,
    symbol: Option<String>,
    release: Option<u16>,
    cancel: &Cancel,
    executor: &gpui::BackgroundExecutor,
) -> Result<Report> {
    check(cancel)?;
    let (path, expected) = match &input {
        Input::File(path) => (path.clone(), None),
        Input::Source { path, .. } => {
            let (class, binary) = from_source(
                scope.model.as_deref().context("Missing Java project")?,
                path,
                symbol,
            )?;
            (class, Some(binary))
        }
    };
    let (bytes, stamp) = read(scope, &path, MAX_CLASS)
        .with_context(|| i18n::t("Cannot read class output. Compile the module and try again."))?;
    let module = scope.model.as_ref().and_then(|model| {
        let [owner] = model.owners(&path) else {
            return None;
        };
        if owner.kind != JavaPathKind::Classes {
            return None;
        }
        model.module(&owner.module)
    });
    let compiler = module.and_then(target);
    let requested = release.or(compiler);
    let jdk = tools::select(&scope.jdks, &scope.roots, tools::Reader::Class)?;
    if let Some(version) = release {
        ensure!(
            (7..=jdk.major).contains(&u32::from(version)),
            "{}",
            i18n::t("The selected Java release is not supported by the inspection JDK.")
        );
    }
    let decoded = tools::inspect(&bytes, requested.unwrap_or(0), &jdk, cancel, executor).await?;
    ensure!(
        expected.as_ref().is_none_or(|name| *name == decoded.name),
        "{}",
        i18n::t("Class name does not match the selected Java type.")
    );
    let compiled = decoded
        .major
        .checked_sub(44)
        .filter(|v| *v > 0)
        .context("Invalid class version")?;
    let release = requested.unwrap_or(compiled);
    let mut warnings = Vec::new();
    if !compatible(decoded.major, decoded.minor, release) {
        warnings.push(format!(
            "{} {} → Java {release}",
            i18n::t("Incompatible class version"),
            decoded.major
        ));
    }
    if let Some(level) = compiler
        && level != compiled
    {
        warnings.push(format!(
            "{} {level} · {} {compiled}",
            i18n::t("Module target"),
            i18n::t("Compiled for Java")
        ));
    }
    if decoded.minor == u16::MAX && compiled >= 12 {
        warnings.push(format!(
            "{} · Java {compiled} --enable-preview",
            i18n::t("Preview class requires its exact runtime")
        ));
    }
    let mut compatibility = vec![
        Row::new(
            i18n::t("Compiled for Java"),
            format!("{compiled} ({}.{})", decoded.major, decoded.minor),
        ),
        Row::new(
            i18n::t("Inspection JDK"),
            format!("{} {}", jdk.vendor, jdk.version),
        ),
        Row::new(i18n::t("Target release"), release.to_string()),
    ];
    if let Some(module) = module {
        if let Some(name) = &module.name {
            compatibility.push(Row::new(i18n::t("Module"), name.clone()));
        }
        if let Some(target) = compiler {
            compatibility.push(Row::new(i18n::t("Module target"), target.to_string()));
        }
    }
    let source = scope
        .model
        .as_ref()
        .and_then(|model| matching_source(model, &path, &decoded));
    let has_lines = decoded
        .sections
        .iter()
        .any(|s| s.title == "Bytecode" && s.rows.iter().any(|r| r.line.is_some()));
    let mut origin = None;
    let mut linked = None;
    let mut stale = false;
    if let (Some(model), Some(source)) = (&scope.model, source)
        && has_lines
        && (!matches!(&input, Input::Source { .. }) || input.path() == source)
        && let Ok((text, source_stamp)) = read(scope, &source, MAX_SOURCE)
    {
        if source_stamp.modified > stamp.modified {
            stale = true;
            warnings.push(
                i18n::t("Source is newer than the class. Recompile before navigating.").into(),
            );
        } else if std::str::from_utf8(&text).is_ok() {
            origin = Some(Origin {
                tree: scope.tree,
                model: Arc::downgrade(model),
                path: source.clone(),
                class: path.clone(),
                class_digest: Sha256::digest(&bytes).into(),
                source_digest: Sha256::digest(&text).into(),
            });
            linked = Some(source);
        }
    }
    if linked.is_none() && !stale {
        warnings.push(
            i18n::t("No verified source and line table. Bytecode navigation is unavailable.")
                .into(),
        );
    }
    check(cancel)?;
    ensure!(
        stamp == Stamp::read(&scope.open(&path)?)?,
        "{}",
        i18n::t("JVM file changed during analysis")
    );
    let mut report = Report::new(decoded.name, Kind::Class, decoded.sections);
    if let Some(api) = report
        .sections
        .iter()
        .find(|section| section.title == "JDK API")
    {
        let missing = api.rows.iter().filter(|r| r.label.ends_with('✗')).count();
        if missing > 0 {
            warnings.push(format!(
                "{}: {missing}",
                i18n::t("JDK APIs absent from the selected release")
            ));
        }
    }
    report
        .sections
        .push(Section::new("Compatibility", compatibility));
    report.omitted = decoded.omitted;
    report.target = Some(release);
    report.warnings = warnings;
    report.source = linked;
    report.class = Some(path);
    report.origin = origin;
    Ok(report)
}

impl Project {
    pub fn open_jvm_source(
        &mut self,
        report: &Arc<Report>,
        line: u32,
        cx: &mut Context<Self>,
    ) -> Task<Result<crate::Location>> {
        let report = report.clone();
        cx.spawn(async move |project, cx| {
            let unavailable = i18n::t("Source or bytecode changed. Inspect the class again.");
            let origin = report.origin.as_ref().context(unavailable)?;
            let row = line.checked_sub(1).context(unavailable)?;
            ensure!(
                report
                    .sections
                    .iter()
                    .any(|s| s.title == "Bytecode" && s.rows.iter().any(|r| r.line == Some(line))),
                "{unavailable}"
            );
            let validate = |project: &Project, cx: &mut App| -> Result<Scope> {
                let scope = Scope::new(project, &origin.path, cx)?;
                scope.allow(&origin.class)?;
                ensure!(
                    scope.tree == origin.tree
                        && scope
                            .model
                            .as_ref()
                            .is_some_and(|model| origin.model.ptr_eq(&Arc::downgrade(model)))
                        && !dirty(project, &origin.path, cx),
                    "{unavailable}"
                );
                Ok(scope)
            };
            let scope = project.update(cx, |project, cx| validate(project, cx))??;
            let path = origin.path.clone();
            let digest = origin.source_digest;
            cx.background_spawn(async move {
                let (text, _) = read(&scope, &path, MAX_SOURCE)?;
                ensure!(
                    <[u8; 32]>::from(Sha256::digest(&text)) == digest,
                    "{unavailable}"
                );
                anyhow::Ok(())
            })
            .await?;
            let buffer = project
                .update(cx, |project, cx| {
                    validate(project, cx)?;
                    anyhow::Ok(project.open_local_buffer(&origin.path, cx))
                })??
                .await?;
            let (scope, content, version) = project.update(cx, |project, cx| {
                let scope = validate(project, cx)?;
                let document = buffer.read(cx);
                anyhow::Ok((scope, document.snapshot(), document.version()))
            })??;
            let class = origin.class.clone();
            let source = origin.path.clone();
            let (class_digest, source_digest, cache_matches) = cx
                .background_spawn(async move {
                    let (source, _) = read(&scope, &source, MAX_SOURCE)?;
                    let (class, _) = read(&scope, &class, MAX_CLASS)?;
                    // A clean buffer may still precede a pending filesystem reload.
                    let normalized = std::str::from_utf8(&source)?
                        .trim_start_matches('\u{feff}')
                        .replace("\r\n", "\n")
                        .replace('\r', "\n");
                    anyhow::Ok((
                        <[u8; 32]>::from(Sha256::digest(&class)),
                        <[u8; 32]>::from(Sha256::digest(&source)),
                        content.text() == normalized,
                    ))
                })
                .await?;
            ensure!(
                class_digest == origin.class_digest
                    && source_digest == origin.source_digest
                    && cache_matches,
                "{unavailable}"
            );
            project.update(cx, |project, cx| {
                validate(project, cx)?;
                let document = buffer.read(cx);
                ensure!(
                    version == document.version() && !document.has_conflict(),
                    "{unavailable}"
                );
                ensure!(
                    !document.is_dirty()
                        && row <= document.max_point().row
                        && document.file().is_some_and(|f| !f.is_private()
                            && f.as_local()
                                .is_some_and(|local| local.abs_path(cx) == origin.path)),
                    "{unavailable}"
                );
                let range = document.anchor_after(text::Point::new(row, 0))
                    ..document.anchor_before(text::Point::new(row, document.line_len(row)));
                Ok(crate::Location {
                    buffer: buffer.clone(),
                    range,
                })
            })?
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::java_project::JavaOrigin;
    use serde_json::json;

    #[test]
    fn nested_types_on_one_line_use_half_open_utf16_ranges() -> Result<()> {
        let span = |start, end| {
            json!({
                "start": { "line": 0, "character": start },
                "end": { "line": 0, "character": end }
            })
        };
        let symbols: Vec<lsp::DocumentSymbol> = serde_json::from_value(json!([{
            "name": "Outer<T>", "kind": 5, "range": span(0, 66), "selectionRange": span(6, 11),
            "children": [{
                "name": "Inner", "kind": 5, "range": span(29, 52), "selectionRange": span(42, 47)
            }]
        }]))?;
        let at = |column| enclosing(&symbols, lsp::Position::new(0, column), 0);
        assert_eq!(at(20)?.as_deref(), Some("Outer"));
        assert_eq!(at(29)?.as_deref(), Some("Outer$Inner"));
        assert_eq!(at(51)?.as_deref(), Some("Outer$Inner"));
        assert_eq!(at(52)?.as_deref(), Some("Outer"));
        assert_eq!(at(66)?, None);
        let duplicate = [symbols.clone(), symbols].concat();
        assert!(enclosing(&duplicate, lsp::Position::new(0, 1), 0).is_err());
        Ok(())
    }

    #[test]
    fn conflicting_outputs_of_the_deepest_source_root_are_ambiguous() {
        let source = Path::new("src/test/Foo.java");
        let root = |path: &str, output: Option<&str>| JavaSourceRoot {
            path: path.into(),
            kind: JavaRootKind::Source,
            kind_origin: JavaOrigin::Jdt,
            test: false,
            source_set: None,
            generated: None,
            output: output.map(PathBuf::from),
        };
        let mut roots = vec![root("src", Some("main")), root("src/test", None)];
        let fallback = Some(Path::new("test"));
        assert_eq!(source_output(&roots, fallback, source), fallback);
        assert_eq!(source_output(&roots, None, source), None);
        roots.push(root("src/test", Some("test")));
        assert_eq!(source_output(&roots, fallback, source), fallback);
        roots.push(root("src/test", Some("other")));
        assert_eq!(source_output(&roots, fallback, source), None);
        roots.reverse();
        assert_eq!(source_output(&roots, fallback, source), None);
    }
}
