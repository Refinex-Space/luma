use anyhow::{Context as _, Result, ensure};
use editor::{
    Editor, EditorEvent, HighlightKey, RowExt, RowHighlightOptions, SelectionEffects,
    display_map::ToDisplayPoint, scroll::Autoscroll,
};
use git::repository::{MergeInputs, RepoPath};
use gpui::{
    App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable, PromptButton,
    PromptLevel, SharedString, Task, WeakEntity, Window, container_query,
};
use language::{Anchor, Buffer, BufferSnapshot, Capability, OffsetRangeExt as _};
use project::{
    ConflictSet, Project, ProjectPath,
    git_store::{Repository, RepositoryState},
};
use std::{ops::Range, sync::Arc};
use ui::{Divider, Tooltip, prelude::*};
use util::ResultExt as _;
use workspace::{
    Item, Workspace,
    item::{ItemEvent, SaveOptions},
    notifications::NotifyTaskExt as _,
};

fn validate_repository(
    project: &Entity<Project>,
    repository: &Entity<Repository>,
    path: &RepoPath,
    cx: &App,
) -> Result<ProjectPath> {
    let project = project.read(cx);
    let repo = repository.read(cx);
    ensure!(
        project.is_local()
            && !project.is_shared()
            && !project.is_via_collab()
            && !project.is_read_only(cx)
            && repo.is_trusted(),
        ui::t("Requires a writable local project")
    );
    ensure!(
        project.active_repository(cx).as_ref() == Some(repository),
        ui::t("Active repository changed. Reopen the menu.")
    );
    let project_path = repo
        .repo_path_to_project_path(path, cx)
        .context(ui::t("Conflict file changed. Reopen the merge editor."))?;
    ensure!(
        repo.status_for_path(path)
            .is_some_and(|entry| entry.status.is_conflicted())
            && project
                .git_store()
                .read(cx)
                .repository_and_path_for_project_path(&project_path, cx)
                .is_some_and(|(owner, mapped)| owner == *repository && mapped == *path),
        ui::t("Conflict file changed. Reopen the merge editor.")
    );
    Ok(project_path)
}

fn load_inputs(
    repository: &Entity<Repository>,
    path: RepoPath,
    cx: &mut App,
) -> Task<Result<MergeInputs>> {
    let job = repository.update(cx, |repo, _| {
        repo.send_job("merge_inputs", None, move |state, _| async move {
            let RepositoryState::Local(local) = state else {
                anyhow::bail!("Local repository required")
            };
            local.backend.merge_inputs(path).await
        })
    });
    cx.spawn(async move |_| {
        job.await?.map_err(|_| {
            anyhow::anyhow!(ui::t(
                "Cannot compare both text versions. Open the file to resolve it manually."
            ))
        })
    })
}

pub(crate) fn open(
    repository: Entity<Repository>,
    path: RepoPath,
    workspace: WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) -> Task<Result<()>> {
    window.spawn(cx, async move |cx| {
        let workspace = workspace.upgrade().context(ui::t("Workspace closed"))?;
        let (project, project_path, source, inputs) = cx.update(|window, cx| -> Result<_> {
            let project = workspace.read(cx).project().clone();
            let project_path = validate_repository(&project, &repository, &path, cx)?;
            let existing = workspace
                .read(cx)
                .items_of_type::<MergeEditor>(cx)
                .find(|view| {
                    view.read(cx).target.repository == repository
                        && view.read(cx).target.path == path
                        && !view.read(cx).applied
                });
            if let Some(existing) = existing {
                workspace.update(cx, |workspace, cx| {
                    workspace.activate_item(&existing, true, true, window, cx)
                });
                return Ok((project, project_path, None, None));
            }
            let buffer = project.update(cx, |project, cx| {
                project.open_buffer(project_path.clone(), cx)
            });
            let inputs = load_inputs(&repository, path.clone(), cx);
            Ok((project, project_path, Some(buffer), Some(inputs)))
        })??;
        let (Some(source), Some(inputs)) = (source, inputs) else {
            return Ok(());
        };
        let source = source.await?;
        let inputs = inputs.await?;
        let target = cx.update(|_, cx| {
            MergeTarget::capture(
                &project,
                &repository,
                &source,
                &path,
                &project_path,
                &inputs,
                cx,
            )
        })??;
        let plan = cx
            .background_spawn({
                let original = target.original.clone();
                let inputs = inputs.clone();
                async move { MergePlan::parse(&original, &inputs) }
            })
            .await?;
        cx.update(|window, cx| -> Result<()> {
            target.validate(cx)?;
            let existing = workspace
                .read(cx)
                .items_of_type::<MergeEditor>(cx)
                .find(|view| {
                    view.read(cx).target.repository == repository
                        && view.read(cx).target.path == path
                        && !view.read(cx).applied
                });
            if let Some(existing) = existing {
                workspace.update(cx, |workspace, cx| {
                    workspace.activate_item(&existing, true, true, window, cx)
                });
                return Ok(());
            }
            let view = cx.new(|cx| {
                MergeEditor::new(target, inputs, plan, workspace.downgrade(), window, cx)
            });
            workspace.update(cx, |workspace, cx| {
                workspace.add_item_to_active_pane(Box::new(view.clone()), None, true, window, cx);
                let pane = workspace.active_pane();
                let viewport = window.viewport_size();
                if (viewport.width < window.rem_size() * 68.
                    || viewport.height < window.rem_size() * 46.)
                    && !pane.read(cx).is_zoomed()
                {
                    view.update(cx, |view, _| view.zoomed_for_merge = Some(pane.downgrade()));
                    pane.update(cx, |pane, cx| pane.zoom_in(&workspace::ZoomIn, window, cx));
                }
            });
            Ok(())
        })?
    })
}

struct MergeTarget {
    repository: Entity<Repository>,
    project: Entity<Project>,
    path: RepoPath,
    project_path: ProjectPath,
    source: Entity<Buffer>,
    original: BufferSnapshot,
    branch: Option<SharedString>,
}

impl MergeTarget {
    fn capture(
        project: &Entity<Project>,
        repository: &Entity<Repository>,
        source: &Entity<Buffer>,
        path: &RepoPath,
        project_path: &ProjectPath,
        inputs: &MergeInputs,
        cx: &App,
    ) -> Result<Self> {
        let target = Self {
            project: project.clone(),
            repository: repository.clone(),
            path: path.clone(),
            project_path: project_path.clone(),
            source: source.clone(),
            original: source.read(cx).snapshot(),
            branch: repository
                .read(cx)
                .branch
                .as_ref()
                .map(|branch| branch.ref_name.clone()),
        };
        target.validate(cx)?;
        ensure!(
            target.original.text() == inputs.working.as_ref(),
            ui::t("Conflict file changed. Reopen the merge editor.")
        );
        Ok(target)
    }

    fn validate(&self, cx: &App) -> Result<()> {
        let current = validate_repository(&self.project, &self.repository, &self.path, cx)?;
        let buffer = self.source.read(cx);
        ensure!(
            self.project_path == current
                && !buffer.read_only()
                && buffer.capability().editable()
                && buffer.file().is_some_and(|file| file.disk_state().exists()
                    && file.worktree_id(cx) == current.worktree_id
                    && file.path() == &current.path)
                && self
                    .project
                    .read(cx)
                    .git_store()
                    .read(cx)
                    .repository_and_path_for_buffer_id(buffer.remote_id(), cx)
                    .is_some_and(|(owner, path)| owner == self.repository && path == self.path)
                && self
                    .repository
                    .read(cx)
                    .branch
                    .as_ref()
                    .map(|branch| &branch.ref_name)
                    == self.branch.as_ref()
                && !buffer.has_conflict()
                && !buffer.is_dirty()
                && &buffer.version() == self.original.version(),
            ui::t("Conflict file changed. Reopen the merge editor.")
        );
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Choice {
    Ours,
    Theirs,
    Both,
    Manual,
}

struct Block {
    ours: String,
    theirs: String,
    base: Option<String>,
    before: Range<usize>,
    after: Range<usize>,
    ancestor: Range<usize>,
    draft: Range<usize>,
}

struct MergePlan {
    text: String,
    blocks: Vec<Block>,
}

fn marker(line: &str) -> bool {
    line.starts_with("<<<<<<< ")
        || line.starts_with(">>>>>>> ")
        || line.starts_with("||||||| ")
        || line == "======="
}

fn locate(side: &str, section: &str, at: usize, from: &mut usize) -> Option<Range<usize>> {
    let start = (*from).min(side.len());
    let start = if section.is_empty() {
        let offset = side.floor_char_boundary(at.min(side.len()).max(start));
        side.get(start..offset)?
            .rfind('\n')
            .map_or(start, |last| start + last + 1)
    } else {
        let needle = section.strip_suffix('\n').unwrap_or(section);
        let mut closest = None;
        if let Some(tail) = side.get(start..) {
            for (offset, _) in tail.match_indices(needle) {
                let offset = start + offset;
                let end = offset + needle.len();
                if (offset != 0 && side.as_bytes().get(offset - 1) != Some(&b'\n'))
                    || (end != side.len() && side.as_bytes().get(end) != Some(&b'\n'))
                    || offset == side.len()
                {
                    continue;
                }
                if closest.is_none_or(|prior: usize| offset.abs_diff(at) < prior.abs_diff(at)) {
                    closest = Some(offset);
                }
                if offset >= at {
                    break;
                }
            }
        }
        // Never offer to accept text edited inside the conflict markers
        // when the corresponding index pane would show something else.
        closest?
    };
    let end = side.floor_char_boundary(start.saturating_add(section.len()).min(side.len()));
    *from = end;
    Some(start..end)
}

impl MergePlan {
    fn parse(source: &BufferSnapshot, inputs: &MergeInputs) -> Result<Self> {
        let conflicts = ConflictSet::parse(&source.text);
        let invalid = ui::t("Unrecognized conflict markers. Resolve this file manually.");
        ensure!(!conflicts.conflicts.is_empty(), invalid);
        let original = &inputs.working;
        let mut result = String::new();
        let mut blocks = Vec::new();
        let (mut cursor, mut before, mut after, mut ancestor) = (0, 0, 0, 0);
        for region in conflicts.conflicts.iter() {
            let range = region.range.to_offset(source);
            let prefix = original.get(cursor..range.start).context(invalid)?;
            ensure!(!prefix.lines().any(marker), invalid);
            result.push_str(prefix);
            let section = |anchors: &Range<Anchor>| -> Result<String> {
                let value = original.get(anchors.to_offset(source)).context(invalid)?;
                ensure!(!value.lines().any(marker), invalid);
                Ok(value.to_owned())
            };
            let ours = section(&region.ours)?;
            let theirs = section(&region.theirs)?;
            let base = region.base.as_ref().map(section).transpose()?;
            let start = result.len();
            // Only the marked ranges are substituted. Git has already merged
            // non-overlapping edits elsewhere in the working copy.
            result.push_str(base.as_ref().unwrap_or(&ours));
            blocks.push(Block {
                before: locate(&inputs.ours, &ours, start, &mut before).context(invalid)?,
                after: locate(&inputs.theirs, &theirs, start, &mut after).context(invalid)?,
                ancestor: locate(
                    inputs.base.as_deref().unwrap_or_default(),
                    base.as_deref().unwrap_or_default(),
                    start,
                    &mut ancestor,
                )
                .context(invalid)?,
                ours,
                theirs,
                base,
                draft: start..result.len(),
            });
            cursor = range.end;
        }
        let suffix = original.get(cursor..).context(invalid)?;
        ensure!(!suffix.lines().any(marker), invalid);
        result.push_str(suffix);
        Ok(Self {
            text: result,
            blocks,
        })
    }
}

struct MergePane {
    buffer: Entity<Buffer>,
    editor: Entity<Editor>,
}

struct CurrentBlock;

fn changed_spans(texts: [&str; 3]) -> [Range<usize>; 3] {
    let [left, center, right] = texts;
    let shared = |((a, b), c): &((char, char), char)| a == b && b == c;
    let prefix = left
        .chars()
        .zip(center.chars())
        .zip(right.chars())
        .take_while(shared)
        .map(|((character, _), _)| character.len_utf8())
        .sum::<usize>();
    // Limit the suffix to what is left on *each* side. An empty side can
    // otherwise make an insertion look like an empty replacement.
    let [left, center, right] = texts.map(|text| text.get(prefix..).unwrap_or_default());
    let suffix = left
        .chars()
        .rev()
        .zip(center.chars().rev())
        .zip(right.chars().rev())
        .take_while(shared)
        .map(|((character, _), _)| character.len_utf8())
        .sum::<usize>();
    texts.map(|text| prefix..text.len() - suffix)
}

impl MergePane {
    fn new(
        text: &str,
        read_only: bool,
        language: Option<Arc<language::Language>>,
        window: &mut Window,
        cx: &mut App,
    ) -> Self {
        let buffer = cx.new(|cx| {
            let mut buffer = Buffer::local(text.to_owned(), cx);
            buffer.set_language(language, cx);
            if read_only {
                buffer.set_capability(Capability::ReadOnly, cx);
            }
            buffer
        });
        let editor = cx.new(|cx| {
            let mut editor = Editor::for_buffer(buffer.clone(), None, window, cx);
            editor.set_read_only(read_only);
            editor.set_should_serialize(false, cx);
            editor.set_show_breakpoints(false, cx);
            editor.set_show_bookmarks(false, cx);
            editor.set_show_git_diff_gutter(false, cx);
            editor.set_show_runnables(false, cx);
            editor.set_soft_wrap();
            editor.set_show_wrap_guides(false, cx);
            editor
        });
        Self { buffer, editor }
    }

    fn show(
        &self,
        range: Range<usize>,
        changed: Range<usize>,
        center: bool,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.editor.update(cx, |editor, cx| {
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            let start = snapshot
                .anchor_before(multi_buffer::MultiBufferOffset(range.start).min(snapshot.len()));
            let end = snapshot
                .anchor_after(multi_buffer::MultiBufferOffset(range.end).min(snapshot.len()));
            editor.clear_row_highlights::<CurrentBlock>();
            editor.highlight_rows::<CurrentBlock>(
                start..end,
                |cx| cx.theme().status().conflict.opacity(0.13),
                RowHighlightOptions::default(),
                cx,
            );
            let focus = snapshot
                .anchor_before(multi_buffer::MultiBufferOffset(range.start + changed.start));
            if changed.is_empty() {
                editor.clear_background_highlights(HighlightKey::Editor, cx);
            } else {
                let finish = snapshot
                    .anchor_after(multi_buffer::MultiBufferOffset(range.start + changed.end));
                editor.highlight_background(
                    HighlightKey::Editor,
                    &[focus..finish],
                    |_, theme| theme.status().conflict.opacity(0.34),
                    cx,
                );
            }
            if center {
                editor.change_selections(
                    SelectionEffects::scroll(Autoscroll::center()).nav_history(false),
                    window,
                    cx,
                    |selections| selections.select_ranges([focus..focus]),
                );
            }
            cx.notify();
        });
    }
}

struct Resolution {
    range: Range<Anchor>,
    accepted: Option<(Choice, String)>,
}

impl Resolution {
    fn value(&self, snapshot: &BufferSnapshot) -> String {
        snapshot
            .text_for_range(self.range.to_offset(snapshot))
            .collect()
    }

    fn decision(&self, snapshot: &BufferSnapshot) -> Option<Choice> {
        let (choice, text) = self.accepted.as_ref()?;
        let range = self.range.to_offset(snapshot);
        (range.len() == text.len()
            && snapshot
                .text_for_range(range)
                .flat_map(str::bytes)
                .eq(text.bytes()))
        .then_some(*choice)
    }
}

pub struct MergeEditor {
    workspace: WeakEntity<Workspace>,
    zoomed_for_merge: Option<WeakEntity<workspace::Pane>>,
    focus_on_mount: bool,
    target: MergeTarget,
    inputs: MergeInputs,
    plan: MergePlan,
    ours: MergePane,
    theirs: MergePane,
    ancestor: Option<MergePane>,
    result: MergePane,
    decisions: Vec<Resolution>,
    current: usize,
    show_base: bool,
    sync_scroll: bool,
    applying: bool,
    applied: bool,
}

gpui::actions!(
    git,
    [
        NextConflict,
        PreviousConflict,
        AcceptLeft,
        AcceptRight,
        AcceptBoth,
        ApplyMerge
    ]
);

impl MergeEditor {
    fn new(
        target: MergeTarget,
        inputs: MergeInputs,
        plan: MergePlan,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let language = target.source.read(cx).language().cloned();
        let ours = MergePane::new(&inputs.ours, true, language.clone(), window, cx);
        let theirs = MergePane::new(&inputs.theirs, true, language.clone(), window, cx);
        let ancestor = inputs
            .base
            .as_ref()
            .map(|base| MergePane::new(base, true, language.clone(), window, cx));
        let result = MergePane::new(&plan.text, false, language, window, cx);
        let snapshot = result.buffer.read(cx).snapshot();
        let decisions = plan
            .blocks
            .iter()
            .map(|block| Resolution {
                range: snapshot.anchor_range_outside(block.draft.clone()),
                accepted: None,
            })
            .collect();
        cx.subscribe(&result.editor, |_, _, event: &EditorEvent, cx| {
            if matches!(event, EditorEvent::BufferEdited) {
                cx.emit(ItemEvent::Edit);
                cx.emit(ItemEvent::UpdateTab);
                cx.notify();
            }
        })
        .detach();
        for pane in [&ours, &theirs, &result].into_iter().chain(ancestor.iter()) {
            cx.subscribe_in(
                &pane.editor,
                window,
                |view, editor, event: &EditorEvent, window, cx| {
                    if view.sync_scroll
                        && matches!(
                            event,
                            EditorEvent::ScrollPositionChanged {
                                local: true,
                                autoscroll: false
                            }
                        )
                        && editor.read(cx).is_focused(window)
                    {
                        view.sync(editor, window, cx);
                    }
                },
            )
            .detach();
        }
        let view = Self {
            workspace,
            zoomed_for_merge: None,
            focus_on_mount: true,
            target,
            inputs,
            plan,
            ours,
            theirs,
            ancestor,
            result,
            decisions,
            current: 0,
            show_base: false,
            sync_scroll: true,
            applying: false,
            applied: false,
        };
        view.reveal(true, window, cx);
        view
    }

    fn left(&self) -> &MergePane {
        if self.show_base
            && let Some(ancestor) = &self.ancestor
        {
            ancestor
        } else {
            &self.ours
        }
    }

    fn active_ranges(&self, cx: &App) -> Option<[Range<usize>; 3]> {
        let block = self.plan.blocks.get(self.current)?;
        let result = self
            .decisions
            .get(self.current)?
            .range
            .to_offset(&self.result.buffer.read(cx).snapshot());
        Some([
            if self.show_base {
                block.ancestor.clone()
            } else {
                block.before.clone()
            },
            result,
            block.after.clone(),
        ])
    }

    fn sync(&self, source: &Entity<Editor>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ranges) = self.active_ranges(cx) else {
            return;
        };
        let panes = [self.left(), &self.result, &self.theirs];
        let Some(index) = panes.iter().position(|pane| pane.editor == *source) else {
            return;
        };
        let origins: Vec<_> = panes
            .iter()
            .zip(ranges)
            .map(|(pane, range)| {
                pane.editor.update(cx, |editor, cx| {
                    let display = editor.display_snapshot(cx);
                    multi_buffer::MultiBufferOffset(range.start)
                        .to_display_point(&display)
                        .row()
                        .as_f64()
                })
            })
            .collect();
        let Some(origin) = origins.get(index).copied() else {
            return;
        };
        let scroll = source.update(cx, |editor, cx| editor.scroll_position(cx));
        for (pane, baseline) in panes.iter().zip(origins) {
            if pane.editor == *source {
                continue;
            }
            pane.editor.update(cx, |editor, cx| {
                let mut position = scroll;
                position.y = (scroll.y + baseline - origin).max(0.);
                editor.set_scroll_position(position, window, cx);
            });
        }
    }

    fn reveal(&self, center: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ranges) = self.active_ranges(cx) else {
            return;
        };
        let panes = [self.left(), &self.result, &self.theirs];
        let mut sections = [String::new(), String::new(), String::new()];
        for ((pane, range), section) in panes.iter().zip(&ranges).zip(&mut sections) {
            section.extend(pane.buffer.read(cx).text_for_range(range.clone()));
        }
        let changed = changed_spans(sections.each_ref().map(String::as_str));
        for ((pane, range), emphasis) in panes.into_iter().zip(ranges).zip(changed) {
            pane.show(range, emphasis, center, window, cx);
        }
        cx.notify();
    }

    fn navigate(&mut self, direction: isize, window: &mut Window, cx: &mut Context<Self>) {
        let count = self.decisions.len();
        if count == 0 {
            return;
        }
        let snapshot = self.result.buffer.read(cx).snapshot();
        let move_by = |step: usize| {
            (self.current as isize + direction * step as isize).rem_euclid(count as isize) as usize
        };
        self.current = (1..count)
            .map(move_by)
            .find(|&index| {
                self.decisions
                    .get(index)
                    .is_some_and(|d| d.decision(&snapshot).is_none())
            })
            .unwrap_or_else(|| move_by(1));
        self.reveal(true, window, cx);
    }

    fn remaining(&self, cx: &App) -> usize {
        let snapshot = self.result.buffer.read(cx).snapshot();
        self.decisions
            .iter()
            .filter(|resolution| resolution.decision(&snapshot).is_none())
            .count()
    }

    fn choose(&mut self, choice: Option<Choice>, window: &mut Window, cx: &mut Context<Self>) {
        if self.applying || self.applied {
            return;
        }
        let Some(block) = self.plan.blocks.get(self.current) else {
            return;
        };
        let Some(decision) = self.decisions.get_mut(self.current) else {
            return;
        };
        let snapshot = self.result.buffer.read(cx).snapshot();
        let range = decision.range.to_offset(&snapshot);
        let value = match choice {
            Some(Choice::Ours) => block.ours.clone(),
            Some(Choice::Theirs) => block.theirs.clone(),
            Some(Choice::Both) => format!("{}{}", block.ours, block.theirs),
            Some(Choice::Manual) => decision.value(&snapshot),
            None => block.base.as_ref().unwrap_or(&block.ours).clone(),
        };
        if value != decision.value(&snapshot) {
            self.result.buffer.update(cx, |buffer, cx| {
                buffer.finalize_last_transaction();
                buffer.edit([(range.clone(), value.as_str())], None, cx);
                buffer.finalize_last_transaction();
                decision.range =
                    buffer.anchor_range_outside(range.start..range.start + value.len());
            });
        }
        decision.accepted = choice.map(|choice| (choice, value));
        self.reveal(false, window, cx);
        if choice.is_some() && self.remaining(cx) > 0 {
            self.navigate(1, window, cx);
        }
        cx.emit(ItemEvent::UpdateTab);
    }

    fn ready_text(&self, cx: &App) -> Result<String> {
        ensure!(
            !self.applied && self.remaining(cx) == 0,
            ui::t("Resolve all conflicts before applying.")
        );
        let text = self.result.buffer.read(cx).text();
        ensure!(
            !text.lines().any(marker),
            ui::t("Conflict markers remain in the result.")
        );
        Ok(text)
    }

    fn apply_result(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Task<Result<()>> {
        self.request_apply(false, window, cx)
    }

    fn request_apply(
        &mut self,
        saving: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        if self.applying && saving {
            return Task::ready(Err(anyhow::anyhow!(ui::t("Git operation in progress"))));
        }
        if self.applying || self.applied {
            return Task::ready(Ok(()));
        }
        let text = match self
            .ready_text(cx)
            .and_then(|text| self.target.validate(cx).map(|()| text))
        {
            Ok(text) => text,
            Err(error) => return Task::ready(Err(error)),
        };
        let confirmation = window.prompt(
            PromptLevel::Warning,
            ui::t("Apply merge result?"),
            Some(ui::t("Replace conflict markers in the open file. Review the result, then save and stage it separately.")),
            &[
                PromptButton::new(ui::t("Apply")),
                PromptButton::cancel(ui::t("Cancel")),
            ],
            cx,
        );
        let version = self.result.buffer.read(cx).version();
        self.applying = true;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let result = async {
                if confirmation.await? != 0 {
                    // A successful save lets Pane close this item, including its private draft.
                    ensure!(!saving, ui::t("Merge cancelled. Your draft is still open."));
                    return Ok(None);
                }
                let read = this.update(cx, |view, cx| {
                    view.target.validate(cx)?;
                    anyhow::Ok(load_inputs(
                        &view.target.repository,
                        view.target.path.clone(),
                        cx,
                    ))
                })??;
                let inputs = read.await?;
                this.update(cx, |view, cx| {
                    view.target.validate(cx)?;
                    ensure!(
                        inputs == view.inputs
                            && version == view.result.buffer.read(cx).version()
                            && view.ready_text(cx)? == text,
                        ui::t("Conflict file changed. Reopen the merge editor.")
                    );
                    let source = view.target.source.clone();
                    source.update(cx, |buffer, cx| {
                        buffer.finalize_last_transaction();
                        buffer.set_text(text, cx);
                        buffer.finalize_last_transaction();
                    });
                    view.applied = true;
                    cx.emit(ItemEvent::UpdateTab);
                    Ok(Some((view.workspace.clone(), source)))
                })?
            }
            .await;
            this.update(cx, |view, cx| {
                view.applying = false;
                cx.notify();
            })?;
            if let Some((workspace, source)) = result? {
                workspace.update_in(cx, |workspace, window, cx| {
                    workspace.open_project_item::<Editor>(
                        None, source, true, true, false, false, window, cx,
                    );
                })?;
                this.update(cx, |_, cx| cx.emit(ItemEvent::CloseItem))
                    .log_err();
            }
            Ok(())
        })
    }

    fn apply(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.apply_result(window, cx)
            .detach_and_notify_err(self.workspace.clone(), window, cx);
    }
}

impl Focusable for MergeEditor {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.result.editor.focus_handle(cx)
    }
}

impl EventEmitter<ItemEvent> for MergeEditor {}

impl Item for MergeEditor {
    type Event = ItemEvent;

    fn deactivated(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(pane) = self.zoomed_for_merge.take() {
            window.defer(cx, move |window, cx| {
                if let Some(pane) = pane.upgrade() {
                    pane.update(cx, |pane, cx| {
                        pane.zoom_out(&workspace::ZoomOut, window, cx)
                    });
                }
            });
        }
    }

    fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
        format!(
            "{} · {}",
            ui::t("Merge"),
            self.target.path.file_name().unwrap_or_default()
        )
        .into()
    }
    fn tab_tooltip_text(&self, _cx: &App) -> Option<SharedString> {
        Some(self.target.path.as_unix_str().to_owned().into())
    }
    fn tab_icon(&self, _window: &Window, _cx: &App) -> Option<Icon> {
        Some(Icon::new(IconName::GitMergeConflict).color(Color::Warning))
    }
    fn to_item_events(event: &ItemEvent, emit: &mut dyn FnMut(ItemEvent)) {
        match event {
            ItemEvent::Edit => emit(ItemEvent::Edit),
            ItemEvent::CloseItem => emit(ItemEvent::CloseItem),
            _ => emit(ItemEvent::UpdateTab),
        }
    }
    fn buffer_kind(&self, _: &App) -> workspace::item::ItemBufferKind {
        workspace::item::ItemBufferKind::Singleton
    }

    fn is_dirty(&self, cx: &App) -> bool {
        !self.applied
            && (self
                .decisions
                .iter()
                .any(|decision| decision.accepted.is_some())
                || self.result.buffer.read(cx).is_dirty())
    }
    fn can_save(&self, _cx: &App) -> bool {
        !self.applied
    }
    fn save(
        &mut self,
        options: SaveOptions,
        _project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        if options.autosave {
            return Task::ready(Ok(()));
        }
        self.request_apply(true, window, cx)
    }
    fn show_toolbar(&self) -> bool {
        false
    }
}

impl MergeEditor {
    fn header(&self, compact: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let remaining = self.remaining(cx);
        let status = if ui::is_chinese() {
            format!("剩余 {remaining} 处冲突")
        } else {
            format!("{remaining} unresolved")
        };
        let choice = self
            .decisions
            .get(self.current)
            .and_then(|decision| decision.decision(&self.result.buffer.read(cx).snapshot()));
        let mut header = h_flex()
            .h_9()
            .px_1p5()
            .gap_1()
            .flex_shrink_0()
            .w_full()
            .bg(cx.theme().colors().toolbar_background)
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                IconButton::new("merge-prev", IconName::ArrowUp)
                    .icon_size(IconSize::Small)
                    .aria_label(ui::t("Previous Conflict"))
                    .tooltip(Tooltip::text(ui::t("Previous Conflict")))
                    .disabled(self.decisions.len() < 2)
                    .on_click(cx.listener(|this, _, window, cx| this.navigate(-1, window, cx))),
            )
            .child(
                Label::new(format!("{} / {}", self.current + 1, self.decisions.len()))
                    .size(LabelSize::Small),
            )
            .child(
                IconButton::new("merge-next", IconName::ArrowDown)
                    .icon_size(IconSize::Small)
                    .aria_label(ui::t("Next Conflict"))
                    .tooltip(Tooltip::text(ui::t("Next Conflict")))
                    .disabled(self.decisions.len() < 2)
                    .on_click(cx.listener(|this, _, window, cx| this.navigate(1, window, cx))),
            )
            .child(Divider::vertical().mx_1());
        for (id, title, action, icon) in [
            (
                "merge-use-left",
                if self.show_base {
                    ui::t("Ours")
                } else {
                    ui::t("Accept Left")
                },
                Choice::Ours,
                IconName::ArrowRight,
            ),
            (
                "merge-use-right",
                ui::t("Accept Right"),
                Choice::Theirs,
                IconName::ArrowLeft,
            ),
            (
                "merge-use-both",
                ui::t("Accept Both"),
                Choice::Both,
                IconName::GitMergeConflict,
            ),
            (
                "merge-manual",
                ui::t("Mark Resolved"),
                Choice::Manual,
                IconName::Check,
            ),
        ] {
            let button =
                if compact {
                    IconButton::new(id, icon)
                        .icon_size(IconSize::Small)
                        .aria_label(title)
                        .tooltip(Tooltip::text(title))
                        .disabled(self.applying)
                        .toggle_state(choice == Some(action))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.choose(Some(action), window, cx)
                        }))
                        .into_any_element()
                } else {
                    Button::new(id, title)
                        .label_size(LabelSize::Small)
                        .start_icon(Icon::new(icon).size(IconSize::Small))
                        .disabled(self.applying)
                        .toggle_state(choice == Some(action))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.choose(Some(action), window, cx)
                        }))
                        .into_any_element()
                };
            header = header.child(div().debug_selector(move || id.into()).child(button));
        }
        header
            .child(
                IconButton::new("merge-reset-block", IconName::RotateCcw)
                    .icon_size(IconSize::Small)
                    .aria_label(ui::t("Reset Conflict"))
                    .tooltip(Tooltip::text(ui::t("Reset Conflict")))
                    .on_click(cx.listener(|this, _, window, cx| this.choose(None, window, cx))),
            )
            .child(div().flex_1())
            .child(
                IconButton::new("merge-sync", IconName::Link)
                    .icon_size(IconSize::Small)
                    .aria_label(ui::t("Synchronize Scrolling"))
                    .toggle_state(self.sync_scroll)
                    .tooltip(Tooltip::text(ui::t("Synchronize Scrolling")))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.sync_scroll = !this.sync_scroll;
                        cx.notify();
                    })),
            )
            .when(self.ancestor.is_some(), |row| {
                row.child(
                    IconButton::new("merge-base", IconName::GitBranch)
                        .aria_label(ui::t("Show Merge Base"))
                        .toggle_state(self.show_base)
                        .icon_size(IconSize::Small)
                        .tooltip(Tooltip::text(ui::t("Show Merge Base")))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.show_base = !this.show_base;
                            this.reveal(true, window, cx);
                        })),
                )
            })
            .when(!compact, |row| {
                row.child(
                    Label::new(status)
                        .color(if remaining == 0 {
                            Color::Success
                        } else {
                            Color::Muted
                        })
                        .size(LabelSize::Small),
                )
            })
            .child(
                div().debug_selector(|| "merge-apply".into()).child(
                    Button::new("merge-apply-button", ui::t("Apply"))
                        .label_size(LabelSize::Small)
                        .style(ButtonStyle::Filled)
                        .disabled(self.applying || remaining != 0 || self.applied)
                        .on_click(cx.listener(|this, _, window, cx| this.apply(window, cx))),
                ),
            )
    }

    fn pane(
        &self,
        pane: &MergePane,
        title: &'static str,
        editable: bool,
        cx: &App,
    ) -> impl IntoElement {
        v_flex()
            .flex_1()
            .size_full()
            .min_w_0()
            .overflow_hidden()
            .child(
                h_flex()
                    .h_7()
                    .w_full()
                    .px_2()
                    .gap_1p5()
                    .flex_shrink_0()
                    .border_b_1()
                    .border_color(cx.theme().colors().border_variant)
                    .child(
                        Icon::new(if editable {
                            IconName::Pencil
                        } else {
                            IconName::Lock
                        })
                        .size(IconSize::XSmall)
                        .color(if editable {
                            Color::Accent
                        } else {
                            Color::Muted
                        }),
                    )
                    .child(Label::new(title).size(LabelSize::Small).truncate())
                    .when(editable, |row| {
                        row.child(
                            Label::new(self.target.path.as_unix_str().to_owned())
                                .size(LabelSize::Small)
                                .color(Color::Muted)
                                .truncate_start(),
                        )
                    }),
            )
            .child(
                div()
                    .w_full()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .child(pane.editor.clone()),
            )
    }

    fn layout(
        &self,
        width: gpui::Pixels,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let compact = width < window.rem_size() * if ui::is_chinese() { 43. } else { 57. };
        let left = self.pane(
            self.left(),
            if self.show_base {
                ui::t("Merge Base")
            } else {
                ui::t("Ours")
            },
            false,
            cx,
        );
        let right = self.pane(&self.theirs, ui::t("Theirs"), false, cx);
        let result = self.pane(&self.result, ui::t("Result"), true, cx);
        let panes = if width < window.rem_size() * 60. {
            v_flex()
                .size_full()
                .child(
                    h_flex()
                        .w_full()
                        .flex_1()
                        .min_h_0()
                        .child(left)
                        .child(Divider::vertical())
                        .child(right),
                )
                .child(Divider::horizontal())
                .child(result)
                .into_any_element()
        } else {
            h_flex()
                .size_full()
                .child(left)
                .child(Divider::vertical())
                .child(result)
                .child(Divider::vertical())
                .child(right)
                .into_any_element()
        };
        v_flex()
            .size_full()
            .bg(cx.theme().colors().editor_background)
            .child(self.header(compact, cx))
            .child(div().w_full().min_h_0().flex_1().child(panes))
            .into_any_element()
    }
}

impl Render for MergeEditor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // A zoomed pane moves into the workspace overlay. Resolve focus after
        // its editors have joined the new dispatch tree, once, on opening.
        if std::mem::take(&mut self.focus_on_mount) {
            cx.defer_in(window, |view, window, cx| {
                if let Some(workspace) = view.workspace.upgrade()
                    && workspace
                        .read(cx)
                        .active_item(cx)
                        .is_some_and(|item| item.item_id() == cx.entity_id())
                {
                    window.focus(&view.focus_handle(cx), cx);
                }
            });
        }
        div()
            .size_full()
            .key_context("GitMergeEditor")
            .debug_selector(|| "git-merge-editor".into())
            .on_action(
                cx.listener(|this, _: &NextConflict, window, cx| this.navigate(1, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &PreviousConflict, window, cx| this.navigate(-1, window, cx)),
            )
            .on_action(cx.listener(|this, _: &AcceptLeft, window, cx| {
                this.choose(Some(Choice::Ours), window, cx)
            }))
            .on_action(cx.listener(|this, _: &AcceptRight, window, cx| {
                this.choose(Some(Choice::Theirs), window, cx)
            }))
            .on_action(cx.listener(|this, _: &AcceptBoth, window, cx| {
                this.choose(Some(Choice::Both), window, cx)
            }))
            .on_action(cx.listener(|this, _: &ApplyMerge, window, cx| this.apply(window, cx)))
            .child(container_query(cx.processor(
                |view, size: gpui::Size<gpui::Pixels>, window, cx| {
                    view.layout(size.width, window, cx)
                },
            )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use git::{
        Oid,
        repository::repo_path,
        status::{UnmergedStatus, UnmergedStatusCode},
    };
    use gpui::TestAppContext;
    use project::FakeFs;
    use settings::SettingsStore;
    use std::path::Path;
    use util::path;
    use workspace::MultiWorkspace;

    const CONFLICT: &str = "top\n<<<<<<< HEAD\nleft: 一\n||||||| base\noriginal\n=======\nright: 二\n>>>>>>> feature\nmerged cleanly\n<<<<<<< HEAD\nold\n=======\nnew\n>>>>>>> feature\nend\n";
    fn inputs(working: &str) -> MergeInputs {
        let head = Oid::from_bytes(&[5; 20]).expect("oid");
        MergeInputs {
            base: Some("top\noriginal\nbefore\nold\nend\n".into()),
            ours: "top\nleft: 一\nold\nend\n".into(),
            theirs: "top\nright: 二\nmerged cleanly\nnew\nend\n".into(),
            working: working.into(),
            stages: [Some(head); 3],
            head,
        }
    }

    #[test]
    fn merge_emphasis_preserves_unicode_and_empty_sides() {
        assert_eq!(
            changed_spans(["示例一\n", "示例二\n", "示例三\n"]),
            [6..9, 6..9, 6..9]
        );
        assert_eq!(changed_spans(["a", "ab", "ac"]), [1..1, 1..2, 1..2]);
        assert_eq!(changed_spans(["x", "", "xyz"]), [0..1, 0..0, 0..3]);
    }

    #[test]
    fn conflict_location_requires_complete_lines_and_handles_missing_final_newline() {
        let side = "foo extra\nfood\nfoo\nfoo";
        let mut cursor = 0;
        assert_eq!(locate(side, "foo\n", 0, &mut cursor), Some(15..19));
        assert_eq!(locate(side, "foo\n", 19, &mut cursor), Some(19..22));
        assert_eq!(locate("同一行\n\n尾行", "\n", 1, &mut 0), Some(10..11));
        assert_eq!(locate("foo extra\n", "foo\n", 0, &mut 0), None);
    }

    #[gpui::test]
    fn draft_preserves_untouched_context_and_rejects_unbalanced_markers(cx: &mut TestAppContext) {
        let parse = |text: &str, cx: &mut TestAppContext| {
            let source = cx.new(|cx| Buffer::local(text.to_owned(), cx));
            source.read_with(cx, |source, _| {
                MergePlan::parse(&source.snapshot(), &inputs(text))
            })
        };
        let plan = parse(CONFLICT, cx).expect("complete conflicts");
        assert_eq!(plan.text, "top\noriginal\nmerged cleanly\nold\nend\n");
        assert_eq!(plan.blocks.len(), 2);
        assert!(parse("<<<<<<< HEAD\ncontent\n", cx).is_err());
        assert!(parse(&format!("{CONFLICT}=======\n"), cx).is_err());
        assert!(parse(&CONFLICT.replace("right: 二", "edited after conflict"), cx).is_err());
        let empty =
            parse("<<<<<<< ours\n=======\nnew\n>>>>>>> theirs\n", cx).expect("removed on left");
        assert_eq!(empty.text, "");
    }

    #[gpui::test]
    async fn three_way_draft_requires_every_decision_and_rechecks_index_and_source(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            language_model::init(cx);
            editor::init(cx);
            crate::init(cx);
        });
        let fs = FakeFs::new(cx.executor());
        let dot_git = Path::new(path!("/project/.git"));
        fs.insert_tree(
            path!("/project"),
            serde_json::json!({".git":{},"file.txt":CONFLICT}),
        )
        .await;
        fs.set_status_for_repo(
            dot_git,
            &[(
                "file.txt",
                UnmergedStatus {
                    first_head: UnmergedStatusCode::Updated,
                    second_head: UnmergedStatusCode::Updated,
                }
                .into(),
            )],
        );
        fs.with_git_state(dot_git, true, |state| {
            state
                .merge_inputs
                .insert(repo_path("file.txt"), inputs(CONFLICT));
        })
        .expect("conflict versions");
        use project::trusted_worktrees::{DbTrustedPaths, PathTrust, TrustedWorktrees};
        cx.update(|cx| project::trusted_worktrees::init(DbTrustedPaths::default(), cx));
        let project =
            Project::test_with_worktree_trust(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let store = project.read_with(cx, |project, _| project.worktree_store());
        let paths = store.read_with(cx, |store, cx| {
            store
                .worktrees()
                .map(|tree| PathTrust::Worktree(tree.read(cx).id()))
                .collect()
        });
        let trust = cx.update(|cx| TrustedWorktrees::try_get_global(cx).expect("trust store"));
        trust.update(cx, |trust, cx| trust.trust(&store, paths, cx));
        cx.run_until_parked();
        let (multi, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        cx.simulate_resize(gpui::size(px(820.), px(660.)));
        cx.run_until_parked();
        let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
        let repo = project.read_with(cx, |project, cx| {
            project.active_repository(cx).expect("repository")
        });
        let load = cx.update(|window, cx| {
            open(
                repo.clone(),
                repo_path("file.txt"),
                workspace.downgrade(),
                window,
                cx,
            )
        });
        load.await.expect("open merge editor");
        cx.run_until_parked();
        let view = workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_item_as::<MergeEditor>(cx)
                .expect("active merge")
        });
        let source = view.read_with(cx, |view, cx| {
            assert!(!view.is_dirty(cx));
            assert!(
                view.ours.buffer.read(cx).read_only() && view.theirs.buffer.read(cx).read_only()
            );
            assert!(view.ready_text(cx).is_err());
            view.target.source.clone()
        });
        workspace.read_with(cx, |workspace, cx| {
            assert!(workspace.active_pane().read(cx).is_zoomed());
        });
        cx.update(|window, cx| {
            window.activate_window();
            window.draw(cx).clear(cx);
            assert!(
                view.focus_handle(cx).is_focused(window),
                "focus {:?}, expected {:?}, pane {:?}, keys {:?}",
                window.focused(cx),
                view.focus_handle(cx),
                workspace.read(cx).active_pane().focus_handle(cx),
                window.context_stack()
            );
        });
        cx.dispatch_action(AcceptRight);
        cx.run_until_parked();
        view.update_in(cx, |view, window, cx| {
            assert_eq!(view.current, 1);
            assert_eq!(view.remaining(cx), 1);
            view.choose(Some(Choice::Both), window, cx);
            assert_eq!(
                view.ready_text(cx).expect("ready"),
                "top\nright: 二\nmerged cleanly\nold\nnew\nend\n"
            );
            let [_, current, _] = view.active_ranges(cx).expect("second conflict");
            view.result.buffer.update(cx, |buffer, cx| {
                buffer.edit([(current, "手动选择\n")], None, cx);
            });
            assert_eq!(view.remaining(cx), 1);
            assert!(view.ready_text(cx).is_err());
            view.choose(Some(Choice::Manual), window, cx);
            assert_eq!(
                view.ready_text(cx).expect("accepted manual choice"),
                "top\nright: 二\nmerged cleanly\n手动选择\nend\n"
            );
            view.choose(None, window, cx);
            assert_eq!(view.remaining(cx), 1);
            view.choose(Some(Choice::Theirs), window, cx);
        });
        source.read_with(cx, |source, _| assert_eq!(source.text(), CONFLICT));
        workspace.read_with(cx, |workspace, cx| {
            assert!(!workspace::Pane::skip_save_on_close(&view, workspace, cx));
        });
        let save = view.update_in(cx, |view, window, cx| {
            view.save(Default::default(), project.clone(), window, cx)
        });
        let again = view.update_in(cx, |view, window, cx| {
            view.save(Default::default(), project.clone(), window, cx)
        });
        cx.simulate_prompt_answer(ui::t("Cancel"));
        assert!(save.await.is_err());
        assert!(again.await.is_err());
        assert!(view.read_with(cx, |view, cx| view.is_dirty(cx)));
        let cancel = view.update_in(cx, |view, window, cx| view.apply_result(window, cx));
        cx.simulate_prompt_answer(ui::t("Cancel"));
        cancel.await.expect("cancel");
        source.read_with(cx, |source, _| assert_eq!(source.text(), CONFLICT));
        let stale = view.update_in(cx, |view, window, cx| view.apply_result(window, cx));
        fs.with_git_state(dot_git, false, |state| {
            state
                .merge_inputs
                .get_mut(&repo_path("file.txt"))
                .expect("versions")
                .stages[0] = None;
        })
        .expect("change index");
        cx.simulate_prompt_answer(ui::t("Apply"));
        assert!(stale.await.is_err());
        source.read_with(cx, |source, _| assert_eq!(source.text(), CONFLICT));
        fs.with_git_state(dot_git, false, |state| {
            state
                .merge_inputs
                .insert(repo_path("file.txt"), inputs(CONFLICT));
        })
        .expect("reset fixture");
        let apply = view.update_in(cx, |view, window, cx| view.apply_result(window, cx));
        cx.simulate_prompt_answer(ui::t("Apply"));
        apply.await.expect("confirmed");
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            assert!(!workspace.active_pane().read(cx).is_zoomed());
        });
        source.read_with(cx, |source, _| {
            assert!(source.is_dirty());
            assert_eq!(source.text(), "top\nright: 二\nmerged cleanly\nnew\nend\n");
        });
        assert!(repo.read_with(cx, |repo, _| {
            repo.status_for_path(&repo_path("file.txt"))
                .expect("unchanged index")
                .status
                .is_conflicted()
        }));
        view.read_with(cx, |view, cx| assert!(view.target.validate(cx).is_err()));
    }
}
