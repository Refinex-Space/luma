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
    CodeAction, File, Location, PathChange, Project,
    java_project::{JavaSemanticState, JavaSymbol, JavaUsage, JavaUsageKind},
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

#[derive(Default)]
struct UsageResults {
    rows: Vec<Usage>,
    omitted: usize,
    partial: bool,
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
    java_state: Option<JavaSemanticState>,
    revision: u64,
    title: SharedString,
    path: SharedString,
    position: Point<Pixels>,
    focus: FocusHandle,
    state: State,
    rows: Vec<Usage>,
    omitted: usize,
    partial: bool,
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
            cx.subscribe_in(&project, window, |popup, project, event, window, cx| {
                let java_tree = popup.java.as_ref().map(JavaSymbol::worktree_id);
                let stale = match event {
                    project::Event::BufferEdited { buffer_id, .. }
                        if *buffer_id == popup.source.buffer_id =>
                    {
                        true
                    }
                    project::Event::BufferEdited { buffer_id, .. } if java_tree.is_some() => {
                        let buffer = project.read(cx).buffer_store().read(cx).get(*buffer_id);
                        buffer.is_some_and(|buffer| {
                            File::from_dyn(buffer.read(cx).file()).is_some_and(|file| {
                                file.path.extension() == Some("java")
                                    && Some(file.worktree_id(cx)) == java_tree
                            })
                        })
                    }
                    project::Event::WorktreeUpdatedEntries(id, changes) => {
                        Some(*id) == java_tree
                            && changes.iter().any(|(path, _, change)| {
                                *change != PathChange::Loaded && path.extension() == Some("java")
                            })
                    }
                    project::Event::WorktreeAdded(_)
                    | project::Event::WorktreeRemoved(_)
                    | project::Event::WorktreePathsChanged { .. }
                    | project::Event::WorktreeOrderChanged => java_tree.is_some(),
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
                java_state: None,
                revision: 0,
                title,
                path,
                position,
                focus,
                state: State::Loading,
                rows: Vec::new(),
                omitted: 0,
                partial: false,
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
        if command.command == "java.show.references" {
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
            self.java = Some(symbol);
            // Directory-specific privacy settings can change without a file
            // event, including while JDT has yet to return the target paths.
            cx.observe_global_in::<settings::SettingsStore>(window, |popup, window, cx| {
                popup.dismiss(popup.focus.is_focused(window), window, cx);
            })
            .detach();
            cx.observe_in(&self.project, window, |popup, _, window, cx| {
                popup.refresh_java(window, cx);
            })
            .detach();
            self.refresh_java(window, cx);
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
            let task = cx.spawn(async move |_, cx| {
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
                Ok(UsageResults {
                    rows,
                    ..Default::default()
                })
            });
            self.receive_results(task, true, window, cx);
        }
    }

    fn current_java_state(&self, cx: &App) -> Option<JavaSemanticState> {
        let symbol = self.java.as_ref()?;
        Some(
            self.project
                .read(cx)
                .java_semantic_state(symbol.worktree_id(), Some(symbol.server_id())),
        )
    }

    fn is_current(&self, revision: u64, cx: &App) -> bool {
        self.revision == revision && self.java_state == self.current_java_state(cx)
    }

    fn clear_results(&mut self) {
        self.revision += 1;
        self.task = None;
        self.preview_tasks.clear();
        self.previews.clear();
        self.rows.clear();
        self.visible.clear();
        self.cursor = 0;
        self.omitted = 0;
        self.partial = false;
    }

    fn refresh_java(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(state) = self.current_java_state(cx) else {
            return;
        };
        if self.java_state == Some(state) || !self.focus.is_focused(window) {
            return;
        }
        // A background reimport can change the number of matches while the user
        // is browsing. Only the original click can authorize a direct jump.
        let auto_open = self.java_state.is_none();
        self.clear_results();
        self.java_state = Some(state);
        self.state = State::Loading;
        cx.notify();
        if !matches!(
            state,
            JavaSemanticState::Ready(_) | JavaSemanticState::Untracked
        ) {
            self.loading_delay = None;
            return;
        }
        let Some(symbol) = self.java.as_ref() else {
            return;
        };
        let query = self.project.update(cx, |project, cx| {
            project.java_usages(symbol, JavaUsageKind::References, cx)
        });
        let source_uri = symbol.uri().clone();
        let task = cx.background_spawn(async move {
            let results = query.await?;
            let partial = results.is_partial();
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
            Ok(UsageResults {
                rows,
                omitted: results.omitted,
                partial,
            })
        });
        self.receive_results(task, auto_open, window, cx);
    }

    fn receive_results(
        &mut self,
        task: Task<Result<UsageResults>>,
        auto_open: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let revision = self.revision;
        self.task = Some(cx.spawn_in(window, async move |popup, cx| {
            let result = task.await;
            popup
                .update_in(cx, |popup, window, cx| {
                    if !popup.is_current(revision, cx) || !popup.focus.is_focused(window) {
                        return;
                    }
                    if let Some(results) = result.log_err() {
                        popup.rows = results.rows;
                        popup.omitted = results.omitted;
                        popup.partial = results.partial;
                        popup.filter(popup.current_only, cx);
                        if auto_open && popup.rows.len() == 1 && !popup.partial {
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

    fn show_results(&self) -> bool {
        self.partial || self.rows.len() > 1 || (self.state == State::Ready && !self.rows.is_empty())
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

    fn dismiss(&mut self, restore_focus: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.clear_results();
        self.loading_delay = None;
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
        if self.java_state != self.current_java_state(cx) {
            return None;
        }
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
        let revision = self.revision;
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
                    ensure!(
                        popup.is_current(revision, cx) && popup.focus.is_focused(window),
                        "Usage popup changed"
                    );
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
                        if !popup.is_current(revision, cx) {
                            return;
                        }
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

    fn expand(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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
            "left" | "right" if self.show_results() => {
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
        let revision = self.revision;
        self.preview_tasks.insert(
            index,
            cx.spawn(async move |popup, cx| {
                let preview = target.await.log_err().and_then(|buffer| {
                    buffer.read_with(cx, |buffer, _| preview(&buffer.snapshot(), range))
                });
                popup
                    .update(cx, |popup, cx| {
                        if !popup.is_current(revision, cx) {
                            return;
                        }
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
        let revision = self.revision;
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
                    if popup.revision == revision && popup.cursor != index {
                        popup.cursor = index;
                        cx.notify();
                    }
                }))
                .on_click(cx.listener(move |popup, _, window, cx| {
                    if popup.revision == revision && popup.visible.get(index) == Some(&row_index) {
                        popup.open(index, window, cx);
                    }
                }))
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
        let show_results = self.show_results();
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
            State::Loading => Some(match self.java_state {
                Some(JavaSemanticState::Loading) => ui::t("Importing Java project…"),
                Some(JavaSemanticState::AwaitingBuildSync) => {
                    ui::t("Waiting for Java build synchronization…")
                }
                Some(JavaSemanticState::Failed) => ui::t("Java project import failed"),
                Some(JavaSemanticState::Restricted) => ui::t("Project is in Restricted Mode"),
                Some(JavaSemanticState::Ambiguous) => {
                    ui::t("Multiple Java language servers are active")
                }
                _ => ui::t("Loading…"),
            }),
            State::Opening => Some(ui::t("Loading…")),
            State::Ready if count == 0 && self.partial => {
                Some(ui::t("No matches in the available results"))
            }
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
            .when(self.partial, |header| {
                header.child(Label::new(ui::t("Partial results")).color(Color::Warning))
            })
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
    use serde_json::json;
    use std::time::Duration;

    const CALLER: &str = "class Caller {\n  String s = \"😀\" + A.KEY;\n}";
    const CALLER_DIRECTORY: &str = "dir/clients";

    fn caller_path() -> std::path::PathBuf {
        EditorLspTestContext::root_path()
            .join(CALLER_DIRECTORY)
            .join("Caller.java")
    }

    async fn java_lens(cx: &mut TestAppContext, unresolved_entry: bool) -> EditorLspTestContext {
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
        fs.as_fake()
            .insert_tree(
                EditorLspTestContext::root_path().join(CALLER_DIRECTORY),
                json!({"Caller.java": CALLER}),
            )
            .await;
        cx.set_request_handler::<lsp::request::ExecuteCommand, _, _>(
            move |_, params, _| async move {
                let root = EditorLspTestContext::root_path();
                let directory = root.join("dir");
                let mut entries = vec![json!({"kind": 3, "path": directory})];
                if unresolved_entry {
                    entries.push(json!({"kind": 1}));
                }
                Ok(Some(match params.command.as_str() {
                    "java.project.getAll" => {
                        json!([lsp::Uri::from_file_path(root).expect("root URI")])
                    }
                    "java.project.listSourcePaths" => json!({
                        "status": true, "data": [{"path": directory, "projectName": "example"}]
                    }),
                    "java.project.getSettings" => json!({
                        "org.eclipse.jdt.ls.core.natureIds": ["org.eclipse.jdt.core.javanature"],
                        "org.eclipse.jdt.ls.core.classpathEntries": entries
                    }),
                    command => anyhow::bail!("unexpected JDT command {command}"),
                }))
            },
        );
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
        cx.set_state("ˇclass A {\n  static int KEY;\n  int v = KEY;\n}");
        assert!(lenses.next().await.is_some());
        cx.run_until_parked();
        cx
    }

    fn click_java_lens(cx: &mut EditorLspTestContext) {
        let lens = cx.debug_bounds("usage-lens-1-0").expect("Java field lens");
        cx.simulate_click(lens.center(), Modifiers::none());
        cx.run_until_parked();
    }

    fn popup(editor: &Editor) -> &Entity<UsagePopup> {
        editor
            .code_lens
            .as_ref()
            .and_then(|state| state.popup.as_ref())
            .expect("visible popup")
    }

    fn settle_import(cx: &mut EditorLspTestContext) {
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(500));
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn java_lens_partial_single_match_requires_confirmation(cx: &mut TestAppContext) {
        let mut cx = java_lens(cx, true).await;
        settle_import(&mut cx);
        cx.set_request_handler::<lsp::request::References, _, _>(|uri, _, _| async move {
            Ok(Some(vec![lsp::Location::new(
                uri,
                lsp::Range::new(lsp::Position::new(2, 10), lsp::Position::new(2, 13)),
            )]))
        });
        click_java_lens(&mut cx);
        assert!(cx.debug_bounds("usage-row-0").is_some());
        assert!(cx.debug_bounds("usage-row-1").is_none());
        cx.editor(|editor, _, cx| {
            let popup = popup(editor).read(cx);
            assert!(popup.partial);
            assert_eq!(popup.omitted, 0);
        });
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert!(cx.debug_bounds("usage-popup").is_none());
        cx.editor(|editor, _, cx| {
            assert_eq!(
                editor
                    .selections
                    .newest::<text::Point>(&editor.display_snapshot(cx))
                    .head()
                    .row,
                2
            );
        });
    }

    #[gpui::test]
    async fn java_lens_waits_for_import_and_drops_stale_requests(cx: &mut TestAppContext) {
        enum ServerStatus {}
        impl lsp::notification::Notification for ServerStatus {
            type Params = serde_json::Value;
            const METHOD: &'static str = "language/status";
        }
        enum ProjectEvent {}
        impl lsp::notification::Notification for ProjectEvent {
            type Params = serde_json::Value;
            const METHOD: &'static str = "language/eventNotification";
        }

        let mut cx = java_lens(cx, false).await;
        let mut first = true;
        let (requested, mut requests) = futures::channel::mpsc::unbounded();
        cx.set_request_handler::<lsp::request::References, _, _>(move |uri, _, cx| {
            requested.unbounded_send(()).expect("request recorded");
            let delayed = std::mem::take(&mut first);
            async move {
                let location = lsp::Location::new(
                    uri,
                    lsp::Range::new(lsp::Position::new(2, 10), lsp::Position::new(2, 13)),
                );
                if delayed {
                    cx.background_executor().timer(Duration::from_secs(3)).await;
                    return Ok(Some(vec![location]));
                }
                let omitted = lsp::Location::new(
                    "https://example.org/Other.java".parse().expect("URI"),
                    location.range,
                );
                Ok(Some(vec![location, omitted]))
            }
        });
        click_java_lens(&mut cx);
        assert!(requests.try_recv().is_err(), "JDT is still importing");
        assert!(cx.debug_bounds("usage-popup").is_some());
        cx.editor(|editor, _, cx| {
            assert_eq!(
                popup(editor).read(cx).java_state,
                Some(JavaSemanticState::Loading)
            );
        });
        settle_import(&mut cx);
        assert!(requests.try_recv().is_ok());
        let project = cx.editor(|editor, _, _| editor.project().expect("project").clone());
        let fs = cx.editor(|_, _, cx| project.read(cx).fs().clone());
        fs.as_fake()
            .insert_file(
                EditorLspTestContext::root_path().join("pom.xml"),
                b"<project/>".to_vec(),
            )
            .await;
        settle_import(&mut cx);
        assert!(cx.debug_bounds("usage-row-0").is_none());
        cx.editor(|editor, _, cx| {
            assert_eq!(
                popup(editor).read(cx).java_state,
                Some(JavaSemanticState::AwaitingBuildSync)
            );
        });
        assert!(
            requests.try_recv().is_err(),
            "POM change awaits JDT confirmation"
        );
        cx.notify::<ServerStatus>(json!({"type":"Started"}));
        settle_import(&mut cx);
        assert!(cx.debug_bounds("usage-row-0").is_some());
        cx.executor().advance_clock(Duration::from_secs(3));
        cx.run_until_parked();
        assert!(cx.debug_bounds("usage-row-0").is_some());
        cx.editor(|editor, _, cx| {
            let popup = popup(editor).read(cx);
            assert_eq!(popup.omitted, 1);
            assert!(popup.partial);
            project.update(cx, |_, cx| cx.notify());
        });
        cx.run_until_parked();
        assert!(requests.try_recv().is_ok());
        assert!(requests.try_recv().is_err());
        fs.as_fake()
            .insert_file(
                EditorLspTestContext::root_path().join(".classpath"),
                b"<classpath/>".to_vec(),
            )
            .await;
        // The default worktree exclusions hide .classpath. JDT reports the
        // change using the URI of the affected project.
        cx.notify::<ProjectEvent>(json!({
            "eventType": 100,
            "data": lsp::Uri::from_file_path(EditorLspTestContext::root_path()).expect("project URI")
        }));
        cx.run_until_parked();
        assert!(cx.debug_bounds("usage-popup").is_some());
        assert!(cx.debug_bounds("usage-row-0").is_none());
        cx.editor(|editor, _, cx| {
            let popup = popup(editor).read(cx);
            assert_eq!(popup.java_state, Some(JavaSemanticState::Loading));
            assert!(popup.previews.is_empty());
        });
        cx.simulate_keystrokes("escape");
        settle_import(&mut cx);
        assert!(cx.debug_bounds("usage-popup").is_none());
        assert!(
            requests.try_recv().is_err(),
            "closed popup requested usages"
        );
    }

    #[gpui::test]
    async fn java_lens_dismisses_on_source_edits_and_revocation(cx: &mut TestAppContext) {
        use project::trusted_worktrees::PathTrust;

        let mut cx = java_lens_with_usages(cx).await;
        cx.update_buffer(|buffer, cx| buffer.edit([(0..0, "// edit\n")], None, cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("usage-popup").is_none());
        cx.set_state("ˇclass A {\n  static int KEY;\n  int v = KEY;\n}");
        settle_import(&mut cx);
        click_java_lens(&mut cx);
        assert!(cx.debug_bounds("usage-row-1").is_some());
        cx.editor(|editor, _, cx| {
            let project = editor.project().expect("project").read(cx);
            let store = project.worktree_store().downgrade();
            let tree = project.worktrees(cx).next().expect("tree").read(cx).id();
            TrustedWorktrees::try_get_global(cx)
                .expect("trust store")
                .update(cx, |trust, cx| {
                    trust.restrict(store, [PathTrust::Worktree(tree)].into_iter().collect(), cx);
                });
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("usage-popup").is_none());
    }

    async fn java_lens_with_usages(cx: &mut TestAppContext) -> EditorLspTestContext {
        let mut cx = java_lens(cx, false).await;
        settle_import(&mut cx);
        let target = lsp::Uri::from_file_path(caller_path()).expect("target URI");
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
        click_java_lens(&mut cx);
        assert!(references.try_recv().is_ok());
        assert!(cx.debug_bounds("usage-row-1").is_some());
        cx
    }

    fn assert_popup_cleared(popup: &Entity<UsagePopup>, cx: &mut EditorLspTestContext) {
        cx.run_until_parked();
        assert!(cx.debug_bounds("usage-popup").is_none());
        cx.update(|_, cx| {
            let popup = popup.read(cx);
            assert!(popup.rows.is_empty() && popup.visible.is_empty());
            assert!(popup.previews.is_empty() && popup.preview_tasks.is_empty());
            assert!(popup.task.is_none());
        });
    }

    fn make_target_private(popup: &Entity<UsagePopup>, cx: &mut EditorLspTestContext) {
        cx.update(|_, cx| {
            let state = popup.read(cx);
            let tree = state.java.as_ref().expect("Java query").worktree_id();
            cx.update_global::<settings::SettingsStore, _>(|store, cx| {
                store
                    .set_local_settings(
                        tree,
                        settings::LocalSettingsPath::InWorktree(
                            util::rel_path::RelPath::from_unix_str(CALLER_DIRECTORY)
                                .expect("target directory")
                                .into(),
                        ),
                        settings::LocalSettingsKind::Settings,
                        Some(r#"{"private_files":["**/Caller.java"]}"#),
                        cx,
                    )
                    .expect("private target");
            });
        });
    }

    #[gpui::test]
    async fn java_lens_clears_previews_when_target_becomes_private(cx: &mut TestAppContext) {
        let mut cx = java_lens_with_usages(cx).await;
        let popup = cx.editor(|editor, _, _| popup(editor).clone());
        cx.update(|_, cx| assert!(popup.read(cx).previews.get(&0).is_some_and(Option::is_some)));
        make_target_private(&popup, &mut cx);
        assert_popup_cleared(&popup, &mut cx);
    }

    #[gpui::test]
    async fn java_lens_cancels_delayed_results_on_privacy_change(cx: &mut TestAppContext) {
        let mut cx = java_lens(cx, false).await;
        settle_import(&mut cx);
        cx.set_request_handler::<lsp::request::References, _, _>(|_, _, cx| async move {
            cx.background_executor().timer(Duration::from_secs(1)).await;
            Ok(Some(vec![lsp::Location::new(
                lsp::Uri::from_file_path(caller_path()).expect("target URI"),
                lsp::Range::new(lsp::Position::new(1, 22), lsp::Position::new(1, 25)),
            )]))
        });
        click_java_lens(&mut cx);
        let popup = cx.editor(|editor, _, _| popup(editor).clone());
        cx.update(|_, cx| assert!(popup.read(cx).task.is_some()));
        make_target_private(&popup, &mut cx);
        assert_popup_cleared(&popup, &mut cx);
        cx.executor().advance_clock(Duration::from_secs(2));
        assert_popup_cleared(&popup, &mut cx);
    }

    #[gpui::test]
    async fn java_lens_clears_previews_when_target_enters_nested_worktree(cx: &mut TestAppContext) {
        let mut cx = java_lens_with_usages(cx).await;
        let popup = cx.editor(|editor, _, _| popup(editor).clone());
        let nested = cx
            .update(|_, cx| {
                let state = popup.read(cx);
                assert!(state.previews.get(&0).is_some_and(Option::is_some));
                let project = state.project.clone();
                project.update(cx, |project, cx| {
                    project.create_worktree(
                        EditorLspTestContext::root_path().join(CALLER_DIRECTORY),
                        true,
                        cx,
                    )
                })
            })
            .await
            .expect("nested worktree");
        assert_popup_cleared(&popup, &mut cx);
        cx.update(|_, cx| {
            let project = popup.read(cx).project.clone();
            project.update(cx, |project, cx| {
                project.remove_worktree(nested.read(cx).id(), cx)
            });
        });
        settle_import(&mut cx);
        assert_popup_cleared(&popup, &mut cx);
    }

    #[gpui::test]
    async fn java_lens_dismisses_after_same_length_target_edits(cx: &mut TestAppContext) {
        let mut cx = java_lens_with_usages(cx).await;
        let file = caller_path();
        let (fs, buffer) = cx.editor(|editor, _, cx| {
            editor
                .project()
                .expect("project")
                .update(cx, |project, cx| {
                    let path = project.find_project_path(&file, cx).expect("project file");
                    (project.fs().clone(), project.open_buffer(path, cx))
                })
        });
        let buffer = buffer.await.expect("caller");
        cx.editor(|_, _, cx| {
            buffer.update(cx, |buffer, cx| {
                let start = CALLER.find("KEY").expect("identifier");
                buffer.edit([(start..start + 3, "ALT")], None, cx);
            });
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("usage-popup").is_none());
        drop(buffer);
        click_java_lens(&mut cx);
        assert!(cx.debug_bounds("usage-row-1").is_some());
        fs.as_fake()
            .insert_file(&file, CALLER.replace("KEY", "ALT").into_bytes())
            .await;
        cx.run_until_parked();
        assert!(cx.debug_bounds("usage-popup").is_none());
    }

    #[gpui::test]
    async fn test_java_usage_refresh_and_mouse_navigation(cx: &mut TestAppContext) {
        let mut cx = java_lens_with_usages(cx).await;
        cx.simulate_keystrokes("right");
        assert!(cx.debug_bounds("usage-row-1").is_none());
        cx.editor(|editor, _, cx| {
            let popup = popup(editor).read(cx);
            assert_eq!(popup.visible, [1]);
        });
        cx.simulate_keystrokes("left");
        let first = cx.debug_bounds("usage-row-0").expect("Caller.java");
        assert!(cx.debug_bounds("usage-row-1").is_some());
        cx.editor(|editor, _, cx| {
            let popup = popup(editor).read(cx);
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
                "dir/clients/Caller.java"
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
