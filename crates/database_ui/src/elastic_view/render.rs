use super::*;
use gpui::uniform_list;
use std::ops::Range;
use ui::{ColumnWidthConfig, ContextMenu, PopoverMenu, SpinnerLabel, Table, Tooltip};

fn action(id: &'static str, icon: IconName, label: &'static str) -> IconButton {
    IconButton::new(id, icon)
        .shape(ui::IconButtonShape::Square)
        .icon_size(IconSize::Small)
        .aria_label(label)
        .tooltip(Tooltip::text(label))
}

fn operator_label(operator: Operator) -> &'static str {
    match operator {
        Operator::Equal => "=",
        Operator::Match => t("Match"),
        Operator::Phrase => t("Match phrase"),
        Operator::Greater => ">",
        Operator::AtLeast => "≥",
        Operator::Less => "<",
        Operator::AtMost => "≤",
        Operator::Exists => t("Exists"),
        Operator::Missing => t("Missing"),
    }
}

fn selector<T: Clone + 'static>(
    id: &'static str,
    label: String,
    choices: Vec<(String, T)>,
    disabled: bool,
    cx: &Context<Documents>,
    select: fn(&mut Documents, T, &mut Window, &mut Context<Documents>),
) -> impl IntoElement {
    let view = cx.weak_entity();
    PopoverMenu::new(id)
        .trigger_with_tooltip(
            Button::new(id, label.clone())
                .truncate(true)
                .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall))
                .disabled(disabled || choices.is_empty()),
            Tooltip::text(label),
        )
        .menu(move |window, cx| {
            Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                for (label, value) in &choices {
                    let value = value.clone();
                    let view = view.clone();
                    menu = menu.entry(label.clone(), None, move |window, cx| {
                        view.update(cx, |this, cx| select(this, value.clone(), window, cx))
                            .log_err();
                    });
                }
                menu
            }))
        })
}

impl Documents {
    fn toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.task.is_some();
        let source = self.session.source();
        h_flex()
            .w_full()
            .flex_none()
            .gap_1()
            .px_2()
            .py_1()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                action("fields", IconName::ListTree, t("Fields"))
                    .toggle_state(self.show_fields)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.show_fields = !this.show_fields;
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .id("index-target")
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .child(
                        Label::new(format!("{}  /  {}", source.name, self.index))
                            .single_line()
                            .truncate(),
                    )
                    .tooltip(Tooltip::text(crate::connection_target(source))),
            )
            .when(busy, |row| {
                row.child(SpinnerLabel::new()).child(
                    action("cancel", IconName::Close, t("Stop")).on_click(cx.listener(
                        |this, _, _, cx| {
                            this.task = None;
                            this.error = Some(t("Stopped").to_owned());
                            cx.notify();
                        },
                    )),
                )
            })
            .child(
                action("refresh", IconName::RotateCw, t("Refresh"))
                    .disabled(busy)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.fetch(this.search.clone(), true, window, cx);
                    })),
            )
            .child(
                Button::new("elastic-dsl", t("Open DSL in console"))
                    .start_icon(Icon::new(IconName::Code).size(IconSize::Small))
                    .on_click(cx.listener(|this, _, window, cx| this.open_console(window, cx))),
            )
    }

    fn filters(&self, field: &Field, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.task.is_some();
        let fields = self
            .fields
            .iter()
            .filter(|field| !field.operators().is_empty())
            .map(|field| (field.name.clone(), field.clone()))
            .collect();
        let operators = field
            .operators()
            .into_iter()
            .map(|operator| (operator_label(operator).to_owned(), operator))
            .collect();
        h_flex()
            .w_full()
            .flex_none()
            .gap_1()
            .px_2()
            .py_1p5()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                Icon::new(IconName::FilterFunnel)
                    .size(IconSize::Small)
                    .color(Color::Muted),
            )
            .child(
                div()
                    .min_w_0()
                    .max_w(rems(11.))
                    .overflow_hidden()
                    .child(selector(
                        "filter-field",
                        field.name.clone(),
                        fields,
                        busy,
                        cx,
                        |this, field, window, cx| {
                            if let Some(operator) = field.operators().first() {
                                this.choose(field, *operator, window, cx);
                            }
                        },
                    )),
            )
            .child(selector(
                "filter-operator",
                operator_label(self.operator).to_owned(),
                operators,
                busy,
                cx,
                |this, operator, window, cx| {
                    if let Some(field) = this.field.clone() {
                        this.choose(field, operator, window, cx);
                    }
                },
            ))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .when(self.operator.needs_value(), |input| {
                        input
                            .px_2()
                            .py_1()
                            .border_1()
                            .border_color(cx.theme().colors().border)
                            .rounded_md()
                            .child(self.input.clone())
                    }),
            )
            .child(
                Button::new("apply-filter", t("Add filter"))
                    .style(ButtonStyle::Outlined)
                    .start_icon(Icon::new(IconName::Plus).size(IconSize::Small))
                    .disabled(busy)
                    .on_click(cx.listener(|this, _, window, cx| this.add_filter(window, cx))),
            )
    }

    fn criteria(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.task.is_some();
        let mut chips = h_flex()
            .id("criteria")
            .flex_1()
            .min_w_0()
            .gap_1()
            .overflow_x_scroll();
        if let Some((field, descending)) = &self.search.sort {
            let icon = if *descending {
                IconName::ArrowDown
            } else {
                IconName::ArrowUp
            };
            chips = chips.child(
                Button::new("clear-sort", field.name.clone())
                    .label_size(LabelSize::Small)
                    .start_icon(Icon::new(icon).size(IconSize::XSmall))
                    .end_icon(Icon::new(IconName::Close).size(IconSize::XSmall))
                    .style(ButtonStyle::Filled)
                    .disabled(busy)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.fetch(
                            Search {
                                sort: None,
                                offset: 0,
                                ..this.search.clone()
                            },
                            false,
                            window,
                            cx,
                        );
                    })),
            );
        }
        for (index, condition) in self.search.conditions.iter().enumerate() {
            let label = format!(
                "{} {} {}",
                condition.field.name,
                operator_label(condition.operator),
                condition.value
            );
            chips = chips.child(
                div().max_w(rems(16.)).flex_none().child(
                    Button::new(("remove-filter", index), label.clone())
                        .label_size(LabelSize::Small)
                        .style(ButtonStyle::Filled)
                        .disabled(busy)
                        .truncate(true)
                        .end_icon(Icon::new(IconName::Close).size(IconSize::XSmall))
                        .tooltip(Tooltip::text(format!("{} · {label}", t("Remove filter"))))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            let mut search = this.search.clone();
                            if index < search.conditions.len() {
                                search.conditions.remove(index);
                                search.offset = 0;
                                this.fetch(search, false, window, cx);
                            }
                        })),
                ),
            );
        }
        h_flex()
            .w_full()
            .flex_none()
            .gap_1()
            .px_2()
            .py_1()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(chips)
            .child(
                Button::new("reset-criteria", t("Reset"))
                    .disabled(busy)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.input
                            .update(cx, |input, cx| input.set_text("", window, cx));
                        this.fetch(
                            Search {
                                size: this.search.size,
                                ..Default::default()
                            },
                            false,
                            window,
                            cx,
                        );
                    })),
            )
    }

    fn field_list(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let query = self.find.read(cx).text(cx).to_lowercase();
        let matches = self
            .fields
            .iter()
            .filter(|field| {
                field.name.to_lowercase().contains(&query)
                    || field.kind.to_lowercase().contains(&query)
            })
            .cloned()
            .collect::<Vec<_>>();
        let colors = cx.theme().colors();
        let count = format!("{}  {}", t("Fields"), self.fields.len());
        let limited = self.columns.len() == COLUMN_LIMIT;
        v_flex()
            .w(rems(13.))
            .flex_none()
            .h_full()
            .overflow_hidden()
            .border_r_1()
            .border_color(colors.border_variant)
            .child(
                h_flex()
                    .px_2()
                    .py_1p5()
                    .justify_between()
                    .child(
                        Label::new(count)
                            .size(LabelSize::Small)
                            .weight(gpui::FontWeight::SEMIBOLD),
                    )
                    .child(
                        Label::new(format!("{} / {COLUMN_LIMIT}", self.columns.len()))
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    ),
            )
            .child(
                div()
                    .mx_2()
                    .mb_1()
                    .px_1p5()
                    .py_1()
                    .rounded_md()
                    .border_1()
                    .border_color(colors.border)
                    .child(self.find.clone()),
            )
            .when(self.limited, |list| {
                list.child(
                    div().px_2().child(
                        Label::new(t("Partial field list"))
                            .size(LabelSize::Small)
                            .color(Color::Warning),
                    ),
                )
            })
            .when(matches.is_empty(), |list| {
                list.child(
                    div()
                        .p_2()
                        .child(Label::new(t("No fields found")).color(Color::Muted)),
                )
            })
            .child(
                uniform_list(
                    "field-results",
                    matches.len(),
                    cx.processor(move |this, range: Range<usize>, _, cx| {
                        range
                            .filter_map(|index| {
                                let field = matches.get(index)?.clone();
                                let selected = this.columns.contains(&field);
                                let disabled = limited && !selected;
                                let color = if selected {
                                    Color::Accent
                                } else {
                                    Color::Muted
                                };
                                let icon = if selected {
                                    IconName::Check
                                } else {
                                    IconName::Plus
                                };
                                let filter = field.operators().first().copied();
                                let column = field.clone();
                                let tooltip = format!("{} · {}", field.name, field.kind);
                                Some(
                                    h_flex()
                                        .id(("field-row", index))
                                        .w_full()
                                        .h(rems(2.65))
                                        .px_1()
                                        .gap_1()
                                        .hover(|row| row.bg(cx.theme().colors().element_hover))
                                        .child(
                                            h_flex()
                                                .id(("toggle-column", index))
                                                .min_w_0()
                                                .flex_1()
                                                .gap_1()
                                                .when(!disabled, |row| row.cursor_pointer())
                                                .child(
                                                    Icon::new(icon)
                                                        .size(IconSize::Small)
                                                        .color(color),
                                                )
                                                .child(
                                                    v_flex()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .child(
                                                            Label::new(field.name.clone())
                                                                .size(LabelSize::Small)
                                                                .single_line()
                                                                .truncate()
                                                                .when(selected, |label| {
                                                                    label.color(color)
                                                                }),
                                                        )
                                                        .child(
                                                            Label::new(field.kind.clone())
                                                                .size(LabelSize::XSmall)
                                                                .single_line()
                                                                .truncate()
                                                                .color(Color::Muted),
                                                        ),
                                                )
                                                .tooltip(Tooltip::text(tooltip))
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.toggle_column(column.clone(), cx)
                                                })),
                                        )
                                        .when_some(filter, |row, operator| {
                                            row.child(
                                                IconButton::new(
                                                    ("filter-column", index),
                                                    IconName::Filter,
                                                )
                                                .icon_size(IconSize::Small)
                                                .aria_label(t("Filter by this field"))
                                                .tooltip(Tooltip::text(t("Filter by this field")))
                                                .on_click(cx.listener(
                                                    move |this, _, window, cx| {
                                                        this.choose(
                                                            field.clone(),
                                                            operator,
                                                            window,
                                                            cx,
                                                        )
                                                    },
                                                )),
                                            )
                                        }),
                                )
                            })
                            .collect::<Vec<_>>()
                    }),
                )
                .w_full()
                .flex_1()
                .min_h_0(),
            )
    }

    fn cells(&self, index: usize, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let Some(document) = self.document(index) else {
            return Vec::new();
        };
        let colors = cx.theme().colors();
        let mut cells = Vec::new();
        for (column, field) in std::iter::once(None)
            .chain(self.columns.iter().map(Some))
            .enumerate()
        {
            let (text, color) = match field {
                None => (document.id.clone(), Color::Accent),
                Some(field) => match &document.source {
                    Payload::Truncated => (t("Truncated").to_owned(), Color::Warning),
                    Payload::Unavailable => (t("Unavailable").to_owned(), Color::Muted),
                    source => match source.cell(&field.name) {
                        Some(value) => (value, Color::Default),
                        None => ("—".into(), Color::Muted),
                    },
                },
            };
            let text = if text.chars().count() > 256 {
                format!("{}…", text.chars().take(256).collect::<String>())
            } else {
                text
            };
            cells.push(
                h_flex()
                    .id(("hit-cell", index * (COLUMN_LIMIT + 1) + column))
                    .h(rems(1.85))
                    .w_full()
                    .px_1p5()
                    .gap_1()
                    .cursor_pointer()
                    .overflow_hidden()
                    .border_b_1()
                    .border_r_1()
                    .border_color(colors.border_variant.opacity(0.65))
                    .when(index == self.selected, |cell| {
                        cell.bg(colors.text_accent.opacity(0.12))
                    })
                    .when(field.is_none(), |cell| {
                        cell.child(
                            Icon::new(IconName::ChevronRight)
                                .size(IconSize::XSmall)
                                .color(Color::Muted),
                        )
                    })
                    .when(field.is_some_and(Field::numeric), |cell| cell.justify_end())
                    .child(
                        Label::new(text.replace(['\n', '\r'], "↵"))
                            .single_line()
                            .size(LabelSize::Small)
                            .color(color)
                            .truncate(),
                    )
                    .tooltip(Tooltip::text(text))
                    .on_click(
                        cx.listener(move |this, _, window, cx| this.inspect(index, window, cx)),
                    )
                    .into_any_element(),
            );
        }
        cells
    }

    fn grid(&self, results: &Results, cx: &mut Context<Self>) -> AnyElement {
        let Some(widths) = &self.widths else {
            return div().into_any_element();
        };
        let mut headers = vec![
            div()
                .pl_2()
                .child(Label::new("_id").size(LabelSize::Small).color(Color::Muted))
                .into_any_element(),
        ];
        for (index, field) in self.columns.iter().enumerate() {
            let field = field.clone();
            let sort = self
                .search
                .sort
                .as_ref()
                .filter(|(current, _)| current == &field)
                .map(|(_, descending)| *descending);
            let icon = match sort {
                Some(true) => IconName::ArrowDown,
                Some(false) => IconName::ArrowUp,
                None => IconName::ChevronUpDown,
            };
            headers.push(
                h_flex()
                    .id(("column-header", index))
                    .w_full()
                    .h(rems(1.7))
                    .px_1()
                    .gap_1()
                    .overflow_hidden()
                    .child(
                        Label::new(field.name.clone())
                            .single_line()
                            .truncate()
                            .size(LabelSize::Small)
                            .weight(gpui::FontWeight::SEMIBOLD),
                    )
                    .when(field.sortable(), |header| {
                        header
                            .cursor_pointer()
                            .child(Icon::new(icon).size(IconSize::XSmall).color(
                                if sort.is_some() {
                                    Color::Accent
                                } else {
                                    Color::Muted
                                },
                            ))
                    })
                    .tooltip(Tooltip::text(format!("{} · {}", field.name, field.kind)))
                    .on_click(cx.listener(move |this, _, window, cx| this.sort(&field, window, cx)))
                    .into_any_element(),
            );
        }
        div()
            .size_full()
            .overflow_hidden()
            .child(
                Table::new(headers.len())
                    .header(headers)
                    .interactable(&self.interaction)
                    .width_config(ColumnWidthConfig::Resizable(widths.clone()))
                    .disable_base_style()
                    .pin_cols(1)
                    .hide_row_borders()
                    .empty_table_callback(|_, _| {
                        Label::new(t("No documents found"))
                            .color(Color::Muted)
                            .into_any_element()
                    })
                    .uniform_list(
                        "elastic-hits",
                        results.documents.len(),
                        cx.processor(move |this, rows: Range<usize>, _, cx| {
                            rows.map(|row| this.cells(row, cx)).collect()
                        }),
                    ),
            )
            .into_any_element()
    }

    fn footer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.task.is_some();
        let offset = self.search.offset;
        let sizes = [10, 25, 50, 100]
            .map(|size| (size.to_string(), size))
            .to_vec();
        h_flex()
            .w_full()
            .flex_none()
            .gap_1()
            .px_2()
            .py_1()
            .border_t_1()
            .border_color(cx.theme().colors().border_variant)
            .child(div().flex_1().min_w_0().overflow_hidden().when_some(
                self.results.as_ref(),
                |bar, results| {
                    let count = results.documents.len() as u64;
                    let range = if count == 0 {
                        "0".to_owned()
                    } else {
                        format!("{}–{}", offset + 1, offset + count)
                    };
                    let relation = if results.lower_bound { "≥" } else { "" };
                    let text = format!(
                        "{range} / {relation}{}  ·  {} ms",
                        results.total, results.took_ms
                    );
                    bar.child(
                        Label::new(text)
                            .size(LabelSize::Small)
                            .single_line()
                            .truncate()
                            .color(Color::Muted),
                    )
                },
            ))
            .child(
                Label::new(t("Per page"))
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .child(selector(
                "page-size",
                self.search.size.to_string(),
                sizes,
                busy || self.widths.is_none(),
                cx,
                |this, size, window, cx| {
                    this.fetch(
                        Search {
                            offset: 0,
                            size,
                            ..this.search.clone()
                        },
                        false,
                        window,
                        cx,
                    );
                },
            ))
            .child(
                action("previous", IconName::ChevronLeft, t("Previous page"))
                    .disabled(busy || offset == 0)
                    .on_click(cx.listener(|this, _, window, cx| this.turn(false, window, cx))),
            )
            .child(
                action("next", IconName::ChevronRight, t("Next page"))
                    .disabled(
                        busy || self
                            .results
                            .as_ref()
                            .is_none_or(|results| results.next.is_none()),
                    )
                    .on_click(cx.listener(|this, _, window, cx| this.turn(true, window, cx))),
            )
    }

    fn detail_view(
        &self,
        detail: &Entity<Editor>,
        document: &Document,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let metadata = format!(
            "_id  {}     _seq_no  {}     _primary_term  {}",
            document.id,
            document.sequence.as_deref().unwrap_or("—"),
            document.term.as_deref().unwrap_or("—")
        );
        v_flex()
            .size_full()
            .child(
                h_flex()
                    .w_full()
                    .gap_1()
                    .px_2()
                    .py_1()
                    .child(
                        Button::new("back", t("Documents"))
                            .start_icon(Icon::new(IconName::ArrowLeft).size(IconSize::Small))
                            .on_click(
                                cx.listener(|this, _, window, cx| this.close_detail(window, cx)),
                            ),
                    )
                    .child(div().flex_1())
                    .child(
                        action(
                            "previous-hit",
                            IconName::ChevronLeft,
                            t("Previous document"),
                        )
                        .disabled(self.selected == 0)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.inspect(this.selected.saturating_sub(1), window, cx)
                        })),
                    )
                    .child(
                        Label::new(format!("{}", self.search.offset + self.selected as u64 + 1))
                            .size(LabelSize::Small),
                    )
                    .child(
                        action("next-hit", IconName::ChevronRight, t("Next document"))
                            .disabled(self.document(self.selected + 1).is_none())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.inspect(this.selected + 1, window, cx)
                            })),
                    )
                    .child(
                        Button::new(
                            "copy-source",
                            if self.copied {
                                t("Copied")
                            } else {
                                t("Copy original JSON")
                            },
                        )
                        .start_icon(
                            Icon::new(if self.copied {
                                IconName::Check
                            } else {
                                IconName::Copy
                            })
                            .size(IconSize::Small),
                        )
                        .disabled(document.source.raw().is_none())
                        .on_click(cx.listener(|this, _, _, cx| this.copy(cx))),
                    ),
            )
            .child(
                div()
                    .id("hit-meta")
                    .w_full()
                    .px_3()
                    .py_1()
                    .mb_2()
                    .border_b_1()
                    .border_color(cx.theme().colors().border_variant)
                    .child(
                        Label::new(metadata.clone())
                            .size(LabelSize::Small)
                            .single_line()
                            .truncate()
                            .color(Color::Muted),
                    )
                    .tooltip(Tooltip::text(metadata)),
            )
            .child(div().w_full().min_h_0().flex_1().child(detail.clone()))
    }
}

impl Render for Documents {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let view = v_flex()
            .size_full()
            .overflow_hidden()
            .track_focus(&self.focus)
            .capture_key_down(cx.listener(Self::key))
            .bg(cx.theme().colors().editor_background);
        if !self.session.active() {
            return view.child(div().p_3().child(
                Label::new(t("Data source changed or disconnected")).color(Color::Warning),
            ));
        }
        if let (Some(detail), Some(document)) = (&self.detail, self.document(self.selected)) {
            return view.child(self.detail_view(detail, document, cx));
        }
        view.child(self.toolbar(cx))
            .when_some(self.field.as_ref(), |view, field| {
                view.child(self.filters(field, cx))
            })
            .when(
                !self.search.conditions.is_empty() || self.search.sort.is_some(),
                |view| view.child(self.criteria(cx)),
            )
            .when_some(self.error.clone(), |view, error| {
                view.child(
                    div()
                        .px_3()
                        .py_1()
                        .child(Label::new(error).color(Color::Error)),
                )
            })
            .when(
                self.results.as_ref().is_some_and(|results| {
                    results.next.is_none()
                        && results.lower_bound
                        && self.search.offset + self.search.size >= 10000
                }),
                |view| {
                    view.child(
                        div().px_3().py_1().child(
                            Label::new(t("Result window reached. Narrow the search."))
                                .color(Color::Warning),
                        ),
                    )
                },
            )
            .child(
                h_flex()
                    .w_full()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .when(self.show_fields && self.widths.is_some(), |body| {
                        body.child(self.field_list(cx))
                    })
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .h_full()
                            .overflow_hidden()
                            .when_some(self.results.as_ref(), |container, results| {
                                container.child(self.grid(results, cx))
                            }),
                    ),
            )
            .child(self.footer(cx))
    }
}
