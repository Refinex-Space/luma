use super::*;
use collections::{HashMap, hash_map::Entry};
use editor::{HighlightKey, MultiBuffer, multibuffer_context_lines};
use gpui::TaskExt as _;
use language::Capability;
use util::ResultExt as _;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Operation {
    Open,
    Selected,
    All,
}

struct Target {
    file: FoundFile,
    ranges: Vec<Range<usize>>,
}

fn check_structural_files(
    targets: &[Target],
    inputs: &structural::Inputs,
    project: &Project,
    cx: &App,
) -> impl Future<Output = Result<(), SharedString>> + use<> {
    let fs = project.fs().clone();
    let mut revisions = HashMap::default();
    let files = targets
        .iter()
        .map(|target| {
            let file = target.file.snapshot.file()?;
            let path = project::ProjectPath::from_file(file.as_ref(), cx);
            if let Entry::Vacant(slot) = revisions.entry(path.worktree_id) {
                slot.insert(
                    inputs
                        .current_revision(path.worktree_id, project, cx)?
                        .clone(),
                );
            }
            let entry = project.entry_for_path(&path, cx)?;
            Some((
                project.absolute_path(&path, cx)?,
                entry.inode,
                entry.mtime,
                entry.size,
            ))
        })
        .collect::<Option<Vec<_>>>();
    let stale = ui::t("Files changed. Refresh the search.");
    let readonly = ui::t("Read-only or conflicting files. No replacements made.");
    async move {
        // A rename and recreation can finish before the watcher updates the
        // buffer. Check the actual targets after preparing the excerpts.
        let mut checks = futures::stream::iter(files.ok_or(stale)?)
            .map(|(path, inode, mtime, size)| {
                let fs = fs.clone();
                async move {
                    let metadata = fs.metadata(&path).await.map_err(|_| stale)?.ok_or(stale)?;
                    if metadata.is_dir
                        || metadata.is_fifo
                        || metadata.is_symlink
                        || metadata.inode != inode
                        || Some(metadata.mtime) != mtime
                        || metadata.len != size
                    {
                        return Err(stale);
                    }
                    if !metadata.is_writable {
                        return Err(readonly);
                    }
                    Ok(())
                }
            })
            .buffer_unordered(8);
        while let Some(result) = checks.next().await {
            result?;
        }
        // The repository scan can lag a checkout even when every target is unchanged.
        for revision in revisions.into_values() {
            revision
                .verify_checkout(fs.as_ref())
                .await
                .map_err(|error| SharedString::from(ui::t(&error.to_string())))?;
        }
        Ok(())
    }
}

type Edit = (Range<multi_buffer::Anchor>, Arc<str>);

pub(super) struct Resume {
    // The buffer store holds weak references. Keep the actual documents alive
    // across the rescan, so an unopened result cannot lose its exclusions.
    excluded: HashMap<Entity<Buffer>, HashSet<Range<usize>>>,
    next: Option<(Entity<Buffer>, Range<usize>)>,
}

impl Resume {
    pub(super) fn restore(&self, results: &mut Results, start: usize) -> Option<usize> {
        let mut selected = None;
        for (index, hit) in results.hits.iter_mut().enumerate().skip(start) {
            let Some(file) = results.files.get(hit.file) else {
                continue;
            };
            if self
                .excluded
                .get(&file.buffer)
                .is_some_and(|ranges| ranges.contains(&hit.range))
            {
                hit.excluded = true;
                results.excluded += 1;
            }
            if self
                .next
                .as_ref()
                .is_some_and(|(buffer, range)| *buffer == file.buffer && *range == hit.range)
            {
                selected = Some(index);
            }
        }
        selected
    }
}

impl FindDialog {
    fn structural_targets_current(&self, operation: Operation, cx: &App) -> bool {
        if self.context != SearchContext::Structural {
            return true;
        }
        let Some(inputs) = &self.structural_inputs else {
            return false;
        };
        if self.pattern_input(cx).is_err() {
            return false;
        }
        let open = self.open_buffers(cx);
        let mut previous = None;
        for hit in self.included_hits(operation) {
            if previous == Some(hit.file) {
                continue;
            }
            let Some(file) = self.results.files.get(hit.file) else {
                return false;
            };
            if !file.current(cx)
                || !self.structural_current(file, cx)
                || ((self.scope == Scope::Open || inputs.was_open(file))
                    && !open.contains(&file.buffer))
            {
                return false;
            }
            previous = Some(hit.file);
        }
        true
    }

    fn check_targets(
        &mut self,
        operation: Operation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.filter.is_some() && !self.structural_targets_current(operation, cx) {
            self.invalidate_structural_results(window, cx);
            return false;
        }
        self.can_run(operation, cx)
    }

    pub(super) fn replacement_query(&self, cx: &App) -> Option<SearchQuery> {
        Some(
            self.filter
                .as_ref()?
                .query
                .clone()
                .with_replacement(self.replacement.read(cx).text(cx))
                .with_preserve_case(
                    self.preserve_case && self.context != SearchContext::Structural,
                ),
        )
    }

    pub(super) fn can_run(&self, operation: Operation, cx: &App) -> bool {
        if self.applying.is_some() || self.results.hits.is_empty() || self.filter.is_none() {
            return false;
        }
        if self.context == SearchContext::Structural
            && (self.structural_inputs.is_none()
                || !structural::available(self.project.read(cx), cx)
                || (self.confirming && operation != Operation::All))
        {
            return false;
        }
        if operation == Operation::Open {
            return matches!(
                self.phase,
                Phase::Ready | Phase::Limited | Phase::Incomplete | Phase::Cancelled
            ) && (!self.replace || self.results.hits.len() > self.results.excluded);
        }
        if !self.replace || self.phase != Phase::Ready || self.project.read(cx).is_read_only(cx) {
            return false;
        }
        match operation {
            Operation::Selected => self
                .results
                .selected()
                .is_some_and(|(file, hit)| !hit.excluded && !file.buffer.read(cx).read_only()),
            Operation::All => self.results.hits.len() > self.results.excluded,
            Operation::Open => false,
        }
    }

    fn included_hits(&self, operation: Operation) -> impl Iterator<Item = &Hit> {
        self.results
            .hits
            .iter()
            .enumerate()
            .filter_map(move |(index, hit)| {
                ((!self.replace || !hit.excluded)
                    && (operation != Operation::Selected || index == self.results.selected))
                    .then_some(hit)
            })
    }

    fn targets(&self, operation: Operation) -> Vec<Target> {
        let mut targets = Vec::<Target>::new();
        let mut previous = None;
        for hit in self.included_hits(operation) {
            if previous != Some(hit.file) {
                let Some(file) = self.results.files.get(hit.file) else {
                    return Vec::new();
                };
                targets.push(Target {
                    file: file.clone(),
                    ranges: Vec::new(),
                });
                previous = Some(hit.file);
            }
            if let Some(target) = targets.last_mut() {
                target.ranges.push(hit.range.clone());
            }
        }
        targets
    }

    pub(super) fn pin_results(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.check_targets(Operation::Open, window, cx) {
            return;
        }
        if self.context == SearchContext::Structural {
            self.execute(Operation::Open, window, cx);
            return;
        }
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let targets = self.targets(Operation::Open);
        if targets.iter().any(|target| !target.file.current(cx)) {
            self.error = Some(ui::t("Files changed. Refresh the search.").into());
            cx.notify();
            return;
        }
        let files = targets
            .into_iter()
            .map(|target| {
                let snapshot = target.file.snapshot;
                let ranges = target
                    .ranges
                    .into_iter()
                    .map(|range| {
                        snapshot.anchor_after(range.start)..snapshot.anchor_before(range.end)
                    })
                    .collect();
                (target.file.buffer, ranges)
            })
            .collect();
        let preset = self.preset(cx);
        cx.emit(DismissEvent);
        window.defer(cx, move |window, cx| {
            workspace.update(cx, |workspace, cx| {
                crate::find_panel::show_results(workspace, preset, files, window, cx);
            });
        });
    }

    pub(super) fn run(
        &mut self,
        operation: Operation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.check_targets(operation, window, cx) {
            return;
        }
        if operation == Operation::All {
            self.confirming = true;
            window.focus(&self.confirmation_focus, cx);
            cx.notify();
            return;
        }
        self.execute(operation, window, cx);
    }

    pub(super) fn confirm_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.confirming && self.check_targets(Operation::All, window, cx) {
            self.confirming = false;
            window.focus(&self.query.focus_handle(cx), cx);
            self.execute(Operation::All, window, cx);
        }
    }

    fn execute(&mut self, operation: Operation, window: &mut Window, cx: &mut Context<Self>) {
        self.error = None;
        let Some(query) = self.replacement_query(cx) else {
            return;
        };
        let Some(filter) = self.filter.as_ref() else {
            return;
        };
        if filter.input != self.query.read(cx).text(cx) {
            self.schedule(window, cx);
            return;
        }
        let pattern = filter.pattern.clone();
        let targets = self.targets(operation);
        if targets.is_empty() {
            return;
        }
        let generation = self.generation;
        let disk_check = if pattern.is_some() && operation != Operation::Open {
            let Some(inputs) = self.structural_inputs.as_ref() else {
                self.invalidate_structural_results(window, cx);
                return;
            };
            Some(check_structural_files(
                &targets,
                inputs,
                self.project.read(cx),
                cx,
            ))
        } else {
            None
        };
        let title = format!(
            "{} · {}",
            if operation == Operation::Open {
                ui::t("Find in Files")
            } else {
                ui::t("Replace in Files")
            },
            filter.input.lines().next().unwrap_or_default()
        );
        let capability = if operation == Operation::Open {
            Capability::ReadOnly
        } else {
            Capability::ReadWrite
        };
        let excerpts = cx.new(|_| MultiBuffer::new(capability).with_title(title));
        let lines = multibuffer_context_lines(cx);
        let query = Arc::new(query);
        self.applying = Some(cx.spawn_in(window, async move |dialog, cx| {
            let result = async {
                let executor = cx.background_executor().clone();
                let concurrency = executor.num_cpus().clamp(1, 8);
                // Keep the results in path order, but let workers revalidate the next files
                // while the foreground installs excerpts. Dropping this stream cancels its tasks.
                let mut prepared = futures::stream::iter(&targets)
                    .map(|target| {
                        let snapshot = target.file.snapshot.clone();
                        let ranges = target.ranges.clone();
                        let query = query.clone();
                        let pattern = pattern.clone();
                        let task = executor.spawn(async move {
                            let replacements = if operation == Operation::Open {
                                vec![Arc::<str>::from(""); ranges.len()]
                            } else if let Some(pattern) = pattern {
                                pattern
                                    .replacements(
                                        &snapshot,
                                        &ranges,
                                        query.replacement().unwrap_or_default(),
                                    )
                                    .map_err(|_| anyhow::anyhow!(structural::replacement_error()))?
                            } else {
                                prepare_replacements(&snapshot, &query, &ranges).await?
                            };
                            let anchors = ranges
                                .into_iter()
                                .map(|range| snapshot.anchor_range_outside(range))
                                .collect();
                            anyhow::Ok((anchors, replacements))
                        });
                        async move { (&target.file, task.await) }
                    })
                    .buffered(concurrency);
                let mut edits = Vec::new();
                while let Some((file, prepared)) = prepared.next().await {
                    let (ranges, replacements) = prepared?;
                    let mapped = excerpts
                        .update(cx, |excerpts, cx| {
                            anyhow::ensure!(
                                file.current(cx),
                                "{}",
                                ui::t("Files changed. Refresh the search.")
                            );
                            Ok::<_, anyhow::Error>(excerpts.set_anchored_excerpts_for_path(
                                file.key.clone(),
                                file.buffer.clone(),
                                ranges,
                                lines,
                                cx,
                            ))
                        })?
                        .await;
                    anyhow::ensure!(
                        mapped.len() == replacements.len(),
                        "{}",
                        ui::t("Files changed. Refresh the search.")
                    );
                    edits.extend(mapped.into_iter().zip(replacements));
                }
                anyhow::Ok(edits)
            }
            .await;
            let disk_result = match disk_check {
                Some(check) if result.is_ok() => check.await,
                _ => Ok(()),
            };
            dialog
                .update_in(cx, |dialog, window, cx| {
                    if dialog.generation != generation || dialog.applying.is_none() {
                        return;
                    }
                    dialog.applying.take();
                    if let Err(message) = disk_result {
                        dialog.invalidate_structural_results(window, cx);
                        dialog.error = Some(message);
                        return;
                    }
                    let result = result.and_then(|edits| {
                        dialog.apply(operation, targets, excerpts, edits, window, cx)
                    });
                    if let Err(error) = result {
                        if !dialog.structural_targets_current(operation, cx) {
                            dialog.invalidate_structural_results(window, cx);
                        }
                        dialog.error = Some(error.to_string().into());
                    }
                    cx.notify();
                })
                .log_err();
        }));
        cx.notify();
    }

    fn apply(
        &mut self,
        operation: Operation,
        targets: Vec<Target>,
        excerpts: Entity<MultiBuffer>,
        edits: Vec<Edit>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        let Some(workspace) = self.workspace.upgrade() else {
            return Ok(());
        };
        let writing = operation != Operation::Open;
        let stale = ui::t("Files changed. Refresh the search.");
        let readonly = ui::t("Read-only or conflicting files. No replacements made.");
        let open: HashSet<_> = self
            .open_buffers(cx)
            .into_iter()
            .map(|buffer| buffer.entity_id())
            .collect();
        let previous = self.filter.as_ref().ok_or_else(|| anyhow::anyhow!(stale))?;
        let filter = self.build_filter(previous.pattern.clone(), cx)?;
        anyhow::ensure!(filter.input == previous.input, "{stale}");
        if let Some(pattern) = &filter.pattern {
            let (language, _) = self
                .pattern_input(cx)?
                .ok_or_else(|| anyhow::anyhow!(stale))?;
            anyhow::ensure!(Arc::ptr_eq(pattern.language(), &language), "{stale}");
        }
        anyhow::ensure!(
            !writing || !self.project.read(cx).is_read_only(cx),
            "{readonly}"
        );
        // A failed last file must not leave the earlier files modified. Nothing
        // below this preflight yields to another edit before the transaction.
        for target in &targets {
            let file = &target.file;
            let buffer = file.buffer.read(cx);
            anyhow::ensure!(
                file.current(cx) && self.structural_current(file, cx) && filter.includes(&file.key),
                "{stale}"
            );
            if self.context != SearchContext::Anywhere {
                anyhow::ensure!(
                    file.snapshot.syntax_update_count() == buffer.snapshot().syntax_update_count(),
                    "{stale}"
                );
            }
            if self.scope == Scope::Open
                || file.key.sort_prefix.is_none()
                || self
                    .structural_inputs
                    .as_ref()
                    .is_some_and(|inputs| inputs.was_open(file))
            {
                anyhow::ensure!(open.contains(&file.buffer.entity_id()), "{stale}");
            }
            if let Some(file) = buffer.file() {
                if writing {
                    let path = project::ProjectPath::from_file(file.as_ref(), cx);
                    // The read-only patterns can change while confirmation is
                    // open, long after the project's buffer capability was set.
                    let settings = project::WorktreeSettings::get(Some((&path).into()), cx);
                    let protected = if path.path.is_empty() {
                        settings.is_std_path_read_only(&file.full_path(cx))
                    } else {
                        settings.is_path_read_only(&path.path)
                    };
                    anyhow::ensure!(!protected, "{readonly}");
                    anyhow::ensure!(
                        self.context != SearchContext::Structural
                            || project::symbol_index::can_inspect_source(
                                self.project.read(cx),
                                &path,
                                true,
                                cx
                            ),
                        "{readonly}"
                    );
                }
                let tree = self
                    .project
                    .read(cx)
                    .worktree_for_id(file.worktree_id(cx), cx)
                    .ok_or_else(|| anyhow::anyhow!("{stale}"))?;
                anyhow::ensure!(
                    tree.read(cx).is_visible() || filter.query.is_opened_only(),
                    "{stale}"
                );
                if !filter.query.include_ignored() {
                    anyhow::ensure!(!tree.read(cx).is_path_ignored(file.path()), "{stale}");
                }
            }
            anyhow::ensure!(
                !writing || (!buffer.read_only() && !buffer.has_conflict()),
                "{readonly}"
            );
        }
        let (transaction, highlights) = if writing {
            anyhow::ensure!(!excerpts.read(cx).read_only(), "{readonly}");
            let history = (!self.project.read(cx).fs().is_fake()).then(|| {
                targets
                    .iter()
                    .map(|target| {
                        let buffer = &target.file.buffer;
                        (buffer.clone(), buffer.read(cx).text_snapshot())
                    })
                    .collect()
            });
            // Stop observing the original versions before publishing our own edits.
            self.structural_inputs = None;
            // The result view has no selections or display state to preserve yet.
            // Attach it after committing, so it need not lay out both versions.
            let transaction = excerpts.update(cx, |excerpts, cx| {
                excerpts.finalize_last_transaction(cx);
                excerpts.start_transaction(cx);
                excerpts.edit(edits, None, cx);
                let transaction = excerpts.end_transaction(cx);
                excerpts.finalize_last_transaction(cx);
                transaction
            });
            if transaction.is_some()
                && let Some(changes) = history
            {
                self.project
                    .update(cx, |project, cx| {
                        project.record_buffer_history(
                            project::local_history::HistorySource::Replace,
                            changes,
                            cx,
                        )
                    })
                    .detach_and_log_err(cx);
            }
            (transaction, Vec::new())
        } else {
            (
                None,
                edits
                    .into_iter()
                    .map(|(range, _)| range)
                    .collect::<Vec<_>>(),
            )
        };
        if operation == Operation::Selected {
            if let Some(target) = targets.first() {
                workspace.update(cx, |workspace, cx| {
                    workspace.open_project_item::<Editor>(
                        None,
                        target.file.buffer.clone(),
                        false,
                        false,
                        true,
                        false,
                        window,
                        cx,
                    );
                });
            }
            let resume = self.resume_after_edit(cx);
            self.schedule_with_resume(Some(resume), window, cx);
        } else {
            cx.emit(DismissEvent);
            window.defer(cx, move |window, cx| {
                workspace.update(cx, |workspace, cx| {
                    let editor = cx.new(|cx| {
                        let mut editor = Editor::for_multibuffer(
                            excerpts,
                            Some(workspace.project().clone()),
                            window,
                            cx,
                        );
                        if let Some(transaction) = transaction {
                            editor.record_initial_transaction(transaction);
                        }
                        if !highlights.is_empty() {
                            editor.highlight_background(
                                HighlightKey::Editor,
                                &highlights,
                                |_, theme| theme.colors().search_match_background,
                                cx,
                            );
                        }
                        editor
                    });
                    workspace.add_item_to_active_pane(Box::new(editor), None, true, window, cx);
                });
            });
        }
        Ok(())
    }

    fn resume_after_edit(&self, cx: &App) -> Resume {
        let mut excluded = HashMap::<_, HashSet<_>>::default();
        let mut next = None;
        for (index, hit) in self.results.hits.iter().enumerate() {
            if !hit.excluded && (index <= self.results.selected || next.is_some()) {
                continue;
            }
            let Some(file) = self.results.files.get(hit.file) else {
                continue;
            };
            let snapshot = file.buffer.read(cx).text_snapshot();
            let start = snapshot.summary_for_anchor(&file.snapshot.anchor_after(hit.range.start));
            let end = snapshot.summary_for_anchor(&file.snapshot.anchor_before(hit.range.end));
            if hit.excluded {
                excluded
                    .entry(file.buffer.clone())
                    .or_default()
                    .insert(start..end);
            } else {
                next = Some((file.buffer.clone(), start..end));
            }
        }
        Resume { excluded, next }
    }
}

async fn prepare_replacements(
    snapshot: &BufferSnapshot,
    query: &SearchQuery,
    ranges: &[Range<usize>],
) -> anyhow::Result<Vec<Arc<str>>> {
    // The stream yields anchors, not the version that produced them. Even a
    // literal hit can have changed between the worker scan and delivery.
    let matches = query
        .try_search_with_limit(snapshot, None, Search::MAX_SEARCH_RESULT_RANGES + 1)
        .await?;
    let mut candidates = matches.iter().peekable();
    let mut edits = Vec::with_capacity(ranges.len());
    let text = query
        .replacement_requires_context()
        .then(|| snapshot.text());
    let literal = query.replacement().map(Arc::<str>::from);
    for range in ranges {
        while candidates
            .peek()
            .is_some_and(|candidate| candidate.start < range.start)
        {
            candidates.next();
        }
        anyhow::ensure!(
            candidates.next() == Some(range),
            "{}",
            ui::t("Files changed. Refresh the search.")
        );
        let replacement = if let Some(text) = &text {
            query
                .replacement_for(text, range.clone())
                .map(|value| Arc::<str>::from(value.as_ref()))
        } else {
            literal.clone()
        };
        edits.push(replacement.ok_or_else(|| anyhow::anyhow!(ui::t("Invalid replacement")))?);
    }
    Ok(edits)
}

impl FindDialog {
    pub(super) fn update_replacement_preview(&mut self, cx: &mut Context<Self>) {
        self.preview_task.take();
        self.replacement_preview = None;
        if !self.replace {
            return;
        }
        let Some((file, hit)) = self.results.selected() else {
            return;
        };
        if self.context == SearchContext::Structural
            && (!file.current(cx) || !self.structural_current(file, cx))
        {
            return;
        }
        let Some(query) = self.replacement_query(cx) else {
            return;
        };
        let range = hit.range.clone();
        let generation = self.generation;
        let selected = self.results.selected;
        let snapshot = file.snapshot.clone();
        let pattern = self
            .filter
            .as_ref()
            .and_then(|filter| filter.pattern.clone());
        self.preview_task = Some(cx.spawn(async move |dialog, cx| {
            let pair = cx
                .background_spawn(async move {
                    let preview = |text: &str| {
                        if text.is_empty() {
                            return SharedString::from("∅");
                        }
                        let mut short = text
                            .chars()
                            .take(100)
                            .collect::<String>()
                            .replace('\n', " ↵ ");
                        if text.chars().nth(100).is_some() {
                            short.push('…');
                        }
                        short.into()
                    };
                    if let Some(pattern) = pattern {
                        let before: String = snapshot.text_for_range(range.clone()).collect();
                        let result = pattern.replacements(
                            &snapshot,
                            std::slice::from_ref(&range),
                            query.replacement().unwrap_or_default(),
                        );
                        return Some((
                            preview(&before),
                            match result {
                                Ok(values) => preview(values.first()?),
                                Err(_) => ui::t("Invalid structural replacement").into(),
                            },
                        ));
                    }
                    if query.is_regex() {
                        let text = snapshot.text();
                        let replacement = query.replacement_for(&text, range.clone())?;
                        Some((preview(text.get(range)?), preview(&replacement)))
                    } else {
                        let text: String = snapshot.text_for_range(range).collect();
                        let replacement = query.replacement_for(&text, 0..text.len())?;
                        Some((preview(&text), preview(&replacement)))
                    }
                })
                .await;
            dialog
                .update(cx, |dialog, cx| {
                    if generation != dialog.generation
                        || selected != dialog.results.selected
                        || (dialog.context == SearchContext::Structural
                            && dialog.results.selected().is_none_or(|(file, _)| {
                                !file.current(cx) || !dialog.structural_current(file, cx)
                            }))
                    {
                        return;
                    }
                    dialog.replacement_preview = pair;
                    cx.notify();
                })
                .log_err();
        }));
    }
}
