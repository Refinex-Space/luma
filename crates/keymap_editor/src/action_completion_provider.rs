use std::sync::Arc;

use crate::ActionName;
use editor::{CompletionProvider, Editor};
use fuzzy::StringMatchCandidate;
use gpui::{Context, Entity, Window};
use project::{self, CompletionDisplayOptions};

pub struct ActionCompletionProvider {
    action_names: Arc<[&'static str]>,
    candidates: Arc<[StringMatchCandidate]>,
}

impl ActionCompletionProvider {
    pub fn new(action_names: Vec<&'static str>, chinese: bool) -> Self {
        let candidates = action_names
            .iter()
            .enumerate()
            .map(|(index, name)| {
                StringMatchCandidate::new(index, &ActionName::new(name, chinese).searchable)
            })
            .collect();
        Self {
            action_names: action_names.into(),
            candidates,
        }
    }
}

impl CompletionProvider for ActionCompletionProvider {
    fn completions(
        &self,
        buffer: &Entity<language::Buffer>,
        buffer_position: language::Anchor,
        _trigger: editor::CompletionContext,
        _window: &mut Window,
        cx: &mut Context<Editor>,
    ) -> gpui::Task<anyhow::Result<Vec<project::CompletionResponse>>> {
        let buffer = buffer.read(cx);
        // The field holds one action ID. Replacing only the last word would
        // leave a translated prefix or a second half of a partially edited ID.
        let replace_range = buffer.anchor_before(0)..buffer.anchor_after(buffer.len());
        let query: String = buffer
            .text_snapshot()
            .text_for_range(replace_range.start..buffer_position)
            .collect();
        let normalized_query = command_palette::normalize_action_query(&query);
        let candidates = self.candidates.clone();
        let executor = cx.background_executor().clone();
        let executor_for_fuzzy = executor.clone();
        let action_names = self.action_names.clone();

        executor.spawn(async move {
            let matches = fuzzy::match_strings(
                &candidates,
                &normalized_query,
                true,
                true,
                50,
                &Default::default(),
                executor_for_fuzzy,
            )
            .await;

            let completions: Vec<project::Completion> = matches
                .into_iter()
                .filter_map(|matched| {
                    let action_name = action_names.get(matched.candidate_id)?;
                    Some(project::Completion {
                        replace_range: replace_range.clone(),
                        label: language::CodeLabel::plain(matched.string, None),
                        new_text: action_name.to_string(),
                        documentation: None,
                        source: project::CompletionSource::Custom,
                        icon_path: None,
                        icon_color: None,
                        match_start: None,
                        snippet_deduplication_key: None,
                        insert_text_mode: None,
                        confirm: None,
                        group: None,
                    })
                })
                .collect();

            Ok(vec![project::CompletionResponse {
                completions,
                display_options: CompletionDisplayOptions {
                    dynamic_width: true,
                },
                is_incomplete: false,
            }])
        })
    }

    fn is_completion_trigger(
        &self,
        _buffer: &Entity<language::Buffer>,
        _position: language::Anchor,
        text: &str,
        _trigger_in_words: bool,
        _cx: &mut Context<Editor>,
    ) -> bool {
        text.chars().last().is_some_and(|last_char| {
            last_char.is_alphanumeric() || matches!(last_char, '_' | ':' | '：')
        })
    }
}
