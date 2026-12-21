use super::{
    Options, Policy, QualityService, buffer_path, eligible, file_limit, fixes, language_for,
    lsp_range,
};
use anyhow::{Context as _, Result, bail, ensure};
use editor::display_map::is_invisible;
use gpui::{App, AppContext as _, Context, Entity, Task};
use language::{Buffer, DiskState};
use lsp::{CodeActionKind, LanguageServer, LanguageServerId, NumberOrString, Uri};
use project::{
    ProjectPath,
    java_project::{JavaSymbol, parse_java_uri},
    project_settings::ProjectSettings,
};
use serde::Deserialize;
use serde_json::Value;
use settings::Settings as _;
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
};

const MAX_FILES: usize = 32;
const MAX_ACTIONS: usize = 32;
const MAX_EDIT_BYTES: usize = 64 * 1024;

type Target = (PathBuf, LanguageServerId, [u32; 4], Option<NumberOrString>);
type Replacement = (Range<usize>, String);

#[derive(Clone)]
pub(super) struct JavaFixPlan {
    pub(super) title: String,
    pub(super) path: PathBuf,
    pub(super) preview: String,
    pub(super) edit_count: usize,
    source: JavaSource,
    edits: Vec<Replacement>,
}

impl JavaFixPlan {
    pub(super) fn is_current(&self, service: &QualityService, cx: &mut App) -> bool {
        self.source.current(&self.path, service, cx).is_ok()
    }
}

#[derive(Clone)]
struct JavaSource {
    buffer: Entity<Buffer>,
    symbol: JavaSymbol,
    version: clock::Global,
    disk_state: DiskState,
    lsp_version: i32,
    diagnostic: Option<lsp::Diagnostic>,
    policy: Arc<Policy>,
}

// The general WorkspaceEdit decoder normalizes URIs and can deserialize
// annotated edits as plain text. Check the original wire data before either
// conversion and preserve all JDT fields across codeAction/resolve.
struct JavaCodeActions;
impl lsp::request::Request for JavaCodeActions {
    type Params = lsp::CodeActionParams;
    type Result = Option<Vec<Value>>;
    const METHOD: &'static str = lsp::request::CodeActionRequest::METHOD;
}

struct ResolveJavaCodeAction;
impl lsp::request::Request for ResolveJavaCodeAction {
    type Params = Value;
    type Result = Value;
    const METHOD: &'static str = lsp::request::CodeActionResolveRequest::METHOD;
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum FileEdit {
    Changes {
        changes: BTreeMap<String, Vec<PlainEdit>>,
    },
    Versioned {
        #[serde(rename = "documentChanges")]
        documents: [DocumentEdit; 1],
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DocumentEdit {
    text_document: Document,
    edits: Vec<PlainEdit>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    uri: String,
    version: Option<i32>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PlainEdit {
    range: lsp::Range,
    new_text: String,
}

fn changed() -> &'static str {
    ui::t("The Java file or its diagnostics changed. Refresh the preview")
}

fn unavailable() -> &'static str {
    ui::t("Open an editable Java source in a trusted local project")
}

fn unsupported() -> &'static str {
    ui::t("This action requires the editor or affects other files")
}

fn too_many() -> &'static str {
    ui::t("Too many Java files or edits. Reduce the selection")
}

fn coordinates(range: lsp::Range) -> [u32; 4] {
    [
        range.start.line,
        range.start.character,
        range.end.line,
        range.end.character,
    ]
}

impl QualityService {
    fn editable_java_source(
        &self,
        path: &Path,
        cx: &App,
    ) -> Option<(ProjectPath, Entity<Buffer>, DiskState)> {
        if language_for(path) != Some("java")
            || !self.tracked.values().any(|(open, _)| open == path)
            || self.blocked(cx).is_some()
        {
            return None;
        }
        let (location, root, config) = self.config(path, cx)?;
        let global = &Options::get_global(cx).0;
        let project = self.project.read(cx);
        let tree = project.worktree_for_id(location.worktree_id, cx)?;
        let buffer = project.get_open_buffer(&location, cx)?;
        let document = buffer.read(cx);
        let disk = document.file()?.disk_state();
        if !disk.exists()
            || document.read_only()
            || document.has_conflict()
            || document.len() > file_limit(&config).min(file_limit(global))
            || buffer_path(document, cx).as_deref() != Some(path)
            || !eligible(path.strip_prefix(root).ok()?, global)
            || !location.path.ancestors().all(|ancestor| {
                tree.read(cx).entry_for_path(ancestor).is_some_and(|entry| {
                    !entry.is_external && !entry.is_private && entry.canonical_path.is_none()
                })
            })
        {
            return None;
        }
        Some((location, buffer, disk))
    }

    fn java_fix_diagnostic(
        &self,
        location: &ProjectPath,
        symbol: &JavaSymbol,
        range: lsp::Range,
        code: Option<&NumberOrString>,
        cx: &App,
    ) -> Result<lsp::Diagnostic> {
        self.project
            .read(cx)
            .lsp_store()
            .read(cx)
            .java_inspection_lsp_diagnostic(
                location,
                symbol.server_id(),
                range,
                code,
                symbol.uri(),
                cx,
            )
            .context(changed())
    }

    fn java_sources(
        &self,
        target: Option<&Target>,
        cx: &mut App,
    ) -> Result<Vec<(PathBuf, JavaSource)>> {
        if let Some(reason) = self.blocked(cx) {
            bail!(reason);
        }
        let paths = if let Some((path, ..)) = target {
            BTreeSet::from([path.clone()])
        } else {
            self.tracked
                .values()
                .filter(|(path, _)| language_for(path) == Some("java"))
                .map(|(path, _)| path.clone())
                .collect()
        };
        let mut sources = Vec::new();
        let policy = Arc::new(self.policy.clone());
        let limit = Options::get_global(cx)
            .0
            .max_files
            .unwrap_or(500)
            .clamp(1, MAX_FILES as u32) as usize;
        for path in paths {
            let Some((location, buffer, disk_state)) = self.editable_java_source(&path, cx) else {
                ensure!(target.is_none(), unavailable());
                continue;
            };
            ensure!(sources.len() < limit, too_many());
            let document = buffer.read(cx);
            let offset = if let Some((_, _, range, _)) = target {
                ensure!(!self.java_pending(&path), changed());
                fixes::offsets(document.as_text_snapshot(), *range)
                    .context(ui::t("Invalid fix position"))?
                    .start
            } else {
                0
            };
            let anchor = document.anchor_before(offset);
            let version = document.version();
            let symbol = self
                .project
                .update(cx, |project, cx| {
                    project.java_symbol(buffer.clone(), anchor, cx)
                })
                .context(ui::t("JDT LS is not ready for this Java file"))?;
            let lsp_version = self
                .project
                .read(cx)
                .lsp_store()
                .read(cx)
                .current_document_version(buffer.read(cx), symbol.server_id())
                .context(changed())?;
            let diagnostic = if let Some((_, server, range, code)) = target {
                ensure!(symbol.server_id() == *server, changed());
                Some(self.java_fix_diagnostic(
                    &location,
                    &symbol,
                    lsp_range(*range),
                    code.as_ref(),
                    cx,
                )?)
            } else {
                None
            };
            sources.push((
                path,
                JavaSource {
                    buffer,
                    symbol,
                    version,
                    disk_state,
                    lsp_version,
                    diagnostic,
                    policy: policy.clone(),
                },
            ));
        }
        ensure!(!sources.is_empty(), unavailable());
        Ok(sources)
    }

    pub(super) fn plan_java_fixes(
        &self,
        target: Option<Target>,
        cx: &mut Context<Self>,
    ) -> Task<Result<Vec<JavaFixPlan>>> {
        let sources = self.java_sources(target.as_ref(), cx);
        let timeout = ProjectSettings::get_global(cx)
            .global_lsp_settings
            .get_request_timeout();
        cx.spawn(async move |service, cx| {
            let mut plans = Vec::new();
            // JDT stores opaque proposal IDs in a short-lived cache. Resolve
            // each document before requesting the actions for the next one.
            for (path, source) in sources? {
                let server =
                    service.update(cx, |service, cx| source.current(&path, service, cx))??;
                let organize = source.diagnostic.is_none();
                let kind = if organize {
                    CodeActionKind::SOURCE_ORGANIZE_IMPORTS
                } else {
                    CodeActionKind::QUICKFIX
                };
                let can_resolve = match server.capabilities().code_action_provider {
                    Some(lsp::CodeActionProviderCapability::Options(options)) => {
                        options.resolve_provider == Some(true)
                    }
                    Some(lsp::CodeActionProviderCapability::Simple(true)) => false,
                    _ => bail!(ui::t("JDT LS is not ready for this Java file")),
                };
                let snapshot = source
                    .buffer
                    .read_with(cx, |buffer, _| buffer.text_snapshot());
                let range = source
                    .diagnostic
                    .as_ref()
                    .map(|entry| entry.range)
                    .unwrap_or_else(|| {
                        lsp::Range::new(
                            lsp::Position::default(),
                            language::point_to_lsp(snapshot.max_point_utf16()),
                        )
                    });
                let params = lsp::CodeActionParams {
                    text_document: lsp::TextDocumentIdentifier {
                        uri: source.symbol.uri().clone(),
                    },
                    range,
                    context: lsp::CodeActionContext {
                        diagnostics: source.diagnostic.iter().cloned().collect(),
                        only: Some(vec![kind.clone()]),
                        trigger_kind: Some(lsp::CodeActionTriggerKind::INVOKED),
                    },
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                };
                let actions = server
                    .request::<JavaCodeActions>(params, timeout)
                    .await
                    .into_response()
                    .context(ui::t("Could not load Java code actions from JDT LS"))?
                    .unwrap_or_default();
                ensure!(actions.len() <= MAX_ACTIONS, too_many());
                ensure!(
                    !organize || actions.len() <= 1,
                    ui::t("JDT LS returned multiple import actions for one file")
                );
                let mut rejected = None;
                for mut action in actions {
                    let Some(title) = action_title(&action, &kind, source.diagnostic.as_ref())
                    else {
                        rejected = Some(anyhow::anyhow!(unsupported()));
                        continue;
                    };
                    if action["edit"].is_null() && !action["data"].is_null() && can_resolve {
                        service.update(cx, |service, cx| source.current(&path, service, cx))??;
                        action = server
                            .request::<ResolveJavaCodeAction>(action, timeout)
                            .await
                            .into_response()
                            .context(ui::t("Could not resolve the Java code action"))?;
                    }
                    if action_title(&action, &kind, source.diagnostic.as_ref()).as_ref()
                        != Some(&title)
                    {
                        rejected = Some(anyhow::anyhow!(unsupported()));
                        continue;
                    }
                    let edit = action["edit"].take();
                    if organize && edit == serde_json::json!({"changes": {}}) {
                        continue;
                    }
                    let prepared = cx
                        .background_spawn({
                            let snapshot = snapshot.clone();
                            let uri = source.symbol.uri().clone();
                            let version = source.lsp_version;
                            async move { prepare_edits(edit, &uri, version, &snapshot, organize) }
                        })
                        .await;
                    match prepared {
                        Ok((edits, preview)) => plans.push(JavaFixPlan {
                            title,
                            path: path.clone(),
                            edit_count: edits.len(),
                            preview,
                            source: source.clone(),
                            edits,
                        }),
                        Err(error) => rejected = Some(error),
                    }
                }
                if let Some(error) = rejected {
                    let Some(first) = plans.first_mut().filter(|_| !organize) else {
                        return Err(error);
                    };
                    first.preview.insert_str(
                        0,
                        &format!("{}\n", ui::t("Other actions require the editor")),
                    );
                }
            }
            service.update(cx, |service, cx| {
                for plan in &plans {
                    plan.source.current(&plan.path, service, cx)?;
                }
                Ok(plans)
            })?
        })
    }

    pub(super) fn apply_java_plans(&self, plans: &[JavaFixPlan], cx: &mut App) -> Result<usize> {
        ensure!(!plans.is_empty(), ui::t("Empty or overlapping edits"));
        ensure!(plans.len() <= MAX_FILES, too_many());
        let mut documents = HashSet::new();
        for plan in plans {
            ensure!(
                (plans.len() == 1 || plan.source.diagnostic.is_none())
                    && documents.insert(plan.source.buffer.entity_id()),
                ui::t("Select one quick fix per file")
            );
            plan.source.current(&plan.path, self, cx)?;
        }
        // There must be no suspension point between the last preflight and
        // the edits. Each file gets its own undo step, isolated from typing.
        for plan in plans {
            plan.source
                .buffer
                .update(cx, |buffer, cx| {
                    buffer.finalize_last_transaction();
                    let result = buffer.edit_non_coalesce(plan.edits.iter().cloned(), None, cx);
                    buffer.finalize_last_transaction();
                    result
                })
                .context(ui::t("Fix did not change the document"))?;
        }
        Ok(plans.len())
    }
}

impl JavaSource {
    fn current(
        &self,
        path: &Path,
        service: &QualityService,
        cx: &mut App,
    ) -> Result<Arc<LanguageServer>> {
        let (location, buffer, disk) = service
            .editable_java_source(path, cx)
            .context(unavailable())?;
        ensure!(
            self.policy.as_ref() == &service.policy
                && buffer == self.buffer
                && disk == self.disk_state
                && buffer.read(cx).as_text_snapshot().version() == &self.version
                && service
                    .project
                    .read(cx)
                    .lsp_store()
                    .read(cx)
                    .is_current_document_version(
                        buffer.read(cx),
                        self.symbol.server_id(),
                        self.lsp_version
                    ),
            changed()
        );
        if let Some(diagnostic) = &self.diagnostic {
            ensure!(
                !service.java_pending(path)
                    && service.java_fix_diagnostic(
                        &location,
                        &self.symbol,
                        diagnostic.range,
                        diagnostic.code.as_ref(),
                        cx
                    )? == *diagnostic,
                changed()
            );
        }
        service
            .project
            .update(cx, |project, cx| self.symbol.current_server(project, cx))
            .context(changed())
    }
}

fn action_title(
    action: &Value,
    kind: &CodeActionKind,
    target: Option<&lsp::Diagnostic>,
) -> Option<String> {
    let title = action["title"].as_str()?;
    if let Some(target) = target
        && !action["diagnostics"].is_null()
    {
        let diagnostics = action["diagnostics"].as_array()?;
        if !diagnostics.is_empty()
            && !diagnostics.iter().any(|value| {
                lsp::Diagnostic::deserialize(value).is_ok_and(|entry| {
                    entry.range == target.range
                        && entry.code == target.code
                        && entry.source == target.source
                })
            })
        {
            return None;
        }
    }
    (action["kind"] == kind.as_str()
        && action["command"].is_null()
        && action["disabled"].is_null()
        && !title.trim().is_empty()
        && !title.chars().any(|ch| ch.is_control() || is_invisible(ch)))
    .then(|| title.to_string())
}

fn prepare_edits(
    edit: Value,
    uri: &Uri,
    version: i32,
    snapshot: &text::BufferSnapshot,
    organize: bool,
) -> Result<(Vec<Replacement>, String)> {
    let (raw, changes) = match serde_json::from_value::<FileEdit>(edit).context(unsupported())? {
        FileEdit::Changes { mut changes } => {
            ensure!(changes.len() == 1, unsupported());
            changes.pop_first().context(unsupported())?
        }
        FileEdit::Versioned {
            documents: [document],
        } => {
            ensure!(
                document
                    .text_document
                    .version
                    .is_none_or(|value| version == value),
                changed()
            );
            (document.text_document.uri, document.edits)
        }
    };
    ensure!(
        parse_java_uri(&raw).as_ref() == Some(uri) && uri.scheme() == "file",
        unsupported()
    );
    ensure!(changes.len() <= 256, too_many());
    let mut remaining = MAX_EDIT_BYTES;
    let mut edits = Vec::new();
    for PlainEdit {
        range,
        mut new_text,
    } in changes
    {
        let range =
            fixes::offsets(snapshot, coordinates(range)).context(ui::t("Invalid fix position"))?;
        remaining = remaining
            .checked_sub(range.len())
            .and_then(|value| value.checked_sub(new_text.len()))
            .context(too_many())?;
        text::LineEnding::normalize(&mut new_text);
        ensure!(
            !new_text.chars().any(is_invisible)
                && !snapshot.chars_for_range(range.clone()).any(is_invisible),
            unsupported()
        );
        ensure!(
            !snapshot.chars_for_range(range.clone()).eq(new_text.chars()),
            ui::t("Fix did not change the document")
        );
        edits.push((range, new_text));
    }
    edits.sort_by_key(|(range, _)| range.start);
    ensure!(
        !edits.is_empty()
            && edits.windows(2).all(|pair| {
                let [left, right] = pair else { return false };
                left.0.start != right.0.start && left.0.end <= right.0.start
            }),
        ui::t("Empty or overlapping edits")
    );
    if organize {
        ensure!(
            only_imports_changed(snapshot, &edits),
            ui::t("This action changes more than imports")
        );
    }
    let mut preview = String::new();
    for (range, new_text) in &edits {
        let start = snapshot.offset_to_point_utf16(range.start);
        let end = snapshot.offset_to_point_utf16(range.end);
        let old_text: String = snapshot.text_for_range(range.clone()).collect();
        preview.push_str(&format!(
            "@@ {}:{}–{}:{} @@\n",
            start.row + 1,
            start.column + 1,
            end.row + 1,
            end.column + 1
        ));
        for (sign, content) in [("-", &old_text), ("+", new_text)] {
            for line in content.split_inclusive('\n') {
                preview.push_str(sign);
                preview.push(' ');
                let visible_end = line.trim_end_matches([' ', '\t', '\n']).len();
                for (index, ch) in line.char_indices() {
                    preview.push(match ch {
                        '\t' => '⇥',
                        '\n' => '⏎',
                        ' ' if index >= visible_end => '·',
                        _ => ch,
                    });
                }
                preview.push('\n');
            }
        }
    }
    preview.pop();
    Ok((edits, preview))
}

fn qualified_name(name: &str) -> bool {
    name.split('.').all(|part| {
        let mut chars = part.chars();
        chars
            .next()
            .is_some_and(|ch| ch.is_alphabetic() || matches!(ch, '_' | '$'))
            && chars.all(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '$'))
    })
}

fn import_line(line: &str) -> bool {
    let Some(name) = line
        .trim_matches([' ', '\t'])
        .strip_prefix("import ")
        .and_then(|line| line.strip_suffix(';'))
    else {
        return false;
    };
    let name = name.strip_prefix("static ").unwrap_or(name);
    qualified_name(name.strip_suffix(".*").unwrap_or(name))
}

// Treat comments and the package declaration as immutable. The first other
// statement ends the header, even if a text block later looks like imports.
fn import_section(text: &str) -> Option<Range<usize>> {
    let mut rest = text;
    let mut package = false;
    loop {
        let line = rest.trim_start_matches([' ', '\t', '\n']);
        if let Some(comment) = line.strip_prefix("/*") {
            let (comment, next) = comment.split_once("*/")?;
            // Java processes Unicode escapes before recognizing comments.
            if comment.contains("\\u") {
                return None;
            }
            rest = next;
        } else if line.starts_with("//") {
            let (comment, next) = line.split_once('\n')?;
            if comment.contains("\\u") {
                return None;
            }
            rest = next;
        } else if !package && let Some(declaration) = line.strip_prefix("package ") {
            let (name, next) = declaration.split_once(';')?;
            if !qualified_name(name.trim_matches([' ', '\t'])) {
                return None;
            }
            package = true;
            rest = next;
        } else {
            break;
        }
    }
    let start = text.len() - rest.len();
    let length = rest
        .split_inclusive('\n')
        .take_while(|line| {
            let line = line.trim_end_matches('\n');
            line.trim_matches([' ', '\t']).is_empty() || import_line(line)
        })
        .map(str::len)
        .sum::<usize>();
    Some(start..start + length)
}

fn only_imports_changed(snapshot: &text::BufferSnapshot, edits: &[Replacement]) -> bool {
    let text = snapshot.text();
    let Some(section) = import_section(&text) else {
        return false;
    };
    let Some(before) = text.get(section.clone()) else {
        return false;
    };
    let mut cursor = section.start;
    let mut after = String::new();
    for (range, replacement) in edits {
        if range.end > section.end {
            return false;
        }
        let Some(untouched) = text.get(cursor..range.start) else {
            return false;
        };
        after.push_str(untouched);
        after.push_str(replacement);
        cursor = range.end;
    }
    let Some(trailing) = text.get(cursor..section.end) else {
        return false;
    };
    after.push_str(trailing);
    before != after
        && (section.end == text.len() || after.is_empty() || after.ends_with('\n'))
        && after
            .lines()
            .all(|line| line.trim_matches([' ', '\t']).is_empty() || import_line(line))
        && (before.lines().any(import_line) || after.lines().any(import_line))
}

#[cfg(test)]
pub(in crate::code_quality) mod tests {
    use super::*;
    use editor::test::editor_lsp_test_context::EditorLspTestContext;
    use gpui::TestAppContext;
    use language::{FakeLspAdapter, Language, LanguageConfig, LanguageMatcher};
    use project::trusted_worktrees::{self, PathTrust, TrustedWorktrees};
    use serde_json::json;
    use settings::SettingsStore;
    use std::{cell::Cell, rc::Rc};

    #[test]
    fn java_organize_imports_never_changes_license_comments_or_text_blocks() {
        let text = concat!(
            "/* License\nimport license.Example;\n*/\n",
            "// Header\npackage demo;\n\n",
            "import java.util.List;\nimport java.util.Map;\n",
            "\nclass Demo {\n    String text = \"\"\"\nimport literal.Example;\n\n\"\"\";\n}\n",
        );
        let buffer = text::Buffer::new(
            text::ReplicaId::LOCAL,
            text::BufferId::new(1).expect("buffer id"),
            text,
        );
        let replace = |needle: &str, new: &str| {
            let start = text.find(needle).expect("fixture text");
            (start..start + needle.len(), new.to_owned())
        };
        let valid = replace("import java.util.List;\n", "");
        assert!(only_imports_changed(
            buffer.snapshot(),
            std::slice::from_ref(&valid)
        ));
        assert!(only_imports_changed(
            buffer.snapshot(),
            &[replace(
                "import java.util.List;\nimport java.util.Map;",
                "import static java.util.Collections.*;\n\nimport java.util.Map;",
            )]
        ));
        assert!(!only_imports_changed(
            buffer.snapshot(),
            &[replace(
                "import java.util.List;",
                "import java.util.List;\nclass Extra {}",
            )]
        ));
        for extra in [
            replace("import license.Example;\n", ""),
            replace("import literal.Example;", "import literal.Changed;"),
            replace("import literal.Example;\n\n", "import literal.Example;\n"),
            replace("class Demo {\n", "class Demo {\n\n"),
            replace("// Header\n", "// Header\n\n"),
            replace("package demo;", "package other;"),
        ] {
            let mut edits = [valid.clone(), extra];
            edits.sort_by_key(|(range, _)| range.start);
            assert!(
                !only_imports_changed(buffer.snapshot(), &edits),
                "{edits:?}"
            );
        }
    }

    #[test]
    fn java_preview_requires_one_local_document_and_exact_utf16_positions() {
        let buffer = text::Buffer::new(
            text::ReplicaId::LOCAL,
            text::BufferId::new(1).expect("buffer id"),
            "😀foo\n",
        );
        let uri = lsp::Uri::from_file_path(util::path!("/app/A.java")).expect("URI");
        let replace = |range| json!({"range": lsp_range(range), "newText":"bar"});
        let valid = replace([0, 2, 0, 5]);
        let check = |edit| prepare_edits(edit, &uri, 7, buffer.snapshot(), false);
        let versioned = |version| {
            json!({
                "documentChanges": [{"textDocument":{"uri":uri, "version":version}, "edits":[valid]}]
            })
        };
        let (edits, preview) = check(versioned(7)).expect("versioned edit");
        assert_eq!(edits, vec![(4..7, "bar".to_string())]);
        assert!(preview.contains("- foo") && preview.contains("+ bar"));
        let insertion = |text: &str| {
            json!({"changes":{uri.as_str():[
                {"range": lsp_range([1,0,1,0]), "newText":text}
            ]}})
        };
        let (_, preview) = check(insertion("\t  \r\n")).expect("visible whitespace");
        assert!(preview.contains("+ ⇥··⏎"));
        assert!(check(insertion("\u{202e}")).is_err());
        assert!(check(insertion(&"a".repeat(MAX_EDIT_BYTES + 1))).is_err());
        for unsafe_edit in [
            versioned(6),
            json!({"changes":{"file:///app/B.java":[valid]}}),
            json!({"changes":{"file:///app/sub/../A.java":[valid]}}),
            json!({"changes":{uri.as_str():[valid],"file:///app/B.java":[valid]}}),
            json!({"changes":{uri.as_str():[]}}),
            json!({"changes":{uri.as_str():[replace([0, 1, 0, 2])]}}),
            json!({"changes":{uri.as_str():[replace([0, 4, 0, 3])]}}),
            json!({"changes":{uri.as_str():[replace([0, 3, 0, 6])]}}),
            json!({"changes":{uri.as_str():[valid, replace([0, 3, 0, 4])]}}),
            json!({"changes":{uri.as_str():[valid, replace([0, 2, 0, 2])]}}),
            json!({"documentChanges":[{"kind":"delete","uri":uri}]}),
            json!({"changes":{uri.as_str():[valid]},"documentChanges":[]}),
            json!({"changes":{uri.as_str():[valid]},"changeAnnotations":{}}),
        ] {
            assert!(check(unsafe_edit.clone()).is_err(), "{unsafe_edit}");
        }
        assert!(
            prepare_edits(
                json!({"changes":{uri.as_str():[valid]}}),
                &uri,
                7,
                buffer.snapshot(),
                true,
            )
            .is_err()
        );
    }

    pub(in crate::code_quality) async fn setup(
        cx: &mut TestAppContext,
    ) -> (EditorLspTestContext, Entity<QualityService>) {
        let service = Rc::new(Cell::new(None));
        cx.update({
            let service = service.clone();
            move |cx| {
                let settings = SettingsStore::test(cx);
                cx.set_global(settings);
                crate::code_quality::init(cx);
                cx.observe_new(move |_: &mut QualityService, _, cx| service.set(Some(cx.entity())))
                    .detach();
            }
        });
        let mut cx = EditorLspTestContext::new_with_adapter(
            Language::new(
                LanguageConfig {
                    name: "Java".into(),
                    matcher: Arc::new(LanguageMatcher {
                        path_suffixes: vec!["java".into()],
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                None,
            ),
            FakeLspAdapter {
                name: "jdtls",
                capabilities: lsp::ServerCapabilities {
                    code_action_provider: Some(lsp::CodeActionProviderCapability::Options(
                        lsp::CodeActionOptions {
                            resolve_provider: Some(true),
                            ..Default::default()
                        },
                    )),
                    text_document_sync: Some(lsp::TextDocumentSyncCapability::Kind(
                        lsp::TextDocumentSyncKind::INCREMENTAL,
                    )),
                    ..Default::default()
                },
                initializer: Some(Box::new(|server| {
                    server.set_request_handler::<lsp::request::ExecuteCommand, _, _>(
                        |_, _| async { Ok(None) },
                    );
                })),
                ..Default::default()
            },
            cx,
        )
        .await;
        let service = service.take().expect("code quality service");
        cx.update(|_, cx| {
            trusted_worktrees::init(Default::default(), cx);
            let trust = TrustedWorktrees::try_get_global(cx).expect("trust");
            let project = service.read(cx).project.read(cx);
            let tree = project
                .worktrees(cx)
                .next()
                .expect("worktree")
                .read(cx)
                .id();
            let store = project.worktree_store();
            trust.update(cx, |trust, cx| {
                trust.trust(
                    &store,
                    [PathTrust::Worktree(tree)].into_iter().collect(),
                    cx,
                )
            });
        });
        cx.set_state("import java.util.List;\nclass Aˇ {}");
        cx.run_until_parked();
        (cx, service)
    }

    #[gpui::test]
    async fn java_import_preview_resolves_before_editing_and_undoes_in_one_step(
        cx: &mut TestAppContext,
    ) {
        let (mut cx, service) = setup(cx).await;
        let uri = cx.buffer_lsp_url.clone();
        let buffer = cx.update_editor(|editor, _, cx| {
            editor.buffer().read(cx).as_singleton().expect("source")
        });
        cx.lsp
            .set_request_handler::<lsp::request::CodeActionRequest, _, _>({
                let uri = uri.clone();
                move |params, _| {
                    assert_eq!(params.text_document.uri, uri);
                    assert_eq!(
                        params.context.only,
                        Some(vec![lsp::CodeActionKind::SOURCE_ORGANIZE_IMPORTS])
                    );
                    assert_eq!(params.range, lsp_range([0, 0, 1, 10]));
                    async {
                        Ok(Some(serde_json::from_value(json!([{
                            "title":"Organize imports", "kind":"source.organizeImports",
                            "diagnostics":[], "data":{"pid":"0","rid":"0"}
                        }]))?))
                    }
                }
            });
        cx.lsp
            .set_request_handler::<lsp::request::CodeActionResolveRequest, _, _>(
                move |action, _| {
                    assert_eq!(action.data, Some(json!({"pid":"0","rid":"0"})));
                    let result = json!({
                        "title":"Organize imports", "kind":"source.organizeImports",
                        "diagnostics":[], "edit":{"changes":{uri.as_str():[
                            {"range":lsp_range([0,0,1,0]),"newText":""}
                        ]}}
                    });
                    async move { Ok(serde_json::from_value(result)?) }
                },
            );
        let plans = cx
            .update(|_, cx| service.update(cx, |service, cx| service.plan_java_fixes(None, cx)))
            .await
            .expect("import actions");
        let [plan] = plans.as_slice() else {
            panic!("one preview")
        };
        assert_eq!(plan.edit_count, 1);
        assert!(plan.preview.contains("- import java.util.List;"));
        cx.update(|_, cx| {
            let original = "import java.util.List;\nclass A {}";
            assert_eq!(buffer.read(cx).text(), original);
            service.update(cx, |service, cx| {
                assert!(
                    service
                        .apply_java_plans(&[plan.clone(), plan.clone()], cx)
                        .is_err()
                );
                assert_eq!(buffer.read(cx).text(), original);
                assert_eq!(service.apply_java_plans(&plans, cx).expect("apply"), 1);
            });
            buffer.update(cx, |buffer, cx| {
                assert_eq!(buffer.text(), "class A {}");
                assert!(buffer.is_dirty());
                buffer.undo(cx).expect("undo");
                assert_eq!(buffer.text(), original);
            });
            service.update(cx, |service, cx| {
                assert!(service.apply_java_plans(&plans, cx).is_err());
            });
        });
    }

    #[gpui::test]
    async fn java_import_batch_cancels_between_files_and_checks_all_versions_before_applying(
        cx: &mut TestAppContext,
    ) {
        use std::{
            sync::atomic::{AtomicUsize, Ordering},
            time::Duration,
        };

        let (mut cx, service) = setup(cx).await;
        let workspace = cx.workspace.clone();
        let fs = cx.update(|_, cx| workspace.read(cx).project().read(cx).fs().as_fake());
        let second_path = EditorLspTestContext::root_path().join("dir/second.java");
        fs.insert_file(&second_path, b"import java.util.Map;\nclass B {}".to_vec())
            .await;
        cx.run_until_parked();
        cx.update(|window, cx| {
            workspace.update(cx, |workspace, cx| {
                let path = workspace
                    .project()
                    .read(cx)
                    .find_project_path(&second_path, cx)
                    .expect("second Java file");
                workspace.open_path(path, None, true, window, cx)
            })
        })
        .await
        .expect("open second Java file");
        cx.run_until_parked();
        let requests = Arc::new(AtomicUsize::new(0));
        cx.lsp
            .set_request_handler::<lsp::request::CodeActionRequest, _, _>({
                let requests = requests.clone();
                move |params, cx| {
                    let request = requests.fetch_add(1, Ordering::SeqCst);
                    let result = json!([{
                        "title":"Organize imports", "kind":"source.organizeImports",
                        "edit":{"changes":{params.text_document.uri.as_str():[
                            {"range":lsp_range([0,0,1,0]),"newText":""}
                        ]}}
                    }]);
                    async move {
                        if request == 0 {
                            cx.background_executor()
                                .timer(Duration::from_millis(20))
                                .await;
                        }
                        Ok(Some(serde_json::from_value(result)?))
                    }
                }
            });
        let request = |cx: &mut EditorLspTestContext| {
            cx.update(|_, cx| service.update(cx, |service, cx| service.plan_java_fixes(None, cx)))
        };
        let cancelled = request(&mut cx);
        cx.run_until_parked();
        drop(cancelled);
        cx.executor().advance_clock(Duration::from_millis(50));
        cx.run_until_parked();
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        let plans = request(&mut cx).await.expect("two open documents");
        let [first, second] = plans.as_slice() else {
            panic!("one plan per source")
        };
        assert_eq!(second.path, second_path);
        cx.update(|_, cx| {
            second.source.buffer.update(cx, |buffer, cx| {
                buffer.edit([(0..0, "// typed\n")], None, cx);
            });
            service.update(cx, |service, cx| {
                assert!(service.apply_java_plans(&plans, cx).is_err())
            });
            assert_eq!(
                first.source.buffer.read(cx).text(),
                "import java.util.List;\nclass A {}"
            );
            assert!(second.source.buffer.read(cx).text().starts_with("// typed"));
            second.source.buffer.update(cx, |buffer, cx| {
                buffer.undo(cx).expect("undo typing");
            });
        });
        cx.run_until_parked();
        let refreshed = request(&mut cx).await.expect("fresh batch");
        cx.update(|_, cx| {
            service.update(cx, |service, cx| {
                assert_eq!(
                    service
                        .apply_java_plans(&refreshed, cx)
                        .expect("apply batch"),
                    2
                );
            });
            second.source.buffer.update(cx, |buffer, cx| {
                assert_eq!(buffer.text(), "class B {}");
                assert!(buffer.is_dirty());
                buffer.undo(cx).expect("undo second");
                assert_eq!(buffer.text(), "import java.util.Map;\nclass B {}");
            });
            first.source.buffer.update(cx, |buffer, cx| {
                assert_eq!(buffer.text(), "class A {}");
                buffer.undo(cx).expect("undo first");
                assert_eq!(buffer.text(), "import java.util.List;\nclass A {}");
            });
        });
    }

    #[gpui::test]
    async fn java_quick_fix_is_bound_to_one_jdt_diagnostic(cx: &mut TestAppContext) {
        use gpui::UpdateGlobal as _;

        let (mut cx, service) = setup(cx).await;
        let uri = cx.buffer_lsp_url.clone();
        let range = [0, 7, 0, 21];
        let code = Some(lsp::NumberOrString::String("268435844".into()));
        let diagnostic = lsp::Diagnostic {
            range: lsp_range(range),
            code: code.clone(),
            severity: Some(lsp::DiagnosticSeverity::WARNING),
            source: Some("Java".into()),
            tags: Some(vec![lsp::DiagnosticTag::UNNECESSARY]),
            message: "The import java.util.List is never used".into(),
            data: Some(json!({"opaque":17})),
            ..Default::default()
        };
        cx.lsp
            .notify::<lsp::notification::PublishDiagnostics>(lsp::PublishDiagnosticsParams {
                uri: uri.clone(),
                version: None,
                diagnostics: vec![
                    diagnostic.clone(),
                    lsp::Diagnostic {
                        code: Some(lsp::NumberOrString::Number(3)),
                        message: "Different diagnostic".into(),
                        ..diagnostic.clone()
                    },
                ],
            });
        cx.run_until_parked();
        let target = (
            uri.to_file_path().expect("local file"),
            cx.lsp.server.server_id(),
            range,
            code,
        );
        cx.lsp.set_request_handler::<lsp::request::CodeActionRequest, _, _>({
            let diagnostic = diagnostic.clone();
            move |params, _| {
                assert_eq!(params.context.only, Some(vec![lsp::CodeActionKind::QUICKFIX]));
                assert_eq!(params.context.diagnostics, vec![diagnostic.clone()]);
                let result = json!([
                    {"title":"Unsupported","kind":"quickfix","command":{"title":"Run","command":"java.apply.workspaceEdit"}},
                    {"title":"Remove unused import","kind":"quickfix","diagnostics":[diagnostic],
                        "data":{"pid":"1","rid":"0"}}
                ]);
                async move { Ok(Some(serde_json::from_value(result)?)) }
            }
        });
        cx.lsp
            .set_request_handler::<lsp::request::CodeActionResolveRequest, _, _>(
                move |action, _| {
                    assert_eq!(action.data, Some(json!({"pid":"1","rid":"0"})));
                    assert_eq!(action.diagnostics, Some(vec![diagnostic.clone()]));
                    let result = json!({
                        "title":"Remove unused import", "kind":"quickfix",
                        "diagnostics":[diagnostic], "edit":{"changes":{uri.as_str():[
                            {"range":lsp_range([0,0,1,0]),"newText":""}
                        ]}}
                    });
                    async move { Ok(serde_json::from_value(result)?) }
                },
            );
        let plans = cx
            .update(|_, cx| {
                service.update(cx, |service, cx| service.plan_java_fixes(Some(target), cx))
            })
            .await
            .expect("quick fixes");
        let [plan] = plans.as_slice() else {
            panic!("one safe edit")
        };
        assert_eq!(plan.title, "Remove unused import");
        assert!(
            plan.preview
                .starts_with(ui::t("Other actions require the editor"))
        );
        assert!(plan.preview.contains("- import java.util.List;⏎"));
        let buffer = cx.update_editor(|editor, _, cx| {
            editor.buffer().read(cx).as_singleton().expect("source")
        });
        cx.update(|_, cx| {
            service.update(cx, |service, cx| assert!(plan.is_current(service, cx)));
            buffer.update(cx, |buffer, cx| {
                buffer.set_capability(language::Capability::Read, cx)
            });
            service.update(cx, |service, cx| {
                assert!(service.apply_java_plans(&plans, cx).is_err())
            });
            assert_eq!(buffer.read(cx).text(), "import java.util.List;\nclass A {}");
            buffer.update(cx, |buffer, cx| {
                buffer.set_capability(language::Capability::ReadWrite, cx)
            });
            service.update(cx, |service, cx| assert!(plan.is_current(service, cx)));
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings
                        .project
                        .code_quality
                        .get_or_insert_default()
                        .automatic = Some(false);
                });
            });
        });
        cx.run_until_parked();
        cx.update(|_, cx| {
            service.update(cx, |service, cx| {
                assert!(!plan.is_current(service, cx));
                assert!(service.apply_java_plans(&plans, cx).is_err());
            });
            assert_eq!(buffer.read(cx).text(), "import java.util.List;\nclass A {}");
        });
    }
}
