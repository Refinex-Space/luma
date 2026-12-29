use crate::{
    BufferDiagnosticsEditor, ProjectDiagnosticsEditor, ToggleDiagnosticsRefresh, ToggleWarnings,
};
use gpui::{Context, EventEmitter, ParentElement, Render, Window};
use language::DiagnosticEntry;
use text::{Anchor, BufferId};
use ui::{Tooltip, prelude::*};
use workspace::{ToolbarItemEvent, ToolbarItemLocation, ToolbarItemView, item::ItemHandle};
use zed_actions::buffer_search;

pub struct ToolbarControls {
    editor: Option<Box<dyn DiagnosticsToolbarEditor>>,
}

pub(crate) trait DiagnosticsToolbarEditor: Send + Sync {
    /// Informs the toolbar whether warnings are included in the diagnostics.
    fn include_warnings(&self, cx: &App) -> bool;
    /// Toggles whether warning diagnostics should be displayed by the
    /// diagnostics editor.
    fn toggle_warnings(&self, window: &mut Window, cx: &mut App);
    /// Indicates whether the diagnostics editor is currently updating the
    /// diagnostics.
    fn is_updating(&self, cx: &App) -> bool;
    /// Only excerpt refresh belongs to this view. Stopping it must
    /// not cancel the language server's work for other editors.
    fn toggle_refresh(&self, window: &mut Window, cx: &mut App);
    /// Returns a list of diagnostics for the provided buffer id.
    fn get_diagnostics_for_buffer(
        &self,
        buffer_id: BufferId,
        cx: &App,
    ) -> Vec<DiagnosticEntry<Anchor>>;
}

impl Render for ToolbarControls {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let include_warnings = self
            .editor()
            .is_some_and(|editor| editor.include_warnings(cx));
        let is_updating = self.editor().is_some_and(|editor| editor.is_updating(cx));
        let (refresh_icon, refresh_title, refresh_color) = if is_updating {
            (
                IconName::Stop,
                ui::t("Stop Diagnostics Update"),
                Color::Error,
            )
        } else {
            (
                IconName::ArrowCircle,
                ui::t("Refresh Diagnostics"),
                Color::Default,
            )
        };

        let (warning_tooltip, warning_color) = if include_warnings {
            (ui::t("Exclude Warnings"), Color::Warning)
        } else {
            (ui::t("Include Warnings"), Color::Muted)
        };

        h_flex()
            .gap_1()
            .child({
                IconButton::new("toggle_search", IconName::MagnifyingGlass)
                    .aria_label(ui::t("Buffer Search"))
                    .tab_index(0isize)
                    .icon_size(IconSize::Small)
                    .tooltip(Tooltip::for_action_title(
                        ui::t("Buffer Search"),
                        &buffer_search::Deploy::find(),
                    ))
                    .on_click(|_, window, cx| {
                        window.dispatch_action(Box::new(buffer_search::Deploy::find()), cx);
                    })
            })
            .child(
                IconButton::new("refresh-diagnostics", refresh_icon)
                    .aria_label(refresh_title)
                    .tab_index(0isize)
                    .icon_size(IconSize::Small)
                    .icon_color(refresh_color)
                    .tooltip(Tooltip::for_action_title(
                        refresh_title,
                        &ToggleDiagnosticsRefresh,
                    ))
                    .on_click(cx.listener(|this, _, window, cx| {
                        if let Some(editor) = this.editor() {
                            editor.toggle_refresh(window, cx)
                        }
                    })),
            )
            .child(
                IconButton::new("toggle-warnings", IconName::Warning)
                    .aria_label(warning_tooltip)
                    .tab_index(0isize)
                    .icon_color(warning_color)
                    .icon_size(IconSize::Small)
                    .tooltip(Tooltip::for_action_title(warning_tooltip, &ToggleWarnings))
                    .on_click(cx.listener(|this, _, window, cx| {
                        if let Some(editor) = &this.editor {
                            editor.toggle_warnings(window, cx)
                        }
                    })),
            )
    }
}

impl EventEmitter<ToolbarItemEvent> for ToolbarControls {}

impl ToolbarItemView for ToolbarControls {
    fn set_active_pane_item(
        &mut self,
        active_pane_item: Option<&dyn ItemHandle>,
        _window: &mut Window,
        _: &mut Context<Self>,
    ) -> ToolbarItemLocation {
        self.editor = None;
        if let Some(pane_item) = active_pane_item.as_ref() {
            if let Some(editor) = pane_item.downcast::<ProjectDiagnosticsEditor>() {
                self.editor = Some(Box::new(editor.downgrade()));
                ToolbarItemLocation::PrimaryRight
            } else if let Some(editor) = pane_item.downcast::<BufferDiagnosticsEditor>() {
                self.editor = Some(Box::new(editor.downgrade()));
                ToolbarItemLocation::PrimaryRight
            } else {
                ToolbarItemLocation::Hidden
            }
        } else {
            ToolbarItemLocation::Hidden
        }
    }
}

impl Default for ToolbarControls {
    fn default() -> Self {
        Self::new()
    }
}

impl ToolbarControls {
    pub fn new() -> Self {
        ToolbarControls { editor: None }
    }

    fn editor(&self) -> Option<&dyn DiagnosticsToolbarEditor> {
        self.editor.as_deref()
    }
}
