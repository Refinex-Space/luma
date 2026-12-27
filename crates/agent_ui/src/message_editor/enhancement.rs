use super::MessageEditor;
use editor::{
    Anchor, AnchorRangeExt as _, Bias, HighlightKey, MultiBufferOffset, display_map::CreaseId,
};
use gpui::{App, Context, EntityId, Window};
use std::{fmt::Write as _, ops::Range, sync::Arc};
use text::LineEnding;

const MARKER_PREFIX: &str = "[[LUMA_";

#[derive(Clone, PartialEq)]
pub(crate) struct EnhancementDraft {
    editor: EntityId,
    buffer: EntityId,
    version: clock::Global,
    text: Arc<str>,
    sections: Vec<DraftSection>,
}

#[derive(Clone, PartialEq)]
struct DraftSection {
    preceding_mention: Option<(CreaseId, Anchor)>,
    start: MultiBufferOffset,
    text: Range<usize>,
}

impl EnhancementDraft {
    pub(crate) fn text(&self) -> &str {
        &self.text
    }

    pub(crate) fn matches(&self, editor: &MessageEditor, cx: &App) -> bool {
        editor.enhancement_draft(cx).as_ref() == Some(self)
    }

    fn edits<'a>(
        &'a self,
        replacement: &'a str,
    ) -> Option<Vec<(Range<MultiBufferOffset>, &'a str)>> {
        let mut parts = replacement.split(MARKER_PREFIX);
        let mut edits = Vec::new();
        let mut has_text = false;
        for (index, section) in self.sections.iter().enumerate() {
            let mut old = self.text.get(section.text.clone())?;
            let mut new = parts.next()?;
            if index > 0 {
                new = new.strip_prefix(&format!("{}]]", index - 1))?;
            }
            has_text |= !new.trim().is_empty();
            if old == new {
                continue;
            }
            let mut start = section.start;
            // Selection and terminal creases end at a right-biased anchor. Replacing
            // its separator would fold the new prose into the attachment on send.
            if let Some((_, end)) = section.preceding_mention
                && end.bias() == Bias::Right
            {
                let separator = old.chars().next()?;
                old = old.strip_prefix(separator)?;
                new = new.strip_prefix(separator)?;
                start += separator.len_utf8();
            }
            edits.extend(
                language::char_diff(old, new)
                    .into_iter()
                    .map(|(range, text)| (start + range.start..start + range.end, text)),
            );
        }
        (parts.next().is_none() && has_text && !edits.is_empty()).then_some(edits)
    }
}

impl MessageEditor {
    pub(crate) fn enhancement_draft(&self, cx: &App) -> Option<EnhancementDraft> {
        let editor = self.editor.read(cx);
        if self.pending_paste().is_some()
            || editor.read_only(cx)
            || editor
                .text_highlights(HighlightKey::InputComposition, cx)
                .is_some()
        {
            return None;
        }

        let buffer = editor.buffer().read(cx).as_singleton()?;
        let snapshot = editor.buffer().read(cx).snapshot(cx);
        let creases = editor.display_map.read(cx).crease_snapshot();
        let mentions = self.mention_set.read(cx);
        let mut text = String::new();
        let mut sections = Vec::new();
        let mut start = MultiBufferOffset(0);
        let mut preceding_mention = None;
        let mut has_text = false;
        let mut append_section = |start, end, preceding_mention: Option<_>| {
            if preceding_mention.is_some() {
                let index = sections.len().checked_sub(1)?;
                write!(text, "{MARKER_PREFIX}{index}]]").ok()?;
            }
            let offset = text.len();
            text.extend(snapshot.text_for_range(start..end));
            let plain = text.get(offset..)?;
            if plain.contains(MARKER_PREFIX) {
                return None;
            }
            has_text |= !plain.trim().is_empty();
            sections.push(DraftSection {
                preceding_mention,
                start,
                text: offset..text.len(),
            });
            Some(())
        };
        for (id, crease) in creases.creases() {
            let anchors = crease.range();
            let valid_start = anchors.start.is_valid(&snapshot);
            let registered = mentions.mention_uri_for_crease(&id).is_some();
            // The crease map can still contain deleted mentions after remove_invalid.
            if !valid_start && !registered {
                continue;
            }
            if !valid_start
                || !registered
                || !anchors.end.is_valid(&snapshot)
                || anchors.start.bias() != Bias::Right
            {
                return None;
            }
            let range = anchors.to_offset(&snapshot);
            if range.is_empty() || range.start < start {
                return None;
            }
            append_section(start, range.start, preceding_mention)?;
            start = range.end;
            preceding_mention = Some((id, anchors.end));
        }
        append_section(start, snapshot.len(), preceding_mention)?;
        has_text.then(|| EnhancementDraft {
            editor: self.editor.entity_id(),
            buffer: buffer.entity_id(),
            version: buffer.read(cx).version(),
            text: text.into(),
            sections,
        })
    }

    pub(crate) fn apply_enhancement(
        &mut self,
        draft: &EnhancementDraft,
        replacement: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !draft.matches(self, cx) {
            return false;
        }
        let mut replacement = replacement.to_owned();
        LineEnding::normalize(&mut replacement);
        let Some(edits) = draft.edits(&replacement) else {
            return false;
        };
        self.editor.update(cx, |editor, cx| {
            editor.finalize_last_transaction(cx);
            let transaction = editor.transact(window, cx, |editor, _, cx| editor.edit(edits, cx));
            editor.finalize_last_transaction(cx);
            transaction.is_some()
        })
    }
}
