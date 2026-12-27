use super::*;
use gpui::Subscription;
use ui::t;

pub(super) struct Find {
    pub(super) input: Entity<Editor>,
    matches: Vec<(usize, usize)>,
    current: usize,
    pending: Option<Task<()>>,
    case_sensitive: bool,
    regex: bool,
    generation: u64,
    error: Option<&'static str>,
    _subscription: Subscription,
}

#[cfg(test)]
fn occurrences(page: &Page, text: &str) -> Vec<(usize, usize)> {
    find_cells(page, text, false, false).expect("valid literal")
}

fn find_cells(
    page: &Page,
    text: &str,
    case_sensitive: bool,
    regex: bool,
) -> Result<Vec<(usize, usize)>, &'static str> {
    if text.len() > 1024 {
        return Err(t("Find text is too long"));
    }
    let pattern = if regex {
        text.to_owned()
    } else {
        regex::escape(text)
    };
    let mut matches = Vec::new();
    if text.is_empty() {
        return Ok(matches);
    }
    let expression = regex::RegexBuilder::new(&pattern)
        .case_insensitive(!case_sensitive)
        .size_limit(512 * 1024)
        .dfa_size_limit(1024 * 1024)
        .build()
        .map_err(|_| t("Invalid or overly complex regular expression"))?;
    for (row, cells) in page.rows.iter().enumerate() {
        for (column, value) in cells.iter().enumerate() {
            let display = match value.as_deref() {
                None => "NULL",
                Some("") => "\"\"",
                Some(value) => value,
            };
            if expression.is_match(display) {
                matches.push((row, column));
            }
        }
    }
    Ok(matches)
}

impl Console {
    pub(super) fn open_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.page.is_none()
            || self.detail.is_some()
            || self.edit.is_some()
            || self.running.is_some()
        {
            return;
        }
        if self.finder.is_none() {
            let input = cx.new(|cx| {
                let mut input = Editor::single_line(window, cx);
                input.set_show_edit_predictions(Some(false), window, cx);
                input.set_placeholder_text(t("Find in this page"), window, cx);
                input
            });
            let subscription = cx.subscribe_in(&input, window, |view, _, event, window, cx| {
                if !matches!(event, editor::EditorEvent::BufferEdited) {
                    return;
                }
                view.run_find(window, cx);
            });
            self.finder = Some(Find {
                input,
                matches: vec![],
                current: 0,
                pending: None,
                case_sensitive: false,
                regex: false,
                error: None,
                generation: 0,
                _subscription: subscription,
            });
        }
        if let Some(find) = &self.finder {
            find.input.focus_handle(cx).focus(window, cx);
        }
        cx.notify();
    }

    fn run_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(page), Some(find)) = (self.page.clone(), self.finder.as_mut()) else {
            return;
        };
        find.generation = find.generation.wrapping_add(1);
        find.matches.clear();
        find.error = None;
        find.current = 0;
        find.pending = None;
        let generation = find.generation;
        let regex = find.regex;
        let case_sensitive = find.case_sensitive;
        let text = find.input.read(cx).text(cx);
        if !text.is_empty() {
            find.pending = Some(cx.spawn_in(window, async move |view, cx| {
                let original = page.clone();
                let found = cx
                    .background_spawn(
                        async move { find_cells(&page, &text, case_sensitive, regex) },
                    )
                    .await;
                view.update_in(cx, |view, window, cx| {
                    if !view
                        .page
                        .as_ref()
                        .is_some_and(|current| Arc::ptr_eq(current, &original))
                    {
                        return;
                    }
                    let Some(find) = view
                        .finder
                        .as_mut()
                        .filter(|state| state.generation == generation)
                    else {
                        return;
                    };
                    find.pending = None;
                    match found {
                        Ok(matches) => {
                            find.matches = matches;
                            view.seek(0, window, cx);
                        }
                        Err(error) => find.error = Some(error),
                    }
                    cx.notify();
                })
                .log_err();
            }));
        }
        cx.notify();
    }

    fn close_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.finder = None;
        self.interaction
            .read(cx)
            .focus_handle
            .clone()
            .focus(window, cx);
        cx.notify();
    }

    fn seek(&mut self, delta: i32, window: &mut Window, cx: &mut Context<Self>) {
        let Some(find) = &mut self.finder else { return };
        if sql::composing(&find.input, window, cx) {
            return;
        }
        if !find.matches.is_empty() {
            let count = find.matches.len();
            find.current = match delta.cmp(&0) {
                std::cmp::Ordering::Less => (find.current + count - 1) % count,
                std::cmp::Ordering::Greater => (find.current + 1) % count,
                _ => 0,
            };
            if let Some(&(row, column)) = find.matches.get(find.current) {
                self.selection = Some(Selection::Cell(row, column));
                self.reveal_cell(row, column, window, cx);
            }
        }
        cx.notify();
    }

    pub(super) fn find_matches(&self, row: usize, column: usize) -> bool {
        self.finder
            .as_ref()
            .is_some_and(|find| find.matches.binary_search(&(row, column)).is_ok())
    }

    pub(super) fn find_bar(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let find = self.finder.as_ref()?;
        if self.page.is_none() || self.detail.is_some() || self.edit.is_some() {
            return None;
        }
        let count = find.matches.len();
        let index = if count == 0 { 0 } else { find.current + 1 };
        Some(
            h_flex()
                .w_full()
                .gap_1()
                .px_2()
                .py_1()
                .flex_none()
                .bg(cx.theme().colors().panel_background)
                .border_b_1()
                .border_color(cx.theme().colors().border_variant)
                .key_context("DatabasePageFind")
                .on_action(
                    cx.listener(|view, _: &menu::Cancel, window, cx| view.close_find(window, cx)),
                )
                .on_action(
                    cx.listener(|view, _: &menu::SelectNext, window, cx| view.seek(1, window, cx)),
                )
                .on_action(cx.listener(|view, _: &menu::SelectPrevious, window, cx| {
                    view.seek(-1, window, cx)
                }))
                .capture_key_down(cx.listener(|view, event: &KeyDownEvent, window, cx| {
                    if let Some(find) = &view.finder
                        && sql::composing(&find.input, window, cx)
                    {
                        return;
                    }
                    match event.keystroke.key.as_str() {
                        "enter" => view.seek(
                            if event.keystroke.modifiers.shift {
                                -1
                            } else {
                                1
                            },
                            window,
                            cx,
                        ),
                        "escape" => view.close_find(window, cx),
                        _ => return,
                    }
                    cx.stop_propagation();
                }))
                .child(
                    Icon::new(IconName::MagnifyingGlass)
                        .size(IconSize::Small)
                        .color(Color::Muted),
                )
                .child(
                    Label::new(t("Current page"))
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
                .child(crate::connection::input(&find.input, cx))
                .child(
                    tool("find-clear", IconName::Eraser, t("Clear search")).on_click(cx.listener(
                        |view, _, window, cx| {
                            if let Some(find) = &view.finder {
                                find.input
                                    .update(cx, |editor, cx| editor.set_text("", window, cx));
                                find.input.focus_handle(cx).focus(window, cx);
                            }
                        },
                    )),
                )
                .child(
                    tool("find-case", IconName::CaseSensitive, t("Match case"))
                        .toggle_state(find.case_sensitive)
                        .selected_style(ButtonStyle::Filled)
                        .on_click(cx.listener(|view, _, window, cx| {
                            if let Some(find) = &mut view.finder {
                                find.case_sensitive = !find.case_sensitive;
                                find.input.focus_handle(cx).focus(window, cx);
                            }
                            view.run_find(window, cx);
                        })),
                )
                .child(
                    tool("find-regex", IconName::Regex, t("Regular expression"))
                        .toggle_state(find.regex)
                        .selected_style(ButtonStyle::Filled)
                        .on_click(cx.listener(|view, _, window, cx| {
                            if let Some(find) = &mut view.finder {
                                find.regex = !find.regex;
                                find.input.focus_handle(cx).focus(window, cx);
                            }
                            view.run_find(window, cx);
                        })),
                )
                .when_some(find.error, |row, error| {
                    row.child(Label::new(error).size(LabelSize::Small).color(Color::Error))
                })
                .when_else(
                    find.pending.is_some(),
                    |row| row.child(SpinnerLabel::new()),
                    |row| {
                        row.child(
                            Label::new(format!("{index} / {count}"))
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                    },
                )
                .child(
                    tool("prev-match", IconName::ChevronUp, t("Previous match"))
                        .disabled(count == 0)
                        .on_click(cx.listener(|this, _, window, cx| this.seek(-1, window, cx))),
                )
                .child(
                    tool("next-match", IconName::ChevronDown, t("Next match"))
                        .disabled(count == 0)
                        .on_click(cx.listener(|this, _, window, cx| this.seek(1, window, cx))),
                )
                .child(
                    tool("close-find", IconName::Close, t("Close"))
                        .on_click(cx.listener(|this, _, window, cx| this.close_find(window, cx))),
                )
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_expression_and_unicode_search_do_not_mutate_remote_columns() {
        let mut page = Page {
            columns: vec!["duplicate".into(); 104],
            ..Default::default()
        };
        let mut row = vec![None; 104];
        row[96] = Some("北京市 Aa.12".into());
        page.push(row.clone());
        assert!(find_cells(&page, "[", false, true).is_err());
        assert!(
            find_cells(&page, "aa", true, false)
                .expect("literal")
                .is_empty()
        );
        assert_eq!(
            find_cells(&page, r"^北京.*aa\.\d+$", false, true).expect("regex"),
            [(0, 96)]
        );
        assert_eq!(page.rows, [row]);
    }

    #[test]
    fn matches_current_page_and_preserves_original_values() {
        let mut page = Page::new(&["key", "city", "description"]);
        page.push(vec![None, Some("ChengDU".into()), Some("到成都".into())]);
        page.push(vec![
            Some(String::new()),
            Some("Chengdu".into()),
            Some("成都人".into()),
        ]);
        assert_eq!(occurrences(&page, "成都"), [(0, 2), (1, 2)]);
        assert_eq!(occurrences(&page, "CHENGDU"), [(0, 1), (1, 1)]);
        assert_eq!(occurrences(&page, "null"), [(0, 0)]);
        assert_eq!(occurrences(&page, "\"\""), [(1, 0)]);
        assert!(occurrences(&page, "").is_empty());
    }
}

#[cfg(all(test, target_os = "macos"))]
impl Console {
    pub(super) fn visual_page_search(
        view: &Entity<Self>,
        cx: &mut gpui::HeadlessAppContext,
        handle: gpui::AnyWindowHandle,
        output: &std::path::Path,
    ) -> anyhow::Result<()> {
        use crate::search::visual::{capture, press, pump};
        use anyhow::{Context as _, ensure};
        cx.update_window(handle, |_, window, cx| {
            view.update(cx, |view, cx| {
                view.open_find(window, cx);
                let input = view
                    .finder
                    .as_ref()
                    .context("Missing search field")?
                    .input
                    .clone();
                input.update(cx, |editor, cx| editor.set_text("102", window, cx));
                anyhow::Ok(())
            })
        })??;
        pump(cx, |cx| {
            view.read(cx)
                .finder
                .as_ref()
                .is_some_and(|find| find.pending.is_none() && find.matches.len() > 1)
        })?;
        capture(cx, handle, output, "grid-search")?;
        press(cx, handle, "enter")?;
        ensure!(
            view.read_with(&*cx, |view, _| view
                .finder
                .as_ref()
                .is_some_and(|find| find.current == 1)),
            "Next match failed"
        );
        press(cx, handle, "escape")?;
        ensure!(
            view.read_with(&*cx, |view, _| view.finder.is_none()),
            "Search did not close"
        );
        Ok(())
    }
}
