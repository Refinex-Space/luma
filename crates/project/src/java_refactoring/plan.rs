use anyhow::{Context as _, Result, ensure};
use indexmap::IndexSet;
use lsp::Uri;
use percent_encoding::percent_decode_str;
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::{BTreeMap, btree_map::Entry},
    path::{Path, PathBuf},
};

const MAX_PATHS: usize = 512;
const MAX_EDITS: usize = 16_384;
const MAX_EDIT_BYTES: usize = 16 * 1024 * 1024;
const MAX_REPLAY_BYTES: usize = 128 * 1024 * 1024;

pub(super) struct Input {
    pub text: String,
    pub version: Option<i32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    pub old_path: Option<PathBuf>,
    pub new_path: Option<PathBuf>,
    pub before: String,
    pub after: String,
    pub edit_count: usize,
    pub annotations: Vec<String>,
}

impl crate::refactoring::disk::DiskChange for Change {
    fn file_edit(&self) -> crate::refactoring::disk::FileEdit<'_> {
        crate::refactoring::disk::FileEdit {
            old_path: self.old_path.as_deref(),
            new_path: self.new_path.as_deref(),
            before: &self.before,
            after: &self.after,
        }
    }
}

pub(super) struct Plan {
    // A moved source remains reserved even after its edits follow the destination.
    paths: BTreeMap<PathBuf, String>,
    files: BTreeMap<PathBuf, File>,
}

#[derive(Default)]
struct File {
    old_path: Option<PathBuf>,
    new_path: Option<PathBuf>,
    batches: Vec<(Option<i32>, Vec<TextEdit>)>,
    annotations: IndexSet<String>,
}

// The generic LSP decoder normalizes aliases and can discard fields when decoding
// an annotated edit or snippet as plain text. Fail closed on any unknown operation.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct WorkspaceEdit {
    #[serde(default)]
    changes: BTreeMap<String, Vec<TextEdit>>,
    #[serde(default)]
    document_changes: Vec<DocumentChange>,
    #[serde(default)]
    change_annotations: BTreeMap<String, Annotation>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Annotation {
    label: String,
    description: Option<String>,
    // All plans require explicit confirmation, including unannotated changes.
    #[serde(default, rename = "needsConfirmation")]
    _needs_confirmation: bool,
}

#[derive(Deserialize)]
#[serde(untagged, rename_all_fields = "camelCase", deny_unknown_fields)]
enum DocumentChange {
    Text {
        text_document: Document,
        edits: Vec<TextEdit>,
    },
    Resource(Resource),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    uri: String,
    version: Option<i32>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TextEdit {
    range: Range,
    new_text: String,
    annotation_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Range {
    start: Position,
    end: Position,
}

#[derive(Clone, Copy, Default, Deserialize, Eq, Ord, PartialEq, PartialOrd)]
#[serde(deny_unknown_fields)]
struct Position {
    line: u32,
    character: u32,
}

#[derive(Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
enum Resource {
    Create {
        uri: String,
        #[serde(default)]
        options: WriteOptions,
        annotation_id: Option<String>,
    },
    Rename {
        old_uri: String,
        new_uri: String,
        #[serde(default)]
        options: WriteOptions,
        annotation_id: Option<String>,
    },
    Delete {
        uri: String,
        #[serde(default)]
        options: DeleteOptions,
        annotation_id: Option<String>,
    },
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
struct WriteOptions {
    overwrite: bool,
    ignore_if_exists: bool,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
struct DeleteOptions {
    recursive: bool,
    ignore_if_not_exists: bool,
}

impl Plan {
    pub fn parse(root: &Path, edit: Value) -> Result<Self> {
        let WorkspaceEdit {
            changes,
            mut document_changes,
            change_annotations,
        } = serde_json::from_value(edit).context("Unsupported Java workspace edit")?;
        ensure!(
            changes.is_empty() || document_changes.is_empty(),
            "Ambiguous Java workspace edit"
        );
        document_changes.extend(
            changes
                .into_iter()
                .map(|(uri, edits)| DocumentChange::Text {
                    text_document: Document { uri, version: None },
                    edits,
                }),
        );
        ensure!(!document_changes.is_empty(), "Empty Java workspace edit");
        ensure!(
            document_changes.len() <= MAX_EDITS && change_annotations.len() <= MAX_EDITS,
            "Too many Java refactoring operations"
        );

        let mut plan = Self {
            paths: BTreeMap::new(),
            files: BTreeMap::new(),
        };
        let mut remaining = MAX_EDITS;
        let mut remaining_bytes = MAX_EDIT_BYTES;
        for change in document_changes {
            let count = match change {
                DocumentChange::Text {
                    text_document: Document { uri, version },
                    mut edits,
                } => {
                    ensure!(
                        !edits.is_empty() && edits.len() <= remaining,
                        "Empty or oversized Java text edit"
                    );
                    ensure!(
                        version.is_none_or(|value| value >= 0),
                        "Invalid document version"
                    );
                    let path = file_path(root, &uri, false)?;
                    let file = plan.source(path, uri)?;
                    // LSP allows ordered inserts at the same position followed by
                    // one replacement. Sorting by the start alone preserves this order.
                    edits.sort_by_key(|edit| edit.range.start);
                    let mut end = Position::default();
                    for edit in &mut edits {
                        ensure!(
                            end <= edit.range.start && edit.range.start <= edit.range.end,
                            "Overlapping or reversed Java text edits"
                        );
                        end = edit.range.end;
                        ensure!(
                            !edit.new_text.contains('\0'),
                            "Invalid Java replacement text"
                        );
                        remaining_bytes = remaining_bytes
                            .checked_sub(edit.new_text.len())
                            .context("Java refactoring is too large")?;
                        file.annotate(edit.annotation_id.take(), &change_annotations)?;
                    }
                    let count = edits.len();
                    file.batches.push((version, edits));
                    count
                }
                DocumentChange::Resource(resource) => {
                    let (file, annotation_id) = match resource {
                        Resource::Create {
                            uri,
                            options,
                            annotation_id,
                        } => {
                            let file = plan.destination(root, uri, options, File::default())?;
                            (file, annotation_id)
                        }
                        Resource::Rename {
                            old_uri,
                            new_uri,
                            options,
                            annotation_id,
                        } => {
                            let path = file_path(root, &old_uri, true)?;
                            let file = plan.source(path.clone(), old_uri)?;
                            ensure!(file.old_path == file.new_path, "Conflicting Java rename");
                            let file = plan.files.remove(&path).context("Missing rename source")?;
                            let file = plan.destination(root, new_uri, options, file)?;
                            (file, annotation_id)
                        }
                        Resource::Delete {
                            uri,
                            options,
                            annotation_id,
                        } => {
                            ensure!(
                                !options.recursive && !options.ignore_if_not_exists,
                                "Unsafe Java deletion options"
                            );
                            let path = file_path(root, &uri, true)?;
                            let file = plan.source(path, uri)?;
                            ensure!(
                                file.old_path == file.new_path && file.batches.is_empty(),
                                "Conflicting Java deletion"
                            );
                            file.new_path = None;
                            (file, annotation_id)
                        }
                    };
                    file.annotate(annotation_id, &change_annotations)?;
                    1
                }
            };
            remaining = remaining
                .checked_sub(count)
                .context("Too many Java edits")?;
            ensure!(
                plan.paths.len() <= MAX_PATHS,
                "Too many Java refactoring paths"
            );
        }
        Ok(plan)
    }

    fn source(&mut self, path: PathBuf, uri: String) -> Result<&mut File> {
        match self.paths.entry(path.clone()) {
            Entry::Occupied(entry) => {
                ensure!(entry.get() == &uri, "Ambiguous Java file URI");
            }
            Entry::Vacant(entry) => {
                entry.insert(uri);
                self.files.insert(
                    path.clone(),
                    File {
                        old_path: Some(path.clone()),
                        new_path: Some(path.clone()),
                        ..File::default()
                    },
                );
            }
        }
        self.files
            .get_mut(&path)
            .filter(|file| file.new_path.is_some())
            .context("Java edit targets a moved or deleted file")
    }

    fn destination(
        &mut self,
        root: &Path,
        uri: String,
        options: WriteOptions,
        mut file: File,
    ) -> Result<&mut File> {
        // JDT's extract-interface action sets ignoreIfExists on create. Never
        // skip that step: build still requires a genuinely absent destination.
        ensure!(
            !options.overwrite && (!options.ignore_if_exists || file.old_path.is_none()),
            "Unsafe Java creation or rename options"
        );
        let path = file_path(root, &uri, true)?;
        ensure!(
            !self.paths.contains_key(&path),
            "Conflicting Java file destination"
        );
        self.paths.insert(path.clone(), uri);
        file.new_path = Some(path.clone());
        Ok(self.files.entry(path).or_insert(file))
    }

    pub fn paths(&self) -> impl Iterator<Item = &Path> {
        self.paths.keys().map(PathBuf::as_path)
    }

    pub fn build(self, inputs: &BTreeMap<PathBuf, Input>) -> Result<Vec<Change>> {
        let mut replay_bytes = MAX_REPLAY_BYTES;
        self.files
            .into_values()
            .map(|file| file.build(inputs, &mut replay_bytes))
            .collect()
    }
}

impl File {
    fn annotate(
        &mut self,
        id: Option<String>,
        annotations: &BTreeMap<String, Annotation>,
    ) -> Result<()> {
        let Some(id) = id else { return Ok(()) };
        let annotation = annotations
            .get(&id)
            .context("Unknown Java change annotation")?;
        let label = &annotation.label;
        let description = annotation.description.as_deref().unwrap_or_default();
        ensure!(
            !label.trim().is_empty()
                && label.len() + description.len() <= 4096
                && !label
                    .chars()
                    .chain(description.chars())
                    .any(char::is_control),
            "Invalid Java change annotation"
        );
        self.annotations.insert(if description.is_empty() {
            label.clone()
        } else {
            format!("{label} — {description}")
        });
        Ok(())
    }

    fn build(self, inputs: &BTreeMap<PathBuf, Input>, replay_bytes: &mut usize) -> Result<Change> {
        let Self {
            old_path,
            new_path,
            batches,
            annotations,
        } = self;
        let resource = old_path != new_path;
        if resource && let Some(path) = &new_path {
            ensure!(
                !inputs.contains_key(path),
                "Java refactoring destination exists"
            );
        }
        let source = old_path
            .as_ref()
            .map(|path| {
                inputs
                    .get(path)
                    .context("Java refactoring source is missing")
            })
            .transpose()?;
        let before = source.map_or("", |input| input.text.as_str());
        ensure!(!before.contains('\0'), "Invalid Java refactoring source");
        let mut after = if new_path.is_some() {
            before.to_owned()
        } else {
            String::new()
        };
        let mut edit_count = usize::from(resource);
        let mut ending = line_ending(before);
        for (version, edits) in batches {
            ensure!(
                version.is_none() || version == source.and_then(|input| input.version),
                "Java refactoring document version changed"
            );
            // Each batch sees the previous result. Bound repeated full-file scans
            // independently of the number of replacement bytes on the wire.
            *replay_bytes = replay_bytes
                .checked_sub(after.len())
                .context("Java refactoring is too large")?;
            edit_count += edits.len();
            after = apply(&after, edits, ending)?;
            ending = ending.or_else(|| line_ending(&after));
        }
        ensure!(
            resource || before != after,
            "Java edit did not change the file"
        );
        ensure!(
            after.len() as u64 <= super::disk::LIMIT
                && !after.starts_with('\u{feff}')
                && !after.contains('\0'),
            "Refactoring output cannot be safely verified or restored"
        );
        Ok(Change {
            old_path,
            new_path,
            before: before.to_owned(),
            after,
            edit_count,
            annotations: annotations.into_iter().collect(),
        })
    }
}

fn line_ending(text: &str) -> Option<&'static str> {
    let offset = text.find(['\r', '\n'])?;
    let suffix = text.get(offset..)?;
    Some(if suffix.starts_with("\r\n") {
        "\r\n"
    } else if suffix.starts_with('\r') {
        "\r"
    } else {
        "\n"
    })
}

fn apply(text: &str, edits: Vec<TextEdit>, ending: Option<&str>) -> Result<String> {
    let mut result = String::with_capacity(text.len());
    let mut remaining = text;
    let mut position = Position::default();
    for TextEdit {
        range,
        mut new_text,
        ..
    } in edits
    {
        result.push_str(consume(&mut remaining, &mut position, range.start)?);
        consume(&mut remaining, &mut position, range.end)?;
        if let Some(ending) = ending {
            text::LineEnding::normalize(&mut new_text);
            if ending != "\n" {
                new_text = new_text.replace('\n', ending);
            }
        }
        result.push_str(&new_text);
    }
    result.push_str(remaining);
    Ok(result)
}

// Advance once through the original UTF-8 bytes. A position inside a surrogate
// pair, inside CRLF, past the end of a line or past EOF must never be clipped.
fn consume<'a>(
    remaining: &mut &'a str,
    position: &mut Position,
    target: Position,
) -> Result<&'a str> {
    let source = *remaining;
    while *position < target {
        let ch = remaining
            .chars()
            .next()
            .context("Java edit extends past end of file")?;
        *remaining = &remaining[ch.len_utf8()..];
        if matches!(ch, '\r' | '\n') {
            if ch == '\r'
                && let Some(rest) = remaining.strip_prefix('\n')
            {
                *remaining = rest;
            }
            position.line += 1;
            position.character = 0;
        } else {
            position.character += ch.len_utf16() as u32;
        }
    }
    ensure!(*position == target, "Invalid Java UTF-16 edit position");
    Ok(&source[..source.len() - remaining.len()])
}

fn file_path(root: &Path, raw: &str, resource: bool) -> Result<PathBuf> {
    let invalid = "Unsafe Java refactoring URI";
    // URL parsing can erase dot segments, convert backslashes and remove a
    // localhost authority. Reject these spellings before constructing a Uri.
    let path = raw
        .strip_prefix("file:///")
        .or_else(|| raw.strip_prefix("file:/"))
        .context(invalid)?;
    ensure!(
        raw.len() <= 16 * 1024 && raw.trim() == raw && !path.contains(['?', '#']),
        invalid
    );
    for segment in path.split('/') {
        let decoded = percent_decode_str(segment).decode_utf8().context(invalid)?;
        ensure!(
            !decoded.is_empty()
                && !matches!(decoded.as_ref(), "." | "..")
                && !decoded.contains(['/', '\\'])
                && !decoded.chars().any(char::is_control),
            invalid
        );
    }
    let uri: Uri = raw.parse().context(invalid)?;
    let path = uri.to_file_path().ok().context(invalid)?;
    let relative = path
        .strip_prefix(root)
        .context("Java edit is outside the worktree")?;
    ensure!(
        path.is_absolute()
            && !relative.as_os_str().is_empty()
            && relative
                .iter()
                .all(|part| part.to_str().is_some_and(safe_name)),
        invalid
    );
    let canonical = Uri::from_file_path(&path).ok().context(invalid)?;
    ensure!(uri == canonical, invalid);
    let extension = path.extension().and_then(|extension| extension.to_str());
    ensure!(
        extension == Some("java")
            || (!resource && matches!(extension, Some("xml" | "yaml" | "yml" | "properties"))),
        "Unsupported Java refactoring file type"
    );
    Ok(path)
}

fn safe_name(name: &str) -> bool {
    // Windows device names still refer to a device with a .java suffix.
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    !name.starts_with('.')
        && !name.ends_with(['.', ' '])
        && !name.contains([':', '|', '<', '>', '"', '*', '?'])
        && !matches!(
            stem.as_str(),
            "CON" | "NUL" | "PRN" | "AUX" | "CONIN$" | "CONOUT$"
        )
        && !["COM", "LPT"].iter().any(|prefix| {
            stem.strip_prefix(prefix).is_some_and(|suffix| {
                matches!(
                    suffix,
                    "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn root() -> &'static Path {
        Path::new(util::path!("/fixture"))
    }

    fn uri(name: &str) -> String {
        Uri::from_file_path(root().join(name))
            .expect("fixture URI")
            .to_string()
    }

    fn edit([line, character, end_line, end_character]: [u32; 4], text: &str) -> Value {
        json!({
            "range": {
                "start": { "line": line, "character": character },
                "end": { "line": end_line, "character": end_character }
            },
            "newText": text
        })
    }

    fn document(name: &str, edit: Value) -> Value {
        json!({ "textDocument": { "version": null, "uri": uri(name) }, "edits": [edit] })
    }

    fn inputs(files: &[(&str, &str)]) -> BTreeMap<PathBuf, Input> {
        files
            .iter()
            .map(|(name, text)| {
                (
                    root().join(name),
                    Input {
                        text: text.to_string(),
                        version: Some(3),
                    },
                )
            })
            .collect()
    }

    #[test]
    fn jdt_extract_interface_requires_an_absent_target_even_with_ignore_if_exists() -> Result<()> {
        let name = "library/MessageSource.java";
        let interface = "package com.example.multimodule.service;\n\npublic interface MessageSource {\n\n    String message();\n\n}";
        let action = json!({
            "changes": {},
            "documentChanges": [
                { "uri": uri(name), "options": { "overwrite": false, "ignoreIfExists": true }, "kind": "create" },
                document(name, edit([0,0,0,0], interface))
            ]
        });
        let changes = Plan::parse(root(), action.clone())?.build(&BTreeMap::new())?;
        assert_eq!(
            changes,
            [Change {
                old_path: None,
                new_path: Some(root().join(name)),
                before: String::new(),
                after: interface.to_owned(),
                edit_count: 2,
                annotations: Vec::new(),
            }]
        );
        assert!(
            Plan::parse(root(), action)?
                .build(&inputs(&[(name, "")]))
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn jdt_move_replays_interleaved_documents_and_returns_one_reversible_change_per_file()
    -> Result<()> {
        let source = "library/service/MyService.java";
        let target = "library/MyService.java";
        let test = "library/service/MyServiceTest.java";
        let before = "package com.example.multimodule.service;\r\n\r\nimport java.util.List;\r\nimport org.springframework.stereotype.Service;\r\n";
        let action = json!({
            "changes": {},
            "documentChanges": [
                document(source, edit([3,46,3,46], "\n\nimport com.example.multimodule.service.ServiceProperties;")),
                document(test, edit([0,0,0,0], "import com.example.multimodule.MyService;\n")),
                document(source, edit([0,8,0,39], "com.example.multimodule")),
                { "oldUri": uri(source), "newUri": uri(target), "kind": "rename" }
            ]
        });
        let plan = Plan::parse(root(), action.clone())?;
        assert_eq!(plan.paths().count(), 3);
        let changes = plan.build(&inputs(&[
            (source, before),
            (test, "class MyServiceTest {}"),
        ]))?;
        let [moved, edited] = changes.as_slice() else {
            anyhow::bail!("Expected two changes")
        };
        assert_eq!(moved.old_path, Some(root().join(source)));
        assert_eq!(moved.new_path, Some(root().join(target)));
        assert_eq!(moved.edit_count, 3);
        assert_eq!(moved.before, before);
        assert_eq!(
            moved.after,
            "package com.example.multimodule;\r\n\r\nimport java.util.List;\r\nimport org.springframework.stereotype.Service;\r\n\r\nimport com.example.multimodule.service.ServiceProperties;\r\n"
        );
        assert_eq!(
            edited.after,
            "import com.example.multimodule.MyService;\nclass MyServiceTest {}"
        );
        let conflict = inputs(&[(source, before), (test, ""), (target, "")]);
        assert!(Plan::parse(root(), action)?.build(&conflict).is_err());
        Ok(())
    }

    #[test]
    fn renamed_document_preserves_version_and_annotation_across_ordered_edits() -> Result<()> {
        let action = json!({
            "changeAnnotations": {
                "id": { "label": "Rename", "description": "Update callers", "needsConfirmation": true }
            },
            "documentChanges": [
                { "kind": "rename", "oldUri": uri("A.java"), "newUri": uri("B.java"), "annotationId": "id" },
                document("B.java", edit([0,0,0,1], "longer")),
                { "textDocument": { "uri": uri("B.java"), "version": 3 }, "edits": [
                    { "range": edit([0,5,0,6], "")["range"], "newText": "st", "annotationId": "id" }
                ] }
            ]
        });
        let mut files = inputs(&[("A.java", "A")]);
        let changes = Plan::parse(root(), action.clone())?.build(&files)?;
        let change = changes.first().expect("one rename");
        assert_eq!(change.after, "longest");
        assert_eq!(change.annotations, ["Rename — Update callers"]);
        for version in [None, Some(2)] {
            files
                .get_mut(&root().join("A.java"))
                .expect("source")
                .version = version;
            assert!(Plan::parse(root(), action.clone())?.build(&files).is_err());
        }
        Ok(())
    }

    #[test]
    fn exact_utf16_preserves_crlf_and_ordered_inserts_before_replacement() -> Result<()> {
        let files = inputs(&[("A.java", "😀中\r\n中\r\n")]);
        let action = json!({"changes": {uri("A.java"): [
            edit([1,0,1,1], "尾\n行"),
            edit([0,2,0,2], "1"),
            edit([0,2,0,2], "2"),
            edit([0,2,0,3], "3")
        ]}});
        let changes = Plan::parse(root(), action)?.build(&files)?;
        assert_eq!(
            changes.first().expect("one edit").after,
            "😀123\r\n尾\r\n行\r\n"
        );
        for range in [
            [0, 1, 0, 2],
            [0, 3, 0, 4],
            [1, 2, 1, 2],
            [2, 1, 2, 1],
            [3, 0, 3, 0],
        ] {
            let action = json!({"changes": {uri("A.java"): [edit(range, "x")]}});
            assert!(
                Plan::parse(root(), action)?.build(&files).is_err(),
                "{range:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn explicit_single_file_deletion_distinguishes_empty_from_missing() -> Result<()> {
        let action = json!({"documentChanges": [{"kind":"delete", "uri":uri("A.java")}]});
        assert!(
            Plan::parse(root(), action.clone())?
                .build(&BTreeMap::new())
                .is_err()
        );
        let changes = Plan::parse(root(), action)?.build(&inputs(&[("A.java", "")]))?;
        let deletion = changes.first().expect("one delete");
        assert_eq!(deletion.old_path, Some(root().join("A.java")));
        assert_eq!(deletion.new_path, None);
        assert!(deletion.before.is_empty() && deletion.after.is_empty());
        Ok(())
    }

    #[test]
    fn rejects_conflicts_unsafe_resources_unknown_fields_and_snippets() {
        let java = uri("A.java");
        let rename = json!({"kind":"rename","oldUri":java,"newUri":uri("B.java")});
        let replace = edit([0, 0, 0, 2], "X");
        let mut snippet = replace.clone();
        snippet["snippet"] = json!({"kind":"snippet","value":"$0"});
        let mut annotated = replace.clone();
        annotated["annotationId"] = json!("missing");
        let mut malformed = replace.clone();
        malformed["range"]["start"]["offset"] = json!(0);
        for action in [
            json!({}),
            json!({"changes":{&java:[replace]},"command":{}}),
            json!({"changes":{&java:[replace]},"documentChanges":[rename]}),
            json!({"changes":{&java:[snippet]}}),
            json!({"changes":{&java:[annotated]}}),
            json!({"changes":{&java:[malformed]}}),
            json!({"changes":{&java:[replace,edit([0,1,0,3],"Y")]}}),
            json!({"changes":{&java:[replace,edit([0,0,0,0],"Y")]}}),
            json!({"changes":{&java:[edit([1,0,0,0],"Y")]}}),
            json!({"documentChanges":[rename,document("A.java",replace)]}),
            json!({"documentChanges":[rename,rename]}),
            json!({"documentChanges":[{"kind":"create","uri":java,"options":{"overwrite":true}}]}),
            json!({"documentChanges":[{"kind":"delete","uri":java,"options":{"recursive":true}}]}),
            json!({"documentChanges":[{"kind":"delete","uri":uri("A.xml")}]}),
            json!({"documentChanges":[{"kind":"create","uri":uri("A.yaml")}]}),
            json!({"documentChanges":[{"kind":"rename","oldUri":java,"newUri":uri("A.properties")}]}),
            json!({"documentChanges":[{"kind":"delete","uri":java,"unknown":1}]}),
            json!({"documentChanges":[{"kind":"copy","uri":java}]}),
        ] {
            assert!(Plan::parse(root(), action.clone()).is_err(), "{action}");
        }
    }

    #[test]
    fn rejects_aliases_and_unsafe_wire_uris_before_url_normalization() -> Result<()> {
        let source = uri("A.java");
        let short = source.replacen("file:///", "file:/", 1);
        let edit = edit([0, 0, 0, 0], "x");
        let alias = json!({"changes": {&source:[edit],&short:[edit]}});
        assert!(Plan::parse(root(), alias).is_err());
        let base = source.strip_suffix("A.java").expect("file name");
        for suffix in [
            "../fixture/A.java",
            "%2e%2e/fixture/A.java",
            "A%2fB.java",
            "A%5cB.java",
            "%41.java",
            "/A.java",
            ".git/A.java",
            "%2Ehidden/A.java",
            "A.java#fragment",
            "A.java?query",
            "A%00.java",
            "A.java/",
            "A.java ",
            "NUL.java",
            "com1/A.java",
            "A:stream.java",
            "A.class",
            "build.gradle",
        ] {
            let raw = format!("{base}{suffix}");
            assert!(
                Plan::parse(root(), json!({"changes":{&raw:[edit]}})).is_err(),
                "{raw}"
            );
        }
        for raw in [
            source.replace("fixture", "fixture2"),
            source.replace("file:///", "file://localhost/"),
            source.replace("file:///", "file:////"),
            source.replace("file:///", "jdt:///"),
        ] {
            assert!(
                Plan::parse(root(), json!({"changes":{&raw:[edit]}})).is_err(),
                "{raw}"
            );
        }
        for name in [
            "demo 类.java",
            "pom.xml",
            "app.yaml",
            "app.yml",
            "app.properties",
        ] {
            let action = json!({"changes": {uri(name):[edit]}});
            let changes = Plan::parse(root(), action)?.build(&inputs(&[(name, "")]))?;
            assert_eq!(changes.first().expect("one edit").after, "x");
        }
        Ok(())
    }

    #[test]
    fn limits_distinct_paths_and_total_edits_and_rejects_missing_sources() -> Result<()> {
        let action = json!({"changes": {uri("A.java"):[edit([0,0,0,0],"X")]}});
        assert!(
            Plan::parse(root(), action)?
                .build(&BTreeMap::new())
                .is_err()
        );
        let documents: Vec<_> = (0..=MAX_PATHS)
            .map(|index| document(&format!("A{index}.java"), edit([0, 0, 0, 0], "X")))
            .collect();
        assert!(Plan::parse(root(), json!({"documentChanges":documents})).is_err());
        let too_many = vec![edit([0, 0, 0, 0], "X"); MAX_EDITS + 1];
        assert!(Plan::parse(root(), json!({"changes": {uri("A.java"):too_many}})).is_err());
        Ok(())
    }
}
