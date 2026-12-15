use super::GitGraph;
use gpui::{DismissEvent, EventEmitter, FocusHandle, Focusable, FontWeight, Role, WeakEntity};
use time::{Date, Duration, OffsetDateTime, UtcOffset};
use ui::{TintColor, Tooltip, prelude::*, utils::calculate_contrast_ratio};
use util::ResultExt;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Endpoint {
    Start,
    End,
}

struct Selection {
    start: Option<Date>,
    end: Option<Date>,
    editing: Option<Endpoint>,
}

impl Selection {
    fn new(start: Option<Date>, end: Option<Date>) -> Self {
        let editing = if start.is_none() {
            Some(Endpoint::Start)
        } else if end.is_none() {
            Some(Endpoint::End)
        } else {
            None
        };
        Self {
            start,
            end,
            editing,
        }
    }

    fn select(&mut self, date: Date) {
        match self.editing {
            None => *self = Self::new(Some(date), None),
            Some(Endpoint::Start) => *self = Self::new(Some(date), self.end),
            Some(Endpoint::End) => *self = Self::new(self.start, Some(date)),
        }
        if self
            .start
            .zip(self.end)
            .is_some_and(|(start, end)| start > end)
        {
            std::mem::swap(&mut self.start, &mut self.end);
        }
    }

    fn preview(&self, hovered: Option<Date>) -> Option<(Date, Date)> {
        let day = hovered?;
        let fixed = match self.editing? {
            Endpoint::Start => self.end?,
            Endpoint::End => self.start?,
        };
        Some((fixed.min(day), fixed.max(day)))
    }

    fn recent(today: Date, days: i64) -> Self {
        Self::new(
            Some(today.saturating_sub(Duration::days(days - 1))),
            Some(today),
        )
    }
}

fn shift_month(date: Date, months: i32) -> Option<Date> {
    let index = i32::from(date.month() as u8) - 1 + months;
    let month = (index.rem_euclid(12) as u8 + 1).try_into().ok()?;
    Date::from_calendar_date(date.year() + index.div_euclid(12), month, 1).ok()
}

fn grid_date(month: Date, index: usize) -> Option<Date> {
    let first = month.replace_day(1).ok()?;
    let offset = i64::from(first.weekday().number_days_from_monday());
    first.checked_add(Duration::days(index as i64 - offset))
}

pub(super) struct DatePicker {
    graph: WeakEntity<GitGraph>,
    focus: FocusHandle,
    today: Date,
    month: Date,
    selection: Selection,
    hovered: Option<Date>,
}

impl DatePicker {
    pub(super) fn new(
        graph: WeakEntity<GitGraph>,
        start: Option<Date>,
        end: Option<Date>,
        cx: &mut Context<Self>,
    ) -> Self {
        let today = OffsetDateTime::now_utc()
            .to_offset(UtcOffset::current_local_offset().unwrap_or(UtcOffset::UTC))
            .date();
        Self {
            graph,
            focus: cx.focus_handle(),
            today,
            month: end.or(start).unwrap_or(today),
            selection: Selection::new(start, end),
            hovered: None,
        }
    }

    fn apply(&self, cx: &mut Context<Self>) {
        self.graph
            .update(cx, |graph, cx| {
                graph.set_date_range(self.selection.start, self.selection.end, cx);
            })
            .log_err();
        cx.emit(DismissEvent);
    }

    fn endpoint(&self, endpoint: Endpoint, cx: &Context<Self>) -> Div {
        let (id, label, clear, date) = match endpoint {
            Endpoint::Start => (
                "start-date",
                ui::t("Start date"),
                ui::t("Clear start date"),
                self.selection.start,
            ),
            Endpoint::End => (
                "end-date",
                ui::t("End date"),
                ui::t("Clear end date"),
                self.selection.end,
            ),
        };
        let editing = self.selection.editing == Some(endpoint);
        let accent = cx.theme().colors().text_accent;
        h_flex()
            .flex_1()
            .rounded_md()
            .border_1()
            .border_color(cx.theme().colors().border)
            .when(editing, |field| {
                field.border_color(accent).bg(accent.opacity(0.08))
            })
            .p_0p5()
            .child(
                div().flex_1().child(
                    Button::new(
                        id,
                        date.map(|date| date.to_string())
                            .unwrap_or_else(|| label.into()),
                    )
                    .aria_label(label)
                    .when_some(date, |button, date| button.aria_value(date.to_string()))
                    .full_width()
                    .label_size(LabelSize::Small)
                    .when(date.is_none(), |button| button.color(Color::Muted))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.selection.editing = Some(endpoint);
                        if let Some(date) = date {
                            this.month = date;
                        }
                        cx.notify();
                    })),
                ),
            )
            .when(date.is_some(), |field| {
                field.child(
                    IconButton::new(("clear-date", endpoint as usize), IconName::Close)
                        .icon_size(IconSize::XSmall)
                        .icon_color(Color::Muted)
                        .aria_label(clear)
                        .tooltip(Tooltip::text(clear))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            match endpoint {
                                Endpoint::Start => this.selection.start = None,
                                Endpoint::End => this.selection.end = None,
                            }
                            this.selection.editing = Some(endpoint);
                            cx.notify();
                        })),
                )
            })
    }

    fn navigation(&self, months: i32, label: &'static str, cx: &Context<Self>) -> IconButton {
        let destination = shift_month(self.month, months);
        let icon = if months < 0 {
            IconName::ChevronLeft
        } else {
            IconName::ChevronRight
        };
        IconButton::new(label, icon)
            .icon_size(IconSize::Small)
            .aria_label(label)
            .tooltip(Tooltip::text(label))
            .disabled(destination.is_none())
            .on_click(cx.listener(move |this, _, _, cx| {
                if let Some(month) = destination {
                    this.month = month;
                    cx.notify();
                }
            }))
    }

    fn day(&self, index: usize, cx: &Context<Self>) -> impl IntoElement {
        let cell = h_flex()
            .flex_1()
            .h(rems(1.75))
            .justify_center()
            .id(("day", index));
        let Some(date) = grid_date(self.month, index) else {
            return cell;
        };
        let start = self.selection.start == Some(date);
        let end = self.selection.end == Some(date);
        let in_range = self
            .selection
            .start
            .zip(self.selection.end)
            .is_some_and(|(start, end)| (start..=end).contains(&date));
        let preview = self.selection.preview(self.hovered);
        let highlighted = preview.or(self.selection.start.zip(self.selection.end));
        let highlighted = highlighted.filter(|&(from, until)| (from..=until).contains(&date));
        let accent = cx.theme().colors().text_accent;
        let color = if start || end {
            Color::Custom(if calculate_contrast_ratio(gpui::white(), accent) >= 4.5 {
                gpui::white()
            } else {
                gpui::black()
            })
        } else if date.month() != self.month.month() && !in_range {
            Color::Muted
        } else {
            Color::Default
        };

        cell.role(Role::Button)
            .aria_label(date.to_string())
            .aria_selected(in_range || start || end)
            .cursor_pointer()
            .when(highlighted.is_some(), |cell| cell.bg(accent.opacity(0.16)))
            .when(start || end, |cell| cell.bg(accent))
            .when(
                highlighted.is_none_or(|(from, _)| date == from) || index.is_multiple_of(7),
                |cell| cell.rounded_l_md(),
            )
            .when(
                highlighted.is_none_or(|(_, until)| date == until) || index % 7 == 6,
                |cell| cell.rounded_r_md(),
            )
            .when(date == self.today && !start && !end, |cell| {
                cell.border_1().border_color(accent)
            })
            .when(!start && !end, |cell| {
                cell.hover(move |style| style.bg(accent.opacity(0.28)))
            })
            .child(
                Label::new(date.day().to_string())
                    .color(color)
                    .size(LabelSize::Small)
                    .when(start || end || date == self.today, |label| {
                        label.weight(FontWeight::BOLD)
                    }),
            )
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                if *hovered {
                    this.hovered = Some(date);
                } else if this.hovered == Some(date) {
                    this.hovered = None;
                }
                if this.selection.editing.is_some() {
                    cx.notify();
                }
            }))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.selection.select(date);
                this.hovered = None;
                cx.notify();
            }))
    }
}

impl Focusable for DatePicker {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl EventEmitter<DismissEvent> for DatePicker {}

impl Render for DatePicker {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let year = self.month.year();
        let month = self.month.month();
        let (year, month) = if ui::is_chinese() {
            (format!("{year} 年"), format!("{} 月", month as u8))
        } else {
            (year.to_string(), month.to_string())
        };
        let weekdays = [
            ui::t("Mon"),
            ui::t("Tue"),
            ui::t("Wed"),
            ui::t("Thu"),
            ui::t("Fri"),
            ui::t("Sat"),
            ui::t("Sun"),
        ];
        let presets = [
            (1, ui::t("Today")),
            (7, ui::t("Last 7 days")),
            (30, ui::t("Last 30 days")),
        ];
        let navigation = h_flex().gap_3().children(
            [
                (12, year, ui::t("Previous year"), ui::t("Next year")),
                (1, month, ui::t("Previous month"), ui::t("Next month")),
            ]
            .into_iter()
            .map(|(months, title, previous, next)| {
                h_flex()
                    .flex_1()
                    .justify_between()
                    .child(self.navigation(-months, previous, cx))
                    .child(Label::new(title).weight(FontWeight::MEDIUM))
                    .child(self.navigation(months, next, cx))
            }),
        );
        let calendar = v_flex()
            .gap_0p5()
            .child(h_flex().children(weekdays.map(|label| {
                h_flex()
                    .flex_1()
                    .justify_center()
                    .child(Label::new(label).size(LabelSize::Small).color(Color::Muted))
            })))
            .children(
                (0..6)
                    .map(|week| h_flex().children((0..7).map(|day| self.day(week * 7 + day, cx)))),
            );
        let shortcuts = h_flex().gap_1p5().children(presets.map(|(days, title)| {
            let range = Selection::recent(self.today, days);
            let selected = (self.selection.start, self.selection.end) == (range.start, range.end);
            div().flex_1().child(
                Button::new(title, title)
                    .full_width()
                    .size(ButtonSize::Medium)
                    .label_size(LabelSize::Small)
                    .style(ButtonStyle::Outlined)
                    .toggle_state(selected)
                    .selected_style(ButtonStyle::Tinted(TintColor::Accent))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.month = this.today;
                        this.selection = Selection::recent(this.today, days);
                        cx.notify();
                    })),
            )
        }));
        let footer = h_flex()
            .gap_1()
            .pt_2()
            .border_t_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                Button::new("clear-dates", ui::t("Clear"))
                    .color(Color::Muted)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.selection = Selection::new(None, None);
                        this.month = this.today;
                        cx.notify();
                    })),
            )
            .child(div().flex_1())
            .child(
                Button::new("cancel-dates", ui::t("Cancel"))
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
            )
            .child(
                div().w(rems(4.)).child(
                    Button::new("apply-dates", ui::t("Apply"))
                        .full_width()
                        .size(ButtonSize::Medium)
                        .style(ButtonStyle::Tinted(TintColor::Accent))
                        .on_click(cx.listener(|this, _, _, cx| this.apply(cx))),
                ),
            );

        div()
            .id("git-date-picker")
            .elevation_2(cx)
            .max_h(window.viewport_size().height - px(16.))
            .max_w(window.viewport_size().width - px(16.))
            .overflow_scroll()
            .track_focus(&self.focus)
            .on_mouse_down_out(cx.listener(|_, _, _, cx| cx.emit(DismissEvent)))
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| cx.emit(DismissEvent)))
            .on_action(cx.listener(|this, _: &menu::Confirm, _, cx| this.apply(cx)))
            .child(
                v_flex()
                    .w(rems(20.5))
                    .p_2()
                    .gap_2()
                    .child(
                        h_flex()
                            .gap_1()
                            .child(self.endpoint(Endpoint::Start, cx))
                            .child(
                                Icon::new(IconName::ArrowRight)
                                    .size(IconSize::Small)
                                    .color(Color::Muted),
                            )
                            .child(self.endpoint(Endpoint::End, cx)),
                    )
                    .child(shortcuts)
                    .child(navigation)
                    .child(calendar)
                    .child(footer),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::date;

    #[test]
    fn weeks_start_on_monday_and_cover_six_row_months() {
        assert_eq!(
            grid_date(date!(2024 - 01 - 31), 0),
            Some(date!(2024 - 01 - 01))
        );
        assert_eq!(
            grid_date(date!(2024 - 02 - 01), 31),
            Some(date!(2024 - 02 - 29))
        );
        assert_eq!(
            grid_date(date!(2023 - 10 - 01), 0),
            Some(date!(2023 - 09 - 25))
        );
        assert_eq!(
            grid_date(date!(2023 - 10 - 01), 36),
            Some(date!(2023 - 10 - 31))
        );
        assert_eq!(
            grid_date(date!(2023 - 10 - 01), 41),
            Some(date!(2023 - 11 - 05))
        );
    }

    #[test]
    fn calendar_navigation_is_independent_of_the_selected_day() {
        assert_eq!(
            shift_month(date!(2024 - 01 - 31), -1),
            Some(date!(2023 - 12 - 01))
        );
        assert_eq!(
            shift_month(date!(2024 - 12 - 31), 1),
            Some(date!(2025 - 01 - 01))
        );
        assert_eq!(
            shift_month(date!(2024 - 02 - 29), 12),
            Some(date!(2025 - 02 - 01))
        );
        assert_eq!(shift_month(Date::MIN, -1), None);
        assert_eq!(shift_month(Date::MAX, 1), None);
    }

    #[test]
    fn single_endpoints_reverse_selection_and_restarting_a_range() {
        let earlier = date!(2024 - 12 - 31);
        let later = date!(2025 - 01 - 01);
        let mut selection = Selection::new(None, None);
        selection.select(later);
        assert_eq!(selection.preview(Some(earlier)), Some((earlier, later)));
        assert_eq!(selection.preview(None), None);
        assert_eq!((selection.start, selection.end), (Some(later), None));
        selection.select(earlier);
        assert_eq!(
            (selection.start, selection.end),
            (Some(earlier), Some(later))
        );
        selection.select(earlier);
        assert_eq!((selection.start, selection.end), (Some(earlier), None));
        selection.select(earlier);
        assert_eq!(
            (selection.start, selection.end),
            (Some(earlier), Some(earlier))
        );

        let mut selection = Selection::new(None, None);
        selection.editing = Some(Endpoint::End);
        selection.select(later);
        assert_eq!((selection.start, selection.end), (None, Some(later)));
        selection.select(earlier);
        assert_eq!(
            (selection.start, selection.end),
            (Some(earlier), Some(later))
        );
    }

    #[test]
    fn presets_include_today() {
        let today = date!(2024 - 03 - 01);
        for (days, start) in [
            (1, today),
            (7, date!(2024 - 02 - 24)),
            (30, date!(2024 - 02 - 01)),
        ] {
            let selection = Selection::recent(today, days);
            assert_eq!((selection.start, selection.end), (Some(start), Some(today)));
        }
    }
}
