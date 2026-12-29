use crate::{CycleNavigationScope, PinNavigationResults};
use editor::{
    Editor,
    actions::{ShowValueSinks, ShowValueSources},
};
use gpui::{Action as _, DismissEvent, Entity, Task, WeakEntity};
use language::{
    Buffer, BufferEvent, BufferSnapshot,
    value_flow::{Direction, IncompleteReason, Kind, Step, Trace},
};
use picker::{Picker, PickerDelegate, PreviewUpdate};
use project::{
    Event, File, Location, Project, ProjectPath,
    navigation::NavigationQuery,
    symbol_trace::value_flow::ValueTrace,
    trusted_worktrees::{TrustedWorktrees, TrustedWorktreesEvent},
};
use settings::SettingsStore;
use std::{cell::RefCell, collections::BTreeMap, ops::Range, rc::Rc, sync::Arc};
use text::{Anchor, ToOffset as _};
use ui::{ListItem, ListItemSpacing, Tooltip, prelude::*};
use util::ResultExt as _;
use workspace::{Toast, Workspace, notifications::NotificationId};

pub(super) fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|workspace, _: &PinNavigationResults, window, cx| {
            if let Some(picker) = workspace.active_modal::<Picker<Flow>>(cx) {
                picker.update(cx, |picker, cx| picker.delegate.pin(window, cx));
            } else {
                cx.propagate();
            }
        });
        workspace.register_action(|workspace, _: &CycleNavigationScope, window, cx| {
            if let Some(picker) = workspace.active_modal::<Picker<Flow>>(cx) {
                picker.update(cx, |picker, cx| picker.delegate.toggle_scope(window, cx));
            } else {
                cx.propagate();
            }
        });
        let pending = Rc::new(RefCell::new(None));
        workspace.register_action({
            let pending = pending.clone();
            move |workspace, _: &ShowValueSources, window, cx| {
                *pending.borrow_mut() = Some(show(workspace, Direction::Sources, window, cx));
            }
        });
        workspace.register_action(move |workspace, _: &ShowValueSinks, window, cx| {
            *pending.borrow_mut() = Some(show(workspace, Direction::Sinks, window, cx));
        });
    })
    .detach();
}

fn title(direction: Direction) -> &'static str {
    match direction {
        Direction::Sources => ui::t("Value Sources"),
        Direction::Sinks => ui::t("Value Uses"),
    }
}

fn reason_label(reason: IncompleteReason) -> &'static str {
    match reason {
        IncompleteReason::Timeout => ui::t("Value analysis timed out"),
        IncompleteReason::RequestLimit => ui::t("Language server request limit reached"),
        IncompleteReason::DocumentLimit => ui::t("Document limit reached"),
        IncompleteReason::ByteLimit => ui::t("Source size limit reached"),
        IncompleteReason::TraversalLimit => ui::t("Analysis depth or complexity limit reached"),
        IncompleteReason::CyclicInheritance => ui::t("Inheritance cycle detected"),
        IncompleteReason::AmbiguousDefinition => ui::t("More than one declaration matches"),
        IncompleteReason::InaccessibleDeclaration => {
            ui::t("Declaration outside the available scope")
        }
        IncompleteReason::ConflictingTypeArguments => ui::t("Conflicting type arguments"),
        IncompleteReason::UnverifiedType => ui::t("Type compatibility could not be verified"),
        IncompleteReason::ServiceUnavailable => ui::t("Language service unavailable"),
        IncompleteReason::OpenDispatch => ui::t("Not all implementations could be resolved"),
        IncompleteReason::UnresolvedCall => ui::t("Call target could not be resolved"),
        IncompleteReason::UnresolvedValue => ui::t("Value crosses an unresolved boundary"),
    }
}

fn partial_results(trace: &Trace) -> Option<String> {
    if trace.reasons().is_empty() {
        return None;
    }
    let reasons = trace
        .reasons()
        .iter()
        .copied()
        .map(reason_label)
        .collect::<Vec<_>>()
        .join(" · ");
    Some(format!("{} · {reasons}", ui::t("Partial results")))
}

fn label(kind: Kind) -> &'static str {
    match kind {
        Kind::Parameter => ui::t("Parameter"),
        Kind::Binding => ui::t("Local binding"),
        Kind::Assignment => ui::t("Assignment"),
        Kind::Read => ui::t("Read"),
        Kind::Expression => ui::t("Expression"),
        Kind::Return => ui::t("Return value"),
        Kind::Invocation => ui::t("Call result"),
        Kind::Call => ui::t("Call boundary"),
        Kind::Field => ui::t("Field boundary"),
        Kind::Loop => ui::t("Loop boundary"),
        Kind::Unknown => ui::t("Unresolved value"),
    }
}

#[derive(Clone)]
struct Origin {
    project: Entity<Project>,
    editor: WeakEntity<Editor>,
    buffer: Entity<Buffer>,
    path: ProjectPath,
    position: Anchor,
    snapshot: BufferSnapshot,
}

impl Origin {
    fn capture(workspace: &Workspace, cx: &App) -> Option<Self> {
        let editor = workspace.active_item_as::<Editor>(cx)?;
        let (buffer, position) = editor
            .read(cx)
            .buffer()
            .read(cx)
            .text_anchor_for_position(editor.read(cx).selections.newest_anchor().start, cx)?;
        let document = buffer.read(cx);
        let file = document.file()?;
        let path = ProjectPath::from_file(file.as_ref(), cx);
        let snapshot = document.snapshot();
        let origin = Self {
            project: workspace.project().clone(),
            editor: editor.downgrade(),
            buffer,
            path,
            position,
            snapshot,
        };
        origin.current(cx).then_some(origin)
    }

    fn current(&self, cx: &App) -> bool {
        let project = self.project.read(cx);
        let document = self.buffer.read(cx);
        let Some(file) = File::from_dyn(document.file()) else {
            return false;
        };
        self.editor.upgrade().is_some()
            && project.is_local()
            && !project.is_shared()
            && !TrustedWorktrees::has_restricted_worktrees(&project.worktree_store(), cx)
            && file.is_local
            && !file.is_private
            && file.path == self.path.path
            && file.worktree_id(cx) == self.path.worktree_id
            && document.language().is_some_and(|language| {
                self.snapshot
                    .language()
                    .is_some_and(|current| Arc::ptr_eq(language, current))
            })
            && document.as_text_snapshot().version() == self.snapshot.version()
            && project::symbol_index::can_inspect_source(project, &self.path, false, cx)
    }
}

fn show(
    workspace: &mut Workspace,
    direction: Direction,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> Task<()> {
    let Some(origin) = Origin::capture(workspace, cx) else {
        workspace.show_toast(
            Toast::new(
                NotificationId::unique::<Flow>(),
                ui::t("Open a trusted local source file to trace a value."),
            ),
            cx,
        );
        return Task::ready(());
    };
    let invalidated = std::rc::Rc::new(std::cell::Cell::new(false));
    let policy = cx.observe_global::<SettingsStore>({
        let invalidated = invalidated.clone();
        move |_, _| invalidated.set(true)
    });
    let trust = TrustedWorktrees::try_get_global(cx).map(|trust| {
        let invalidated = invalidated.clone();
        let owner = origin.project.read(cx).worktree_store().downgrade();
        cx.subscribe(&trust, move |_, _, event, _| {
            if let TrustedWorktreesEvent::Restricted(store, _) = event
                && *store == owner
            {
                invalidated.set(true);
            }
        })
    });
    Buffer::ensure_syntax(&origin.buffer, cx);
    let pending = origin.buffer.read(cx).parsing_idle();
    cx.spawn_in(window, async move |workspace, cx| {
        let _watch = (policy, trust);
        pending.await;
        let Some(origin) = workspace
            .read_with(cx, |_, cx| {
                let mut origin = origin;
                if !origin.current(cx) {
                    return None;
                }
                origin.snapshot = origin.buffer.read(cx).snapshot();
                Some(origin)
            })
            .log_err()
            .flatten()
        else {
            return;
        };
        let offset = origin.position.to_offset(&origin.snapshot);
        if invalidated.get() {
            return;
        }
        let result = origin
            .project
            .update(cx, |project, cx| {
                project.trace_values(origin.buffer.clone(), origin.position, direction, cx)
            })
            .await;
        workspace
            .update_in(cx, |workspace, window, cx| {
                // A slow parse must never open a trace over a different selection.
                if invalidated.get()
                    || workspace.has_active_modal(window, cx)
                    || !origin.current(cx)
                    || workspace.active_item_as::<Editor>(cx) != origin.editor.upgrade()
                    || !Origin::capture(workspace, cx).is_some_and(|now| {
                        now.buffer == origin.buffer
                            && now.position.to_offset(&now.snapshot) == offset
                            && now.snapshot.syntax_update_count()
                                == origin.snapshot.syntax_update_count()
                    })
                {
                    return;
                }
                let Ok(result) = result else {
                    workspace.show_toast(
                        Toast::new(
                            NotificationId::unique::<Flow>(),
                            ui::t("Place the cursor on a local variable or parameter."),
                        ),
                        cx,
                    );
                    return;
                };
                let result = Rc::new(result);
                let Some((trace, buffers)) = result.checked(&origin.project, cx) else {
                    return;
                };
                if trace.steps.is_empty() {
                    workspace.show_toast(
                        Toast::new(
                            NotificationId::unique::<Flow>(),
                            partial_results(trace)
                                .unwrap_or_else(|| ui::t("No further local values").into()),
                        ),
                        cx,
                    );
                    return;
                }
                workspace.toggle_modal(window, cx, |window, cx| {
                    Flow::picker(
                        origin,
                        direction,
                        result.clone(),
                        (trace, buffers),
                        window,
                        cx,
                    )
                });
            })
            .log_err();
    })
}

struct Candidate {
    name: SharedString,
    declaration: SharedString,
    call_site: SharedString,
    details: SharedString,
}

impl Candidate {
    fn new(step: &Step, buffers: &[Entity<Buffer>], cx: &App) -> Option<Self> {
        let dispatch = step.dispatch.as_ref()?;
        let owners = step.dispatch_owners.as_ref()?;
        let definition = &dispatch.definition;
        let caller = buffers.get(definition.caller)?.read(cx);
        let base = buffers.get(definition.callee)?.read(cx);
        let implementation = buffers.get(dispatch.implementation)?.read(cx);
        let location = |buffer: &Buffer, offset| {
            let point = buffer.as_text_snapshot().offset_to_point_utf16(offset);
            Some(format!(
                "{}:{}:{}",
                buffer.file()?.path().as_unix_str(),
                point.row + 1,
                point.column + 1
            ))
        };
        let method = |buffer: &Buffer, owner: &Range<usize>, method: &Range<usize>| {
            let name = |range: &Range<usize>| {
                buffer
                    .as_text_snapshot()
                    .text_for_range(range.clone())
                    .flat_map(str::chars)
                    .take(100)
                    .collect::<String>()
            };
            format!("{}.{}", name(owner), name(method))
        };
        let name = method(implementation, &owners.implementation, &dispatch.method);
        let declaration = method(base, &owners.declaration, &definition.declaration);
        let call_site = location(caller, definition.reference.start)?;
        let details = format!(
            "{}  {name}  {}\n{}  {declaration}  {}\n{}  {call_site}",
            ui::t("Possible implementation"),
            location(implementation, dispatch.method.start)?,
            ui::t("Declaration"),
            location(base, definition.declaration.start)?,
            ui::t("Call site"),
        );
        Some(Self {
            name: name.into(),
            declaration: declaration.into(),
            call_site: call_site.into(),
            details: details.into(),
        })
    }
}

// Include the shortest directory suffix that distinguishes otherwise
// identical entry points such as src/lib.rs and src/index.ts.
fn document_label<'a>(path: &'a str, paths: &[SharedString]) -> &'a str {
    for (slash, _) in path.rmatch_indices('/') {
        if let Some(suffix) = path.get(slash + 1..)
            && !paths.iter().any(|other| {
                other.as_str() != path
                    && other
                        .strip_suffix(suffix)
                        .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with('/'))
            })
        {
            return suffix;
        }
    }
    path
}

struct Row {
    step: Step,
    path: SharedString,
    file_label: SharedString,
    text: SharedString,
    highlight: Range<usize>,
    owner: Option<SharedString>,
    line: u32,
    column: u32,
    candidate: Option<Rc<Candidate>>,
}

impl Row {
    fn is_named_implementation(&self, query: &str) -> bool {
        let (Some(candidate), Some(dispatch)) = (&self.candidate, &self.step.dispatch) else {
            return false;
        };
        if self.step.document != dispatch.implementation
            || self.step.owner.as_ref() != Some(&dispatch.method)
        {
            return false;
        }
        let name = candidate.name.to_lowercase();
        name == query
            || name
                .rsplit_once('.')
                .is_some_and(|(owner, _)| owner == query)
    }

    fn matches(&self, query: &str) -> bool {
        let matches_step = |part: &str| {
            self.path.to_lowercase().contains(part)
                || self.text.to_lowercase().contains(part)
                || self
                    .owner
                    .as_ref()
                    .is_some_and(|name| name.to_lowercase().contains(part))
                || label(self.step.kind).to_lowercase().contains(part)
        };
        if query.is_empty() || matches_step(query) {
            return true;
        }
        // A method can occur twice on the same source line. Allow a candidate
        // name and a call location to narrow the trace together.
        self.candidate.as_ref().is_some_and(|candidate| {
            let details = candidate.details.to_lowercase();
            query
                .split_whitespace()
                .all(|part| details.contains(part) || matches_step(part))
        })
    }

    fn description(&self, multiple_files: bool, cx: &App) -> Div {
        let kind = Label::new(label(self.step.kind))
            .size(LabelSize::Small)
            .color(Color::Muted)
            .truncate();
        let line = h_flex().gap_2().min_w_0();
        let line = if let Some(candidate) = &self.candidate {
            line.child(
                Label::new(ui::t("Possible"))
                    .size(LabelSize::Small)
                    .color(Color::Muted)
                    .flex_shrink_0(),
            )
            .child(
                Label::new(candidate.name.clone())
                    .size(LabelSize::Small)
                    .color(Color::Accent)
                    .truncate_middle(),
            )
            .child(kind)
        } else {
            line.child(kind)
                .when_some(self.owner.clone(), |line, owner| {
                    line.child(
                        Label::new(owner)
                            .size(LabelSize::Small)
                            .buffer_font(cx)
                            .color(Color::Muted)
                            .truncate(),
                    )
                })
                .when(multiple_files, |line| {
                    line.child(
                        Label::new(self.file_label.clone())
                            .truncate()
                            .size(LabelSize::Small)
                            .color(if self.step.document == 0 {
                                Color::Muted
                            } else {
                                Color::Accent
                            }),
                    )
                })
        };
        line.when(self.step.conditional, |line| {
            line.child(
                Label::new(ui::t("Conditional"))
                    .color(Color::Accent)
                    .size(LabelSize::Small)
                    .truncate(),
            )
        })
    }
}

struct Flow {
    origin: Origin,
    result: Rc<ValueTrace>,
    multiple_files: bool,
    current_file: bool,
    _cancellation: Task<()>,
    direction: Direction,
    partial: Option<SharedString>,
    implementations: Option<SharedString>,
    rows: Vec<Row>,
    visible: Vec<usize>,
    selected: usize,
}

impl Flow {
    fn picker(
        origin: Origin,
        direction: Direction,
        result: Rc<ValueTrace>,
        (trace, buffers): (&Trace, &[Entity<Buffer>]),
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Picker<Self> {
        let preview = picker_preview::editor_preview(origin.project.clone(), window, cx);
        let cancelled = result.cancelled();
        let cancellation = cx.spawn(async move |picker, cx| {
            cancelled.await;
            if let Some(picker) = picker.upgrade() {
                picker.update(cx, |picker, cx| picker.retire(cx));
            }
        });
        let multiple_files = trace.steps.iter().any(|step| step.document != 0);
        let partial = partial_results(trace).map(SharedString::from);
        for buffer in buffers {
            cx.subscribe(buffer, |picker, _, event: &BufferEvent, cx| {
                if matches!(
                    event,
                    BufferEvent::Edited { .. }
                        | BufferEvent::FileHandleChanged
                        | BufferEvent::Reloaded
                        | BufferEvent::LanguageChanged(_)
                ) {
                    picker.retire(cx);
                }
            })
            .detach();
        }
        cx.subscribe(&origin.project, |picker, _, event, cx| {
            if matches!(
                event,
                Event::RemoteIdChanged(_) | Event::Closed | Event::WorktreeRemoved(_)
            ) || !picker.delegate.current(cx)
            {
                picker.retire(cx);
            }
        })
        .detach();
        if let Some(trust) = TrustedWorktrees::try_get_global(cx) {
            cx.subscribe(&trust, |picker, _, event, cx| {
                if let TrustedWorktreesEvent::Restricted(store, _) = event
                    && *store
                        == picker
                            .delegate
                            .origin
                            .project
                            .read(cx)
                            .worktree_store()
                            .downgrade()
                {
                    picker.retire(cx);
                }
            })
            .detach();
        }
        cx.observe_global::<SettingsStore>(|picker, cx| {
            if !picker.delegate.current(cx) {
                picker.retire(cx);
            }
        })
        .detach();
        let paths = buffers
            .iter()
            .map(|buffer| {
                buffer
                    .read(cx)
                    .file()
                    .map(|file| SharedString::from(file.path().as_unix_str().to_owned()))
                    .unwrap_or_default()
            })
            .collect::<Vec<_>>();
        let labels = paths
            .iter()
            .map(|path| SharedString::from(document_label(path.as_str(), &paths).to_owned()))
            .collect::<Vec<_>>();
        let mut candidates = BTreeMap::new();
        let entries = trace.steps.iter().cloned().filter_map(|step| {
            let candidate = if let Some(dispatch) = &step.dispatch {
                let key = (
                    dispatch.definition.caller,
                    dispatch.definition.reference.start,
                    dispatch.implementation,
                    dispatch.method.start,
                );
                Some(
                    candidates
                        .entry(key)
                        .or_insert_with(|| Candidate::new(&step, buffers, cx).map(Rc::new))
                        .clone()?,
                )
            } else {
                None
            };
            let buffer = buffers.get(step.document)?.read(cx);
            let path = ProjectPath::from_file(buffer.file()?.as_ref(), cx);
            let snapshot = buffer.as_text_snapshot();
            let point = snapshot.offset_to_point_utf16(step.range.start);
            let line_start = snapshot.point_to_offset(text::Point::new(point.row, 0));
            // On a long line, preserve the selected expression and its left
            // context rather than showing the same prefix for every step.
            let start = snapshot.clip_offset(
                line_start.max(step.range.start.saturating_sub(40)),
                text::Bias::Right,
            );
            let excerpt: String = snapshot
                .text_for_range(start..snapshot.len())
                .flat_map(str::chars)
                .take_while(|ch| *ch != '\n')
                .take(200)
                .collect();
            let text = excerpt.trim();
            let offset = start + excerpt.len() - excerpt.trim_start().len();
            let highlight = step.range.start.saturating_sub(offset).min(text.len())
                ..step.range.end.saturating_sub(offset).min(text.len());
            let owner = step.owner.as_ref().map(|name| {
                snapshot
                    .text_for_range(name.clone())
                    .flat_map(str::chars)
                    .take(100)
                    .collect::<String>()
                    .into()
            });
            Some(Row {
                file_label: labels.get(step.document)?.clone(),
                step,
                path: path.path.as_unix_str().to_owned().into(),
                text: text.into(),
                highlight,
                owner,
                line: point.row + 1,
                column: point.column + 1,
                candidate,
            })
        });
        let mut rows: Vec<Row> = Vec::with_capacity(trace.steps.len());
        for row in entries {
            // Rust's implicit return and tail expression share a range. A
            // breadth-first trace can put other implementations between
            // them. Only pair them within the same call and implementation.
            let step = &row.step;
            let look_back = if step.dispatch.is_some() {
                rows.len()
            } else {
                1
            };
            if matches!(step.kind, Kind::Return | Kind::Expression)
                && let Some(earlier) = rows.iter_mut().rev().take(look_back).find(|earlier| {
                    let other = &earlier.step;
                    matches!(
                        (step.kind, other.kind),
                        (Kind::Return, Kind::Expression) | (Kind::Expression, Kind::Return)
                    ) && step.document == other.document
                        && step.range == other.range
                        && step.owner == other.owner
                        && step.conditional == other.conditional
                        && step.dispatch == other.dispatch
                })
            {
                earlier.step.kind = Kind::Return;
                continue;
            }
            rows.push(row);
        }
        let mut names = candidates
            .values()
            .flatten()
            .map(|candidate| candidate.name.as_str())
            .collect::<Vec<_>>();
        names.sort_unstable();
        names.dedup();
        let implementations = (!names.is_empty()).then(|| names.join("  ·  ").into());
        let visible = (0..rows.len()).collect();
        Picker::list_with_preview(
            Self {
                origin,
                direction,
                result,
                partial,
                implementations,
                multiple_files,
                current_file: false,
                _cancellation: cancellation,
                rows,
                visible,
                selected: 0,
            },
            preview,
            window,
            cx,
        )
        .preview_minimums(
            gpui::size(rems(20.), rems(18.)),
            gpui::size(rems(18.), rems(8.)),
        )
    }
    fn current(&self, cx: &App) -> bool {
        self.origin.current(cx) && self.result.current(&self.origin.project, cx)
    }

    fn toggle_scope(&mut self, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        if self.multiple_files && self.current(cx) {
            self.current_file = !self.current_file;
            cx.defer_in(window, |picker, window, cx| picker.refresh(window, cx));
            cx.notify();
        }
    }

    fn pin(&self, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        if !editor::semantic_results::available(cx) || self.visible.is_empty() || !self.current(cx)
        {
            return;
        }
        let Some(workspace) = self
            .origin
            .editor
            .upgrade()
            .and_then(|editor| editor.read(cx).workspace())
        else {
            return;
        };
        let Some((_, buffers)) = self.result.checked(&self.origin.project, cx) else {
            return;
        };
        let Some(query) = NavigationQuery::capture(&self.origin.project, &self.origin.buffer, cx)
        else {
            return;
        };
        let locations = self.visible.iter().filter_map(|&index| {
            let step = &self.rows.get(index)?.step;
            let buffer = buffers.get(step.document)?;
            Some(Location {
                buffer: buffer.clone(),
                range: buffer
                    .read(cx)
                    .as_text_snapshot()
                    .anchor_range_inside(step.range.clone()),
            })
        });
        let Some(results) = query.resolve(locations, cx) else {
            return;
        };
        let trace = self.result.clone();
        let project = self.origin.project.downgrade();
        // The originating cursor can move after pinning. The actual call
        // path, service versions and manifests are still required.
        let mut results = results.with_guard(move |cx| {
            project
                .upgrade()
                .is_some_and(|project| trace.current(&project, cx))
        });
        if let Some(reason) = &self.partial {
            results = results.with_incomplete_reason(reason.clone());
        }
        let title = title(self.direction);
        let title = self
            .origin
            .path
            .path
            .file_name()
            .map(|name| format!("{title} · {name}"))
            .unwrap_or_else(|| title.to_owned());
        cx.emit(DismissEvent);
        editor::semantic_results::pin(&workspace, title.into(), results, window, cx);
    }

    fn active(&self) -> Option<&Row> {
        self.rows.get(*self.visible.get(self.selected)?)
    }
}

impl PickerDelegate for Flow {
    type ListItem = ListItem;
    fn name() -> &'static str {
        "local value flow"
    }
    fn match_count(&self) -> usize {
        self.visible.len()
    }
    fn selected_index(&self) -> usize {
        self.selected
    }
    fn set_selected_index(&mut self, index: usize, _: &mut Window, _: &mut Context<Picker<Self>>) {
        self.selected = index;
    }
    fn placeholder_text(&self, _: &mut Window, _: &mut App) -> Arc<str> {
        if self.implementations.is_some() {
            ui::t("Filter by implementation, call site or expression")
        } else {
            ui::t("Filter by file, method or expression")
        }
        .into()
    }
    fn update_matches(
        &mut self,
        query: String,
        _: &mut Window,
        _: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        let needle = query.trim().to_lowercase();
        self.visible = self
            .rows
            .iter()
            .enumerate()
            .filter(|(_, row)| {
                (!self.current_file || row.step.document == 0) && row.matches(&needle)
            })
            .map(|(index, _)| index)
            .collect();
        // Keep the trace in traversal order, but don't jump to a matching
        // caller variable when the query names an implementation exactly.
        self.selected = self
            .visible
            .iter()
            .position(|&index| {
                self.rows
                    .get(index)
                    .is_some_and(|row| row.is_named_implementation(&needle))
            })
            .unwrap_or_default();
        Task::ready(())
    }
    fn confirm(&mut self, secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let Some(row) = self.active() else {
            return;
        };
        if self.current(cx)
            && let Some(workspace) = self
                .origin
                .editor
                .upgrade()
                .and_then(|editor| editor.read(cx).workspace())
        {
            let origin = self.origin.clone();
            let result = self.result.clone();
            let step = row.step.clone();
            window.defer(cx, move |window, cx| {
                workspace.update(cx, |workspace, cx| {
                    let Some((_, buffers)) = result.checked(workspace.project(), cx) else {
                        workspace.show_toast(
                            Toast::new(
                                NotificationId::unique::<Flow>(),
                                ui::t("Value locations changed. Trace the value again."),
                            )
                            .autohide(),
                            cx,
                        );
                        return;
                    };
                    if !origin.current(cx)
                        || workspace.active_item_as::<Editor>(cx) != origin.editor.upgrade()
                        || !Origin::capture(workspace, cx).is_some_and(|now| {
                            now.buffer == origin.buffer
                                && now.position.to_offset(&now.snapshot)
                                    == origin.position.to_offset(&origin.snapshot)
                        })
                    {
                        return;
                    }
                    let Some(buffer) = buffers.get(step.document).cloned() else {
                        return;
                    };
                    let range = buffer
                        .read(cx)
                        .as_text_snapshot()
                        .anchor_range_inside(step.range);
                    editor::semantic_results::open(
                        workspace,
                        Location { buffer, range },
                        secondary,
                        window,
                        cx,
                    );
                });
            });
        }
        cx.emit(DismissEvent);
    }
    fn dismissed(&mut self, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        cx.emit(DismissEvent);
    }
    fn try_get_preview_data_for_match(&self, cx: &App) -> Option<PreviewUpdate> {
        if !self.origin.current(cx) {
            return None;
        }
        let step = &self.active()?.step;
        let range = step.range.clone();
        let (_, buffers) = self.result.checked(&self.origin.project, cx)?;
        let buffer = buffers.get(step.document)?;
        Some(PreviewUpdate::from_buffer(
            buffer.clone(),
            picker::MatchLocation {
                anchor_range: buffer
                    .read(cx)
                    .as_text_snapshot()
                    .anchor_range_inside(range.clone()),
                range,
            },
        ))
    }
    fn actions_menu(
        &self,
        _: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Vec<picker::PickerAction> {
        let mut actions = Vec::new();
        if self.multiple_files {
            actions.push(
                picker::PickerAction::button(
                    ui::t("Current File"),
                    CycleNavigationScope.boxed_clone(),
                )
                .toggled(self.current_file),
            );
        }
        if self.current(cx) && !self.visible.is_empty() && editor::semantic_results::available(cx) {
            actions.push(picker::PickerAction::button(
                ui::t("Show in Find Window"),
                PinNavigationResults.boxed_clone(),
            ));
        }
        actions
    }

    fn render_header(&self, _: &mut Window, cx: &mut Context<Picker<Self>>) -> Option<AnyElement> {
        if !self.current(cx) {
            return None;
        }
        let selected = self.active();
        let location = selected
            .map(|selected| {
                if selected.candidate.is_some() {
                    format!("{}:{}:{}", selected.path, selected.line, selected.column).into()
                } else {
                    selected.path.clone()
                }
            })
            .unwrap_or_default();
        let heading = h_flex()
            .px_3()
            .py_1()
            .gap_2()
            .min_w_0()
            .child(
                Icon::new(if self.direction == Direction::Sources {
                    IconName::ArrowUp
                } else {
                    IconName::ArrowDown
                })
                .color(Color::Muted),
            )
            .child(Label::new(title(self.direction)).weight(gpui::FontWeight::SEMIBOLD))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(Label::new(location).truncate_start().color(Color::Muted)),
            )
            .when(self.multiple_files, |row| {
                row.child(
                    IconButton::toolbar("flow-current-file", IconName::File, ui::t("Current File"))
                        .toggle_state(self.current_file)
                        .tooltip(Tooltip::text(ui::t("Current File")))
                        .on_click(cx.listener(|picker, _, window, cx| {
                            picker.delegate.toggle_scope(window, cx)
                        })),
                )
            })
            .when(editor::semantic_results::available(cx), |row| {
                row.child(
                    IconButton::toolbar("flow-pin", IconName::Pin, ui::t("Show in Find Window"))
                        .disabled(self.visible.is_empty())
                        .tooltip(Tooltip::text(ui::t("Show in Find Window")))
                        .on_click(
                            cx.listener(|picker, _, window, cx| picker.delegate.pin(window, cx)),
                        ),
                )
            });
        let heading = v_flex().w_full().min_w_0().child(heading).when_some(
            self.partial.as_ref(),
            |header, details| {
                header.child(
                    h_flex()
                        .id("value-flow-incomplete")
                        .aria_label(details.clone())
                        .tooltip(Tooltip::text(details.clone()))
                        .px_3()
                        .pb_1()
                        .gap_1()
                        .min_w_0()
                        .child(
                            Icon::new(IconName::Warning)
                                .size(IconSize::Small)
                                .color(Color::Warning),
                        )
                        .child(
                            Label::new(details.clone())
                                .color(Color::Warning)
                                .size(LabelSize::Small)
                                .truncate(),
                        ),
                )
            },
        );
        let Some(implementations) = &self.implementations else {
            return Some(heading.into_any_element());
        };
        let context = if let Some(candidate) = selected.and_then(|row| row.candidate.as_ref()) {
            format!(
                "{}  {}   ·   {}  {}",
                ui::t("Declaration"),
                candidate.declaration,
                ui::t("Call site"),
                candidate.call_site,
            )
        } else {
            format!("{}  {implementations}", ui::t("Possible implementations"))
        };
        Some(
            heading
                .child(
                    div().px_3().pb_1().min_w_0().child(
                        Label::new(context)
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .truncate_middle(),
                    ),
                )
                .into_any_element(),
        )
    }
    fn render_match(
        &self,
        index: usize,
        selected: bool,
        _: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<ListItem> {
        if !self.current(cx) {
            return None;
        }
        let row = self.rows.get(*self.visible.get(index)?)?;
        let boundary = matches!(
            row.step.kind,
            Kind::Call | Kind::Field | Kind::Loop | Kind::Unknown
        );
        let icon = if boundary {
            IconName::Warning
        } else if row.step.conditional {
            IconName::GitBranch
        } else if row.candidate.is_some() {
            IconName::GitGraph
        } else if row.step.kind == Kind::Invocation {
            IconName::ArrowUpRight
        } else {
            IconName::ArrowDownRight
        };
        let position = if row.candidate.is_some() {
            format!("{}:{}", row.file_label, row.line)
        } else {
            row.line.to_string()
        };
        Some(
            ListItem::new(("value-flow", index))
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .when_some(row.candidate.as_ref(), |item, candidate| {
                    item.aria_label(format!(
                        "{}  {}  {}:{}\n{}",
                        label(row.step.kind),
                        row.text,
                        row.path,
                        row.line,
                        candidate.details
                    ))
                    .tooltip(Tooltip::text(candidate.details.clone()))
                })
                .child(
                    h_flex()
                        .min_w_0()
                        .w_full()
                        .gap_2()
                        .pl(px(row.step.depth.min(6) as f32 * 10.))
                        .child(Icon::new(icon).size(IconSize::Small).color(if boundary {
                            Color::Warning
                        } else if row.candidate.is_some() {
                            Color::Accent
                        } else {
                            Color::Muted
                        }))
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .child(div().min_w_0().w_full().truncate().child(
                                    super::render_source_match(
                                        row.text.clone(),
                                        row.highlight.clone(),
                                        &[],
                                        cx,
                                    ),
                                ))
                                .child(row.description(self.multiple_files, cx)),
                        )
                        .child(
                            v_flex()
                                .items_end()
                                .max_w(rems(7.))
                                .child(
                                    Label::new(position)
                                        .size(LabelSize::Small)
                                        .truncate_start()
                                        .color(Color::Muted),
                                )
                                .when_some(row.candidate.as_ref(), |column, candidate| {
                                    let position =
                                        candidate.call_site.rsplit('/').next().unwrap_or_default();
                                    column.child(
                                        Label::new(position.to_owned())
                                            .size(LabelSize::Small)
                                            .truncate_start()
                                            .color(Color::Muted),
                                    )
                                }),
                        ),
                ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use editor::test::editor_lsp_test_context::EditorLspTestContext;
    use gpui::TestAppContext;
    use project::trusted_worktrees::{self, PathTrust};

    #[test]
    fn value_flow_paths_distinguish_crate_and_package_entry_points() {
        let paths = [
            "packages/store/src/index.ts",
            "packages/tools/src/index.ts",
            "src/index.ts",
            "app/src/unique.ts",
            "pkg/otherindex.ts",
            "app/lib.rs",
            "lib.rs",
        ]
        .map(SharedString::from);
        assert_eq!(
            document_label("packages/store/src/index.ts", &paths),
            "store/src/index.ts"
        );
        assert_eq!(
            document_label("packages/tools/src/index.ts", &paths),
            "tools/src/index.ts"
        );
        assert_eq!(document_label("src/index.ts", &paths), "src/index.ts");
        assert_eq!(document_label("app/src/unique.ts", &paths), "unique.ts");
        assert_eq!(document_label("pkg/otherindex.ts", &paths), "otherindex.ts");
        assert_eq!(document_label("app/lib.rs", &paths), "app/lib.rs");
        assert_eq!(document_label("lib.rs", &paths), "lib.rs");
    }

    fn trust_project(context: &mut EditorLspTestContext) {
        context.update_workspace(|workspace, _, cx| {
            let project = workspace.project().read(cx);
            let store = project.worktree_store();
            let id = project
                .visible_worktrees(cx)
                .next()
                .expect("worktree")
                .read(cx)
                .id();
            if TrustedWorktrees::try_get_global(cx).is_none() {
                trusted_worktrees::init(Default::default(), cx);
            }
            trusted_worktrees::track_worktree_trust(store.clone(), None, None, None, cx);
            TrustedWorktrees::try_get_global(cx)
                .expect("trusted store")
                .update(cx, |trust, cx| {
                    trust.trust(&store, [PathTrust::Worktree(id)].into_iter().collect(), cx);
                });
        });
    }

    #[gpui::test]
    async fn data_flow_pinned_values_keep_proof_after_the_picker_closes(cx: &mut TestAppContext) {
        crate::tests::install_pins(cx);
        cx.update(crate::init);
        let mut context = EditorLspTestContext::new_rust(Default::default(), cx).await;
        trust_project(&mut context);
        context.set_state("fn main() { let rate = 8; let cost = rate; let total = coˇst; }");
        context.run_until_parked();
        context.dispatch_action(ShowValueSources);
        context.run_until_parked();
        assert!(
            context
                .update_workspace(|workspace, _, cx| workspace.active_modal::<Picker<Flow>>(cx))
                .is_some()
        );
        context.dispatch_action(crate::PinNavigationResults);
        context.run_until_parked();
        assert!(
            context
                .update_workspace(|workspace, _, cx| workspace.active_modal::<Picker<Flow>>(cx))
                .is_none()
        );
        context.update(|_, cx| {
            let pins = &cx.global::<crate::tests::Pins>().0;
            assert_eq!(pins.len(), 1);
            assert!(
                pins.first()
                    .and_then(|pin| pin.checked(cx))
                    .is_some_and(|positions| positions.len() >= 2)
            );
        });
        context.set_state("fn changed() {ˇ}");
        context.run_until_parked();
        context.update(|_, cx| {
            assert!(
                cx.global::<crate::tests::Pins>()
                    .0
                    .iter()
                    .all(|pin| !pin.current(cx))
            )
        });
    }

    #[gpui::test]
    async fn data_flow_picker_filters_by_owner_and_selects_the_called_parameter(
        cx: &mut TestAppContext,
    ) {
        let mut context = EditorLspTestContext::new_rust(Default::default(), cx).await;
        trust_project(&mut context);
        let source = "fn subtotal(units: i32) -> i32 {\n    units\n}\nfn main() { let count = 2; let cost = subtotal(count); let total = coˇst; }";
        context.set_state(source);
        context.run_until_parked();
        context.update_workspace(|workspace, window, cx| {
            show(workspace, Direction::Sources, window, cx).detach()
        });
        context.run_until_parked();
        let picker = context
            .update_workspace(|workspace, _, cx| workspace.active_modal::<Picker<Flow>>(cx))
            .expect("flow");
        context.assert_editor_state(source);
        context.update(|window, cx| {
            picker.update(cx, |picker, cx| {
                let flow = &mut picker.delegate;
                assert!(
                    flow.rows
                        .iter()
                        .any(|row| row.step.kind == Kind::Invocation)
                );
                flow.update_matches("subtotal".into(), window, cx).detach();
                assert!(
                    flow.visible
                        .iter()
                        .filter_map(|index| flow.rows.get(*index))
                        .any(|row| row.owner.as_deref() == Some("subtotal")
                            && row.text.as_str() == "units")
                );
                let position = flow
                    .visible
                    .iter()
                    .position(|index| {
                        flow.rows.get(*index).is_some_and(|row| {
                            row.step.kind == Kind::Parameter
                                && row.owner.as_deref() == Some("subtotal")
                        })
                    })
                    .expect("parameter in callee");
                flow.set_selected_index(position, window, cx);
                let row = flow.active().expect("selected");
                assert_eq!(row.text.get(row.highlight.clone()), Some("units"));
                assert!(flow.try_get_preview_data_for_match(cx).is_some());
                flow.confirm(false, window, cx);
            })
        });
        context.run_until_parked();
        context.assert_editor_state("fn subtotal(«unitsˇ»: i32) -> i32 {\n    units\n}\nfn main() { let count = 2; let cost = subtotal(count); let total = cost; }");
    }

    #[gpui::test]
    async fn data_flow_picker_previews_local_sources_and_retires_after_an_edit(
        cx: &mut TestAppContext,
    ) {
        let mut context = EditorLspTestContext::new_rust(Default::default(), cx).await;
        trust_project(&mut context);
        context.set_state("fn main() { let rate = 8; let cost = rate; let total = coˇst; }");
        context.run_until_parked();
        context.update_workspace(|workspace, window, cx| {
            show(workspace, Direction::Sources, window, cx).detach()
        });
        context.run_until_parked();
        let picker = context
            .update_workspace(|workspace, _, cx| workspace.active_modal::<Picker<Flow>>(cx))
            .expect("source trace");
        let buffer = context.update(|_, cx| {
            let delegate = &picker.read(cx).delegate;
            assert!(!delegate.visible.is_empty());
            assert!(delegate.try_get_preview_data_for_match(cx).is_some());
            delegate.origin.buffer.clone()
        });
        context.update(|_, cx| {
            buffer.update(cx, |buffer, cx| {
                buffer.edit([(0..0, "// changed\n")], None, cx)
            })
        });
        context.run_until_parked();
        assert!(
            context
                .update_workspace(|workspace, _, cx| workspace.active_modal::<Picker<Flow>>(cx))
                .is_none()
        );
    }

    const CALCULATE: &str = "fn calculate(rate: &dyn Price, amount: i32) -> i32 {\n    let value = rate.scale(amount);\n    valˇue\n}";
    const PRICE: &str = "trait Price { fn scale(&self, input: i32) -> i32; }";
    const DOUBLE: &str =
        "impl Price for Double { fn scale(&self, input: i32) -> i32 { input * 2 } }";
    const ADD: &str = "impl Price for Add { fn scale(&self, input: i32) -> i32 { input + 1 } }";

    async fn dynamic_trace(
        source: &str,
        direction: Direction,
        implementations: &[(&str, &str)],
        cx: &mut TestAppContext,
    ) -> (EditorLspTestContext, Entity<Picker<Flow>>) {
        let mut context = EditorLspTestContext::new_rust(
            lsp::ServerCapabilities {
                text_document_sync: Some(lsp::TextDocumentSyncCapability::Kind(
                    lsp::TextDocumentSyncKind::INCREMENTAL,
                )),
                definition_provider: Some(lsp::OneOf::Left(true)),
                implementation_provider: Some(lsp::ImplementationProviderCapability::Simple(true)),
                ..Default::default()
            },
            cx,
        )
        .await;
        trust_project(&mut context);
        let fs = context
            .update_workspace(|workspace, _, cx| workspace.project().read(cx).fs().as_fake());
        let root = EditorLspTestContext::root_path().join("dir");
        let location = |path: &str, text: &str| {
            let start = text.find("scale").expect("method name") as u32;
            lsp::Location::new(
                lsp::Uri::from_file_path(root.join(path)).expect("URI"),
                lsp::Range::new(
                    lsp::Position::new(0, start),
                    lsp::Position::new(0, start + 5),
                ),
            )
        };
        fs.insert_file(&root.join("price.rs"), PRICE.as_bytes().to_vec())
            .await;
        let declaration = location("price.rs", PRICE);
        let mut targets = Vec::new();
        for &(path, text) in implementations {
            fs.insert_file(&root.join(path), text.as_bytes().to_vec())
                .await;
            targets.push(location(path, text));
        }
        // Repeated server answers should not multiply a candidate's paths.
        if let Some(first) = targets.first().cloned() {
            targets.push(first);
        }
        let caller = context.buffer_lsp_url.clone();
        let calls = source
            .replace('ˇ', "")
            .lines()
            .enumerate()
            .flat_map(|(line, text)| {
                text.match_indices("scale(")
                    .map(move |(column, _)| lsp::Position::new(line as u32, column as u32))
            })
            .collect::<Vec<_>>();
        context
            .lsp
            .set_request_handler::<lsp::request::GotoDefinition, _, _>({
                let declaration = declaration.clone();
                move |params, _| {
                    let target = params.text_document_position_params;
                    let reply = (target.text_document.uri == caller
                        && calls.contains(&target.position))
                    .then(|| lsp::GotoDefinitionResponse::Scalar(declaration.clone()));
                    async move { Ok(reply) }
                }
            });
        context
            .lsp
            .set_request_handler::<lsp::request::GotoImplementation, _, _>(move |params, _| {
                let target = params.text_document_position_params;
                let reply = (target.text_document.uri == declaration.uri
                    && target.position == declaration.range.start)
                    .then(|| lsp::GotoDefinitionResponse::Array(targets.clone()));
                async move { Ok(reply) }
            });
        context.set_state(source);
        context.run_until_parked();
        context.update_workspace(|workspace, window, cx| {
            show(workspace, direction, window, cx).detach()
        });
        context.run_until_parked();
        let picker = context
            .update_workspace(|workspace, _, cx| workspace.active_modal::<Picker<Flow>>(cx))
            .expect("dynamic trace");
        (context, picker)
    }

    #[gpui::test]
    async fn data_flow_dispatch_filter_preview_and_jump_select_the_same_implementation(
        cx: &mut TestAppContext,
    ) {
        let (mut context, picker) = dynamic_trace(
            CALCULATE,
            Direction::Sources,
            &[("extra.rs", ADD), ("pair.rs", DOUBLE)],
            cx,
        )
        .await;
        let expected = DOUBLE.find("input * 2").expect("return");
        let range = expected..expected + "input * 2".len();
        context.update(|window, cx| {
            picker.update(cx, |picker, cx| {
                let flow = &mut picker.delegate;
                let all = flow.match_count();
                for (query, path) in [("Double", "dir/pair.rs"), ("add.scale", "dir/extra.rs")] {
                    flow.update_matches(query.into(), window, cx).detach();
                    let selected = flow.active().expect("candidate selected by its type");
                    assert_eq!(selected.path.as_str(), path);
                    assert_eq!(selected.step.kind, Kind::Return);
                    let matches = || {
                        flow.visible
                            .iter()
                            .filter_map(|index| flow.rows.get(*index))
                            .filter(|row| row.path == selected.path)
                    };
                    assert_eq!(
                        matches()
                            .filter(|row| row.step.range == selected.step.range)
                            .count(),
                        1,
                        "the implicit return and its expression should share one jump"
                    );
                    assert!(
                        matches().any(|row| {
                            row.step.kind == Kind::Read
                                && row.text.get(row.highlight.clone()) == Some("input")
                        }),
                        "retain the individual operands"
                    );
                    let preview = flow.try_get_preview_data_for_match(cx).expect("preview");
                    let picker::PreviewSource::Buffer(buffer) = preview.source else {
                        panic!("expected an existing implementation buffer");
                    };
                    assert_eq!(
                        buffer.read(cx).file().expect("file").path().as_unix_str(),
                        path
                    );
                    assert_eq!(
                        preview.match_location.expect("range").range,
                        selected.step.range
                    );
                }
                flow.update_matches(String::new(), window, cx).detach();
                assert_eq!(flow.match_count(), all);
                flow.update_matches("absent method".into(), window, cx)
                    .detach();
                assert!(flow.active().is_none());
                assert!(flow.try_get_preview_data_for_match(cx).is_none());
                flow.confirm(false, window, cx);
            });
        });
        context.run_until_parked();
        context.assert_editor_state(CALCULATE);
        context.update_workspace(|workspace, window, cx| {
            let active = workspace
                .active_modal::<Picker<Flow>>(cx)
                .expect("empty filter remains editable");
            active.update(cx, |picker, cx| {
                let flow = &mut picker.delegate;
                flow.update_matches("dOuBle".into(), window, cx).detach();
                assert_eq!(flow.active().expect("restored candidate").step.range, range);
                flow.confirm(false, window, cx);
            });
        });
        context.run_until_parked();
        context.update_workspace(|workspace, _, cx| {
            assert_eq!(
                workspace
                    .active_project_path(cx)
                    .expect("target")
                    .path
                    .as_unix_str(),
                "dir/pair.rs"
            );
            let editor = workspace.active_item_as::<Editor>(cx).expect("editor");
            let selection = editor.read(cx).selections.newest_anchor();
            let document = editor.read(cx).buffer().read(cx);
            let (buffer, start) = document
                .text_anchor_for_position(selection.start, cx)
                .expect("start");
            let (_, end) = document
                .text_anchor_for_position(selection.end, cx)
                .expect("end");
            let snapshot = buffer.read(cx).as_text_snapshot();
            assert_eq!(start.to_offset(snapshot)..end.to_offset(snapshot), range);
        });
    }

    #[gpui::test]
    async fn data_flow_dispatch_without_a_target_stops_at_the_call(cx: &mut TestAppContext) {
        let (mut context, picker) = dynamic_trace(CALCULATE, Direction::Sources, &[], cx).await;
        context.update(|_, cx| {
            let flow = &picker.read(cx).delegate;
            let details = flow.partial.as_ref().expect("reason for the partial trace");
            assert!(details.contains(ui::t("Partial results")));
            assert!(
                details.contains(reason_label(IncompleteReason::OpenDispatch)),
                "{details}"
            );
            assert!(flow.implementations.is_none());
            assert!(
                flow.rows
                    .iter()
                    .all(|row| row.path.as_str() == "dir/file.rs")
            );
            assert!(flow.rows.iter().any(|row| {
                row.step.kind == Kind::Call
                    && row.text.get(row.highlight.clone()) == Some("rate.scale(amount)")
            }));
        });
    }

    #[gpui::test]
    async fn data_flow_dispatch_type_filter_prefers_the_target_over_matching_local_text(
        cx: &mut TestAppContext,
    ) {
        let source = "fn calculate(rate: &dyn Price, amount: i32) -> i32 { let double_cost = rate.scale(amount); double_coˇst }";
        let (mut context, picker) =
            dynamic_trace(source, Direction::Sources, &[("pair.rs", DOUBLE)], cx).await;
        context.update(|window, cx| {
            picker.update(cx, |picker, cx| {
                let flow = &mut picker.delegate;
                flow.update_matches("Double".into(), window, cx).detach();
                let selected = flow.active().expect("selected implementation");
                assert_eq!(selected.path.as_str(), "dir/pair.rs");
                assert_eq!(selected.step.kind, Kind::Return);
                assert!(flow.visible.iter().any(|&index| {
                    flow.rows
                        .get(index)
                        .is_some_and(|row| row.path.as_str() == "dir/file.rs")
                }));
                flow.update_matches("double_cost".into(), window, cx)
                    .detach();
                assert_eq!(
                    flow.active().expect("local binding").path.as_str(),
                    "dir/file.rs"
                );
            });
        });
    }

    #[gpui::test]
    async fn data_flow_dispatch_declaration_edits_retire_an_implementation_preview(
        cx: &mut TestAppContext,
    ) {
        let (mut context, picker) =
            dynamic_trace(CALCULATE, Direction::Sources, &[("pair.rs", DOUBLE)], cx).await;
        context.update(|window, cx| {
            let declaration = picker.update(cx, |picker, cx| {
                let flow = &mut picker.delegate;
                flow.update_matches("Double".into(), window, cx).detach();
                let candidate = flow
                    .active()
                    .and_then(|row| row.candidate.as_ref())
                    .expect("possible target");
                assert_eq!(candidate.name.as_str(), "Double.scale");
                assert_eq!(candidate.declaration.as_str(), "Price.scale");
                assert_eq!(candidate.call_site.as_str(), "dir/file.rs:2:22");
                assert!(candidate.details.contains(ui::t("Possible implementation")));
                assert!(flow.try_get_preview_data_for_match(cx).is_some());
                let (_, documents) = flow
                    .result
                    .checked(&flow.origin.project, cx)
                    .expect("trace");
                documents
                    .iter()
                    .find(|document| {
                        document
                            .read(cx)
                            .file()
                            .is_some_and(|file| file.path().as_unix_str() == "dir/price.rs")
                    })
                    .expect("interface document")
                    .clone()
            });
            declaration.update(cx, |buffer, cx| {
                buffer.edit([(0..0, "// changed contract\n")], None, cx);
            });
            picker.update(cx, |picker, cx| {
                assert!(picker.delegate.try_get_preview_data_for_match(cx).is_none());
                picker.delegate.confirm(false, window, cx);
            });
        });
        context.run_until_parked();
        context.assert_editor_state(CALCULATE);
        context.update_workspace(|workspace, _, cx| {
            assert!(workspace.active_modal::<Picker<Flow>>(cx).is_none());
            assert_eq!(
                workspace
                    .active_project_path(cx)
                    .expect("source")
                    .path
                    .as_unix_str(),
                "dir/file.rs"
            );
        });
    }

    #[gpui::test]
    async fn data_flow_dispatch_distinguishes_repeated_calls_on_the_same_line(
        cx: &mut TestAppContext,
    ) {
        let source = "fn calculate(rate: &dyn Price, amoˇunt: i32) -> i32 {\n    rate.scale(amount) + rate.scale(amount)\n}";
        let (mut context, picker) =
            dynamic_trace(source, Direction::Sinks, &[("pair.rs", DOUBLE)], cx).await;
        context.update(|window, cx| {
            picker.update(cx, |picker, cx| {
                let flow = &mut picker.delegate;
                for (filter, count) in [
                    ("Price.scale", 2),
                    ("Double file.rs:2:10", 1),
                    ("Double file.rs:2:31", 1),
                    ("Double file.rs:2:29", 0),
                ] {
                    flow.update_matches(filter.into(), window, cx).detach();
                    for (kind, text) in [(Kind::Parameter, "input"), (Kind::Return, "input * 2")] {
                        let rows = flow
                            .visible
                            .iter()
                            .filter_map(|index| flow.rows.get(*index))
                            .filter(|row| {
                                row.step.kind == kind && row.path.as_str() == "dir/pair.rs"
                            })
                            .collect::<Vec<_>>();
                        assert_eq!(rows.len(), count, "{filter} {kind:?}");
                        for row in rows {
                            assert_eq!(row.text.get(row.highlight.clone()), Some(text));
                        }
                    }
                }
            });
        });
    }

    const TARGET: &str = "pub fn price(amount: i32) -> i32 { amount * 2 }";

    async fn cross_document(
        cx: &mut TestAppContext,
    ) -> (EditorLspTestContext, Entity<Picker<Flow>>) {
        let mut context = EditorLspTestContext::new_rust(
            lsp::ServerCapabilities {
                text_document_sync: Some(lsp::TextDocumentSyncCapability::Kind(
                    lsp::TextDocumentSyncKind::INCREMENTAL,
                )),
                definition_provider: Some(lsp::OneOf::Left(true)),
                ..Default::default()
            },
            cx,
        )
        .await;
        trust_project(&mut context);
        let fs = context
            .update_workspace(|workspace, _, cx| workspace.project().read(cx).fs().as_fake());
        let path = EditorLspTestContext::root_path().join("dir/calc.rs");
        fs.insert_file(&path, TARGET.as_bytes().to_vec()).await;
        let uri = lsp::Uri::from_file_path(&path).expect("URI");
        context
            .lsp
            .set_request_handler::<lsp::request::GotoDefinition, _, _>(move |_, _| {
                let uri = uri.clone();
                async move {
                    Ok(Some(lsp::GotoDefinitionResponse::Scalar(
                        lsp::Location::new(
                            uri,
                            lsp::Range::new(lsp::Position::new(0, 7), lsp::Position::new(0, 12)),
                        ),
                    )))
                }
            });
        context.set_state("fn quote(units: i32) -> i32 { let total = calc::price(units); toˇtal }");
        context.run_until_parked();
        context.update_workspace(|workspace, window, cx| {
            show(workspace, Direction::Sources, window, cx).detach()
        });
        context.run_until_parked();
        let picker = context
            .update_workspace(|workspace, _, cx| workspace.active_modal::<Picker<Flow>>(cx))
            .expect("trace");
        context.update(|window, cx| {
            picker.update(cx, |picker, cx| {
                let flow = &mut picker.delegate;
                flow.update_matches("dir/calc.rs".into(), window, cx)
                    .detach();
                assert!(flow.multiple_files);
                assert!(flow.visible.iter().all(|index| {
                    flow.rows
                        .get(*index)
                        .is_some_and(|row| row.path.as_str() == "dir/calc.rs")
                }));
                flow.selected = flow
                    .visible
                    .iter()
                    .position(|&index| {
                        flow.rows
                            .get(index)
                            .is_some_and(|row| row.step.kind == Kind::Parameter)
                    })
                    .expect("parameter");
                assert!(flow.try_get_preview_data_for_match(cx).is_some());
            });
        });
        (context, picker)
    }

    #[gpui::test]
    async fn data_flow_file_filter_previews_and_opens_the_target_parameter(
        cx: &mut TestAppContext,
    ) {
        let (mut context, picker) = cross_document(cx).await;
        context.update(|window, cx| {
            picker.update(cx, |picker, cx| picker.delegate.confirm(false, window, cx));
        });
        context.run_until_parked();
        context.update_workspace(|workspace, _, cx| {
            let active = workspace.active_project_path(cx).expect("target");
            assert_eq!(active.path.as_unix_str(), "dir/calc.rs");
            let editor = workspace.active_item_as::<Editor>(cx).expect("editor");
            let selection = editor.read(cx).selections.newest_anchor();
            let snapshot = editor.read(cx).buffer().read(cx).snapshot(cx);
            assert_eq!(
                snapshot
                    .text_for_range(selection.start..selection.end)
                    .collect::<String>(),
                "amount"
            );
        });
    }

    #[gpui::test]
    async fn data_flow_edits_in_a_callee_invalidate_preview_and_confirmation(
        cx: &mut TestAppContext,
    ) {
        let (mut context, picker) = cross_document(cx).await;
        context.update(|window, cx| {
            let target = {
                let flow = &picker.read(cx).delegate;
                let (_, documents) = flow
                    .result
                    .checked(&flow.origin.project, cx)
                    .expect("valid");
                documents.get(1).expect("callee").clone()
            };
            target.update(cx, |buffer, cx| {
                buffer.edit([(0..0, "// stale\n")], None, cx)
            });
            picker.update(cx, |picker, cx| {
                assert!(picker.delegate.try_get_preview_data_for_match(cx).is_none());
                picker.delegate.confirm(false, window, cx);
            });
        });
        context.run_until_parked();
        context.update_workspace(|workspace, _, cx| {
            assert!(workspace.active_modal::<Picker<Flow>>(cx).is_none());
            assert_eq!(
                workspace
                    .active_project_path(cx)
                    .expect("source")
                    .path
                    .as_unix_str(),
                "dir/file.rs"
            );
        });
    }

    #[gpui::test]
    async fn data_flow_edit_between_enter_and_deferred_navigation_cancels_the_jump(
        cx: &mut TestAppContext,
    ) {
        let (mut context, picker) = cross_document(cx).await;
        context.update(|window, cx| {
            let target = {
                let flow = &picker.read(cx).delegate;
                let (_, documents) = flow
                    .result
                    .checked(&flow.origin.project, cx)
                    .expect("trace");
                documents.get(1).expect("callee").clone()
            };
            picker.update(cx, |picker, cx| picker.delegate.confirm(false, window, cx));
            target.update(cx, |buffer, cx| {
                buffer.edit([(0..0, "// changed after Enter\n")], None, cx)
            });
        });
        context.run_until_parked();
        context.update_workspace(|workspace, _, cx| {
            assert_eq!(
                workspace
                    .active_project_path(cx)
                    .expect("source")
                    .path
                    .as_unix_str(),
                "dir/file.rs"
            );
            assert!(workspace.active_modal::<Picker<Flow>>(cx).is_none());
        });
    }

    #[gpui::test]
    async fn data_flow_secondary_confirmation_preserves_the_original_pane(cx: &mut TestAppContext) {
        let (mut context, picker) = cross_document(cx).await;
        let original = context.update_workspace(|workspace, _, cx| {
            workspace.active_item_as::<Editor>(cx).expect("caller")
        });
        context.update(|window, cx| {
            picker.update(cx, |picker, cx| picker.delegate.confirm(true, window, cx));
        });
        context.run_until_parked();
        context.update_workspace(|workspace, _, cx| {
            assert_eq!(workspace.panes().len(), 2);
            assert_eq!(
                workspace
                    .active_project_path(cx)
                    .expect("target")
                    .path
                    .as_unix_str(),
                "dir/calc.rs"
            );
            assert!(
                workspace
                    .items_of_type::<Editor>(cx)
                    .any(|item| item == original)
            );
        });
    }
}
