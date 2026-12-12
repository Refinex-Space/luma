use super::*;

pub(super) fn adjacent_task(
    parsed: &ParsedMarkdown,
    root: Range<usize>,
    current: usize,
    forward: bool,
) -> Option<usize> {
    let mut markers = parsed.events.iter().filter_map(|(span, event)| {
        (matches!(event, MarkdownEvent::TaskListMarker(_)) && root.contains(&span.start))
            .then_some(span.start)
    });
    let candidate = if forward {
        markers.find(|marker| *marker > current)
    } else {
        markers.rev().filter(|marker| *marker < current).nth(1)
    }?;
    let body = parsed.task_body_for_source_index(candidate)?;
    Some(if forward { body.start } else { body.end })
}

impl MarkdownPreviewView {
    pub(super) fn split_task(
        &mut self,
        _: &editor::actions::Newline,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(writer) = self.writing.editor.clone() else {
            return;
        };
        if writer.read(cx).read_only(cx)
            || self
                .active_editor
                .as_ref()
                .is_none_or(|source| source.editor.read(cx).read_only(cx))
        {
            return;
        }

        let snapshot = writer.read(cx).buffer().read(cx).snapshot(cx);
        let Some((buffer, start)) = snapshot.point_to_buffer_offset(MultiBufferOffset(0)) else {
            return;
        };
        let line = buffer.offset_to_point(start.0).row;
        let prefix = buffer
            .text_for_range(language::Point::new(line, 0)..buffer.offset_to_point(start.0))
            .collect::<String>();
        let Some((marker, state)) = prefix.rsplit_once('[') else {
            cx.propagate();
            return;
        };
        if !matches!(state.trim_end(), " ]" | "x]" | "X]") {
            cx.propagate();
            return;
        }
        let container = marker.trim_start_matches([' ', '\t', '>']);
        let bullet = container.trim_end();
        let numbered = bullet
            .strip_suffix(['.', ')'])
            .and_then(|number| number.parse::<u32>().ok());
        if !matches!(bullet, "-" | "*" | "+") && numbered.is_none() {
            cx.propagate();
            return;
        };
        if writer.update(cx, |editor, cx| {
            editor
                .key_context(window, cx)
                .contains("markdown_slash_menu")
        }) || !writer
            .read(cx)
            .buffer()
            .read(cx)
            .language_settings(cx)
            .extend_list_on_newline
        {
            cx.propagate();
            return;
        }
        if snapshot.is_empty() {
            let Some(source) = self
                .active_editor
                .as_ref()
                .map(|source| source.editor.clone())
            else {
                return;
            };
            let preserved = marker.rfind('>').map_or(0, |offset| offset + 1);
            let line_start = MultiBufferOffset(start.0.saturating_sub(prefix.len() - preserved));
            source.update(cx, |editor, cx| {
                editor.finalize_last_transaction(cx);
                editor.transact(window, cx, |editor, _, cx| {
                    editor.edit([(line_start..MultiBufferOffset(start.0), "")], cx)
                });
                editor.finalize_last_transaction(cx);
            });
            self.writing.content = Content::Block;
        } else {
            let marker = if let Some(number) = numbered.and_then(|number| number.checked_add(1)) {
                let indent = &marker[..marker.len() - container.len()];
                format!(
                    "{indent}{number}{}",
                    container.trim_start_matches(|ch: char| ch.is_ascii_digit())
                )
            } else {
                marker.to_owned()
            };
            let continuation = format!("\n{marker}[ ] ");
            writer.update(cx, |writer, cx| {
                writer.finalize_last_transaction(cx);
                writer.insert(&continuation, window, cx);
                writer.finalize_last_transaction(cx);
            });
        }
        self.update_markdown_from_active_editor(false, false, window, cx);
        cx.stop_propagation();
    }
}
