use super::*;
use gpui::Subscription;
use ui::t;

pub(super) struct Find {
    input: Entity<Editor>,
    matches: Vec<(usize, usize)>,
    current: usize,
    pending: Option<Task<()>>,
    _subscription: Subscription,
}

fn occurrences(page: &Page, text: &str) -> Vec<(usize, usize)> {
    let text = text.to_lowercase();
    let mut matches = Vec::new();
    if text.is_empty() {
        return matches;
    }
    for (row, cells) in page.rows.iter().enumerate() {
        for (column, value) in cells.iter().enumerate() {
            let display = match value.as_deref() {
                None => "NULL",
                Some("") => "\"\"",
                Some(value) => value,
            };
            if display.to_lowercase().contains(&text) {
                matches.push((row, column));
            }
        }
    }
    matches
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
            let subscription = cx.subscribe_in(&input, window, |view, input, event, window, cx| {
                if !matches!(event, editor::EditorEvent::BufferEdited) {
                    return;
                }
                let Some(page) = view.page.clone() else {
                    return;
                };
                let Some(find) = view.finder.as_mut() else {
                    return;
                };
                find.matches.clear();
                find.current = 0;
                find.pending = None;
                let text = input.read(cx).text(cx);
                if !text.is_empty() {
                    find.pending = Some(cx.spawn_in(window, async move |view, cx| {
                        let found = cx
                            .background_spawn(async move { occurrences(&page, &text) })
                            .await;
                        view.update_in(cx, |view, window, cx| {
                            let Some(find) = &mut view.finder else { return };
                            find.matches = found;
                            find.pending = None;
                            view.seek(0, window, cx);
                        })
                        .log_err();
                    }));
                }
                cx.notify();
            });
            self.finder = Some(Find {
                input,
                matches: vec![],
                current: 0,
                pending: None,
                _subscription: subscription,
            });
        }
        if let Some(find) = &self.finder {
            find.input.focus_handle(cx).focus(window, cx);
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
                .capture_key_down(cx.listener(|view, event: &KeyDownEvent, window, cx| {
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
                .child(crate::connection::input(&find.input, cx))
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
