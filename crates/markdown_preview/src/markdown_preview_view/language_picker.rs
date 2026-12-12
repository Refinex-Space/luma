use super::*;
use gpui::{KeystrokeEvent, MouseButton, TextStyleRefinement, anchored, deferred};
use markdown::ParsedMarkdown;

pub(super) struct LanguagePicker {
    input: Entity<Editor>,
    original: String,
    target: Range<editor::Anchor>,
    offset: usize,
    languages: Vec<String>,
    matches: Vec<String>,
    selected: usize,
    scroll: ScrollHandle,
    _subscriptions: [Subscription; 3],
}

fn language_choices(editor: &Editor, cx: &App) -> Vec<String> {
    // Fences can name languages without a locally installed grammar.
    let mut choices: Vec<_> = [
        "rust",
        "javascript",
        "typescript",
        "python",
        "java",
        "go",
        "c",
        "cpp",
        "csharp",
        "css",
        "html",
        "json",
        "jsx",
        "kotlin",
        "lua",
        "markdown",
        "mermaid",
        "php",
        "ruby",
        "shell",
        "sql",
        "swift",
        "toml",
        "tsx",
        "xml",
        "yaml",
        "bash",
        "diff",
        "math",
        "latex",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    if let Some(project) = editor.project() {
        let registry = project.read(cx).languages();
        choices.extend(registry.language_names().into_iter().filter_map(|name| {
            let language = registry.available_language_for_name(name.as_ref())?;
            if language.hidden() {
                return None;
            }
            let name = name.0.to_lowercase();
            (!name.contains(char::is_whitespace)).then_some(name)
        }));
    }
    choices.sort_unstable();
    choices.dedup();
    choices
}

fn clean_language(value: &str) -> String {
    value
        .trim()
        .chars()
        .take_while(|ch| !ch.is_whitespace() && !matches!(ch, '`' | '~'))
        .collect()
}

fn matches_for(query: &str, languages: &[String]) -> Vec<String> {
    let custom = query;
    let query = query.to_lowercase();
    let alias = match query.as_str() {
        "js" => "javascript",
        "ts" => "typescript",
        "py" => "python",
        "rs" => "rust",
        "md" => "markdown",
        "sh" => "shell",
        "c++" => "cpp",
        "c#" => "csharp",
        "yml" => "yaml",
        _ => "",
    };
    let mut matches: Vec<_> = languages
        .iter()
        .filter(|name| name.to_lowercase().contains(&query) || name.as_str() == alias)
        .cloned()
        .collect();
    matches.sort_by_key(|name| (name != &query, name != alias, !name.starts_with(&query)));
    if query.is_empty() {
        matches.insert(0, String::new());
    } else if !matches.iter().any(|name| name.eq_ignore_ascii_case(custom)) {
        matches.push(custom.to_owned());
    }
    matches
}

impl MarkdownPreviewView {
    pub(super) fn open_language_picker(
        &mut self,
        range: Range<usize>,
        parsed: &ParsedMarkdown,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(state) = &self.active_editor else {
            return;
        };
        let editor = state.editor.read(cx);
        if !self.writing.enabled
            || editor.read_only(cx)
            || editor.text(cx) != parsed.source.as_ref()
        {
            return;
        }
        let Some(original) = parsed.source.get(range.clone()).map(str::to_owned) else {
            return;
        };
        let snapshot = editor.buffer().read(cx).snapshot(cx);
        let target = snapshot.anchor_before(MultiBufferOffset(range.start))
            ..snapshot.anchor_after(MultiBufferOffset(range.end));
        let mut languages = language_choices(editor, cx);
        if !original.is_empty() {
            if let Some(current) = languages
                .iter_mut()
                .find(|name| name.eq_ignore_ascii_case(&original))
            {
                current.clone_from(&original);
            } else {
                languages.insert(0, original.clone());
            }
        }
        let matches = matches_for("", &languages);
        let selected = matches
            .iter()
            .position(|name| name.eq_ignore_ascii_case(&original))
            .unwrap_or_default();
        let input = cx.new(|cx| {
            let mut input = Editor::single_line(window, cx);
            input.set_text_style_refinement(TextStyleRefinement {
                font_size: Some(ui::TextSize::Small.rems(cx).into()),
                line_height: Some(gpui::relative(1.25)),
                ..Default::default()
            });
            input.set_use_autoclose(false);
            input.set_placeholder_text(ui::t("Plain text"), window, cx);
            input.set_text(original.clone(), window, cx);
            input.select_all(&editor::actions::SelectAll, window, cx);
            input
        });
        let focus = input.focus_handle(cx);
        let change = cx.subscribe(&input, |view, input, event: &EditorEvent, cx| {
            if matches!(event, EditorEvent::BufferEdited)
                && let Some(picker) = &mut view.writing.language_picker
                && picker.input == input
            {
                picker.matches =
                    matches_for(&clean_language(&input.read(cx).text(cx)), &picker.languages);
                picker.selected = 0;
                picker.scroll.scroll_to_item(0);
                cx.notify();
            }
        });
        let blur = cx.on_blur(&focus, window, |view, window, cx| {
            view.flush_language_picker(window, cx)
        });
        let listener = cx.listener(Self::language_key);
        let keys = cx.intercept_keystrokes(listener);
        let scroll = ScrollHandle::new();
        scroll.scroll_to_item(selected);
        self.writing.language_picker = Some(LanguagePicker {
            input,
            target,
            original,
            offset: range.start,
            languages,
            matches,
            selected,
            scroll,
            _subscriptions: [change, blur, keys],
        });
        window.focus(&focus, cx);
        cx.notify();
    }

    fn language_key(
        &mut self,
        event: &KeystrokeEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(picker) = self.writing.language_picker.as_mut() else {
            return;
        };
        if !picker.input.focus_handle(cx).is_focused(window) {
            return;
        }
        let key = event.keystroke.key.as_str();
        match key {
            "escape" => {
                self.writing.language_picker = None;
                window.focus(&self.focus_handle, cx);
            }
            "up" | "down" => {
                let count = picker.matches.len();
                picker.selected = if key == "up" {
                    (picker.selected + count - 1) % count
                } else {
                    (picker.selected + 1) % count
                };
                picker.scroll.scroll_to_item(picker.selected);
            }
            "enter" | "tab" => {
                if let Some(name) = picker.matches.get(picker.selected).cloned() {
                    self.commit_language(name, window, cx);
                    window.focus(&self.focus_handle, cx);
                }
            }
            _ => return,
        }
        cx.notify();
        cx.stop_propagation();
    }

    pub(super) fn flush_language_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(picker) = &self.writing.language_picker {
            let name = clean_language(&picker.input.read(cx).text(cx));
            self.commit_language(name, window, cx);
        }
    }

    fn commit_language(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(picker) = self.writing.language_picker.take() else {
            return;
        };
        cx.notify();
        if name == picker.original || !self.writing.enabled {
            return;
        }
        let Some(state) = &self.active_editor else {
            return;
        };
        state.editor.update(cx, |editor, cx| {
            if editor.read_only(cx) {
                return;
            }
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            if !snapshot.can_resolve(&picker.target.start)
                || !snapshot.can_resolve(&picker.target.end)
                || snapshot
                    .text_for_range(picker.target.clone())
                    .collect::<String>()
                    != picker.original
            {
                return;
            }
            editor.finalize_last_transaction(cx);
            editor.transact(window, cx, |editor, _, cx| {
                editor.edit([(picker.target, name)], cx)
            });
            editor.finalize_last_transaction(cx);
        });
        self.writing.owns_edits = true;
        self.update_markdown_from_active_editor(false, false, window, cx);
    }

    pub(super) fn render_language_picker(
        &self,
        window: &mut Window,
        cx: &Context<Self>,
    ) -> Option<(Range<usize>, AnyElement)> {
        let picker = self.writing.language_picker.as_ref()?;
        let input_height = ui::TextSize::Small.rems(cx).to_pixels(window.rem_size()) * 1.25;
        let mut list = v_flex()
            .id("code-language-menu")
            .debug_selector(|| "markdown-language-suggestions".into())
            .elevation_2(cx)
            .occlude()
            .p_1()
            .w(px(188.))
            .max_h(px(202.))
            .overflow_y_scroll()
            .track_scroll(&picker.scroll)
            .on_mouse_down(MouseButton::Left, |_, window, cx| {
                window.prevent_default();
                cx.stop_propagation();
            });
        for (index, name) in picker.matches.iter().enumerate() {
            let language = name.clone();
            let display = if name.is_empty() {
                ui::t("Plain text")
            } else {
                name.as_str()
            };
            let icon = if name.eq_ignore_ascii_case(&picker.original) {
                Icon::new(IconName::Check).color(Color::Accent)
            } else {
                theme::GlobalTheme::icon_theme(cx)
                    .file_icons
                    .get(&name.to_lowercase())
                    .map(|definition| Icon::from_path(definition.path.clone()))
                    .unwrap_or_else(|| Icon::new(IconName::FileCode).color(Color::Muted))
            };
            list = list.child(
                h_flex()
                    .id(("code-language-option", index))
                    .debug_selector(|| format!("markdown-language-option-{name}"))
                    .flex_none()
                    .h(px(24.))
                    .px_2()
                    .gap_2()
                    .rounded_sm()
                    .cursor_pointer()
                    .when(index == picker.selected, |row| {
                        row.bg(cx.theme().colors().element_selected)
                    })
                    .hover(|row| row.bg(cx.theme().colors().element_hover))
                    .child(icon.size(IconSize::Small))
                    .child(
                        Label::new(display.to_owned())
                            .size(LabelSize::Small)
                            .truncate(),
                    )
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.commit_language(language.clone(), window, cx);
                        window.focus(&view.focus_handle, cx);
                        cx.stop_propagation();
                    })),
            );
        }
        let field = div()
            .relative()
            .w(px(140.))
            .max_w_full()
            .min_w_0()
            .debug_selector(|| "markdown-language-input".into())
            .rounded_sm()
            .px_1()
            .bg(cx.theme().colors().element_background)
            .child(picker.input.clone())
            .child(
                div().absolute().top_full().left_0().child(
                    deferred(
                        anchored()
                            .position_mode(gpui::AnchoredPositionMode::Local)
                            .attach(
                                gpui::Bounds::new(
                                    point(px(0.), -input_height),
                                    gpui::size(px(140.), input_height),
                                ),
                                gpui::Anchor::BottomLeft,
                            )
                            .offset(point(px(0.), px(4.)))
                            .snap_to_window_with_margin(px(6.))
                            .child(list),
                    )
                    .with_priority(2),
                ),
            );
        Some((
            picker.offset..picker.offset + picker.original.len(),
            field.into_any_element(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aliases_and_custom_names_remain_selectable() {
        let candidates = ["java", "javascript", "json", "python"].map(str::to_owned);
        assert_eq!(matches_for("ja", &candidates), ["java", "javascript", "ja"]);
        assert_eq!(matches_for("js", &candidates), ["javascript", "json", "js"]);
        assert_eq!(matches_for("MyCustomLang", &candidates), ["MyCustomLang"]);
        assert_eq!(clean_language("rust\n```"), "rust");
    }
}
