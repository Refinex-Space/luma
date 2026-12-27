use super::*;
use ui::t;

#[derive(Clone)]
struct ResizeValue(gpui::EntityId);

pub(super) struct Value {
    input: Entity<Editor>,
    raw: String,
    title: String,
    formatted: bool,
    pretty: Option<String>,
    _format: Option<Task<()>>,
}

// Parsing numbers through f64 or maps would change monetary values and
// discard repeated keys. Validate the JSON but only replace whitespace.
fn indent_json(text: &str) -> Option<String> {
    let _: &serde_json::value::RawValue = serde_json::from_str(text).ok()?;
    let mut pretty = String::with_capacity(text.len());
    let mut depth = 0usize;
    let mut quoted = false;
    let mut escaped = false;
    let mut previous = None;
    let indent = |out: &mut String, depth: usize| {
        out.push('\n');
        out.extend(std::iter::repeat_n(' ', depth * 2));
    };
    for ch in text.chars() {
        if pretty.len() > MAX_CELL * 4 || depth > 64 {
            return None;
        }
        if quoted {
            pretty.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                quoted = false;
            }
            continue;
        }
        if ch.is_ascii_whitespace() {
            continue;
        }
        let close = matches!(ch, ']' | '}');
        if close {
            depth = depth.checked_sub(1)?;
        }
        let open = matches!(previous, Some('[' | '{'));
        if open != close || previous == Some(',') {
            indent(&mut pretty, depth);
        }
        pretty.push(ch);
        match ch {
            '[' | '{' => depth += 1,
            '"' => quoted = true,
            ':' => pretty.push(' '),
            _ => {}
        }
        previous = Some(ch);
    }
    Some(pretty)
}

impl Console {
    pub(super) fn inspect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(Selection::Cell(row, column)), Some(page)) = (self.selection, &self.page) else {
            return;
        };
        let Some(cell) = page.rows.get(row).and_then(|values| values.get(column)) else {
            return;
        };
        let Some(name) = page.columns.get(column) else {
            return;
        };
        let raw = cell.as_deref().unwrap_or("NULL").to_owned();
        let binary = page
            .binary_cells
            .get(row)
            .and_then(|flags| flags.get(column))
            .copied()
            .unwrap_or_default();
        let kind = if cell.is_none() {
            "SQL NULL"
        } else if binary {
            t("Binary")
        } else if raw.is_empty() {
            t("Empty string")
        } else {
            page.table_origin
                .as_ref()
                .and_then(|origin| origin.column_metadata(column))
                .map(|(kind, ..)| kind)
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| t("Value"))
        };
        let mut title = format!("{name} · {kind}");
        if cell.is_some() && !binary {
            title.push_str(&format!(" · {} B", raw.len()));
        }
        if page.truncated {
            title.push_str(&format!(" · {}", t("Truncated")));
        }
        let input = cx.new(|cx| {
            let mut editor = Editor::multi_line(window, cx);
            editor.set_show_edit_predictions(Some(false), window, cx);
            editor.set_minimap_visibility(MinimapVisibility::Disabled, window, cx);
            editor.set_show_gutter(false, cx);
            editor.set_soft_wrap();
            editor.set_text(raw.clone(), window, cx);
            editor.set_read_only(true);
            editor
        });
        let format = if !page.truncated && raw.trim_start().starts_with(['{', '[']) {
            let raw = raw.clone();
            let id = input.entity_id();
            Some(cx.spawn(async move |view, cx| {
                let pretty = cx.background_spawn(async move { indent_json(&raw) }).await;
                view.update(cx, |view, cx| {
                    if let Some(detail) = view
                        .detail
                        .as_mut()
                        .filter(|detail| detail.input.entity_id() == id)
                    {
                        detail.pretty = pretty;
                        cx.notify();
                    }
                })
                .log_err();
            }))
        } else {
            None
        };
        if self.detail.is_none() {
            input.focus_handle(cx).focus(window, cx);
        }
        self.detail = Some(Value {
            input,
            raw,
            title,
            formatted: false,
            pretty: None,
            _format: format,
        });
        self.finder = None;
        cx.notify();
    }

    fn close_value(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.detail = None;
        self.interaction
            .read(cx)
            .focus_handle
            .clone()
            .focus(window, cx);
        cx.notify();
    }

    pub(super) fn result_grid(
        &self,
        page: &Page,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let grid = div()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .h_full()
            .overflow_hidden()
            .child(self.grid(page, window, cx));
        let Some(detail) = &self.detail else {
            return grid.into_any_element();
        };
        let colors = cx.theme().colors();
        h_flex()
            .size_full()
            .min_h_0()
            .overflow_hidden()
            .on_drag_move::<ResizeValue>(cx.listener(
                |this, event: &gpui::DragMoveEvent<ResizeValue>, _, cx| {
                    if event.drag(cx).0 == cx.entity_id() && event.bounds.size.width > px(0.) {
                        this.detail_width = ((event.bounds.right() - event.event.position.x)
                            / event.bounds.size.width)
                            .clamp(0.2, 0.8);
                        this.remember_split(cx);
                        cx.notify();
                    }
                },
            ))
            .child(grid)
            .child(
                div()
                    .id("resize-value")
                    .flex_none()
                    .w(px(5.))
                    .h_full()
                    .border_l_1()
                    .border_color(colors.border)
                    .cursor_col_resize()
                    .hover(|bar| bar.bg(colors.border_focused))
                    .on_drag(ResizeValue(cx.entity_id()), |_, _, _, cx| {
                        cx.new(|_| gpui::Empty)
                    }),
            )
            .child(
                v_flex()
                    .key_context("DatabaseValue")
                    .h_full()
                    .w(relative(self.detail_width))
                    .flex_none()
                    .overflow_hidden()
                    .on_action(cx.listener(|view, _: &menu::Cancel, window, cx| {
                        view.close_value(window, cx)
                    }))
                    .child(
                        h_flex()
                            .w_full()
                            .gap_1()
                            .p_1()
                            .flex_none()
                            .border_b_1()
                            .border_color(colors.border_variant)
                            .child(
                                Label::new(detail.title.clone())
                                    .size(LabelSize::Small)
                                    .truncate()
                                    .flex_1(),
                            )
                            .when(detail.pretty.is_some(), |bar| {
                                bar.child(
                                    tool(
                                        "format-value",
                                        IconName::Json,
                                        t("Toggle formatted JSON"),
                                    )
                                    .toggle_state(detail.formatted)
                                    .on_click(cx.listener(
                                        |this, _, window, cx| {
                                            if let Some(value) = this.detail.as_mut()
                                                && let Some(pretty) = &value.pretty
                                            {
                                                value.formatted = !value.formatted;
                                                let text = if value.formatted {
                                                    pretty
                                                } else {
                                                    &value.raw
                                                };
                                                value.input.update(cx, |input, cx| {
                                                    input.set_text(text.clone(), window, cx)
                                                });
                                                cx.notify();
                                            }
                                        },
                                    )),
                                )
                            })
                            .child(
                                tool("copy-raw-value", IconName::Copy, t("Copy original value"))
                                    .on_click(cx.listener(|view, _, _, cx| view.copy(cx))),
                            )
                            .child(
                                tool("close-value", IconName::Close, t("Close value viewer"))
                                    .on_click(cx.listener(|view, _, window, cx| {
                                        view.close_value(window, cx)
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .p_2()
                            .overflow_hidden()
                            .child(detail.input.clone()),
                    ),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn formatted_value_preserves_duplicate_keys_and_exact_numeric_tokens() {
        let raw = r#"{"x":1234567890123456789012345678.0001,"x":"a,b\"{x}","items":[true,{}]}"#;
        let pretty = indent_json(raw).expect("valid JSON");
        assert_eq!(pretty.matches("\"x\"").count(), 2);
        assert!(pretty.contains("1234567890123456789012345678.0001"));
        assert!(pretty.contains(r#""a,b\"{x}""#));
        assert!(serde_json::from_str::<&serde_json::value::RawValue>(&pretty).is_ok());
        assert!(indent_json("{").is_none());
    }
}
