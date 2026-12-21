use editor::{
    Editor, SelectionEffects,
    actions::{FindUsages, OpenJavaLens},
    scroll::Autoscroll,
};
use gpui::{
    Action, DispatchPhase, Entity, EventEmitter, FocusHandle, Focusable, KeyDownEvent,
    ScrollStrategy, Task, UniformListScrollHandle, WeakEntity, actions, uniform_list,
};
use language::{Bias, Buffer, point_from_lsp};
use project::{
    Event, File, PathChange, Project,
    java_project::{JavaSymbol, JavaUsage, JavaUsageKind, JavaUsages},
    trusted_worktrees::{TrustedWorktrees, TrustedWorktreesEvent},
};
use std::{any::TypeId, time::Duration};
use ui::{ListItem, Tooltip, prelude::*};
use workspace::{
    Workspace,
    dock::{DockPosition, Panel, PanelEvent},
};

actions!(java, [ToggleUsages]);

pub(super) fn register_editor(editor: &mut Editor) {
    editor
        .register_action_renderer(|editor, window, cx| {
            if !editor.lsp_data_enabled()
                || !editor
                    .language_at(editor.selections.newest_anchor().head(), cx)
                    .is_some_and(|language| language.name() == "Java")
            {
                return;
            }
            let editor = cx.weak_entity();
            window.on_action(TypeId::of::<FindUsages>(), move |_, phase, window, cx| {
                if phase != DispatchPhase::Bubble {
                    return;
                }
                let Some(editor) = editor.upgrade() else {
                    return;
                };
                let editor = editor.read(cx);
                let Some(workspace) = editor.workspace() else {
                    return;
                };
                let source = editor
                    .buffer()
                    .read(cx)
                    .text_anchor_for_position(editor.selections.newest_anchor().head(), cx);
                workspace.update(cx, |workspace, cx| {
                    show(
                        workspace,
                        source,
                        None,
                        JavaUsageKind::References,
                        window,
                        cx,
                    )
                });
            });
        })
        .detach();
}

pub(super) fn register(
    workspace: &mut Workspace,
    _: Option<&mut Window>,
    _: &mut Context<Workspace>,
) {
    workspace.register_action(|workspace, lens: &OpenJavaLens, window, cx| {
        let source = workspace
            .project()
            .read(cx)
            .buffer_store()
            .read(cx)
            .get(lens.anchor.buffer_id)
            .map(|buffer| (buffer, lens.anchor));
        show(
            workspace,
            source,
            Some(lens.server_id),
            lens.kind,
            window,
            cx,
        );
    });
}

fn show(
    workspace: &mut Workspace,
    source: Option<(Entity<Buffer>, text::Anchor)>,
    requested_server: Option<lsp::LanguageServerId>,
    kind: JavaUsageKind,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let project = workspace.project().clone();
    let query = source.and_then(|(buffer, anchor)| {
        let symbol = project
            .update(cx, |project, cx| {
                project.java_symbol(buffer.clone(), anchor, cx)
            })
            .ok()?;
        if requested_server.is_some_and(|id| symbol.server_id() != id) {
            return None;
        }
        let name = SharedString::new(symbol.spelling());
        // Replacing a preview tab may close the last editor for this file.
        let registration = buffer.read(cx).file().is_some().then(|| {
            project.update(cx, |project, cx| {
                project.register_buffer_with_language_servers(&buffer, cx)
            })
        });
        Some((symbol, name, registration))
    });
    let panel = workspace.panel::<JavaUsagesPanel>(cx).unwrap_or_else(|| {
        let workspace_handle = cx.weak_entity();
        let panel = cx.new(|cx| JavaUsagesPanel::new(project, workspace_handle, cx));
        workspace.add_panel(panel.clone(), window, cx);
        workspace.register_action(|workspace, _: &ToggleUsages, window, cx| {
            workspace.toggle_panel_focus::<JavaUsagesPanel>(window, cx);
        });
        panel
    });
    panel.update(cx, |panel, cx| {
        panel.query = query;
        panel.kind = kind;
        panel.library = false;
        panel.cursor = 0;
        panel.scroll = UniformListScrollHandle::new();
        panel.refresh(false, cx);
    });
    workspace.focus_panel::<JavaUsagesPanel>(window, cx);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Unavailable,
    Loading,
    Ready,
    Failed,
    OpenFailed,
}

struct JavaUsagesPanel {
    focus: FocusHandle,
    project: Entity<Project>,
    workspace: WeakEntity<Workspace>,
    query: Option<(
        JavaSymbol,
        SharedString,
        Option<project::lsp_store::OpenLspBufferHandle>,
    )>,
    kind: JavaUsageKind,
    active: bool,
    cursor: usize,
    library: bool,
    state: State,
    usages: JavaUsages,
    scroll: UniformListScrollHandle,
    revision: u64,
    task: Option<Task<()>>,
    navigation: Option<Task<()>>,
}

impl JavaUsagesPanel {
    fn new(
        project: Entity<Project>,
        workspace: WeakEntity<Workspace>,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.subscribe(&project, |this, project, event, cx| {
            let Some((symbol, ..)) = &this.query else {
                return;
            };
            let tree = symbol.worktree_id();
            match event {
                Event::BufferEdited { buffer_id, .. } => {
                    let is_java = project
                        .read(cx)
                        .buffer_store()
                        .read(cx)
                        .get(*buffer_id)
                        .is_some_and(|buffer| {
                            File::from_dyn(buffer.read(cx).file()).is_some_and(|file| {
                                file.path.extension() == Some("java")
                                    && file.worktree_id(cx) == tree
                            })
                        });
                    if is_java {
                        this.refresh(true, cx);
                    }
                }
                Event::WorktreeUpdatedEntries(id, changes)
                    if *id == tree
                        && changes.iter().any(|(path, _, change)| {
                            *change != PathChange::Loaded && path.extension() == Some("java")
                        }) =>
                {
                    this.refresh(true, cx)
                }
                Event::LanguageServerRemoved(id) if *id == symbol.server_id() => this.clear(cx),
                Event::WorktreeRemoved(id) if *id == tree => this.clear(cx),
                Event::RemoteIdChanged(_) | Event::Closed => this.clear(cx),
                _ => {}
            }
        })
        .detach();
        if let Some(trust) = TrustedWorktrees::try_get_global(cx) {
            cx.subscribe(&trust, |this, _, event, cx| {
                if let TrustedWorktreesEvent::Restricted(owner, _) = event
                    && *owner == this.project.read(cx).worktree_store().downgrade()
                {
                    this.clear(cx);
                }
            })
            .detach();
        }
        Self {
            focus: cx.focus_handle(),
            project,
            workspace,
            query: None,
            kind: JavaUsageKind::References,
            active: false,
            cursor: 0,
            library: false,
            state: State::Unavailable,
            usages: JavaUsages::default(),
            scroll: UniformListScrollHandle::new(),
            revision: 0,
            task: None,
            navigation: None,
        }
    }

    fn clear(&mut self, cx: &mut Context<Self>) {
        self.query = None;
        self.refresh(false, cx);
    }

    fn refresh(&mut self, edited: bool, cx: &mut Context<Self>) {
        self.revision += 1;
        self.task = None;
        self.navigation = None;
        self.usages = JavaUsages::default();
        self.state = State::Unavailable;
        cx.notify();
        let Some((symbol, ..)) = &self.query else {
            return;
        };
        if !self.active {
            return;
        }
        self.state = State::Loading;
        let symbol = symbol.clone();
        let project = self.project.clone();
        let kind = self.kind;
        let revision = self.revision;
        self.task = Some(cx.spawn(async move |panel, cx| {
            if edited {
                cx.background_executor()
                    .timer(Duration::from_millis(320))
                    .await;
            }
            let mut result = project
                .update(cx, |project, cx| project.java_usages(&symbol, kind, cx))
                .await;
            // A multi-file didChange can precede reconciliation of JDT's working copies.
            if edited
                && result
                    .as_ref()
                    .is_ok_and(|usages| usages.project.is_empty())
            {
                cx.background_executor()
                    .timer(Duration::from_millis(180))
                    .await;
                result = project
                    .update(cx, |project, cx| project.java_usages(&symbol, kind, cx))
                    .await;
            }
            panel
                .update(cx, |panel, cx| {
                    if panel.revision != revision {
                        return;
                    }
                    match result {
                        Ok(usages) => {
                            panel.usages = usages;
                            panel.state = State::Ready;
                            panel.cursor = panel.cursor.min(panel.rows().len().saturating_sub(1));
                        }
                        Err(_) => panel.state = State::Failed,
                    }
                    cx.notify();
                })
                .ok();
        }));
    }

    fn rows(&self) -> &[JavaUsage] {
        if self.library {
            &self.usages.libraries
        } else {
            &self.usages.project
        }
    }

    fn open(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some((symbol, ..)) = &self.query else {
            return;
        };
        let Some(usage) = self.rows().get(index).cloned() else {
            return;
        };
        let range = usage.range;
        self.cursor = index;
        let open = self
            .project
            .update(cx, |project, cx| project.open_java_usage(symbol, usage, cx));
        let revision = self.revision;
        self.navigation = Some(cx.spawn_in(window, async move |panel, cx| {
            let result = open.await;
            panel
                .update_in(cx, |panel, window, cx| {
                    if panel.revision != revision {
                        return;
                    }
                    let Some((buffer, range)) = result.ok().and_then(|buffer| {
                        let text = buffer.read(cx);
                        let start = point_from_lsp(range.start);
                        let end = point_from_lsp(range.end);
                        if text.clip_point_utf16(start, Bias::Left) != start.0
                            || text.clip_point_utf16(end, Bias::Right) != end.0
                        {
                            return None;
                        }
                        let range =
                            text.point_utf16_to_point(start.0)..text.point_utf16_to_point(end.0);
                        Some((buffer, range))
                    }) else {
                        panel.state = State::OpenFailed;
                        cx.notify();
                        return;
                    };
                    if let Some(workspace) = panel.workspace.upgrade() {
                        workspace.update(cx, |workspace, cx| {
                            let editor = workspace.open_project_item::<Editor>(
                                None, buffer, true, true, true, true, window, cx,
                            );
                            editor.update(cx, |editor, cx| {
                                editor.change_selections(
                                    SelectionEffects::scroll(Autoscroll::center()),
                                    window,
                                    cx,
                                    |selections| selections.select_ranges([range]),
                                );
                            });
                        });
                        panel.state = State::Ready;
                    }
                    cx.notify();
                })
                .ok();
        }));
        cx.notify();
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.focus.is_focused(window) || event.keystroke.modifiers.modified() {
            return;
        }
        match event.keystroke.key.as_str() {
            "up" => self.cursor = self.cursor.saturating_sub(1),
            "down" => self.cursor = (self.cursor + 1).min(self.rows().len().saturating_sub(1)),
            "home" => self.cursor = 0,
            "end" => self.cursor = self.rows().len().saturating_sub(1),
            "enter" => self.open(self.cursor, window, cx),
            "left" | "right" => self.switch(!self.library, cx),
            "escape" => cx.emit(PanelEvent::Close),
            _ => return,
        }
        if !self.rows().is_empty() {
            self.scroll
                .scroll_to_item(self.cursor, ScrollStrategy::Nearest);
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn switch(&mut self, library: bool, cx: &mut Context<Self>) {
        self.library = library;
        self.navigation = None;
        self.cursor = 0;
        self.scroll = UniformListScrollHandle::new();
        if self.state == State::OpenFailed {
            self.state = State::Ready
        }
        cx.notify();
    }

    fn row(&self, index: usize, cx: &Context<Self>) -> Option<AnyElement> {
        let item = self.rows().get(index)?;
        let position = format!(
            "{}:{}",
            u64::from(item.range.start.line) + 1,
            u64::from(item.range.start.character) + 1
        );
        let label = format!("{}  {position}", item.label);
        let (path, file) = item
            .label
            .rsplit_once('/')
            .unwrap_or(("", item.label.as_str()));
        Some(
            ListItem::new(("java-usage", index))
                .height(rems_from_px(28_f32))
                .aria_role(gpui::Role::Button)
                .aria_label(label.clone())
                .toggle_state(self.cursor == index)
                .tooltip(Tooltip::text(label))
                .start_slot(
                    Icon::new(if self.library {
                        IconName::FileLock
                    } else {
                        IconName::File
                    })
                    .color(Color::Muted),
                )
                .child(
                    h_flex()
                        .gap_2()
                        .w_full()
                        .min_w_0()
                        .child(Label::new(file.to_owned()).size(LabelSize::Small))
                        .child(
                            Label::new(position)
                                .size(LabelSize::Small)
                                .color(Color::Accent),
                        )
                        .when_some(item.module.clone(), |row, module| {
                            row.child(
                                Label::new(module)
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            )
                        })
                        .child(
                            Label::new(path.to_owned())
                                .size(LabelSize::Small)
                                .color(Color::Muted)
                                .truncate(),
                        ),
                )
                .on_click(cx.listener(move |this, _, window, cx| this.open(index, window, cx)))
                .into_any_element(),
        )
    }
}

impl Render for JavaUsagesPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let title = match self.kind {
            JavaUsageKind::References => ui::t("Java Usages"),
            JavaUsageKind::Implementations => ui::t("Java Implementations"),
        };
        let status = match self.state {
            State::Unavailable => Some(ui::t(
                "Select a symbol in a trusted local Java project with JDT LS",
            )),
            State::Failed => Some(ui::t(
                "The Java symbol or server changed, or the query failed. Run the search again.",
            )),
            State::Loading => Some(ui::t("Querying JDT LS…")),
            State::OpenFailed => Some(if self.library {
                ui::t("Could not open this class. Check its source attachment.")
            } else {
                ui::t("Could not open this Java location")
            }),
            State::Ready if self.rows().is_empty() => Some(ui::t(
                "No static matches in this scope. Dynamic uses may be missing.",
            )),
            State::Ready => None,
        };
        v_flex()
            .size_full()
            .track_focus(&self.focus)
            .key_context("JavaUsagesPanel")
            .on_key_down(cx.listener(Self::key_down))
            .child(
                h_flex()
                    .px_2()
                    .py_1()
                    .gap_2()
                    .border_b_1()
                    .border_color(cx.theme().colors().border)
                    .child(Label::new(title).weight(gpui::FontWeight::MEDIUM))
                    .when_some(self.query.as_ref(), |bar, (_, name, _)| {
                        bar.child(Label::new(name.clone()).truncate().color(Color::Accent))
                    })
                    .children(
                        [
                            (false, ui::t("Project"), self.usages.project.len()),
                            (true, ui::t("Libraries"), self.usages.libraries.len()),
                        ]
                        .into_iter()
                        .map(|(library, label, total)| {
                            Button::new(
                                ("java-scope", usize::from(library)),
                                if self.state == State::Loading {
                                    format!("{label}  …")
                                } else {
                                    format!("{label}  {total}")
                                },
                            )
                            .toggle_state(library == self.library)
                            .tab_index(0_isize)
                            .label_size(LabelSize::Small)
                            .on_click(cx.listener(
                                move |this, _, window, cx| {
                                    this.switch(library, cx);
                                    window.focus(&this.focus, cx);
                                },
                            ))
                        }),
                    )
                    .child(div().flex_1())
                    .when(self.usages.omitted > 0, |bar| {
                        bar.child(
                            Label::new(ui::t("Partial results"))
                                .color(Color::Warning)
                                .size(LabelSize::Small),
                        )
                    })
                    .child(
                        Label::new("JDT LS")
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .child(
                        IconButton::new("refresh-java-usages", IconName::RotateCw)
                            .aria_label(ui::t("Refresh"))
                            .tooltip(Tooltip::text(ui::t("Refresh")))
                            .tab_index(0_isize)
                            .disabled(self.query.is_none())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.refresh(false, cx);
                                window.focus(&this.focus, cx);
                            })),
                    ),
            )
            .when_some(status, |panel, message| {
                panel.child(
                    h_flex().px_3().py_2().child(
                        Label::new(message)
                            .color(Color::Muted)
                            .size(LabelSize::Small),
                    ),
                )
            })
            .child(
                uniform_list(
                    "java-usages",
                    self.rows().len(),
                    cx.processor(|this, range: std::ops::Range<usize>, _, cx| {
                        range
                            .filter_map(|index| this.row(index, cx))
                            .collect::<Vec<_>>()
                    }),
                )
                .track_scroll(&self.scroll)
                .flex_1()
                .w_full()
                .min_h_0(),
            )
    }
}
impl EventEmitter<PanelEvent> for JavaUsagesPanel {}
impl Focusable for JavaUsagesPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}
impl Panel for JavaUsagesPanel {
    fn persistent_name() -> &'static str {
        "JavaUsagesPanel"
    }
    fn panel_key() -> &'static str {
        Self::persistent_name()
    }
    fn activation_priority(&self) -> u32 {
        7
    }
    fn position(&self, _: &Window, _: &App) -> DockPosition {
        DockPosition::Bottom
    }
    fn position_is_valid(&self, position: DockPosition) -> bool {
        position == DockPosition::Bottom
    }
    fn set_position(&mut self, _: DockPosition, _: &mut Window, _: &mut Context<Self>) {}
    fn default_size(&self, _: &Window, _: &App) -> Pixels {
        px(245.)
    }
    fn icon(&self, _: &Window, _: &App) -> Option<IconName> {
        Some(IconName::ListTree)
    }
    fn icon_tooltip(&self, _: &Window, _: &App) -> Option<&'static str> {
        Some(ui::t("Java Usages"))
    }
    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleUsages)
    }
    fn set_active(&mut self, active: bool, _: &mut Window, cx: &mut Context<Self>) {
        if self.active != active {
            self.active = active;
            self.refresh(false, cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use editor::test::editor_lsp_test_context::EditorLspTestContext;
    use gpui::TestAppContext;
    use language::{FakeLspAdapter, Language, LanguageConfig, LanguageMatcher};
    use project::trusted_worktrees::{self, PathTrust};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    async fn setup(cx: &mut TestAppContext) -> EditorLspTestContext {
        cx.update(crate::init);
        let mut cx = EditorLspTestContext::new_with_adapter(
            Language::new(
                LanguageConfig {
                    name: "Java".into(),
                    matcher: Arc::new(LanguageMatcher {
                        path_suffixes: vec!["java".into()],
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                None,
            ),
            FakeLspAdapter {
                name: "jdtls",
                initializer: Some(Box::new(|server| {
                    server.set_request_handler::<lsp::request::ExecuteCommand, _, _>(
                        |_, _| async { Ok(None) },
                    );
                })),
                ..Default::default()
            },
            cx,
        )
        .await;
        let workspace = cx.workspace.clone();
        cx.update(|_, cx| {
            trusted_worktrees::init(Default::default(), cx);
            let trust = TrustedWorktrees::try_get_global(cx).expect("trust");
            let project = workspace.read(cx).project().read(cx);
            let tree = project
                .worktrees(cx)
                .next()
                .expect("worktree")
                .read(cx)
                .id();
            let store = project.worktree_store();
            trust.update(cx, |trust, cx| {
                trust.trust(
                    &store,
                    [PathTrust::Worktree(tree)].into_iter().collect(),
                    cx,
                )
            });
        });
        cx.set_state("😀 Aˇbc");
        cx.run_until_parked();
        cx
    }

    fn usage_panel(cx: &mut EditorLspTestContext) -> Entity<JavaUsagesPanel> {
        let workspace = cx.workspace.clone();
        cx.update(|_, cx| {
            workspace
                .read(cx)
                .panel::<JavaUsagesPanel>(cx)
                .expect("Java usages")
        })
    }

    #[gpui::test]
    async fn java_usages_deduplicate_and_refresh_after_edits(cx: &mut TestAppContext) {
        let mut cx = setup(cx).await;
        let calls = Arc::new(AtomicUsize::new(0));
        let uri = cx.buffer_lsp_url.clone();
        cx.lsp.set_request_handler::<lsp::request::References,_,_>({
            let calls = calls.clone();
            move |params,_| {
                let call = calls.fetch_add(1,Ordering::SeqCst);
                assert!(!params.context.include_declaration);
                assert_eq!(params.text_document_position.text_document.uri,uri);
                assert_eq!(params.text_document_position.position.character,4);
                assert_eq!(params.text_document_position.position.line,if call==0 {0} else {2});
                let range = lsp::Range::new(lsp::Position::new(0,3),lsp::Position::new(0,6));
                let hit = lsp::Location::new(uri.clone(),range);
                let class = lsp::Location::new("jdt://contents/classes.jar/org.example/Factory.java?=project/classes.jar%3Corg.example%28Factory.class".parse().expect("class URI"),range);
                let other = lsp::Location::new("https://example.org/Other.java".parse().expect("URL"),range);
                async move { Ok(match call {
                    0 => Some(vec![hit.clone(),hit,class,other]),
                    1 => None,
                    _ => Some(vec![hit]),
                }) }
            }
        });
        cx.dispatch_action(FindUsages);
        cx.run_until_parked();
        let panel = usage_panel(&mut cx);
        cx.update(|_, cx| {
            let panel = panel.read(cx);
            assert!(panel.active && panel.state == State::Ready);
            assert_eq!(panel.usages.project.len(), 1);
            assert_eq!(panel.usages.libraries.len(), 1);
            assert_eq!(panel.usages.omitted, 1);
        });
        let editor = cx.editor.clone();
        let buffer = cx.update(|_, cx| {
            editor
                .read(cx)
                .buffer()
                .read(cx)
                .as_singleton()
                .expect("file")
        });
        for _ in 0..2 {
            cx.update(|_, cx| {
                buffer.update(cx, |buffer, cx| buffer.edit([(0..0, "\n")], None, cx))
            });
            cx.run_until_parked();
            cx.executor().advance_clock(Duration::from_millis(100));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        cx.executor().advance_clock(Duration::from_millis(230));
        cx.run_until_parked();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        cx.update(|_, cx| assert!(panel.read(cx).state == State::Loading));
        cx.executor().advance_clock(Duration::from_millis(190));
        cx.run_until_parked();
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        cx.update(|_, cx| assert_eq!(panel.read(cx).rows().len(), 1));
        cx.update(|_, cx| {
            buffer.update(cx, |buffer, cx| {
                let end = buffer.len();
                buffer.edit([(end - 1..end, "x")], None, cx);
            })
        });
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(350));
        cx.run_until_parked();
        cx.update(|_, cx| {
            assert!(panel.read(cx).state == State::Failed);
            assert!(panel.read(cx).rows().is_empty());
        });
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        cx.update(|_, cx| {
            let symbol = &panel.read(cx).query.as_ref().expect("symbol").0;
            let tree = symbol.worktree_id();
            let store = panel.read(cx).project.read(cx).worktree_store();
            TrustedWorktrees::try_get_global(cx)
                .expect("trust")
                .update(cx, |trust, cx| {
                    trust.restrict(
                        store.downgrade(),
                        [PathTrust::Worktree(tree)].into_iter().collect(),
                        cx,
                    )
                });
        });
        cx.run_until_parked();
        cx.update(|_, cx| {
            assert!(panel.read(cx).query.is_none());
            assert!(panel.read(cx).rows().is_empty());
        });
    }

    #[gpui::test]
    async fn java_code_lens_uses_bound_anchor_and_rejects_cross_server_commands(
        cx: &mut TestAppContext,
    ) {
        let mut cx = setup(cx).await;
        let editor = cx.editor.clone();
        let (anchor, server_id) = cx.update(|_, cx| {
            let editor = editor.read(cx);
            let buffer = editor.buffer().read(cx).as_singleton().expect("file");
            let anchor = buffer.read(cx).anchor_after("😀 ".len());
            let project = editor
                .workspace()
                .expect("workspace")
                .read(cx)
                .project()
                .clone();
            let server = project
                .read(cx)
                .lsp_store()
                .read(cx)
                .relevant_server_ids_for_capability_check(&buffer, cx)
                .into_iter()
                .next()
                .expect("JDT LS");
            (anchor, server)
        });
        let calls = Arc::new(AtomicUsize::new(0));
        cx.lsp
            .set_request_handler::<lsp::request::GotoImplementation, _, _>({
                let calls = calls.clone();
                move |params, _| {
                    assert_eq!(params.text_document_position_params.position.character, 3);
                    calls.fetch_add(1, Ordering::SeqCst);
                    async { Ok(None) }
                }
            });
        for id in [server_id, lsp::LanguageServerId(9465)] {
            cx.dispatch_action(OpenJavaLens {
                anchor,
                server_id: id,
                kind: JavaUsageKind::Implementations,
            });
            cx.run_until_parked();
            let panel = usage_panel(&mut cx);
            cx.update(|_, cx| assert_eq!(panel.read(cx).query.is_some(), id == server_id));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
