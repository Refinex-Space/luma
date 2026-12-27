use super::view::{bytes, detail, marked, outcome, path_at, path_text};
use super::*;
use gpui::uniform_list;
use ui::{ButtonSize, Checkbox};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Filter {
    All,
    Conflicts,
    Differences,
    Sensitive,
    Replacements,
    Selected,
    Skipped,
    Review,
    Failed,
    Verified,
    Pending,
}

#[derive(Clone, Copy)]
pub(super) enum Pick {
    All,
    None,
    Differences,
    Row(usize, bool),
}

pub(super) fn conflict(item: &transfer::Item) -> bool {
    item.conflict
        && !matches!((&item.existing, item.source.kind), (Some(old), Kind::Directory) if old.kind == Kind::Directory)
}

pub(super) fn difference(item: &transfer::Item) -> bool {
    item.same == Some(false)
        || item.skip == Some(Skip::TypeMismatch)
        || item.existing.is_none() && !item.conflict && item.skip.is_none()
}

pub(super) fn replaces(item: &transfer::Item) -> bool {
    item.source.kind == Kind::File && item.existing.is_some() && item.skip.is_none()
}

fn pending_replacement(
    item: &transfer::Item,
    row: &transfer::ResultRow,
    selected: Option<bool>,
) -> bool {
    replaces(item)
        && selected.unwrap_or(matches!(
            row.outcome,
            Outcome::Pending | Outcome::Partial | Outcome::Failed
        ))
}

impl Job {
    pub(super) fn preview(&mut self, batch: Batch) {
        self.stage = Stage::Preview;
        let mut selection = Selection::new(&batch.plan);
        if let Some(previous) = self.previous.take()
            && let Err(error) =
                selection.retain(&batch.plan, |item| previous.contains(&item.source.path))
        {
            self.error = Some(t(&error.to_string()).to_owned());
            self.stage = Stage::ScanFailed;
            return;
        }
        self.summary = Summary::collect(&batch, Some(&selection));
        self.plan = Some(batch.plan.clone());
        self.selection = Some(selection);
        self.batch = Some(batch);
        self.filter = if self.summary.conflicts > 0 {
            self.details = true;
            Filter::Conflicts
        } else {
            Filter::All
        };
        self.refilter(true);
    }

    pub(super) fn refilter(&mut self, reset: bool) {
        self.visible.clear();
        let Some(batch) = self.batch.as_ref() else {
            return;
        };
        for (index, (item, row)) in batch.plan.items.iter().zip(&batch.results).enumerate() {
            let selected = self
                .selection
                .as_ref()
                .map(|selection| selection.includes(index));
            let accepted = match self.filter {
                Filter::All => true,
                Filter::Conflicts => conflict(item),
                Filter::Differences => difference(item),
                Filter::Sensitive => item.sensitive,
                Filter::Replacements => pending_replacement(item, row, selected),
                Filter::Selected => selected == Some(true),
                Filter::Skipped => {
                    matches!(row.outcome, Outcome::Skipped(_)) || selected == Some(false)
                }
                Filter::Review => needs_review(item, row),
                Filter::Failed => row.outcome == Outcome::Failed,
                Filter::Verified => row.outcome == Outcome::Verified,
                Filter::Pending => matches!(row.outcome, Outcome::Pending | Outcome::Partial),
            };
            if accepted {
                self.visible.push(index);
            }
        }
        if reset {
            self.scroll.scroll_to_item(0, ScrollStrategy::Top);
        }
    }

    pub(super) fn pick(&mut self, revision: u64, pick: Pick) {
        if self.stage != Stage::Preview || self.revision != revision {
            return;
        }
        let (Some(batch), Some(selection)) = (&self.batch, &mut self.selection) else {
            return;
        };
        let changed = match pick {
            Pick::All => {
                *selection = Selection::new(&batch.plan);
                Ok(())
            }
            Pick::None => {
                selection.clear();
                Ok(())
            }
            Pick::Differences => selection.differences(&batch.plan),
            Pick::Row(index, checked) => selection.set(&batch.plan, index, checked),
        };
        if let Err(error) = changed {
            self.error = Some(t(&error.to_string()).to_owned());
            return;
        }
        self.selection_changed = !matches!(pick, Pick::All);
        self.revision = self.revision.wrapping_add(1);
        self.summary = Summary::collect(batch, Some(selection));
        self.refilter(false);
    }
}

fn preview_status(
    item: &transfer::Item,
    row: &transfer::ResultRow,
    selected: bool,
) -> (&'static str, Color) {
    if item.same == Some(true) {
        return (t("Identical · skipped"), Color::Muted);
    }
    if item.skip.is_some() && item.skip != Some(Skip::Exists) {
        return outcome(&row.outcome);
    }
    if let Some(old) = &item.existing {
        if item.source.kind == Kind::Directory {
            return (t("Merge folder"), Color::Muted);
        }
        if let (Some(source), Some(target)) = (item.source.modified, old.modified) {
            if source < target {
                return (t("Destination newer"), Color::Warning);
            } else if source > target {
                return (t("Source newer"), Color::Accent);
            }
        }
        if item.same == Some(false) {
            return (t("Different content"), Color::Warning);
        }
        return (t("Same name"), Color::Warning);
    }
    if !selected {
        return (t("Excluded"), Color::Muted);
    }
    if item.conflict {
        (t("Keep both"), Color::Accent)
    } else {
        (t("Add"), Color::Success)
    }
}

impl Queue {
    pub(super) fn details(
        &self,
        job: &Job,
        batch: &Batch,
        standalone: bool,
        cx: &App,
    ) -> AnyElement {
        let id = job.id;
        let revision = job.revision;
        let summary = &job.summary;
        let preview = job.stage == Stage::Preview;
        let mut filters = h_flex()
            .w_full()
            .min_w_0()
            .flex_wrap()
            .gap_1()
            .child(
                Icon::new(IconName::Filter)
                    .size(IconSize::Small)
                    .color(Color::Muted),
            )
            .child(detail(t("Filter"), Color::Muted));
        for (filter, label, count) in [
            (Filter::All, t("All"), batch.results.len()),
            (Filter::Conflicts, t("Conflicts"), summary.conflicts),
            (Filter::Differences, t("Differences"), summary.differences),
            (Filter::Sensitive, t("Sensitive"), summary.sensitive),
            (
                Filter::Replacements,
                t("Files to replace"),
                summary.replaced,
            ),
            (
                Filter::Selected,
                t("Selected"),
                if preview { summary.selected } else { 0 },
            ),
            (Filter::Skipped, t("Skipped"), summary.skipped),
            (Filter::Review, t("Items to review"), summary.review_rows),
            (Filter::Failed, t("Failed"), summary.failed),
            (
                Filter::Pending,
                t("Paused"),
                if preview { 0 } else { summary.remaining },
            ),
            (Filter::Verified, t("Content verified"), summary.verified),
        ] {
            if count == 0 && job.filter != filter && filter != Filter::All {
                continue;
            }
            let handle = self.handle.clone();
            let tint = match filter {
                Filter::Replacements | Filter::Sensitive | Filter::Review => TintColor::Warning,
                Filter::Failed => TintColor::Error,
                _ => TintColor::Accent,
            };
            filters = filters.child(marked(
                Button::new(
                    ("transfer-filter", filter as usize),
                    format!("{label} {count}"),
                )
                .size(ButtonSize::Default)
                .label_size(LabelSize::Small)
                .on_click(move |_, _, cx| {
                    handle
                        .update(cx, |queue, cx| {
                            if let Some(job) = queue
                                .jobs
                                .iter_mut()
                                .find(|job| job.id == id && job.revision == revision)
                            {
                                job.filter = filter;
                                job.refilter(true);
                                cx.notify();
                            }
                        })
                        .log_err();
                }),
                job.filter == filter,
                tint,
            ));
        }
        let mut details = v_flex()
            .w_full()
            .flex_none()
            .gap_1()
            .pt_1()
            .border_t_1()
            .border_color(cx.theme().colors().border_variant)
            .child(filters);
        if preview {
            let mut selection = h_flex().w_full().min_w_0().flex_wrap().gap_2().child(
                h_flex()
                    .gap_1()
                    .child(
                        Icon::new(IconName::SelectAll)
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    )
                    .child(detail(
                        format!(
                            "{} {} / {}",
                            t("Selected"),
                            summary.selected,
                            batch.results.len()
                        ),
                        Color::Muted,
                    )),
            );
            for (pick, label) in [
                (Pick::All, t("Select eligible")),
                (Pick::Differences, t("Select differences")),
                (Pick::None, t("Deselect all")),
            ] {
                if matches!(pick, Pick::Differences)
                    && (!job.options.compare || job.options.conflict != Conflict::Replace)
                {
                    continue;
                }
                selection = selection.child(
                    self.button(label, move |queue, _, _| {
                        if let Some(job) = queue.jobs.iter_mut().find(|job| job.id == id) {
                            job.pick(revision, pick);
                        }
                    })
                    .style(ButtonStyle::OutlinedGhost)
                    .disabled(matches!(pick, Pick::None) && summary.selected == 0),
                );
            }
            details = details.child(selection);
        }

        let count = job.visible.len();
        let handle = self.handle.clone();
        if count > 0 {
            details = details.child(
                uniform_list("transfer-items", count, move |range, _, cx| {
                    let Some(queue) = handle.upgrade() else {
                        return Vec::new();
                    };
                    let queue = queue.read(cx);
                    let Some(job) = queue
                        .jobs
                        .iter()
                        .find(|job| job.id == id && job.revision == revision)
                    else {
                        return Vec::new();
                    };
                    range
                        .filter_map(|offset| queue.detail_row(job, *job.visible.get(offset)?, cx))
                        .collect()
                })
                .w_full()
                .flex_none()
                .h(px(48. * count.min(if standalone { 8 } else { 4 }) as f32))
                .track_scroll(&job.scroll),
            );
        } else {
            details = details.child(detail(t("No matching items"), Color::Muted));
        }
        details.into_any_element()
    }

    fn detail_row(&self, job: &Job, index: usize, cx: &App) -> Option<AnyElement> {
        let batch = job.batch.as_ref()?;
        let item = batch.plan.items.get(index)?;
        let row = batch.results.get(index)?;
        let id = job.id;
        let revision = job.revision;
        let preview = job.stage == Stage::Preview;
        let selected = job
            .selection
            .as_ref()
            .map(|selection| selection.includes(index));
        let checked = selected == Some(true);
        let (status, color) = if preview {
            preview_status(item, row, checked)
        } else {
            outcome(&row.outcome)
        };
        let mut status = status.to_owned();
        let replacing = pending_replacement(item, row, selected);
        if replacing {
            status.push_str(&format!(" · {}", t("Replace")));
        } else if preview
            && item.existing.is_some()
            && item.source.kind == Kind::File
            && (item.skip.is_none() || item.skip == Some(Skip::Exists) && item.same != Some(true))
        {
            status.push_str(&format!(" · {}", t("Skip")));
        }
        if item.sensitive && item.skip != Some(Skip::Sensitive) {
            status.push_str(&format!(" · {}", t("Sensitive")));
        }
        let mut description = format!(
            "{} → {}",
            path_at(&job.origin, &item.source.path),
            path_at(&job.destination, &item.target)
        );
        if let Some(temporary) = row.temporary(item) {
            description.push_str(&format!(
                "\n{} · {}",
                t("Temporary file"),
                path_at(&job.destination, &temporary)
            ));
        }
        for temporary in row.retained_temporaries(item) {
            description.push_str(&format!(
                "\n{} · {}",
                t("Previous temporary file"),
                path_at(&job.destination, &temporary)
            ));
        }
        if row.resumed_at > 0 {
            description.push_str(&format!(
                "\n{} · {}",
                t("Resumed from"),
                bytes(row.resumed_at)
            ));
        }
        if let Some(error) = &row.error {
            description.push_str(&format!("\n{}", t(error)));
        }
        let hint = row
            .error
            .as_ref()
            .map(|error| t(error).to_owned())
            .unwrap_or_else(|| path_at(&job.destination, &item.target));
        let name = item
            .source
            .path
            .file_name()
            .map(|name| path_text(Path::new(name)))
            .unwrap_or_default();
        let handle = self.handle.clone();
        Some(
            h_flex()
                .id(("transfer-item", index))
                .h(px(48.))
                .w_full()
                .gap_2()
                .px_1()
                .border_b_1()
                .border_color(cx.theme().colors().border_variant)
                .when(replacing, |line| {
                    line.bg(cx.theme().status().warning_background.opacity(0.35))
                })
                .hover(|style| style.bg(cx.theme().colors().element_hover))
                .tooltip(Tooltip::text(description))
                .when(preview, |line| {
                    line.child(
                        Checkbox::new(("include-item", index), checked.into())
                            .fill()
                            .disabled(item.skip.is_some())
                            .tooltip(Tooltip::text(path_at(&job.destination, &item.target)))
                            .on_click(move |_, _, cx| {
                                handle
                                    .update(cx, |queue, cx| {
                                        if let Some(job) =
                                            queue.jobs.iter_mut().find(|job| job.id == id)
                                        {
                                            job.pick(revision, Pick::Row(index, !checked));
                                            cx.notify();
                                        }
                                    })
                                    .log_err();
                            }),
                    )
                })
                .child(
                    v_flex()
                        .min_w_0()
                        .flex_1()
                        .overflow_hidden()
                        .child(
                            h_flex()
                                .w_full()
                                .gap_2()
                                .child(
                                    div()
                                        .min_w_0()
                                        .flex_1()
                                        .child(detail(name, Color::Default).truncate_middle()),
                                )
                                .when(item.source.kind == Kind::File, |line| {
                                    line.child(detail(
                                        if preview {
                                            bytes(item.source.size)
                                        } else {
                                            format!(
                                                "{} / {}",
                                                bytes(row.confirmed),
                                                bytes(item.source.size)
                                            )
                                        },
                                        Color::Muted,
                                    ))
                                })
                                .child(
                                    h_flex()
                                        .gap_1()
                                        .when(replacing, |line| {
                                            line.child(
                                                Icon::new(IconName::Warning)
                                                    .size(IconSize::Small)
                                                    .color(Color::Warning),
                                            )
                                        })
                                        .child(detail(
                                            status,
                                            if replacing && row.outcome != Outcome::Failed {
                                                Color::Warning
                                            } else {
                                                color
                                            },
                                        )),
                                ),
                        )
                        .child(
                            detail(
                                hint,
                                if row.error.is_some() {
                                    Color::Error
                                } else {
                                    Color::Muted
                                },
                            )
                            .single_line()
                            .truncate_middle(),
                        ),
                )
                .into_any_element(),
        )
    }
}
