use super::*;
use workspace::{ToolbarItemEvent, ToolbarItemLocation, ToolbarItemView};

use MarkdownOpenMode::{Preview, Source, Write};

fn switcher(
    active: MarkdownOpenMode,
    read_only: bool,
    select: impl Fn(MarkdownOpenMode, &mut Window, &mut App) + Clone + 'static,
    cx: &App,
) -> gpui::Div {
    let modes = [
        (
            Source,
            "markdown-mode-source",
            IconName::Code,
            ui::t("Source code"),
            ui::t("View and edit the Markdown source"),
        ),
        (
            Write,
            "markdown-mode-write",
            IconName::Pencil,
            ui::t("Writing"),
            if read_only {
                ui::t("Writing is unavailable for read-only files")
            } else {
                ui::t("Edit blocks in the rendered document")
            },
        ),
        (
            Preview,
            "markdown-mode-preview",
            IconName::Book,
            ui::t("Preview"),
            ui::t("Read the rendered document"),
        ),
    ];
    h_flex()
        .flex_none()
        .gap_0p5()
        .p_0p5()
        .rounded_md()
        .bg(cx.theme().colors().element_background)
        .children(modes.into_iter().map(|(mode, id, icon, label, hint)| {
            let select = select.clone();
            div().debug_selector(move || id.into()).child(
                IconButton::new(id, icon)
                    .width(px(30.))
                    .icon_size(IconSize::Small)
                    .icon_color(Color::Muted)
                    .selected_style(ButtonStyle::Tinted(ui::TintColor::Accent))
                    .toggle_state(mode == active)
                    .aria_label(label)
                    .tab_index(0_isize)
                    .disabled(mode == Write && read_only)
                    .tooltip(move |_, cx| ui::Tooltip::with_meta(label, None, hint, cx))
                    .on_click(move |_, window, cx| select(mode, window, cx)),
            )
        }))
}

pub(super) fn zoom_button(pane: Entity<Pane>, cx: &App) -> IconButton {
    let (icon, label) = if pane.read(cx).is_zoomed() {
        (IconName::Minimize, ui::t("Restore document pane"))
    } else {
        (IconName::Maximize, ui::t("Expand document pane"))
    };
    IconButton::new("expand-markdown-document", icon)
        .icon_color(Color::Muted)
        .icon_size(IconSize::Small)
        .aria_label(label)
        .tooltip(ui::Tooltip::text(label))
        .on_click(move |_, window, cx| {
            pane.update(cx, |pane, cx| {
                pane.toggle_zoom(&workspace::ToggleZoom, window, cx)
            });
        })
}

impl MarkdownPreviewView {
    pub(super) fn document_toolbar(&self, cx: &Context<Self>) -> Option<AnyElement> {
        if self.mode == MarkdownPreviewMode::Follow {
            return None;
        }
        let owner = &self.active_editor.as_ref()?.editor;
        let view = cx.weak_entity();
        let pane = self
            .workspace
            .upgrade()
            .and_then(|workspace| workspace.read(cx).pane_for_item_id(cx.entity_id()));
        Some(
            h_flex()
                .w_full()
                .flex_none()
                .justify_end()
                .gap_2()
                .px_3()
                .py_1()
                .border_b_1()
                .border_color(cx.theme().colors().border_variant)
                .when_some(pane, |bar, pane| bar.child(zoom_button(pane, cx)))
                .child(switcher(
                    self.writing.mode(),
                    owner.read(cx).read_only(cx),
                    move |mode, window, cx| {
                        if let Some(view) = view.upgrade() {
                            view.update(cx, |view, cx| view.set_document_mode(mode, window, cx));
                        }
                    },
                    cx,
                ))
                .into_any_element(),
        )
    }
}

// Restored, dirty and explicitly opened source tabs remain native editors. Their
// toolbar belongs to the pane, so a click in an unfocused split never edits a different file.
pub(super) struct SourceToolbar {
    workspace: WeakEntity<Workspace>,
    editor: Option<Entity<Editor>>,
}

impl SourceToolbar {
    pub(super) fn install(
        pane: &Entity<Pane>,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let toolbar = pane.read(cx).toolbar().clone();
        if toolbar.read(cx).item_of_type::<Self>().is_some() {
            return;
        }
        let view = cx.new(|_| Self {
            workspace,
            editor: None,
        });
        toolbar.update(cx, |toolbar, cx| toolbar.add_item(view, window, cx));
    }
}

impl EventEmitter<ToolbarItemEvent> for SourceToolbar {}

impl ToolbarItemView for SourceToolbar {
    fn set_active_pane_item(
        &mut self,
        item: Option<&dyn ItemHandle>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> ToolbarItemLocation {
        self.editor = item
            .and_then(|item| item.downcast::<Editor>())
            .filter(|editor| MarkdownPreviewView::is_markdown_file(editor, cx));
        cx.notify();
        if self.editor.is_some() {
            ToolbarItemLocation::PrimaryRight
        } else {
            ToolbarItemLocation::Hidden
        }
    }
}

impl Render for SourceToolbar {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(editor) = self.editor.clone() else {
            return gpui::Empty.into_any_element();
        };
        let workspace = self.workspace.clone();
        switcher(
            Source,
            editor.read(cx).read_only(cx),
            move |mode, window, cx| {
                let Some(workspace) = workspace.upgrade() else {
                    return;
                };
                workspace.update(cx, |workspace, cx| {
                    let Some(pane) = workspace.pane_for_item_id(editor.entity_id()) else {
                        return;
                    };
                    if mode == Source {
                        workspace.activate_item(&editor, true, true, window, cx);
                    } else if mode == Preview && window.modifiers().alt {
                        MarkdownPreviewView::open_preview_to_the_side_of_pane(
                            workspace,
                            editor.clone(),
                            pane,
                            window,
                            cx,
                        );
                    } else {
                        MarkdownPreviewView::open_document(
                            workspace,
                            editor.clone(),
                            pane,
                            Some(mode),
                            window,
                            cx,
                        );
                    }
                });
            },
            cx,
        )
        .into_any_element()
    }
}
