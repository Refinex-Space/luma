use crate::actions::ShowSignatureHelp;
use crate::hover_popover::open_markdown_url;
use crate::{BufferOffset, Editor, EditorSettings, ToggleAutoSignatureHelp, hover_markdown_style};
use gpui::{
    App, Context, Entity, HighlightStyle, MouseButton, ScrollHandle, Size, StyledText,
    Subscription, Task, TextStyle, Window, combine_highlights,
};
use language::{BufferSnapshot, Language};
use markdown::{CopyButtonVisibility, Markdown, MarkdownElement};
use multi_buffer::{Anchor, MultiBufferOffset, ToOffset};
use project::lsp_command::signature_help::SignatureHelpData;
use settings::Settings;
use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;
use theme_settings::ThemeSettings;
use ui::{
    ActiveTheme, AnyElement, ButtonCommon, ButtonStyle, Clickable, FluentBuilder, IconButton,
    IconButtonShape, IconName, IconSize, InteractiveElement, IntoElement, Label, LabelCommon,
    LabelSize, ParentElement, Pixels, SharedString, StatefulInteractiveElement, Styled, StyledExt,
    WithScrollbar, div, relative,
};

#[cfg(test)]
mod tests;

// Language-specific settings may define quotes as "brackets", so filter them out separately.
fn not_quote_like_brackets(
    buffer: &BufferSnapshot,
    start: Range<BufferOffset>,
    end: Range<BufferOffset>,
) -> bool {
    [start, end]
        .into_iter()
        .all(|range| !matches!(buffer.chars_for_range(range).next(), Some('\'' | '"' | '`')))
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SignatureHelpHiddenBy {
    AutoClose,
    Escape,
    Selection,
}

impl Editor {
    pub fn toggle_auto_signature_help_menu(
        &mut self,
        _: &ToggleAutoSignatureHelp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.auto_signature_help = self
            .auto_signature_help
            .map(|auto_signature_help| !auto_signature_help)
            .or_else(|| Some(!EditorSettings::get_global(cx).auto_signature_help));
        match self.auto_signature_help {
            Some(true) => {
                self.show_signature_help(&ShowSignatureHelp, window, cx);
            }
            Some(false) => {
                self.hide_signature_help(cx, SignatureHelpHiddenBy::AutoClose);
            }
            None => {}
        }
    }

    pub(super) fn hide_signature_help(
        &mut self,
        cx: &mut Context<Self>,
        signature_help_hidden_by: SignatureHelpHiddenBy,
    ) -> bool {
        if self.signature_help_state.is_active() {
            self.signature_help_state.hide(signature_help_hidden_by);
            cx.notify();
            true
        } else {
            false
        }
    }

    pub fn auto_signature_help_enabled(&self, cx: &App) -> bool {
        if let Some(auto_signature_help) = self.auto_signature_help {
            auto_signature_help
        } else {
            EditorSettings::get_global(cx).auto_signature_help
        }
    }

    pub(super) fn should_open_signature_help_automatically(
        &mut self,
        old_cursor_position: &Anchor,
        cx: &mut Context<Self>,
    ) -> bool {
        if !(self.signature_help_state.is_active() || self.auto_signature_help_enabled(cx)) {
            return false;
        }
        let newest_selection = self
            .selections
            .newest::<MultiBufferOffset>(&self.display_snapshot(cx));
        let head = newest_selection.head();

        if !newest_selection.is_empty() {
            self.signature_help_state
                .hide(SignatureHelpHiddenBy::Selection);
            return false;
        }

        let buffer_snapshot = self.buffer().read(cx).snapshot(cx);
        let enclosing = |position: MultiBufferOffset| {
            let start = MultiBufferOffset(position.0.saturating_sub(1));
            let end = (position + 1usize).min(buffer_snapshot.len());
            let range = buffer_snapshot.clip_offset(start, text::Bias::Left)
                ..buffer_snapshot.clip_offset(end, text::Bias::Right);
            buffer_snapshot
                .innermost_enclosing_bracket_ranges(range, Some(&not_quote_like_brackets))
                .filter(|(open, close)| open.start != position && close.end != position)
        };
        let previous_brackets_surround = enclosing(old_cursor_position.to_offset(&buffer_snapshot));
        let current_brackets_surround = enclosing(head);
        // Typing an opening bracket requests help inside the input transaction.
        // The deferred selection event for that very cursor must not cancel it
        // or replace it with a delayed automatic request.
        let requested_here = self
            .signature_help_state
            .task
            .as_ref()
            .is_some_and(|(position, _)| *position == self.selections.newest_anchor().head());
        if current_brackets_surround.is_none()
            || current_brackets_surround != previous_brackets_surround
        {
            if requested_here {
                self.signature_help_state.popover = None;
                return false;
            }
            self.signature_help_state
                .hide(SignatureHelpHiddenBy::AutoClose);
            return current_brackets_surround.is_some();
        }
        !requested_here
            && (self.signature_help_state.hidden_by_selection()
                || self.signature_help_state.is_active())
    }

    pub fn show_signature_help(
        &mut self,
        _: &ShowSignatureHelp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_signature_help_impl(false, window, cx);
    }

    pub(super) fn show_signature_help_auto(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.show_signature_help_impl(true, window, cx);
    }

    fn show_signature_help_impl(
        &mut self,
        use_delay: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.is_focused(window)
            || self.pending_rename.is_some()
            || self.has_visible_completions_menu()
        {
            self.hide_signature_help(cx, SignatureHelpHiddenBy::AutoClose);
            return;
        }

        let selection = self.selections.newest_anchor();
        let position = selection.head();
        let tail = selection.tail();
        let Some((buffer, buffer_position)) =
            self.buffer.read(cx).text_anchor_for_position(position, cx)
        else {
            self.hide_signature_help(cx, SignatureHelpHiddenBy::AutoClose);
            return;
        };
        let Some(lsp_store) = self.project().map(|p| p.read(cx).lsp_store()) else {
            self.hide_signature_help(cx, SignatureHelpHiddenBy::AutoClose);
            return;
        };
        let documentation = self.project().and_then(|project| {
            project::lsp_store::DocumentationContext::capture(project, &buffer, cx)
        });
        let version = buffer.read(cx).version();
        // A tab can lose and regain focus while the same request is in flight.
        if self.signature_help_state.blur_subscription.is_none() {
            self.signature_help_state.blur_subscription =
                Some(cx.on_blur(&self.focus_handle, window, |editor, _, cx| {
                    editor.hide_signature_help(cx, SignatureHelpHiddenBy::AutoClose);
                }));
        }
        let lsp_task = lsp_store.update(cx, |lsp_store, cx| {
            lsp_store.signature_help(&buffer, buffer_position, cx)
        });
        let language = self.language_at(position, cx);

        let signature_help_delay_ms = if use_delay {
            EditorSettings::get_global(cx).hover_popover_delay.0
        } else {
            0
        };

        self.signature_help_state.set_task(
            position,
            cx.spawn_in(window, async move |editor, cx| {
                if signature_help_delay_ms > 0 {
                    cx.background_executor()
                        .timer(Duration::from_millis(signature_help_delay_ms))
                        .await;
                }

                let signature_help = lsp_task.await;

                editor
                    .update_in(cx, |editor, window, cx| {
                        let selection = editor.selections.newest_anchor();
                        let snapshot = editor.buffer.read(cx).snapshot(cx);
                        let cursor = editor
                            .buffer
                            .read(cx)
                            .text_anchor_for_position(selection.head(), cx);
                        if !editor.is_focused(window)
                            || editor.pending_rename.is_some()
                            || editor.has_visible_completions_menu()
                            || selection.tail().to_offset(&snapshot) != tail.to_offset(&snapshot)
                            || buffer.read(cx).version() != version
                            || documentation
                                .as_ref()
                                .is_some_and(|request| !request.current(cx))
                            || cursor != Some((buffer.clone(), buffer_position))
                        {
                            editor.hide_signature_help(cx, SignatureHelpHiddenBy::AutoClose);
                            return;
                        }
                        let Some(mut signature_help) =
                            signature_help.unwrap_or_default().into_iter().next()
                        else {
                            editor.hide_signature_help(cx, SignatureHelpHiddenBy::AutoClose);
                            return;
                        };

                        if language
                            .as_ref()
                            .is_some_and(|language| language.name() == "Java")
                            && let Some(jdt) =
                                crate::completions::java::server(editor.project(), &buffer, cx)
                        {
                            signature_help.refine_jdt_call(jdt, buffer.read(cx), buffer_position);
                        }
                        let settings = ThemeSettings::get_global(cx);
                        let style = TextStyle {
                            color: cx.theme().colors().text,
                            font_family: settings.buffer_font.family.clone(),
                            font_fallbacks: settings.buffer_font.fallbacks.clone(),
                            font_features: settings.buffer_font.features.clone(),
                            font_size: settings.buffer_font_size(cx).into(),
                            font_weight: settings.buffer_font.weight,
                            line_height: relative(settings.buffer_line_height.value()),
                            ..TextStyle::default()
                        };
                        let scroll_handle = ScrollHandle::new();
                        let signatures = signature_help
                            .signatures
                            .into_iter()
                            .map(|signature| {
                                SignatureHelp::from_project(signature, language.as_ref(), cx)
                            })
                            .collect::<Vec<_>>();

                        if signatures.is_empty() {
                            editor.hide_signature_help(cx, SignatureHelpHiddenBy::AutoClose);
                            return;
                        }

                        let chosen = editor
                            .signature_help_state
                            .popover
                            .as_ref()
                            .and_then(|popover| popover.chosen_signature(&signatures));
                        let current_signature = chosen.unwrap_or(signature_help.active_signature);

                        let signature_help_popover = SignatureHelpPopover {
                            style,
                            signatures,
                            current_signature,
                            automatic_signature: chosen.is_none().then_some(current_signature),
                            rendered_signature: None,
                            scroll_handle,
                        };
                        editor
                            .signature_help_state
                            .set_popover(signature_help_popover);
                        cx.notify();
                    })
                    .ok();
            }),
        );
    }
}

#[derive(Default, Debug)]
pub struct SignatureHelpState {
    task: Option<(Anchor, Task<()>)>,
    blur_subscription: Option<Subscription>,
    popover: Option<SignatureHelpPopover>,
    hidden_by: Option<SignatureHelpHiddenBy>,
}

impl SignatureHelpState {
    fn set_task(&mut self, position: Anchor, task: Task<()>) {
        self.task = Some((position, task));
        self.hidden_by = None;
    }

    #[cfg(test)]
    pub fn popover(&self) -> Option<&SignatureHelpPopover> {
        self.popover.as_ref()
    }

    pub fn popover_mut(&mut self) -> Option<&mut SignatureHelpPopover> {
        self.popover.as_mut()
    }

    fn set_popover(&mut self, popover: SignatureHelpPopover) {
        self.task = None;
        self.popover = Some(popover);
        self.hidden_by = None;
    }

    fn hide(&mut self, hidden_by: SignatureHelpHiddenBy) {
        self.task = None;
        self.blur_subscription = None;
        self.popover = None;
        self.hidden_by.get_or_insert(hidden_by);
    }

    fn is_active(&self) -> bool {
        self.is_shown() || self.task.is_some()
    }

    fn hidden_by_selection(&self) -> bool {
        self.hidden_by == Some(SignatureHelpHiddenBy::Selection)
    }

    pub fn is_shown(&self) -> bool {
        self.popover.is_some()
    }

    pub fn has_multiple_signatures(&self) -> bool {
        self.popover
            .as_ref()
            .is_some_and(|popover| popover.signatures.len() > 1)
    }
}

#[cfg(test)]
impl SignatureHelpState {
    pub fn task(&self) -> Option<&Task<()>> {
        self.task.as_ref().map(|(_, task)| task)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct SignatureHelp {
    pub(crate) label: SharedString,
    documentation: Option<Entity<Markdown>>,
    highlights: Vec<(Range<usize>, HighlightStyle)>,
    active_parameter: Option<usize>,
    active_parameter_start: Option<usize>,
    parameter_documentation: Option<Entity<Markdown>>,
}

impl SignatureHelp {
    fn from_project(
        signature: SignatureHelpData,
        language: Option<&Arc<Language>>,
        cx: &App,
    ) -> Self {
        let active = signature.highlights.first().cloned();
        let highlights = if let Some(language) = language {
            let syntax = language
                .highlight_text(signature.label.as_str(), 0..signature.label.len())
                .filter_map(|(range, id)| Some((range, *cx.theme().syntax().get(id)?)));
            combine_highlights(signature.highlights, syntax)
                .map(|(range, mut style)| {
                    if let Some((parameter, highlight)) = &active
                        && parameter.contains(&range.start)
                    {
                        style.font_weight = highlight.font_weight;
                    }
                    (range, style)
                })
                .collect()
        } else {
            signature.highlights
        };
        Self {
            label: signature.label,
            documentation: signature.documentation,
            highlights,
            active_parameter: signature.active_parameter,
            active_parameter_start: active.map(|(range, _)| range.start),
            parameter_documentation: signature
                .active_parameter
                .and_then(|index| signature.parameters.get(index))
                .and_then(|parameter| parameter.documentation.clone()),
        }
    }
}

#[derive(Clone, Debug)]
pub struct SignatureHelpPopover {
    pub style: TextStyle,
    pub signatures: Vec<SignatureHelp>,
    pub current_signature: usize,
    automatic_signature: Option<usize>,
    rendered_signature: Option<usize>,
    scroll_handle: ScrollHandle,
}

impl SignatureHelpPopover {
    fn chosen_signature(&self, updated: &[SignatureHelp]) -> Option<usize> {
        if self.automatic_signature == Some(self.current_signature) {
            return None;
        }
        // LSP has no stable overload ID. An ambiguous label cannot identify the
        // user's choice after a reorder, and old documentation may be stale.
        let label = &self.signatures.get(self.current_signature)?.label;
        let unique_index = |signatures: &[SignatureHelp]| {
            let mut matching = signatures
                .iter()
                .enumerate()
                .filter(|(_, signature)| &signature.label == label);
            let (index, _) = matching.next()?;
            matching.next().is_none().then_some(index)
        };
        unique_index(&self.signatures)?;
        unique_index(updated)
    }

    pub fn render(
        &mut self,
        max_size: Size<Pixels>,
        window: &mut Window,
        cx: &mut Context<Editor>,
    ) -> AnyElement {
        let Some(signature) = self.signatures.get(self.current_signature) else {
            return div().into_any_element();
        };

        let label = StyledText::new(signature.label.clone())
            .with_default_highlights(&self.style, signature.highlights.iter().cloned());
        let mut container = div();
        if self.rendered_signature.replace(self.current_signature) != Some(self.current_signature) {
            self.scroll_handle.set_offset(Default::default());
            if let Some(start) = signature.active_parameter_start {
                // Wrapping depends on the actual popup width. Reveal the active
                // line once after layout so manual scrolling remains possible.
                let layout = label.layout().clone();
                let scroll = self.scroll_handle.clone();
                container = container.on_children_prepainted(move |_, window, cx| {
                    if let Some(position) = layout.position_for_index(start) {
                        let overflow = position.y + layout.line_height() - scroll.bounds().bottom();
                        if overflow > Pixels::ZERO {
                            let mut offset = scroll.offset();
                            offset.y -= overflow;
                            scroll.set_offset(offset);
                            window.defer(cx, |window, _| window.refresh());
                        }
                    }
                });
            }
        }
        let editor = cx.weak_entity();
        let main_content = div()
            .occlude()
            .p_2()
            .child(
                container
                    .id("signature_help_container")
                    .overflow_y_scroll()
                    .max_w(max_size.width)
                    .max_h(max_size.height)
                    .track_scroll(&self.scroll_handle)
                    .child(label)
                    .when_some(
                        signature.parameter_documentation.clone(),
                        |this, param_doc| {
                            this.child(div().h_px().bg(cx.theme().colors().border_variant).my_1())
                                .child(
                                    MarkdownElement::new(
                                        param_doc,
                                        hover_markdown_style(window, cx),
                                    )
                                    .code_block_renderer(markdown::CodeBlockRenderer::Default {
                                        copy_button_visibility: CopyButtonVisibility::Hidden,
                                        wrap_button_visibility:
                                            markdown::WrapButtonVisibility::Hidden,
                                        border: false,
                                    })
                                    .on_url_click({
                                        let editor = editor.clone();
                                        move |link, window, cx| {
                                            open_markdown_url(
                                                editor
                                                    .read_with(cx, |editor, _| editor.workspace())
                                                    .ok()
                                                    .flatten(),
                                                link,
                                                window,
                                                cx,
                                            )
                                        }
                                    }),
                                )
                        },
                    )
                    .when_some(signature.documentation.clone(), |this, description| {
                        this.child(div().h_px().bg(cx.theme().colors().border_variant).my_1())
                            .child(
                                MarkdownElement::new(description, hover_markdown_style(window, cx))
                                    .code_block_renderer(markdown::CodeBlockRenderer::Default {
                                        copy_button_visibility: CopyButtonVisibility::Hidden,
                                        wrap_button_visibility:
                                            markdown::WrapButtonVisibility::Hidden,
                                        border: false,
                                    })
                                    .on_url_click(move |link, window, cx| {
                                        open_markdown_url(
                                            editor
                                                .read_with(cx, |editor, _| editor.workspace())
                                                .ok()
                                                .flatten(),
                                            link,
                                            window,
                                            cx,
                                        )
                                    }),
                            )
                    }),
            )
            .vertical_scrollbar_for(&self.scroll_handle, window, cx);

        let controls = if self.signatures.len() > 1 {
            let prev_button = IconButton::new("signature_help_prev", IconName::ChevronUp)
                .shape(IconButtonShape::Square)
                .style(ButtonStyle::Subtle)
                .icon_size(IconSize::Small)
                .tooltip(move |_window, cx| {
                    ui::Tooltip::for_action(
                        ui::t("Previous Signature"),
                        &crate::SignatureHelpPrevious,
                        cx,
                    )
                })
                .on_click(cx.listener(|editor, _, window, cx| {
                    editor.signature_help_prev(&crate::SignatureHelpPrevious, window, cx);
                }));

            let next_button = IconButton::new("signature_help_next", IconName::ChevronDown)
                .shape(IconButtonShape::Square)
                .style(ButtonStyle::Subtle)
                .icon_size(IconSize::Small)
                .tooltip(move |_window, cx| {
                    ui::Tooltip::for_action(ui::t("Next Signature"), &crate::SignatureHelpNext, cx)
                })
                .on_click(cx.listener(|editor, _, window, cx| {
                    editor.signature_help_next(&crate::SignatureHelpNext, window, cx);
                }));

            let page = Label::new(format!(
                "{}/{}",
                self.current_signature + 1,
                self.signatures.len()
            ))
            .size(LabelSize::Small);

            Some(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_0p5()
                    .px_0p5()
                    .py_0p5()
                    .children([
                        prev_button.into_any_element(),
                        div().child(page).into_any_element(),
                        next_button.into_any_element(),
                    ])
                    .into_any_element(),
            )
        } else {
            None
        };
        div()
            .elevation_2(cx)
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_move(|_, _, cx| cx.stop_propagation())
            .flex()
            .flex_row()
            .when_some(controls, |this, controls| {
                this.children(vec![
                    div().flex().items_end().child(controls),
                    div().w_px().bg(cx.theme().colors().border_variant),
                ])
            })
            .child(main_content)
            .into_any_element()
    }
}
