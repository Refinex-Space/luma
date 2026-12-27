use super::*;
use chrono::{DateTime, Local, NaiveDateTime, Utc};
use editor::{SelectionEffects, scroll::Autoscroll};
use gpui::EntityInputHandler;
use multi_buffer::MultiBufferOffset;
use std::ops::Range;
use ui::{ContextMenu, PopoverMenu};

const MAX_MATCHES: usize = 1000;
const MAX_HISTORY: usize = 10;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Period {
    #[default]
    All,
    QuarterHour,
    Hour,
    Day,
}

impl Period {
    fn next(self) -> Self {
        match self {
            Self::All => Self::QuarterHour,
            Self::QuarterHour => Self::Hour,
            Self::Hour => Self::Day,
            Self::Day => Self::All,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::All => t("All times"),
            Self::QuarterHour => t("Last 15 minutes"),
            Self::Hour => t("Last hour"),
            Self::Day => t("Last 24 hours"),
        }
    }

    fn seconds(self) -> Option<i64> {
        match self {
            Self::All => None,
            Self::QuarterHour => Some(900),
            Self::Hour => Some(3600),
            Self::Day => Some(86400),
        }
    }
}

fn timestamp(line: &str) -> Option<i64> {
    let line = line.trim_start_matches([' ', '[']);
    if line.as_bytes().get(4) == Some(&b'-') {
        let date = line.get(..19)?;
        let suffix = line
            .get(19..)?
            .split([' ', '\t', '\n', ']'])
            .next()
            .unwrap_or("")
            .trim_end_matches(']');
        if suffix.ends_with('Z') || suffix.contains(['+', '-']) {
            let value = line.get(..19 + suffix.len())?;
            return DateTime::parse_from_rfc3339(value)
                .ok()
                .map(|date| date.timestamp());
        }
        return NaiveDateTime::parse_from_str(date, "%Y-%m-%d %H:%M:%S")
            .or_else(|_| NaiveDateTime::parse_from_str(date, "%Y-%m-%dT%H:%M:%S"))
            .ok()?
            .and_local_timezone(Local)
            .single()
            .map(|date| date.timestamp());
    }
    if let Some((_, stamp)) = line
        .get(..line.floor_char_boundary(line.len().min(128)))
        .unwrap_or_default()
        .split_once('[')
    {
        return DateTime::parse_from_str(stamp.split_once(']')?.0, "%d/%b/%Y:%H:%M:%S %z")
            .ok()
            .map(|date| date.timestamp());
    }
    None
}

#[derive(Default)]
struct Hits {
    ranges: Vec<Range<usize>>,
    limited: bool,
    undated: usize,
    current: usize,
}

fn find(text: &str, query: &str, case_sensitive: bool, period: Period, now: i64) -> Result<Hits> {
    ensure!(
        !query.is_empty() && query.len() <= 256,
        t("Enter a search term of up to 256 bytes.")
    );
    let pattern = regex::RegexBuilder::new(&regex::escape(query))
        .case_insensitive(!case_sensitive)
        .build()?;
    let mut hits = Hits::default();
    let mut stamp = None;
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        if let Some(seconds) = period.seconds() {
            if let Some(timestamp) = timestamp(line) {
                stamp = Some(timestamp);
            }
            hits.undated += usize::from(stamp.is_none());
            if !stamp.is_some_and(|timestamp| (now - seconds..=now).contains(&timestamp)) {
                offset += line.len();
                continue;
            }
        }
        for found in pattern.find_iter(line) {
            if hits.ranges.len() == MAX_MATCHES {
                hits.limited = true;
                return Ok(hits);
            }
            hits.ranges
                .push(offset + found.start()..offset + found.end());
        }
        offset += line.len();
    }
    Ok(hits)
}

fn with_context(text: &str, range: Range<usize>) -> Range<usize> {
    let start = text
        .get(..range.start)
        .and_then(|before| before.rmatch_indices('\n').nth(2))
        .map_or(0, |(index, _)| index + 1);
    let end = text
        .get(range.end..)
        .and_then(|after| after.match_indices('\n').nth(2))
        .map_or(text.len(), |(index, _)| range.end + index);
    start..end
}

pub(super) struct Find {
    query: Entity<Editor>,
    case_sensitive: bool,
    context: bool,
    period: Period,
    hits: Option<Hits>,
    task: Option<Task<()>>,
    error: Option<String>,
    _edits: Subscription,
}

impl Find {
    fn invalidate(&mut self) {
        self.task = None;
        self.hits = None;
        self.error = None;
    }
}

impl Document {
    pub(super) fn toggle_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.find.take().is_some() {
            if let Some(editor) = &self.editor {
                window.focus(&editor.focus_handle(cx), cx);
            }
        } else if !self.editing && self.task.is_none() && self.editor.is_some() {
            self.follow = None;
            let query = field("", t("Find in loaded text"), window, cx);
            let edits = cx.subscribe(&query, |this, editor, event: &EditorEvent, cx| {
                if let Some(find) = this.find.as_mut()
                    && find.query == editor
                    && matches!(event, EditorEvent::Edited { .. })
                {
                    find.invalidate();
                    cx.notify();
                }
            });
            window.focus(&query.focus_handle(cx), cx);
            self.find = Some(Find {
                query,
                case_sensitive: false,
                context: false,
                period: Period::All,
                hits: None,
                task: None,
                error: None,
                _edits: edits,
            });
        }
        cx.notify();
    }

    fn next_match(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(search), Some(editor)) = (&mut self.find, &self.editor) else {
            return;
        };
        if search.task.is_some()
            || search.query.update(cx, |editor, cx| {
                editor.marked_text_range(window, cx).is_some()
            })
        {
            return;
        }
        if let Some(hits) = search.hits.as_mut() {
            if !hits.ranges.is_empty() {
                hits.current = (hits.current + 1) % hits.ranges.len();
                self.select_match(window, cx);
            }
            return;
        }
        let query = search.query.read(cx).text(cx);
        let text = editor.read(cx).text(cx);
        let case_sensitive = search.case_sensitive;
        let period = search.period;
        let task = cx.background_spawn(async move {
            let hits = find(
                &text,
                &query,
                case_sensitive,
                period,
                Utc::now().timestamp(),
            );
            (hits, query)
        });
        search.task = Some(cx.spawn_in(window, async move |this, cx| {
            let (result, query) = task.await;
            this.update_in(cx, |this, window, cx| {
                let Some(search) = this.find.as_mut() else {
                    return;
                };
                search.task = None;
                match result {
                    Ok(hits) => {
                        this.find_history.retain(|prior| prior != &query);
                        this.find_history.push_front(query);
                        this.find_history.truncate(MAX_HISTORY);
                        search.hits = Some(hits);
                        this.select_match(window, cx);
                    }
                    Err(error) => search.error = Some(message(&error)),
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    fn select_match(&self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(search), Some(editor)) = (&self.find, &self.editor) else {
            return;
        };
        let Some(range) = search
            .hits
            .as_ref()
            .and_then(|hits| hits.ranges.get(hits.current))
            .cloned()
        else {
            return;
        };
        editor.update(cx, |editor, cx| {
            let range = if search.context {
                with_context(&editor.text(cx), range)
            } else {
                range
            };
            let selection = MultiBufferOffset(range.start)..MultiBufferOffset(range.end);
            editor.change_selections(
                SelectionEffects::scroll(Autoscroll::center()).from_search(true),
                window,
                cx,
                |selections| selections.select_ranges([selection]),
            );
        });
        cx.notify();
    }

    pub(super) fn find_bar(&self, search: &Find, cx: &Context<Self>) -> impl IntoElement {
        let query = search.query.clone();
        let history = self.find_history.clone();
        let scope = if self.entry.size == self.original.len() as u64 {
            t("Entire file")
        } else {
            t("Loaded excerpt only")
        };
        let mut status = scope.to_owned();
        if let Some(hits) = &search.hits {
            let total = hits.ranges.len();
            let current = if total == 0 { 0 } else { hits.current + 1 };
            status.push_str(&format!(
                " · {current}/{total}{}",
                if hits.limited { "+" } else { "" }
            ));
            if hits.undated > 0 {
                status.push_str(&format!(
                    " · {} {}",
                    t("Undated lines skipped"),
                    hits.undated
                ));
            }
        }
        if let Some(error) = &search.error {
            status.push_str(&format!(" · {error}"));
        }
        v_flex()
            .w_full()
            .px_2()
            .py_1()
            .flex_none()
            .gap_1()
            .on_action(
                cx.listener(|this, _: &menu::Confirm, window, cx| this.next_match(window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &menu::Cancel, window, cx| this.toggle_find(window, cx)),
            )
            .child(
                h_flex()
                    .w_full()
                    .gap_1()
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .px_2()
                            .py_1()
                            .rounded_sm()
                            .border_1()
                            .border_color(cx.theme().colors().border)
                            .child(search.query.clone()),
                    )
                    .child(
                        PopoverMenu::new("find-history")
                            .trigger_with_tooltip(
                                IconButton::new("find-history-list", IconName::ChevronDown)
                                    .disabled(history.is_empty())
                                    .aria_label(t("Search history")),
                                Tooltip::text(t("Search history")),
                            )
                            .menu(move |window, cx| {
                                Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                                    for text in &history {
                                        let query = query.clone();
                                        let text = text.clone();
                                        menu =
                                            menu.entry(escaped(&text), None, move |window, cx| {
                                                query.update(cx, |editor, cx| {
                                                    editor.set_text(text.clone(), window, cx)
                                                });
                                                window.focus(&query.focus_handle(cx), cx);
                                            });
                                    }
                                    menu
                                }))
                            }),
                    )
                    .child(
                        Button::new(
                            "find-next",
                            if search.task.is_some() {
                                t("Searching…")
                            } else {
                                t("Next match")
                            },
                        )
                        .disabled(search.task.is_some() || search.query.read(cx).is_empty(cx))
                        .on_click(cx.listener(|this, _, window, cx| this.next_match(window, cx))),
                    )
                    .child(
                        IconButton::new("close-find", IconName::Close)
                            .aria_label(t("Close search"))
                            .tooltip(Tooltip::text(t("Close search")))
                            .on_click(
                                cx.listener(|this, _, window, cx| this.toggle_find(window, cx)),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .flex_wrap()
                    .gap_1()
                    .child(
                        Button::new("case-sensitive", t("Match case"))
                            .toggle_state(search.case_sensitive)
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(search) = &mut this.find {
                                    search.case_sensitive = !search.case_sensitive;
                                    search.invalidate();
                                    cx.notify();
                                }
                            })),
                    )
                    .child(
                        Button::new("find-context", t("Context ±2 lines"))
                            .toggle_state(search.context)
                            .on_click(cx.listener(|this, _, window, cx| {
                                if let Some(search) = &mut this.find {
                                    search.context = !search.context;
                                    this.select_match(window, cx);
                                    cx.notify();
                                }
                            })),
                    )
                    .child(
                        Button::new("find-period", search.period.label())
                            .toggle_state(search.period != Period::All)
                            .tooltip(Tooltip::text(t(
                                "Use local time for timestamps without a time zone.",
                            )))
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(search) = &mut this.find {
                                    search.period = search.period.next();
                                    search.invalidate();
                                    cx.notify();
                                }
                            })),
                    )
                    .child(Label::new(status).size(LabelSize::Small).color(
                        if search.error.is_some() {
                            Color::Error
                        } else {
                            Color::Muted
                        },
                    )),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context as _;

    #[test]
    fn log_search_limits_keep_offsets_context_and_timestamped_continuations() -> Result<()> {
        let now = DateTime::parse_from_rfc3339("2026-12-27T12:00:00Z")?.timestamp();
        let text = "unknown ERROR\n2026-12-27T11:44:59Z ERROR\n2026-12-27T11:45:00Z Error\n中文 error\n2026-12-27T12:01:00Z ERROR\nend";
        let hits = find(text, "error", false, Period::QuarterHour, now)?;
        assert_eq!(hits.ranges.len(), 2);
        assert_eq!(hits.undated, 1);
        assert_eq!(
            text.get(hits.ranges.last().context("match")?.clone()),
            Some("error")
        );
        assert!(
            find(text, "ERROR", true, Period::QuarterHour, now)?
                .ranges
                .is_empty()
        );
        assert_eq!(find(text, "ERROR", true, Period::All, now)?.ranges.len(), 3);
        let repeated = "match\n".repeat(MAX_MATCHES + 1);
        let limited = find(&repeated, "match", false, Period::All, now)?;
        assert!(limited.limited && limited.ranges.len() == MAX_MATCHES);
        let text = "0\n1\n2\n3\n4\n5\n6\n";
        assert_eq!(text.get(with_context(text, 6..7)), Some("1\n2\n3\n4\n5"));
        assert_eq!(
            timestamp("server [27/Dec/2026:12:00:00 +0000] 502"),
            Some(now)
        );
        Ok(())
    }
}
