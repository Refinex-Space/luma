use editor::{
    Editor,
    actions::{ShowValueSinks, ShowValueSources},
};
use gpui::{DismissEvent, Entity, Task, WeakEntity};
use language::{
    Buffer, BufferEvent, BufferSnapshot,
    value_flow::{Direction, Kind, Step, Trace},
};
use picker::{Picker, PickerDelegate, PreviewUpdate};
use project::{
    Event, File, Project, ProjectPath,
    symbol_trace::value_flow::ValueTrace,
    trusted_worktrees::{TrustedWorktrees, TrustedWorktreesEvent},
};
use settings::SettingsStore;
use std::{cell::RefCell, rc::Rc, sync::Arc};
use text::{Anchor, ToOffset as _};
use ui::{ListItem, ListItemSpacing, prelude::*};
use util::ResultExt as _;
use workspace::{Toast, Workspace, notifications::NotificationId};

pub(super) fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, _| {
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
                            if trace.incomplete {
                                ui::t("The value crosses an unresolved boundary.")
                            } else {
                                ui::t("No further local values")
                            },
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

struct Row {
    step: Step,
    path: SharedString,
    text: SharedString,
    highlight: std::ops::Range<usize>,
    owner: Option<SharedString>,
    line: u32,
}

struct Flow {
    origin: Origin,
    result: Rc<ValueTrace>,
    multiple_files: bool,
    _cancellation: Task<()>,
    direction: Direction,
    incomplete: bool,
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
                picker.update(cx, |_, cx| cx.emit(DismissEvent));
            }
        });
        let multiple_files = trace.steps.iter().any(|step| step.document != 0);
        let incomplete = trace.incomplete;
        for buffer in buffers {
            cx.subscribe(buffer, |_, _, event: &BufferEvent, cx| {
                if matches!(
                    event,
                    BufferEvent::Edited { .. }
                        | BufferEvent::FileHandleChanged
                        | BufferEvent::Reloaded
                        | BufferEvent::LanguageChanged(_)
                ) {
                    cx.emit(DismissEvent);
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
                cx.emit(DismissEvent);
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
                    cx.emit(DismissEvent);
                }
            })
            .detach();
        }
        cx.observe_global::<SettingsStore>(|picker, cx| {
            if !picker.delegate.current(cx) {
                cx.emit(DismissEvent);
            }
        })
        .detach();
        let mut rows = trace
            .steps
            .iter()
            .cloned()
            .filter_map(|step| {
                let buffer = buffers.get(step.document)?.read(cx);
                let path = ProjectPath::from_file(buffer.file()?.as_ref(), cx);
                let snapshot = buffer.as_text_snapshot();
                let line = snapshot.offset_to_point(step.range.start).row;
                let line_start = snapshot.point_to_offset(text::Point::new(line, 0));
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
                    step,
                    path: path.path.as_unix_str().to_owned().into(),
                    text: text.into(),
                    highlight,
                    owner,
                    line: line + 1,
                })
            })
            .collect::<Vec<_>>();
        // Rust's implicit return often occupies the exact same range as
        // the tail expression. Keep one jump for that pair, but keep the
        // individual operands even if they share a source line.
        rows.dedup_by(|later, earlier| {
            if later.step.document == earlier.step.document
                && later.step.range == earlier.step.range
                && later.step.owner == earlier.step.owner
                && later.step.conditional == earlier.step.conditional
                && matches!(
                    (earlier.step.kind, later.step.kind),
                    (Kind::Return, Kind::Expression) | (Kind::Expression, Kind::Return)
                )
            {
                earlier.step.kind = Kind::Return;
                true
            } else {
                false
            }
        });
        let visible = (0..rows.len()).collect();
        Picker::list_with_preview(
            Self {
                origin,
                direction,
                result,
                incomplete,
                multiple_files,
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
        ui::t("Filter by file, method or expression").into()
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
                needle.is_empty()
                    || row.path.to_lowercase().contains(&needle)
                    || row.text.to_lowercase().contains(&needle)
                    || row
                        .owner
                        .as_ref()
                        .is_some_and(|name| name.to_lowercase().contains(&needle))
                    || label(row.step.kind).to_lowercase().contains(&needle)
            })
            .map(|(index, _)| index)
            .collect();
        self.selected = 0;
        Task::ready(())
    }
    fn confirm(&mut self, secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        if let Some(row) = self.active()
            && self.current(cx)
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
                    let document = buffer.read(cx);
                    let range = document.offset_to_point(step.range.start)
                        ..document.offset_to_point(step.range.end);
                    let pane = secondary.then(|| workspace.adjacent_pane(window, cx));
                    let editor = workspace.open_project_item::<Editor>(
                        pane, buffer, true, true, true, false, window, cx,
                    );
                    editor.update(cx, |editor, cx| {
                        editor.go_to_singleton_buffer_range(range, window, cx)
                    });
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
    fn render_header(&self, _: &mut Window, cx: &mut Context<Picker<Self>>) -> Option<AnyElement> {
        if !self.current(cx) {
            return None;
        }
        Some(
            h_flex()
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
                    Label::new(
                        self.active()
                            .map(|row| row.path.clone())
                            .unwrap_or_default(),
                    )
                    .truncate()
                    .color(Color::Muted),
                )
                .when(self.incomplete, |row| {
                    row.child(
                        Label::new(ui::t("Partial results"))
                            .color(Color::Warning)
                            .size(LabelSize::Small),
                    )
                })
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
        } else if row.step.kind == Kind::Invocation {
            IconName::ArrowUpRight
        } else if row.step.conditional {
            IconName::GitBranch
        } else {
            IconName::ArrowDownRight
        };
        Some(
            ListItem::new(("value-flow", index))
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .child(
                    h_flex()
                        .min_w_0()
                        .w_full()
                        .gap_2()
                        .pl(px(row.step.depth.min(6) as f32 * 10.))
                        .child(Icon::new(icon).size(IconSize::Small).color(if boundary {
                            Color::Warning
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
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .child(
                                            Label::new(label(row.step.kind))
                                                .size(LabelSize::Small)
                                                .color(Color::Muted),
                                        )
                                        .min_w_0()
                                        .when_some(row.owner.clone(), |line, owner| {
                                            line.child(
                                                Label::new(owner)
                                                    .size(LabelSize::Small)
                                                    .buffer_font(cx)
                                                    .color(Color::Muted)
                                                    .truncate(),
                                            )
                                        })
                                        .when(self.multiple_files, |line| {
                                            line.child(
                                                Label::new(
                                                    row.path
                                                        .rsplit('/')
                                                        .next()
                                                        .unwrap_or_default()
                                                        .to_owned(),
                                                )
                                                .truncate()
                                                .size(LabelSize::Small)
                                                .color(if row.step.document == 0 {
                                                    Color::Muted
                                                } else {
                                                    Color::Accent
                                                }),
                                            )
                                        })
                                        .when(row.step.conditional, |line| {
                                            line.child(
                                                Label::new(ui::t("Conditional"))
                                                    .color(Color::Accent)
                                                    .size(LabelSize::Small),
                                            )
                                        }),
                                ),
                        )
                        .child(
                            Label::new(row.line.to_string())
                                .size(LabelSize::Small)
                                .color(Color::Muted),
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
