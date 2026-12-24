use std::{ops::Range, path::Path};

use anyhow::{Context as _, Result, ensure};
use collections::HashMap;
use file_icons::FileIcons;
use gpui::{
    Bounds, Entity, FocusHandle, HighlightStyle, KeyDownEvent, MouseButton, Pixels, Point,
    ScrollStrategy, StyledText, Task, UniformListScrollHandle, WeakEntity, anchored, point, size,
    uniform_list,
};
use language::{Bias, Buffer, BufferSnapshot, ToPointUtf16 as _, point_from_lsp, point_to_lsp};
use project::{
    CodeAction, Location, Project,
    java_project::{JavaSymbol, JavaUsage, JavaUsageKind},
    trusted_worktrees::{TrustedWorktrees, TrustedWorktreesEvent},
};
use ui::{Tooltip, prelude::*};
use util::ResultExt as _;

use super::{usage_count, usage_label};
use crate::{
    Editor, Navigated, SelectionEffects,
    actions::{FindAllReferences, OpenJavaLens},
};

struct Usage {
    path: SharedString,
    range: lsp::Range,
    current_file: bool,
    target: Target,
}

enum Target {
    Java(JavaUsage),
    Lsp(lsp::Uri),
}

struct Preview {
    text: SharedString,
    highlight: Range<usize>,
}

#[derive(Clone, Copy, PartialEq)]
enum State {
    Loading,
    Ready,
    Opening,
    Failed,
    OpenFailed,
}

pub(super) struct UsagePopup {
    editor: WeakEntity<Editor>,
    project: Entity<Project>,
    source: text::Anchor,
    server_id: lsp::LanguageServerId,
    java: Option<JavaSymbol>,
    title: SharedString,
    path: SharedString,
    position: Point<Pixels>,
    focus: FocusHandle,
    state: State,
    rows: Vec<Usage>,
    omitted: usize,
    current_only: bool,
    visible: Vec<usize>,
    cursor: usize,
    scroll: UniformListScrollHandle,
    previews: HashMap<usize, Option<Preview>>,
    preview_tasks: HashMap<usize, Task<()>>,
    task: Option<Task<()>>,
    loading_delay: Option<Task<()>>,
}

impl Editor {
    pub(super) fn show_usage_popup(
        &mut self,
        action: CodeAction,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(project) = self.project.clone() else {
            return;
        };
        let source = action.range.start;
        let Some(buffer) = self.buffer.read(cx).buffer(source.buffer_id) else {
            return;
        };
        let snapshot = buffer.read(cx).snapshot();
        if !source.is_valid(&snapshot) {
            return;
        }
        let Some(command) = action.lsp_action.command() else {
            return;
        };
        let server_id = action.server_id;
        let path = snapshot
            .file()
            .map(|file| SharedString::from(file.path().as_unix_str().to_owned()))
            .unwrap_or_default();
        let title = snapshot
            .symbols_containing(source, None)
            .pop()
            .map(|item| item.text)
            .unwrap_or_else(|| {
                snapshot
                    .text_for_range(snapshot.surrounding_word(source, None).0)
                    .collect::<String>()
                    .into()
            });
        let editor = cx.weak_entity();
        let Some(state) = &mut self.code_lens else {
            return;
        };
        let popup = cx.new(|cx| {
            let focus = cx.focus_handle();
            cx.on_blur(&focus, window, |popup: &mut UsagePopup, window, cx| {
                popup.dismiss(false, window, cx)
            })
            .detach();
            cx.subscribe_in(&project, window, |popup, _, event, window, cx| {
                let stale = match event {
                    project::Event::BufferEdited { buffer_id, .. } => {
                        *buffer_id == popup.source.buffer_id
                    }
                    project::Event::LanguageServerRemoved(id) => *id == popup.server_id,
                    project::Event::RemoteIdChanged(_) | project::Event::Closed => true,
                    _ => false,
                };
                if stale {
                    popup.dismiss(popup.focus.is_focused(window), window, cx);
                }
            })
            .detach();
            if let Some(trust) = TrustedWorktrees::try_get_global(cx) {
                cx.subscribe_in(&trust, window, |popup, _, event, window, cx| {
                    if let TrustedWorktreesEvent::Restricted(owner, _) = event
                        && *owner == popup.project.read(cx).worktree_store().downgrade()
                    {
                        popup.dismiss(popup.focus.is_focused(window), window, cx);
                    }
                })
                .detach();
            }
            window.focus(&focus, cx);
            UsagePopup {
                editor,
                project,
                source,
                server_id,
                java: None,
                title,
                path,
                position,
                focus,
                state: State::Loading,
                rows: Vec::new(),
                omitted: 0,
                current_only: false,
                visible: Vec::new(),
                cursor: 0,
                scroll: UniformListScrollHandle::new(),
                previews: HashMap::default(),
                preview_tasks: HashMap::default(),
                task: None,
                loading_delay: Some(cx.spawn(async move |popup, cx| {
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(160))
                        .await;
                    popup
                        .update(cx, |popup, cx| {
                            popup.loading_delay = None;
                            cx.notify();
                        })
                        .log_err();
                })),
            }
        });
        state.popup = Some(popup.clone());
        popup.update(cx, |popup, cx| popup.load(buffer, command, window, cx));
        cx.notify();
    }
}

impl UsagePopup {
    fn load(
        &mut self,
        buffer: Entity<Buffer>,
        command: &lsp::Command,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let task = if command.command == "java.show.references" {
            // Never navigate using JDT's cached URI array. Revalidate the symbol,
            // server, worktree and trust before searching and again on open.
            let symbol = self.project.update(cx, |project, cx| {
                project.java_symbol(buffer, self.source, cx)
            });
            let Some(symbol) = symbol
                .log_err()
                .filter(|symbol| symbol.server_id() == self.server_id)
            else {
                self.state = State::Failed;
                return;
            };
            let query = self.project.update(cx, |project, cx| {
                project.java_usages(&symbol, JavaUsageKind::References, cx)
            });
            let source_uri = symbol.uri().clone();
            self.java = Some(symbol);
            cx.background_spawn(async move {
                let results = query.await?;
                let rows = results
                    .project
                    .into_iter()
                    .chain(results.libraries)
                    .map(|usage| Usage {
                        path: usage.label.clone().into(),
                        range: usage.range,
                        current_file: usage.uri() == &source_uri,
                        target: Target::Java(usage),
                    })
                    .collect();
                anyhow::Ok((rows, results.omitted))
            })
        } else {
            let source_uri = buffer
                .read(cx)
                .file()
                .and_then(|file| file.as_local())
                .and_then(|file| lsp::Uri::from_file_path(file.abs_path(cx)).ok());
            let source_position = point_to_lsp(self.source.to_point_utf16(buffer.read(cx)));
            let locations = command
                .arguments
                .as_ref()
                .and_then(|args| args.get(2))
                .cloned();
            let empty = usage_count(command) == Some(0);
            let project = self.project.clone();
            cx.spawn(async move |_, cx| {
                let locations = match locations {
                    Some(value) => serde_json::from_value::<Vec<lsp::Location>>(value)?,
                    None if empty => Vec::new(),
                    None => anyhow::bail!("Missing reference locations"),
                };
                let mut rows = Vec::new();
                let mut seen = collections::HashSet::default();
                for location in locations {
                    let lsp::Location { uri, range } = location;
                    let current_file = Some(&uri) == source_uri.as_ref();
                    if range.start > range.end
                        || (current_file
                            && range.start <= source_position
                            && source_position < range.end)
                        || !seen.insert((uri.clone(), range.start, range.end))
                    {
                        continue;
                    }
                    let path = uri
                        .to_file_path()
                        .ok()
                        .map(|path| {
                            project
                                .read_with(cx, |project, cx| project.find_project_path(&path, cx))
                                .map(|path| path.path.as_unix_str().to_owned())
                                .unwrap_or_else(|| path.to_string_lossy().into_owned())
                        })
                        .unwrap_or_else(|| uri.path().to_owned());
                    rows.push(Usage {
                        path: path.into(),
                        range,
                        current_file,
                        target: Target::Lsp(uri),
                    });
                }
                Ok((rows, 0))
            })
        };
        self.task = Some(cx.spawn_in(window, async move |popup, cx| {
            let result = task.await.log_err();
            popup
                .update_in(cx, |popup, window, cx| {
                    if let Some((rows, omitted)) = result {
                        popup.rows = rows;
                        popup.omitted = omitted;
                        popup.state = State::Ready;
                        popup.filter(false, cx);
                        if popup.rows.len() == 1 && omitted == 0 && popup.focus.is_focused(window) {
                            popup.open(0, window, cx);
                        }
                    } else {
                        popup.state = State::Failed;
                        cx.notify();
                    }
                })
                .log_err();
        }));
    }

    fn filter(&mut self, current_only: bool, cx: &mut Context<Self>) {
        if self.state == State::Opening {
            self.task = None;
        }
        self.state = State::Ready;
        self.current_only = current_only;
        self.visible = self
            .rows
            .iter()
            .enumerate()
            .filter_map(|(index, row)| (!current_only || row.current_file).then_some(index))
            .collect();
        self.cursor = 0;
        self.scroll = UniformListScrollHandle::new();
        cx.notify();
    }

    fn dismiss(&self, restore_focus: bool, window: &mut Window, cx: &mut Context<Self>) {
        let id = cx.entity_id();
        if let Some(editor) = self.editor.upgrade() {
            editor.update(cx, |editor, cx| {
                if let Some(state) = &mut editor.code_lens
                    && state
                        .popup
                        .as_ref()
                        .is_some_and(|popup| popup.entity_id() == id)
                {
                    state.popup = None;
                    if restore_focus {
                        window.focus(&editor.focus_handle, cx);
                    }
                    cx.notify();
                }
            });
        }
    }

    fn target_buffer(
        &self,
        row: &Usage,
        preview: bool,
        cx: &mut Context<Self>,
    ) -> Option<Task<Result<Entity<Buffer>>>> {
        match &row.target {
            Target::Java(usage) => {
                if preview && usage.uri().scheme() != "file" {
                    return None;
                }
                let symbol = self.java.as_ref()?;
                Some(self.project.update(cx, |project, cx| {
                    project.open_java_usage(symbol, usage.clone(), cx)
                }))
            }
            Target::Lsp(uri) => {
                if preview {
                    let path = self
                        .project
                        .read(cx)
                        .find_project_path(uri.to_file_path().ok()?, cx)?;
                    let tree = self
                        .project
                        .read(cx)
                        .worktree_for_id(path.worktree_id, cx)?;
                    if tree.read(cx).entry_for_path(&path.path)?.is_external {
                        return None;
                    }
                    return Some(
                        self.project
                            .update(cx, |project, cx| project.open_buffer(path, cx)),
                    );
                }
                Some(self.project.update(cx, |project, cx| {
                    project.open_local_buffer_via_lsp(uri.clone(), self.server_id, cx)
                }))
            }
        }
    }

    fn open(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(row) = self
            .visible
            .get(index)
            .and_then(|&index| self.rows.get(index))
        else {
            return;
        };
        let range = row.range;
        let Some(target) = self.target_buffer(row, false, cx) else {
            return;
        };
        self.cursor = index;
        self.state = State::Opening;
        self.task = Some(cx.spawn_in(window, async move |popup, cx| {
            let result = async {
                let buffer = target.await?;
                let location = buffer.read_with(cx, |text, _| {
                    let range =
                        checked_range(&text.snapshot(), range).context("Invalid usage range")?;
                    anyhow::Ok(Location {
                        buffer: buffer.clone(),
                        range: text.anchor_after(range.start)..text.anchor_before(range.end),
                    })
                })?;
                let navigation = popup.update_in(cx, |popup, window, cx| {
                    ensure!(popup.focus.is_focused(window), "Usage popup dismissed");
                    popup.editor.update(cx, |editor, cx| {
                        editor.open_location(location, false, window, cx)
                    })
                })??;
                ensure!(navigation.await? == Navigated::Yes, "Usage unavailable");
                anyhow::Ok(())
            }
            .await;
            if let Some(popup) = popup.upgrade() {
                popup
                    .update_in(cx, |popup, window, cx| {
                        if result.log_err().is_some() {
                            popup.dismiss(popup.focus.is_focused(window), window, cx);
                        } else {
                            popup.state = State::OpenFailed;
                            cx.notify();
                        }
                    })
                    .log_err();
            }
        }));
        cx.notify();
    }

    fn expand(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.dismiss(true, window, cx);
        if self.java.is_some() {
            window.dispatch_action(
                Box::new(OpenJavaLens {
                    anchor: self.source,
                    server_id: self.server_id,
                    kind: JavaUsageKind::References,
                }),
                cx,
            );
        } else if let Some(editor) = self.editor.upgrade() {
            editor.update(cx, |editor, cx| {
                if let Some(anchor) = editor
                    .buffer
                    .read(cx)
                    .snapshot(cx)
                    .anchor_in_excerpt(self.source)
                {
                    editor.change_selections(
                        SelectionEffects::default(),
                        window,
                        cx,
                        |selections| selections.select_anchor_ranges([anchor..anchor]),
                    );
                    window.dispatch_action(Box::new(FindAllReferences::default()), cx);
                }
            });
        }
    }

    fn select(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.visible.is_empty() {
            return;
        }
        self.cursor = index.min(self.visible.len() - 1);
        self.scroll
            .scroll_to_item(self.cursor, ScrollStrategy::Nearest);
        cx.notify();
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.modifiers.modified() {
            return;
        }
        match event.keystroke.key.as_str() {
            "left" | "right" if self.rows.len() > 1 => {
                self.filter(event.keystroke.key == "right", cx)
            }
            "up" => self.select(self.cursor.saturating_sub(1), cx),
            "down" => self.select(self.cursor + 1, cx),
            "home" => self.select(0, cx),
            "end" => self.select(self.visible.len().saturating_sub(1), cx),
            "enter" => self.open(self.cursor, window, cx),
            "escape" => self.dismiss(true, window, cx),
            _ => return,
        }
        cx.stop_propagation();
    }

    fn load_preview(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.previews.contains_key(&index) || self.preview_tasks.contains_key(&index) {
            return;
        }
        let Some(row) = self.rows.get(index) else {
            return;
        };
        let range = row.range;
        let Some(target) = self.target_buffer(row, true, cx) else {
            return;
        };
        self.preview_tasks.insert(
            index,
            cx.spawn(async move |popup, cx| {
                let preview = target.await.log_err().and_then(|buffer| {
                    buffer.read_with(cx, |buffer, _| preview(&buffer.snapshot(), range))
                });
                popup
                    .update(cx, |popup, cx| {
                        popup.previews.insert(index, preview);
                        popup.preview_tasks.remove(&index);
                        cx.notify();
                    })
                    .log_err();
            }),
        );
    }

    fn row(&mut self, index: usize, cx: &mut Context<Self>) -> Option<AnyElement> {
        let &row_index = self.visible.get(index)?;
        self.load_preview(row_index, cx);
        let row = self.rows.get(row_index)?;
        let filename = row.path.rsplit(['/', '\\']).next()?.to_owned();
        let icon = FileIcons::get_icon(Path::new(&filename), cx)
            .map(Icon::from_path)
            .unwrap_or_else(|| Icon::new(IconName::File));
        let line = (u64::from(row.range.start.line) + 1).to_string();
        let colors = cx.theme().colors();
        let selected = self.cursor == index;
        let preview = self.previews.get(&row_index).and_then(Option::as_ref);
        Some(
            h_flex()
                .id(("usage-row", index))
                .w_full()
                .h(rems_from_px(26_f32))
                .px_2()
                .gap_2()
                .rounded_sm()
                .cursor_pointer()
                .role(gpui::Role::ListBoxOption)
                .aria_selected(selected)
                .aria_label(format!("{}:{line}", row.path))
                .debug_selector(move || format!("usage-row-{index}"))
                .when(selected, |row| row.bg(colors.text_accent.opacity(0.25)))
                .when(!selected, |row| {
                    row.hover(|style| style.bg(colors.element_hover))
                })
                .on_mouse_move(cx.listener(move |popup, _, _, cx| {
                    if popup.cursor != index {
                        popup.cursor = index;
                        cx.notify();
                    }
                }))
                .on_click(cx.listener(move |popup, _, window, cx| popup.open(index, window, cx)))
                .child(icon.size(IconSize::Small).color(Color::Accent))
                .child(
                    div()
                        .w(rems_from_px(174_f32))
                        .max_w(gpui::relative(0.32))
                        .flex_shrink_0()
                        .truncate()
                        .child(filename),
                )
                .child(
                    div()
                        .w(rems_from_px(44_f32))
                        .flex_shrink_0()
                        .text_color(if selected {
                            colors.text
                        } else {
                            colors.text_muted
                        })
                        .child(line),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .when_some(preview, |line, preview| {
                            line.child(StyledText::new(preview.text.clone()).with_highlights([(
                                preview.highlight.clone(),
                                HighlightStyle {
                                    font_weight: Some(gpui::FontWeight::BOLD),
                                    ..Default::default()
                                },
                            )]))
                        })
                        .when(preview.is_none(), |line| {
                            line.text_color(colors.text_muted).child(row.path.clone())
                        }),
                )
                .into_any_element(),
        )
    }
}

fn checked_range(snapshot: &BufferSnapshot, range: lsp::Range) -> Option<Range<text::Point>> {
    let start = point_from_lsp(range.start);
    let end = point_from_lsp(range.end);
    if range.start > range.end
        || snapshot.clip_point_utf16(start, Bias::Left) != start.0
        || snapshot.clip_point_utf16(end, Bias::Right) != end.0
    {
        return None;
    }
    Some(snapshot.point_utf16_to_point(start.0)..snapshot.point_utf16_to_point(end.0))
}

fn preview(snapshot: &BufferSnapshot, range: lsp::Range) -> Option<Preview> {
    let range = checked_range(snapshot, range)?;
    let row = range.start.row;
    let line_end = snapshot.line_len(row);
    let start = snapshot.clip_point(
        text::Point::new(row, range.start.column.saturating_sub(64)),
        Bias::Right,
    );
    let end = snapshot.clip_point(
        text::Point::new(row, line_end.min(range.start.column.saturating_add(320))),
        Bias::Left,
    );
    let line = snapshot.text_for_range(start..end).collect::<String>();
    let trimmed = line.trim_start();
    let offset = start.column as usize + line.len() - trimmed.len();
    let last = if range.end.row == row {
        range.end.column.min(end.column)
    } else {
        end.column
    };
    let highlight =
        (range.start.column as usize).checked_sub(offset)?..(last as usize).checked_sub(offset)?;
    Some(Preview {
        text: trimmed.to_owned().into(),
        highlight,
    })
}

impl Render for UsagePopup {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors();
        let viewport = window.viewport_size();
        let show_results = self.rows.len() > 1 || self.omitted > 0;
        let delayed = !show_results
            && self.loading_delay.is_some()
            && matches!(self.state, State::Loading | State::Opening);
        let width = (viewport.width - px(16.)).min(
            rems_from_px(if show_results { 940_f32 } else { 420_f32 }).to_pixels(window.rem_size()),
        );
        let count = self.visible.len();
        let path = self
            .visible
            .get(self.cursor)
            .and_then(|&index| self.rows.get(index))
            .map(|row| row.path.clone());
        let message = match self.state {
            State::Failed => Some(ui::t("Could not load usages")),
            State::OpenFailed => Some(ui::t("Could not open file")),
            State::Loading | State::Opening => Some(ui::t("Loading…")),
            State::Ready if count == 0 => Some(ui::t("No usages found")),
            State::Ready => None,
        };
        let header = h_flex()
            .h(rems_from_px(38_f32))
            .gap_2()
            .px_3()
            .border_b_1()
            .border_color(colors.border_variant)
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(self.title.clone()),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(colors.text_muted)
                    .child(self.path.clone()),
            )
            .when(self.state == State::Ready, |header| {
                header.child(Label::new(usage_label(count)).color(Color::Muted))
            })
            .when(self.state != State::Failed, |header| {
                header.child(
                    IconButton::new("expand-usages", IconName::ArrowUpRight)
                        .tooltip(Tooltip::text(if self.java.is_some() {
                            ui::t("Open in Usages panel")
                        } else {
                            ui::t("Find All References")
                        }))
                        .on_click(cx.listener(|popup, _, window, cx| popup.expand(window, cx))),
                )
            });
        let toolbar = h_flex()
            .h(rems_from_px(34_f32))
            .px_2()
            .gap_1()
            .border_b_1()
            .border_color(colors.border_variant)
            .child(
                IconButton::new("previous-usage", IconName::ChevronUp)
                    .tooltip(Tooltip::text(ui::t("Previous Match")))
                    .disabled(self.cursor == 0)
                    .on_click(cx.listener(|popup, _, _, cx| {
                        popup.select(popup.cursor.saturating_sub(1), cx)
                    })),
            )
            .child(
                IconButton::new("next-usage", IconName::ChevronDown)
                    .tooltip(Tooltip::text(ui::t("Next Match")))
                    .disabled(self.cursor + 1 >= count)
                    .on_click(cx.listener(|popup, _, _, cx| popup.select(popup.cursor + 1, cx))),
            )
            .child(
                div()
                    .h(rems_from_px(16_f32))
                    .w_px()
                    .mx_1()
                    .bg(colors.border),
            )
            .child(
                Button::new("all-usages", ui::t("All Files"))
                    .toggle_state(!self.current_only)
                    .on_click(cx.listener(|popup, _, _, cx| popup.filter(false, cx))),
            )
            .child(
                Button::new("file-usages", ui::t("Current File"))
                    .toggle_state(self.current_only)
                    .on_click(cx.listener(|popup, _, _, cx| popup.filter(true, cx))),
            )
            .when(self.omitted > 0, |bar| {
                bar.child(
                    Label::new(
                        ui::t("{} entries omitted").replace("{}", &self.omitted.to_string()),
                    )
                    .color(Color::Warning),
                )
            });
        let list_height = (viewport.height - px(136.))
            .max(px(26.))
            .min(rems_from_px(26. * count.min(10) as f32).to_pixels(window.rem_size()));
        let content = v_flex()
            .id("usage-popup")
            .role(gpui::Role::ListBox)
            .aria_label(ui::t("Usages"))
            .track_focus(&self.focus)
            .occlude()
            .debug_selector(|| "usage-popup".to_owned())
            .elevation_3(cx)
            .w(width)
            .overflow_hidden()
            .text_ui(cx)
            .when(delayed, |content| content.size_0().opacity(0.))
            .on_key_down(cx.listener(Self::key_down))
            .on_mouse_down_out(cx.listener(|popup, _, window, cx| popup.dismiss(true, window, cx)))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_move(|_, _, cx| cx.stop_propagation())
            .child(header)
            .when(show_results, |content| content.child(toolbar))
            .when(count > 0 && show_results, |content| {
                content.child(
                    div().w_full().p_1().child(
                        uniform_list(
                            "usage-results",
                            count,
                            cx.processor(|popup, range: Range<usize>, _, cx| {
                                range
                                    .filter_map(|index| popup.row(index, cx))
                                    .collect::<Vec<_>>()
                            }),
                        )
                        .track_scroll(&self.scroll)
                        .h(list_height)
                        .w_full(),
                    ),
                )
            })
            .child(
                h_flex()
                    .text_ui_sm(cx)
                    .border_t_1()
                    .border_color(colors.border_variant)
                    .px_3()
                    .h(rems_from_px(30_f32))
                    .child(
                        div()
                            .truncate()
                            .text_color(colors.text_muted)
                            .child(message.map(SharedString::from).or(path).unwrap_or_default()),
                    ),
            );
        anchored()
            .attach(
                Bounds::new(
                    self.position - point(px(0.), px(12.)),
                    size(px(0.), px(24.)),
                ),
                gpui::Anchor::BottomLeft,
            )
            .snap_to_window_with_margin(px(8.))
            .child(content)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{editor_tests::init_test, test::editor_lsp_test_context::EditorLspTestContext};
    use futures::StreamExt as _;
    use gpui::{Modifiers, TestAppContext};

    #[gpui::test]
    async fn test_java_usage_refresh_and_mouse_navigation(cx: &mut TestAppContext) {
        use language::{FakeLspAdapter, Language, LanguageConfig, LanguageMatcher};
        use project::trusted_worktrees::{self, PathTrust, TrustedWorktrees};
        use std::sync::Arc;
        init_test(cx, |_| {});
        let java = Language::new(
            LanguageConfig {
                name: "Java".into(),
                matcher: Arc::new(LanguageMatcher {
                    path_suffixes: vec!["java".into()],
                    ..Default::default()
                }),
                ..Default::default()
            },
            None,
        );
        let mut cx = EditorLspTestContext::new_with_adapter(
            java,
            FakeLspAdapter {
                name: "jdtls",
                capabilities: lsp::ServerCapabilities {
                    code_lens_provider: Some(lsp::CodeLensOptions {
                        resolve_provider: Some(true),
                    }),
                    references_provider: Some(lsp::OneOf::Left(true)),
                    ..Default::default()
                },
                ..Default::default()
            },
            cx,
        )
        .await;
        let fs = cx.editor(|editor, _, cx| {
            trusted_worktrees::init(Default::default(), cx);
            let project = editor.project().expect("project").read(cx);
            let store = project.worktree_store();
            let worktree = project.worktrees(cx).next().expect("tree").read(cx).id();
            let fs = project.fs().clone();
            TrustedWorktrees::try_get_global(cx)
                .expect("trust store")
                .update(cx, |trust, cx| {
                    trust.trust(
                        &store,
                        [PathTrust::Worktree(worktree)].into_iter().collect(),
                        cx,
                    );
                });
            fs
        });
        let target = EditorLspTestContext::root_path()
            .join("dir")
            .join("Caller.java");
        fs.as_fake()
            .insert_file(
                target.clone(),
                "class Caller {\n  String s = \"😀\" + A.KEY;\n}"
                    .as_bytes()
                    .to_vec(),
            )
            .await;
        let target = lsp::Uri::from_file_path(target).expect("target URI");
        let mut lenses = cx.set_request_handler::<lsp::request::CodeLensRequest, _, _>(
            |uri, params, _| async move {
                if params.text_document.uri != uri {
                    return Ok(Some(Vec::new()));
                }
                Ok(Some(vec![lsp::CodeLens {
                    range: lsp::Range::new(lsp::Position::new(1, 13), lsp::Position::new(1, 16)),
                    command: None,
                    data: Some(serde_json::json!([uri, {"line":1,"character":13}, "references"])),
                }]))
            },
        );
        cx.set_request_handler::<lsp::request::CodeLensResolve, _, _>(|uri, lens, _| async move {
            Ok(lsp::CodeLens {
                command: Some(lsp::Command {
                    command: "java.show.references".into(),
                    title: "1 reference".into(),
                    arguments: Some(vec![
                        serde_json::json!(uri),
                        serde_json::Value::Null,
                        serde_json::json!([]),
                    ]),
                }),
                ..lens
            })
        });
        let mut references =
            cx.set_request_handler::<lsp::request::References, _, _>(move |uri, params, _| {
                let target = target.clone();
                async move {
                    assert!(!params.context.include_declaration);
                    assert_eq!(
                        params.text_document_position.position,
                        lsp::Position::new(1, 13)
                    );
                    let usage = |uri, row, column| {
                        lsp::Location::new(
                            uri,
                            lsp::Range::new(
                                lsp::Position::new(row, column),
                                lsp::Position::new(row, column + 3),
                            ),
                        )
                    };
                    Ok(Some(vec![usage(uri, 2, 10), usage(target, 1, 22)]))
                }
            });
        cx.set_state("ˇclass A {\n  static int KEY;\n  int v = KEY;\n}");
        assert!(lenses.next().await.is_some());
        cx.run_until_parked();
        let lens = cx.debug_bounds("usage-lens-1-0").expect("Java field lens");
        cx.simulate_click(lens.center(), Modifiers::none());
        cx.run_until_parked();
        assert!(references.try_recv().is_ok());
        assert!(cx.debug_bounds("usage-row-1").is_some());
        cx.simulate_keystrokes("right");
        assert!(cx.debug_bounds("usage-row-1").is_none());
        cx.editor(|editor, _, cx| {
            let popup = editor
                .code_lens
                .as_ref()
                .and_then(|state| state.popup.as_ref())
                .expect("filtered popup")
                .read(cx);
            assert_eq!(popup.visible, [1]);
        });
        cx.simulate_keystrokes("left");
        let first = cx.debug_bounds("usage-row-0").expect("Caller.java");
        assert!(cx.debug_bounds("usage-row-1").is_some());
        cx.editor(|editor, _, cx| {
            let popup = editor
                .code_lens
                .as_ref()
                .and_then(|state| state.popup.as_ref())
                .expect("popup")
                .read(cx);
            let preview = popup
                .previews
                .get(&0)
                .and_then(Option::as_ref)
                .expect("preview");
            assert_eq!(preview.text.get(preview.highlight.clone()), Some("KEY"));
        });
        cx.simulate_click(first.center(), Modifiers::none());
        cx.run_until_parked();
        cx.update_workspace(|workspace, _, cx| {
            let editor = workspace
                .active_item_as::<Editor>(cx)
                .expect("target editor");
            let buffer = editor
                .read(cx)
                .buffer()
                .read(cx)
                .as_singleton()
                .expect("target buffer");
            assert_eq!(
                buffer.read(cx).file().expect("file").path().as_unix_str(),
                "dir/Caller.java"
            );
        });
    }

    #[gpui::test]
    async fn test_inline_usage_navigation(cx: &mut TestAppContext) {
        init_test(cx, |_| {});
        let mut cx = EditorLspTestContext::new_typescript(
            lsp::ServerCapabilities {
                code_lens_provider: Some(lsp::CodeLensOptions {
                    resolve_provider: None,
                }),
                ..Default::default()
            },
            cx,
        )
        .await;
        let mut requests =
            cx.set_request_handler::<lsp::request::CodeLensRequest, _, _>(|uri, _, _| async move {
                let range = |row, column| {
                    lsp::Range::new(
                        lsp::Position::new(row, column),
                        lsp::Position::new(row, column + 3),
                    )
                };
                let lens = |row, locations: Vec<u32>| lsp::CodeLens {
                    range: range(row, 9),
                    command: Some(lsp::Command {
                        command: if locations.is_empty() {
                            String::new()
                        } else {
                            "editor.action.showReferences".into()
                        },
                        title: format!("{} references", locations.len()),
                        arguments: Some(vec![
                            serde_json::json!(uri),
                            serde_json::json!(range(row, 9).start),
                            serde_json::json!(
                                locations
                                    .iter()
                                    .map(|&line| lsp::Location::new(uri.clone(), range(line, 0)))
                                    .collect::<Vec<_>>()
                            ),
                        ]),
                    }),
                    data: None,
                };
                Ok(Some(vec![
                    lens(0, vec![]),
                    lens(1, vec![3]),
                    lens(2, vec![4, 5]),
                ]))
            });
        let original =
            "ˇfunction nil() {}\nfunction one() {}\nfunction two() {}\none();\ntwo();\ntwo();";
        cx.set_state(original);
        assert!(requests.next().await.is_some());
        cx.run_until_parked();
        cx.editor(|editor, _, _| {
            assert!(
                editor
                    .code_lens
                    .as_ref()
                    .expect("usage lenses enabled")
                    .blocks
                    .is_empty()
            )
        });
        let zero = cx.debug_bounds("usage-lens-0-0").expect("zero usage count");
        let one = cx
            .debug_bounds("usage-lens-1-0")
            .expect("single usage count");
        let many = cx
            .debug_bounds("usage-lens-2-0")
            .expect("multiple usage count");
        assert!(zero.origin.x > cx.pixel_position("function nil() {}ˇ\nfunction one() {}\nfunction two() {}\none();\ntwo();\ntwo();").x);
        cx.simulate_click(zero.center(), Modifiers::none());
        cx.run_until_parked();
        assert!(cx.debug_bounds("usage-popup").is_some());
        assert!(cx.debug_bounds("usage-row-0").is_none());
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        cx.assert_editor_state(original);
        assert!(cx.debug_bounds("usage-popup").is_none());
        cx.simulate_click(many.center(), Modifiers::none());
        cx.run_until_parked();
        let row = cx.debug_bounds("usage-row-1").expect("second usage");
        let popup = cx.debug_bounds("usage-popup").expect("popup");
        assert!(popup.contains(&row.center()));
        cx.editor(|editor, _, cx| {
            let popup = editor
                .code_lens
                .as_ref()
                .and_then(|state| state.popup.as_ref())
                .expect("visible popup")
                .read(cx);
            let preview = popup
                .previews
                .get(&1)
                .and_then(Option::as_ref)
                .expect("live source preview");
            assert_eq!(preview.text.as_ref(), "two();");
            assert_eq!(preview.highlight, 0..3);
        });
        cx.simulate_keystrokes("down enter");
        cx.run_until_parked();
        assert!(cx.debug_bounds("usage-popup").is_none());
        cx.editor(|editor, _, cx| {
            assert_eq!(
                editor
                    .selections
                    .newest::<text::Point>(&editor.display_snapshot(cx))
                    .head()
                    .row,
                5
            )
        });
        cx.simulate_click(one.center(), Modifiers::none());
        cx.run_until_parked();
        assert!(cx.debug_bounds("usage-popup").is_none());
        cx.editor(|editor, _, cx| {
            assert_eq!(
                editor
                    .selections
                    .newest::<text::Point>(&editor.display_snapshot(cx))
                    .head()
                    .row,
                3
            )
        });
    }
}
