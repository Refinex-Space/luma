use super::*;
use workspace::dock::{PanelActivity, PanelStatus};

pub(super) fn register(
    workspace: &mut Workspace,
    store: &Entity<MavenStore>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let panel = cx.new(|cx: &mut Context<BuildPanel>| {
        cx.observe(store, |this, _, cx| {
            if this.scroll.is_scrolled_to_end().unwrap_or(true) {
                this.scroll.scroll_to_bottom();
            }
            cx.notify();
        })
        .detach();
        let focus = cx.focus_handle();
        cx.on_focus_in(&focus, window, |this, _, _| this.auto_opened = false)
            .detach();
        BuildPanel {
            store: store.clone(),
            focus,
            auto_opened: false,
            scroll: UniformListScrollHandle::new(),
            issues_only: false,
            tree_ratio: None,
        }
    });
    workspace.add_panel(panel, window, cx);
    workspace.register_action(|workspace, _: &ToggleBuildPanel, window, cx| {
        workspace.toggle_panel_focus::<BuildPanel>(window, cx);
    });
    let mut last = 0;
    cx.observe_in(store, window, move |workspace, store, window, cx| {
        let Some(build) = latest(store.read(cx)).and_then(|root| root.build.as_ref()) else {
            return;
        };
        let id = build.id;
        let test_run = build.test_run;
        if id <= last {
            return;
        }
        last = id;
        let Some(panel) = workspace.panel::<BuildPanel>(cx) else {
            return;
        };
        let visible = workspace.is_panel_visible(panel.entity_id(), cx);
        let reveal = !test_run
            && !visible
            && workspace
                .panel::<MavenPanel>(cx)
                .is_some_and(|panel| panel.read(cx).position(window, cx) != DockPosition::Bottom);
        let close = panel.update(cx, |panel, cx| {
            panel.issues_only = false;
            panel.scroll.scroll_to_bottom();
            cx.notify();
            // The test tree owns its output. Reclaim only the space that
            // automatic sync opened, never a console the user has focused.
            let automatic =
                visible && panel.auto_opened && !panel.focus.contains_focused(window, cx);
            panel.auto_opened = reveal || (automatic && !test_run);
            automatic && test_run
        });
        if close {
            workspace.close_panel::<BuildPanel>(window, cx);
        } else if reveal {
            workspace.open_panel::<BuildPanel>(window, cx);
        }
    })
    .detach();
}

fn latest(store: &MavenStore) -> Option<&MavenProject> {
    store
        .roots()
        .filter(|root| root.build.is_some())
        .max_by_key(|root| root.build.as_ref().map(|build| build.id))
}

struct BuildPanel {
    store: Entity<MavenStore>,
    focus: FocusHandle,
    auto_opened: bool,
    scroll: UniformListScrollHandle,
    issues_only: bool,
    tree_ratio: Option<f32>,
}

struct BuildDivider;

impl EventEmitter<PanelEvent> for BuildPanel {}

impl Focusable for BuildPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Panel for BuildPanel {
    fn persistent_name() -> &'static str {
        "MavenBuildPanel"
    }
    fn panel_key() -> &'static str {
        Self::persistent_name()
    }
    fn position(&self, _: &Window, _: &App) -> DockPosition {
        DockPosition::Bottom
    }
    fn position_is_valid(&self, position: DockPosition) -> bool {
        position == DockPosition::Bottom
    }
    fn set_position(&mut self, _: DockPosition, _: &mut Window, _: &mut Context<Self>) {}
    fn default_size(&self, _: &Window, _: &App) -> Pixels {
        px(220.)
    }
    fn activation_priority(&self) -> u32 {
        1
    }
    fn icon(&self, _: &Window, cx: &App) -> Option<IconName> {
        latest(self.store.read(cx)).map(|_| IconName::MavenBuild)
    }
    fn button_status(&self, cx: &App) -> PanelStatus {
        let Some(project) = latest(self.store.read(cx)) else {
            return PanelStatus::default();
        };
        let activity = build_activity(&project.status);
        PanelStatus {
            activity,
            ..Default::default()
        }
    }
    fn icon_tooltip(&self, _: &Window, _: &App) -> Option<&'static str> {
        Some(ui::t("Maven build"))
    }
    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleBuildPanel)
    }
}

fn build_activity(status: &MavenStatus) -> PanelActivity {
    match status {
        MavenStatus::Syncing | MavenStatus::Running(_) => PanelActivity::Running,
        MavenStatus::Ready | MavenStatus::Succeeded => PanelActivity::Completed,
        MavenStatus::Tested(TestOutcome::Passed) => PanelActivity::Completed,
        MavenStatus::Tested(TestOutcome::Failed) => PanelActivity::Failed,
        MavenStatus::Tested(TestOutcome::Cancelled) => PanelActivity::Stopped,
        MavenStatus::Tested(_) => PanelActivity::Incomplete,
        MavenStatus::Failed(_) => PanelActivity::Failed,
        MavenStatus::Cancelled => PanelActivity::Stopped,
        MavenStatus::Restricted | MavenStatus::Discovered => PanelActivity::Idle,
    }
}

pub(super) fn test_status(outcome: TestOutcome) -> (&'static str, IconName, Color) {
    match outcome {
        TestOutcome::Passed => (ui::t("Tests passed"), IconName::Check, Color::Success),
        TestOutcome::Failed => (ui::t("Tests failed"), IconName::XCircle, Color::Error),
        TestOutcome::Cancelled => (outcome.label(), IconName::Stop, Color::Muted),
        _ => (outcome.label(), IconName::Warning, Color::Warning),
    }
}

fn line_color(line: &str) -> Color {
    if line.contains("[ERROR]") || line.contains("[FATAL]") || line.contains("BUILD FAILURE") {
        Color::Error
    } else if line.contains("[WARNING]")
        || line.starts_with("[WARN]")
        || line.starts_with("[WARN ]")
    {
        Color::Warning
    } else if line.contains("BUILD SUCCESS") {
        Color::Success
    } else {
        Color::Default
    }
}

impl Render for BuildPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors();
        let panel = v_flex()
            .key_context("MavenBuildPanel")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.modifiers.modified() || !this.focus.is_focused(window) {
                    return;
                }
                match event.keystroke.key.as_str() {
                    "home" => this.scroll.scroll_to_item(0, ScrollStrategy::Top),
                    "end" => this.scroll.scroll_to_bottom(),
                    "escape" if this.issues_only => this.issues_only = false,
                    "escape" => cx.emit(PanelEvent::Close),
                    "up" => {
                        this.issues_only = false;
                        this.scroll.scroll_to_item(0, ScrollStrategy::Top);
                    }
                    "down" => {
                        if latest(this.store.read(cx)).is_some_and(|root| {
                            matches!(root.status, MavenStatus::Failed(_))
                                || root.console.iter().any(|line| {
                                    matches!(line_color(line), Color::Warning | Color::Error)
                                })
                        }) {
                            this.issues_only = true;
                            this.scroll.scroll_to_item(0, ScrollStrategy::Top);
                        }
                    }
                    _ => return,
                }
                cx.stop_propagation();
                cx.notify();
            }))
            .size_full()
            .bg(colors.panel_background);
        let store = self.store.read(cx);
        let Some((root, build)) = latest(store).and_then(|root| Some((root, root.build.as_ref()?)))
        else {
            return panel
                .justify_center()
                .items_center()
                .child(Label::new(ui::t("No Maven output yet")).color(Color::Muted));
        };
        let running = store.running() == Some(&root.directory)
            && build_activity(&root.status) == PanelActivity::Running;
        let title = build.goals.as_deref().unwrap_or(ui::t("Sync"));
        let (status, icon, color) = match &root.status {
            MavenStatus::Ready => (ui::t("Sync finished"), IconName::Check, Color::Success),
            MavenStatus::Succeeded => (ui::t("Build succeeded"), IconName::Check, Color::Success),
            MavenStatus::Tested(outcome) => test_status(*outcome),
            MavenStatus::Failed(_) => (
                if build.goals.is_none() {
                    ui::t("Sync failed")
                } else {
                    ui::t("Build failed")
                },
                IconName::Close,
                Color::Error,
            ),
            MavenStatus::Cancelled => (ui::t("Cancelled"), IconName::Stop, Color::Muted),
            MavenStatus::Syncing | MavenStatus::Running(_) => {
                (ui::t("Running"), IconName::LoadCircle, Color::Accent)
            }
            MavenStatus::Discovered => (ui::t("Not imported"), IconName::Info, Color::Muted),
            MavenStatus::Restricted => {
                (ui::t("Restricted Mode"), IconName::Warning, Color::Warning)
            }
        };
        let name = build.module.clone().unwrap_or_else(|| {
            root.directory
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        });
        let duration = build
            .duration
            .map(|time| format!("{:.2} s", time.as_secs_f32()));
        let build_id = build.id;
        let issues = root
            .console
            .iter()
            .enumerate()
            .filter_map(|(index, line)| {
                (matches!(line_color(line), Color::Warning | Color::Error)
                    || (index + 1 == root.console.len()
                        && matches!(root.status, MavenStatus::Failed(_))))
                .then_some(index)
            })
            .collect::<Vec<_>>();
        let count = if self.issues_only {
            issues.len()
        } else {
            root.console.len()
        };
        let has_issues = !issues.is_empty();
        let summary = h_flex()
            .w_full()
            .h_7()
            .px_2()
            .gap_1p5()
            .child(Icon::new(icon).size(IconSize::Small).color(color))
            .child(Label::new(name).truncate().flex_1())
            .when_some(duration, |row, duration| {
                row.child(
                    Label::new(duration)
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
            });
        let selected = colors.element_selected;
        let row = |id: &'static str, icon, label: String, filter| {
            h_flex()
                .id(id)
                .w_full()
                .h_6()
                .rounded_sm()
                .pl_6()
                .gap_1p5()
                .cursor_pointer()
                .when(self.issues_only == filter, |row| row.bg(selected))
                .hover(|row| row.bg(colors.element_hover))
                .child(Icon::new(icon).size(IconSize::Small).color(if filter {
                    Color::Warning
                } else {
                    Color::Accent
                }))
                .child(Label::new(label).truncate().size(LabelSize::Small))
                .on_click(cx.listener(move |this, _, window, cx| {
                    window.focus(&this.focus, cx);
                    this.issues_only = filter;
                    this.scroll.scroll_to_item(0, ScrollStrategy::Top);
                    cx.notify();
                }))
        };
        let header = ui::tool_window_header(ui::t("Maven build"), cx)
            .child(Label::new(ui::t("Build")).weight(gpui::FontWeight::SEMIBOLD))
            .child(
                h_flex()
                    .ml_2()
                    .px_2()
                    .max_w(relative(0.55))
                    .rounded_sm()
                    .bg(selected)
                    .child(
                        Label::new(title.to_owned())
                            .truncate()
                            .size(LabelSize::Small),
                    ),
            )
            .child(div().flex_1())
            .when(running, |header| {
                header.child(
                    IconButton::toolbar(("maven-stop", build_id), IconName::Stop, ui::t("Stop"))
                        .icon_color(Color::Error)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.store.update(cx, |store, cx| {
                                if let Some(current) = latest(store)
                                    && current
                                        .build
                                        .as_ref()
                                        .is_some_and(|build| build.id == build_id)
                                    && build_activity(&current.status) == PanelActivity::Running
                                    && store.running() == Some(&current.directory)
                                {
                                    store.cancel(cx);
                                }
                            });
                        })),
                )
            })
            .child(
                IconButton::toolbar(
                    ("maven-copy-output", build_id),
                    IconName::Copy,
                    ui::t("Copy Maven console"),
                )
                .disabled(root.console.is_empty())
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(root) = latest(this.store.read(cx))
                        && root
                            .build
                            .as_ref()
                            .is_some_and(|build| build.id == build_id)
                        && !root.console.is_empty()
                    {
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                            root.console.iter().cloned().collect::<Vec<_>>().join("\n"),
                        ));
                    }
                })),
            )
            .child(
                IconButton::toolbar(
                    ("maven-end", build_id),
                    IconName::ArrowDown,
                    ui::t("Scroll to Bottom"),
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.scroll.scroll_to_bottom();
                    cx.notify();
                })),
            )
            .child(
                IconButton::toolbar(
                    "maven-close-build",
                    IconName::Dash,
                    ui::t("Hide Tool Window"),
                )
                .on_click(cx.listener(|_, _, _, cx| cx.emit(PanelEvent::Close))),
            );
        let log = uniform_list(
            "maven-build-log",
            count,
            cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
                let root = latest(this.store.read(cx));
                range
                    .filter_map(|index| {
                        let root = root?;
                        let index = if this.issues_only {
                            *issues.get(index)?
                        } else {
                            index
                        };
                        let line = root.console.get(index)?;
                        Some(
                            div()
                                .id(("maven-output", index))
                                .px_2()
                                .h_5()
                                .w_full()
                                .child(
                                    Label::new(line.clone())
                                        .buffer_font(cx)
                                        .size(LabelSize::Small)
                                        .color(line_color(line))
                                        .truncate(),
                                )
                                .tooltip(Tooltip::text(line.clone())),
                        )
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .track_scroll(&self.scroll)
        .size_full();
        let highlight = colors.border_focused;
        let divider = div()
            .id("maven-build-divider")
            .absolute()
            .right(px(-4.))
            .top_0()
            .w(px(8.))
            .h_full()
            .block_mouse_except_scroll()
            .cursor_col_resize()
            .group("maven-build-divider")
            .child(
                div()
                    .ml(px(3.))
                    .w(px(2.))
                    .h_full()
                    .group_hover("maven-build-divider", |line| line.bg(highlight)),
            )
            .on_click(cx.listener(|this, event: &gpui::ClickEvent, _, cx| {
                if event.click_count() == 2 {
                    this.tree_ratio = None;
                    cx.notify();
                }
                cx.stop_propagation();
            }))
            .on_drag(BuildDivider, |_, _, _, cx| cx.new(|_| gpui::Empty));
        panel.child(header).child(
            h_flex()
                .id("maven-build-body")
                .flex_1()
                .min_h_0()
                .w_full()
                .on_drag_move::<BuildDivider>(cx.listener(
                    |this, event: &gpui::DragMoveEvent<BuildDivider>, _, cx| {
                        let width = event.bounds.size.width;
                        if width > px(0.) {
                            let desired = event.event.position.x - event.bounds.left();
                            this.tree_ratio = Some((desired / width).clamp(0.12, 0.65));
                            cx.notify();
                        }
                    },
                ))
                .on_drop::<BuildDivider>(|_, _, _| {})
                .child(
                    v_flex()
                        .relative()
                        .w(relative(self.tree_ratio.unwrap_or(0.28)))
                        .min_w(px(132.))
                        .when(self.tree_ratio.is_none(), |tree| tree.max_w(px(300.)))
                        .flex_none()
                        .h_full()
                        .px_1()
                        .py_1()
                        .border_r_1()
                        .border_color(colors.border_variant)
                        .child(summary)
                        .child(row("maven-summary", IconName::Info, status.into(), false))
                        .when(has_issues, |tree| {
                            tree.child(row(
                                "maven-issues",
                                IconName::ListX,
                                ui::t("Errors and warnings").into(),
                                true,
                            ))
                        })
                        .child(divider),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .py_1()
                        .bg(colors.editor_background)
                        .child(log),
                ),
        )
    }
}

#[cfg(test)]
#[test]
fn build_panel_toolbar_keeps_cancelled_or_unavailable_roots_out_of_running_state() {
    for (status, expected) in [
        (MavenStatus::Syncing, PanelActivity::Running),
        (MavenStatus::Running("test".into()), PanelActivity::Running),
        (MavenStatus::Ready, PanelActivity::Completed),
        (MavenStatus::Succeeded, PanelActivity::Completed),
        (
            MavenStatus::Tested(TestOutcome::Passed),
            PanelActivity::Completed,
        ),
        (
            MavenStatus::Tested(TestOutcome::AllSkipped),
            PanelActivity::Incomplete,
        ),
        (
            MavenStatus::Tested(TestOutcome::Failed),
            PanelActivity::Failed,
        ),
        (
            MavenStatus::Failed("build stopped".into()),
            PanelActivity::Failed,
        ),
        (MavenStatus::Cancelled, PanelActivity::Stopped),
        (MavenStatus::Discovered, PanelActivity::Idle),
        (MavenStatus::Restricted, PanelActivity::Idle),
    ] {
        assert_eq!(build_activity(&status), expected);
    }
}
