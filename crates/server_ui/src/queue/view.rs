use super::*;
use ui::{ButtonSize, ProgressBar};

fn display(text: &str) -> String {
    let mut result = String::new();
    for character in text.chars() {
        if character.is_control()
            || matches!(character,'\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        {
            result.extend(character.escape_default());
        } else {
            result.push(character);
        }
    }
    result
}

pub(super) fn path_text(path: &Path) -> String {
    path.to_str()
        .map(display)
        .unwrap_or_else(|| format!("{:?}", path.as_os_str()))
}

pub(super) fn path_at(endpoint: &str, path: &Path) -> String {
    if cfg!(windows)
        && endpoint != "local"
        && let Some(text) = path.to_str()
    {
        return display(&text.replace('\\', "/"));
    }
    path_text(path)
}

pub(super) fn bytes(size: u64) -> String {
    if size < 1024 {
        return format!("{size} B");
    }
    let mut value = size as f64;
    for unit in ["KiB", "MiB", "GiB", "TiB", "PiB", "EiB"] {
        value /= 1024.;
        if value < 1024. {
            return format!("{value:.1} {unit}");
        }
    }
    format!("{size} B")
}

pub(super) fn detail(text: impl Into<SharedString>, color: Color) -> Label {
    Label::new(text).size(LabelSize::Small).color(color)
}

pub(super) fn marked(button: Button, selected: bool, tint: TintColor) -> Button {
    button
        .toggle_state(selected)
        .selected_style(ButtonStyle::Tinted(tint))
        .selected_label_color(Color::Default)
        .when(selected, |button| {
            button.start_icon(
                Icon::new(IconName::Check)
                    .size(IconSize::Small)
                    .color(Color::from(tint)),
            )
        })
}

fn summary_line(stats: Vec<String>, replacements: usize) -> impl IntoElement {
    h_flex()
        .w_full()
        .flex_wrap()
        .gap_2()
        .child(detail(stats.join(" · "), Color::Muted))
        .when(replacements > 0, |line| {
            line.child(
                h_flex()
                    .gap_1()
                    .child(
                        Icon::new(IconName::Warning)
                            .size(IconSize::Small)
                            .color(Color::Warning),
                    )
                    .child(detail(
                        format!("{} {replacements}", t("Files to replace")),
                        Color::Warning,
                    )),
            )
        })
}

fn skip_reason(reason: Skip) -> &'static str {
    match reason {
        Skip::Sensitive => t("Sensitive item skipped"),
        Skip::Exists => t("Existing file skipped"),
        Skip::TypeMismatch => t("Type mismatch skipped"),
        Skip::Special => t("Link or special file skipped"),
        Skip::Unreadable => t("Unreadable item skipped"),
        Skip::Excluded => t("Excluded"),
    }
}

pub(super) fn outcome(outcome: &Outcome) -> (&'static str, Color) {
    match outcome {
        Outcome::Verified => (t("Content verified"), Color::Success),
        Outcome::Written => (t("Write confirmed"), Color::Success),
        Outcome::Check => (t("Needs verification"), Color::Warning),
        Outcome::Failed => (t("Failed"), Color::Error),
        Outcome::Skipped(reason) => (skip_reason(*reason), Color::Muted),
        Outcome::Cancelled => (t("Cancelled"), Color::Muted),
        Outcome::Partial => (t("Paused"), Color::Warning),
        Outcome::Pending => (t("Pending"), Color::Muted),
    }
}

impl Job {
    fn status(&self) -> (&'static str, Color) {
        match self.stage {
            Stage::Scanning => (t("Scanning…"), Color::Accent),
            Stage::Preview => (t("Review transfer"), Color::Accent),
            Stage::Checking => (t("Verifying…"), Color::Accent),
            Stage::Cancelling => (t("Cancelling…"), Color::Muted),
            Stage::Running if self.control.cancelled() => (t("Cancelling…"), Color::Muted),
            Stage::Running if self.control.stopped() => (t("Pausing…"), Color::Muted),
            Stage::Running if self.control.verifying.load(Ordering::Relaxed) => {
                (t("Verifying…"), Color::Accent)
            }
            Stage::Running => (t("Transferring…"), Color::Accent),
            Stage::Exporting => (t("Exporting…"), Color::Accent),
            Stage::ScanFailed => (t("Scan failed"), Color::Error),
            Stage::Stopped if self.summary.check > 0 => (t("Needs verification"), Color::Warning),
            Stage::Stopped if self.summary.failed > 0 || self.error.is_some() => {
                (t("Failed"), Color::Error)
            }
            Stage::Stopped if self.summary.review_rows > 0 => (t("To review"), Color::Warning),
            Stage::Stopped if self.summary.remaining > 0 => (t("Paused"), Color::Muted),
            Stage::Stopped if self.summary.cancelled > 0 => (t("Cancelled"), Color::Muted),
            Stage::Stopped if self.summary.skipped > 0 => {
                (t("Finished with skipped items"), Color::Warning)
            }
            Stage::Stopped => (t("Completed"), Color::Success),
        }
    }

    fn progress(&self, plan: &Plan) -> String {
        let confirmed = self.control.confirmed.load(Ordering::Relaxed);
        let transferred = confirmed.saturating_sub(self.summary.bytes);
        let speed = (transferred as f64 / self.started.elapsed().as_secs_f64().max(0.1)) as u64;
        let seconds = plan.bytes.saturating_sub(confirmed).checked_div(speed);
        let time = match seconds {
            Some(seconds) => format!(
                "{}/s · {} {}:{:02}",
                bytes(speed),
                t("Remaining"),
                seconds / 60,
                seconds % 60
            ),
            None => t("Estimating…").into(),
        };
        format!(
            "{}/{} · {} / {} · {time}",
            self.control.processed.load(Ordering::Relaxed),
            plan.items.len(),
            bytes(confirmed),
            bytes(plan.bytes)
        )
    }
}

#[derive(Default, Debug, PartialEq, Eq)]
pub(super) struct Activity {
    pub(super) active: usize,
    pub(super) paused: usize,
    pub(super) attention: usize,
    pub(super) percent: Option<u128>,
    pub(super) checking: bool,
}

impl Activity {
    pub(super) fn collect(jobs: &[Job]) -> Self {
        let mut active = 0;
        let mut checking = false;
        let mut bytes = 0_u128;
        let mut confirmed = 0_u128;
        let mut paused = 0;
        let mut attention = 0;
        for job in jobs {
            if job.busy() {
                active += 1;
                if job.stage == Stage::Running
                    && !job.control.stopped()
                    && let Some(plan) = &job.plan
                {
                    bytes += u128::from(plan.bytes);
                    confirmed += u128::from(
                        job.control
                            .confirmed
                            .load(Ordering::Relaxed)
                            .min(plan.bytes),
                    );
                    checking |= job.control.verifying.load(Ordering::Relaxed);
                }
            } else if job.stage == Stage::Stopped
                && job.summary.remaining > 0
                && job.summary.review_rows == 0
                && job.error.is_none()
            {
                paused += 1;
            } else if job.needs_attention() {
                attention += 1;
            }
        }
        Self {
            active,
            paused,
            attention,
            checking,
            percent: (confirmed < bytes).then(|| confirmed * 100 / bytes),
        }
    }
}

impl Queue {
    pub(super) fn status_label(&self) -> AnyElement {
        let Activity {
            active,
            paused,
            attention,
            percent,
            checking,
        } = Activity::collect(&self.jobs);
        let progress = if let Some(percent) = percent {
            format!("{percent}%")
        } else if checking {
            t("Verifying…").to_owned()
        } else {
            t("In progress").to_owned()
        };
        h_flex()
            .min_w_0()
            .flex_wrap()
            .gap_2()
            .when(attention > 0, |row| {
                row.child(detail(
                    format!("{} {attention}", t("To review")),
                    Color::Warning,
                ))
            })
            .when(paused > 0, |row| {
                row.child(detail(format!("{} {paused}", t("Paused")), Color::Muted))
            })
            .when(active > 0, |row| {
                row.child(detail(format!("{active} · {progress}"), Color::Accent))
            })
            .into_any_element()
    }

    fn label(&self, id: &str) -> String {
        match self.endpoints.get(id) {
            Some(endpoint) if endpoint.is_local() => t("Local").into(),
            Some(endpoint) => display(endpoint.label()),
            None => format!(
                "{} · {}",
                t("Disconnected"),
                display(id).chars().take(12).collect::<String>()
            ),
        }
    }

    pub(super) fn route(&self, job: &Job) -> String {
        let mut label = format!(
            "{} → {}",
            self.label(&job.origin),
            self.label(&job.destination)
        );
        if job.origin != "local" && job.destination != "local" && job.origin != job.destination {
            label.push_str(&format!(" · {}", t("Via this device")));
        }
        label
    }

    pub(super) fn paths(&self, job: &Job) -> String {
        let mut source = job
            .roots
            .first()
            .map(|entry| path_at(&job.origin, &entry.path))
            .unwrap_or_default();
        if job.roots.len() > 1 {
            source.push_str(&format!(" +{}", job.roots.len() - 1));
        }
        let target = if job.roots.len() == 1 && !job.options.contents_only {
            job.plan
                .as_ref()
                .and_then(|plan| plan.items.first())
                .map(|item| &item.target)
                .unwrap_or(&job.folder)
        } else {
            &job.folder
        };
        format!("{source} → {}", path_at(&job.destination, target))
    }

    pub(super) fn button(
        &self,
        label: &'static str,
        callback: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) -> Button {
        let handle = self.handle.clone();
        Button::new(label, label)
            .size(ButtonSize::Default)
            .label_size(LabelSize::Small)
            .on_click(move |_, window, cx| {
                handle
                    .update(cx, |queue, cx| {
                        callback(queue, window, cx);
                        cx.notify();
                    })
                    .log_err();
            })
    }

    fn scan_button(&self, job: &Job, label: &'static str, options: Options) -> Button {
        let id = job.id;
        let revision = job.revision;
        self.button(label, move |queue, _, cx| {
            if queue
                .jobs
                .iter()
                .any(|job| job.id == id && job.revision == revision && job.options != options)
            {
                queue.scan(id, options, cx);
            }
        })
    }

    fn preview_options(&self, job: &Job) -> AnyElement {
        let options = job.options;
        let id = job.id;
        let revision = job.revision;
        let mut buttons = h_flex().w_full().min_w_0().flex_wrap().gap_2();
        let show_conflicts =
            job.summary.conflicts > 0 || options.compare || options.conflict != Conflict::Skip;
        if show_conflicts {
            let mut policy = h_flex()
                .flex_wrap()
                .gap_1()
                .child(detail(t("Conflicts"), Color::Muted));
            for (conflict, label) in [
                (Conflict::Skip, t("Skip")),
                (Conflict::KeepBoth, t("Keep both")),
                (Conflict::Replace, t("Replace")),
            ] {
                let tint = if conflict == Conflict::Replace {
                    TintColor::Warning
                } else {
                    TintColor::Accent
                };
                policy = policy.child(marked(
                    self.scan_button(
                        job,
                        label,
                        Options {
                            conflict,
                            ..options
                        },
                    ),
                    options.conflict == conflict,
                    tint,
                ));
            }
            buttons = buttons.child(policy);
        }
        if matches!(job.roots.as_slice(), [root] if root.kind == Kind::Directory) {
            buttons = buttons.child(marked(
                self.scan_button(
                    job,
                    t("Folder contents only"),
                    Options {
                        contents_only: !options.contents_only,
                        ..options
                    },
                ),
                options.contents_only,
                TintColor::Accent,
            ));
        }
        if show_conflicts && options.conflict != Conflict::KeepBoth {
            buttons = buttons.child(marked(
                self.scan_button(
                    job,
                    t("Compare content"),
                    Options {
                        compare: !options.compare,
                        ..options
                    },
                ),
                options.compare,
                TintColor::Accent,
            ));
        }
        if job.summary.conflicts > 0 && (!options.compare || options.conflict != Conflict::Replace)
        {
            buttons = buttons.child(
                self.scan_button(
                    job,
                    t("Preview one-way sync"),
                    Options {
                        compare: true,
                        conflict: Conflict::Replace,
                        ..options
                    },
                )
                .start_icon(Icon::new(IconName::Diff).size(IconSize::Small)),
            );
        }
        if job.summary.sensitive > 0 {
            buttons = buttons.child(marked(
                self.scan_button(
                    job,
                    t("Include sensitive files"),
                    Options {
                        include_sensitive: !options.include_sensitive,
                        ..options
                    },
                )
                .color(Color::Warning),
                options.include_sensitive,
                TintColor::Warning,
            ));
        }
        buttons
            .child(marked(
                self.button(t("Save recovery record"), move |queue, _, _| {
                    if let Some(job) = queue.jobs.iter_mut().find(|job| {
                        job.id == id && job.revision == revision && job.stage == Stage::Preview
                    }) {
                        job.recovery = !job.recovery;
                        job.revision = job.revision.wrapping_add(1);
                    }
                }),
                job.recovery,
                TintColor::Accent,
            ))
            .into_any_element()
    }

    fn actions(&self, job: &Job, view: EntityId, standalone: bool) -> AnyElement {
        let id = job.id;
        let mut actions = h_flex().w_full().flex_wrap().gap_2();
        let warning = job.summary.replaced > 0 || job.summary.selected_sensitive > 0;
        let confirm = |label| {
            self.button(label, move |queue, window, cx| {
                queue.confirm(id, window, cx)
            })
            .style(ButtonStyle::Tinted(if warning {
                TintColor::Warning
            } else {
                TintColor::Accent
            }))
            .start_icon(
                Icon::new(if warning {
                    IconName::Warning
                } else {
                    IconName::PlayOutlined
                })
                .size(IconSize::Small)
                .color(if warning {
                    Color::Warning
                } else {
                    Color::Accent
                }),
            )
        };
        let control = job.control.clone();
        let dismiss = self.button(t("Cancel"), move |queue, _, cx| queue.remove(id, cx));
        match job.stage {
            Stage::Scanning | Stage::Running | Stage::Checking => {
                if job.stage == Stage::Running {
                    let signal = control.clone();
                    actions = actions.child(
                        self.button(t("Pause"), move |_, _, _| signal.pause())
                            .disabled(control.stopped()),
                    );
                }
                actions = actions.child(self.button(t("Cancel"), move |_, _, _| control.cancel()));
            }
            Stage::Preview => {
                actions = actions
                    .child(
                        confirm(t("Confirm transfer")).disabled(
                            job.summary.selected == 0
                                || job
                                    .plan
                                    .as_ref()
                                    .and_then(|plan| plan.available)
                                    .is_some_and(|space| space < job.summary.selected_bytes),
                        ),
                    )
                    .child(dismiss);
            }
            Stage::ScanFailed => {
                let options = job.options;
                if options.conflict != Conflict::KeepBoth {
                    actions = actions.child(self.scan_button(
                        job,
                        t("Keep both"),
                        Options {
                            conflict: Conflict::KeepBoth,
                            ..options
                        },
                    ));
                }
                actions = actions
                    .child(self.button(t("Scan again"), move |queue, _, cx| {
                        queue.scan(id, options, cx)
                    }))
                    .child(dismiss);
            }
            Stage::Stopped => {
                if job.summary.check > 0 {
                    actions =
                        actions.child(self.button(t("Check destination"), move |queue, _, cx| {
                            queue.run(id, Operation::Check, cx)
                        }));
                }
                if job.summary.remaining + job.summary.failed > 0 && job.batch.is_some() {
                    if job.summary.remaining > 0 {
                        let label = if job.batch.as_ref().is_some_and(|batch| batch.restored) {
                            t("Review and resume")
                        } else {
                            t("Resume")
                        };
                        actions = actions.child(confirm(label));
                    }
                    if job.summary.failed > 0 {
                        actions = actions.child(self.button(
                            t("Retry failed"),
                            move |queue, window, cx| {
                                queue.confirm_operation(id, Operation::RetryFailed, window, cx);
                            },
                        ));
                    }
                    actions = actions.child(self.button(t("Cancel"), move |queue, _, cx| {
                        queue.run(id, Operation::Cancel, cx)
                    }));
                }
                if !standalone {
                    let destination = job.destination.clone();
                    let folder = job.folder.clone();
                    actions = actions.child(self.button(t("Locate"), move |_, _, cx| {
                        cx.emit(Locate {
                            view,
                            id: destination.clone(),
                            folder: folder.clone(),
                        })
                    }));
                } else if job.destination == "local" {
                    let folder = job.folder.clone();
                    actions =
                        actions.child(self.button(t("Reveal in file manager"), move |_, _, cx| {
                            cx.reveal_path(&folder)
                        }));
                }
                if job.batch.is_some() {
                    actions =
                        actions.child(self.button(t("Export manifest"), move |queue, _, cx| {
                            queue.export(id, cx)
                        }));
                }
                if job.summary.remaining == 0 {
                    actions =
                        actions.child(self.button(t("Clear record"), move |queue, window, cx| {
                            queue.clear_record(id, window, cx)
                        }));
                }
            }
            Stage::Exporting | Stage::Cancelling => {}
        }
        if job.batch.is_some() {
            actions = actions.child(
                self.button(t("Details"), move |queue, _, _| {
                    if let Some(job) = queue.jobs.iter_mut().find(|job| job.id == id) {
                        job.details = !job.details;
                    }
                })
                .aria_expanded(job.details)
                .start_icon(
                    Icon::new(if job.details {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    })
                    .size(IconSize::Small),
                ),
            );
        }
        actions.into_any_element()
    }

    fn row(&self, job: &Job, view: EntityId, standalone: bool, cx: &App) -> AnyElement {
        let (status, color) = job.status();
        let mut row = v_flex()
            .id(job.id)
            .flex_none()
            .gap_1()
            .px_3()
            .py_2()
            .border_t_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Label::new(self.route(job)).truncate_middle()),
                    )
                    .child(detail(status, color)),
            )
            .child(detail(self.paths(job), Color::Muted));
        if let Some(plan) = &job.plan {
            let summary = &job.summary;
            let count = plan.items.len();
            match job.stage {
                Stage::Preview => {
                    if cfg!(windows) && job.destination == "local" {
                        row = row.child(detail(crate::local_staging_notice(), Color::Warning));
                    }
                    let mut stats = vec![
                        format!(
                            "{count} {}",
                            if count == 1 { t("item") } else { t("items") }
                        ),
                        format!(
                            "{} {} · {}",
                            t("Selected"),
                            summary.selected,
                            bytes(summary.selected_bytes)
                        ),
                    ];
                    for (number, label) in [
                        (summary.conflicts, t("Conflicts")),
                        (summary.skipped, t("Skipped")),
                        (summary.sensitive, t("Sensitive")),
                    ] {
                        if number > 0 {
                            stats.push(format!("{label} {number}"));
                        }
                    }
                    if let Some(available) = plan.available {
                        stats.push(format!("{} {}", t("Available"), bytes(available)));
                    }
                    row = row.child(summary_line(stats, summary.replaced));
                    if plan
                        .available
                        .is_some_and(|space| space < summary.selected_bytes)
                    {
                        row =
                            row.child(detail(t("Not enough space for all files"), Color::Warning));
                    }
                    row = row.child(self.preview_options(job));
                    if job.options.compare && job.options.conflict == Conflict::Replace {
                        row = row.child(detail(
                            t("One-way sync · Destination-only files are kept."),
                            Color::Muted,
                        ));
                    }
                }
                Stage::Running => {
                    let confirmed = job.control.confirmed.load(Ordering::Relaxed);
                    if plan.bytes > 0 {
                        row = row.child(ProgressBar::new(
                            "progress",
                            confirmed as f32,
                            plan.bytes as f32,
                            cx,
                        ));
                    }
                    if let Some(item) = plan.items.get(job.control.index.load(Ordering::Relaxed)) {
                        let confirmed = job
                            .control
                            .file_confirmed
                            .load(Ordering::Relaxed)
                            .min(item.source.size);
                        row = row.child(
                            h_flex()
                                .w_full()
                                .gap_2()
                                .child(
                                    div().flex_1().min_w_0().child(
                                        detail(
                                            path_at(&job.destination, &item.target),
                                            Color::Muted,
                                        )
                                        .truncate_middle(),
                                    ),
                                )
                                .when(item.source.kind == Kind::File, |line| {
                                    line.child(detail(
                                        format!(
                                            "{} / {}",
                                            bytes(confirmed),
                                            bytes(item.source.size)
                                        ),
                                        Color::Muted,
                                    ))
                                }),
                        );
                    }
                    row = row.child(detail(job.progress(plan), Color::Muted));
                }
                Stage::Stopped => {
                    let mut results = vec![
                        format!(
                            "{count} {}",
                            if count == 1 { t("item") } else { t("items") }
                        ),
                        format!("{} / {}", bytes(summary.bytes), bytes(plan.bytes)),
                    ];
                    for (number, label) in [
                        (summary.written, t("Write confirmed")),
                        (summary.verified, t("Content verified")),
                        (summary.permission_warnings, t("Review file permissions")),
                        (summary.skipped, t("Skipped")),
                        (summary.failed, t("Failed")),
                        (summary.check, t("Needs verification")),
                        (summary.cancelled, t("Cancelled")),
                    ] {
                        if number > 0 {
                            results.push(format!("{label} {number}"));
                        }
                    }
                    if summary.resumed > 0 {
                        results.push(format!("{} {}", t("Resumed from"), bytes(summary.resumed)));
                    }
                    row = row.child(summary_line(results, summary.replaced));
                    if summary.retained > 0 {
                        row = row.child(detail(
                            format!("{} · {}", t("Review previous temporary files in Details before removing them."), summary.retained),
                            Color::Warning,
                        ));
                    }
                    if summary.partials > 0 {
                        row = row.child(detail(
                            format!(
                                "{} · {}",
                                t("Temporary files listed in Details"),
                                summary.partials
                            ),
                            Color::Warning,
                        ));
                    }
                }
                _ => {}
            }
        } else if job.stage == Stage::Scanning {
            row = row.child(detail(
                format!(
                    "{} {}",
                    job.control.discovered.load(Ordering::Relaxed),
                    t("items found")
                ),
                Color::Muted,
            ));
        }
        row = row
            .when_some(job.error.as_ref(), |row, error| {
                row.child(detail(error.clone(), Color::Error))
            })
            .child(self.actions(job, view, standalone));
        if job.details
            && let Some(batch) = &job.batch
        {
            row = row.child(self.details(job, batch, standalone, cx));
        }
        row.into_any_element()
    }

    pub(crate) fn render_bar(&self, view: EntityId, window: &mut Window, cx: &App) -> AnyElement {
        self.render_queue(view, false, window, cx)
    }

    pub(super) fn render_queue(
        &self,
        view: EntityId,
        standalone: bool,
        window: &mut Window,
        cx: &App,
    ) -> AnyElement {
        let expanded = self.expanded || standalone;
        let mut header = h_flex().flex_none().px_2().py_1().gap_2();
        if standalone {
            header = header.child(Label::new(t("Transfer queue")));
        } else {
            header = header.child(
                self.button(t("Transfer queue"), |queue, _, _| {
                    queue.expanded = !queue.expanded
                })
                .start_icon(
                    Icon::new(if expanded {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    })
                    .size(IconSize::Small),
                ),
            );
        }
        header = header.child(detail(self.jobs.len().to_string(), Color::Muted));
        header = header.child(self.status_label());
        let mut queue = v_flex()
            .id("server-transfer-drawer")
            .w_full()
            .bg(cx.theme().colors().panel_background)
            .when(standalone, |queue| queue.flex_1().min_h_0())
            .when(!standalone, |queue| {
                queue
                    .flex_none()
                    .border_t_1()
                    .border_color(cx.theme().colors().border)
            })
            .child(header);
        if expanded {
            let mut body = v_flex()
                .id("server-transfer-jobs")
                .overflow_y_scroll()
                .when(standalone, |body| body.flex_1().min_h_0())
                .when(!standalone, |body| {
                    body.max_h((window.viewport_size().height * 0.35).min(px(300.)))
                });
            if let Some(notice) = &self.notice {
                body = body.child(
                    div()
                        .px_3()
                        .py_1()
                        .child(detail(notice.clone(), Color::Warning)),
                );
            }
            if self.jobs.is_empty() {
                body = body.child(
                    div()
                        .px_3()
                        .py_2()
                        .child(detail(t("No transfers"), Color::Muted)),
                );
            }
            body = body.children(
                self.jobs
                    .iter()
                    .map(|job| self.row(job, view, standalone, cx)),
            );
            queue = queue.child(body);
        }
        queue.into_any_element()
    }
}
