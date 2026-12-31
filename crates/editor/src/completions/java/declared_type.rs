use fuzzy::StringMatch;
use language::{BufferSnapshot, ToOffset};
use lsp::{CompletionItemKind, LanguageServerId};
use project::{Completion, CompletionSource};

/// An imported short name can collide with the constructor's explicit package.
/// Reorder only JDT's two spellings of the same name, retaining the edit that
/// JDT provided for each. Never synthesize an import or a candidate.
pub(super) fn rank(
    matches: &mut [StringMatch],
    completions: &[Completion],
    snapshot: &BufferSnapshot,
    server: LanguageServerId,
) {
    let candidate = |item: &StringMatch| {
        let completion = completions.get(item.candidate_id)?;
        let CompletionSource::Lsp {
            server_id,
            insert_range,
            lsp_completion,
            ..
        } = &completion.source
        else {
            return None;
        };
        (*server_id == server
            && lsp_completion.kind == Some(CompletionItemKind::CLASS)
            && lsp_completion.preselect != Some(true)
            && completion.group.is_none())
        .then_some((completion, insert_range, lsp_completion))
    };
    let Some((first, insert, _)) = matches.iter().find_map(candidate) else {
        return;
    };
    let range = &first.replace_range;
    if !range.start.is_valid(snapshot) || !range.end.is_valid(snapshot) {
        return;
    }
    let start = range.start.to_offset(snapshot);
    let end = range.end.to_offset(snapshot);
    if start >= end {
        return;
    }
    let Some(qualified) = constructor_type(snapshot, start, end) else {
        return;
    };
    let Some((package, name)) = qualified.rsplit_once('.') else {
        return;
    };
    let mut first_slot = None;
    for (slot, item) in matches.iter().enumerate() {
        let Some((completion, insert_range, entry)) = candidate(item) else {
            continue;
        };
        if &completion.replace_range != range
            || completion.match_start != first.match_start
            || insert_range != insert
            || entry.label != name
        {
            continue;
        }
        let first_slot = *first_slot.get_or_insert(slot);
        if entry.detail.as_deref() == Some(&qualified)
            && entry
                .label_details
                .as_ref()
                .and_then(|details| details.description.as_deref())
                == Some(package)
            && completion.new_text == qualified
        {
            matches.swap(first_slot, slot);
            break;
        }
    }
}

fn constructor_type(snapshot: &BufferSnapshot, start: usize, end: usize) -> Option<String> {
    if let Some(mut declaration) = snapshot.syntax_ancestor(start..end) {
        while matches!(declaration.kind(), "type_identifier" | "generic_type") {
            declaration = declaration.parent()?;
        }
        if !matches!(
            declaration.kind(),
            "field_declaration" | "local_variable_declaration"
        ) || declaration.child_by_field_name("type")?.start_byte() != start
        {
            return None;
        }
        let value = declaration
            .child_by_field_name("declarator")?
            .child_by_field_name("value")?;
        if value.kind() != "object_creation_expression" {
            return None;
        }
        let mut ty = value.child_by_field_name("type")?;
        if ty.kind() == "generic_type" {
            ty = ty.named_child(0)?;
        }
        return (ty.kind() == "scoped_type_identifier" && ty.byte_range().len() <= 512)
            .then(|| snapshot.text_for_range(ty.byte_range()).collect());
    }

    // JDT can answer before the grammar loads. Only a direct variable
    // initializer with an explicit constructor is unambiguous in plain text.
    let suffix: String = snapshot.chars_at(end).take(512).collect();
    let (variable, initializer) = suffix.split_once('=')?;
    if !variable.starts_with(char::is_whitespace) || !identifier(variable.trim()) {
        return None;
    }
    let initialized = initializer.trim_start().strip_prefix("new")?;
    if !initialized.starts_with(char::is_whitespace) {
        return None;
    }
    let (ty, _) = initialized.trim_start().split_once(['(', '<'])?;
    let ty = ty.trim_end();
    ty.split('.').all(identifier).then(|| ty.to_owned())
}

fn identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|ch| ch == '_' || ch == '$' || ch.is_alphabetic())
        && chars.all(|ch| ch == '_' || ch == '$' || ch.is_alphanumeric())
}
