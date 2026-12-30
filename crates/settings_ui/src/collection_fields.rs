use super::*;
use gpui::{DismissEvent, EventEmitter};
use settings::{ConfiguredLanguageServer, ExtendingVec, FontFamilyName, SplicingVec};

pub(super) fn register(renderer: &mut SettingFieldRenderer) {
    renderer
        .add_basic_renderer::<Vec<usize>>(render_list)
        .add_basic_renderer::<ExtendingVec<String>>(render_list)
        .add_basic_renderer::<SplicingVec>(render_list)
        .add_basic_renderer::<Vec<FontFamilyName>>(render_list)
        .add_basic_renderer::<Vec<String>>(render_list)
        .add_basic_renderer::<Vec<ConfiguredLanguageServer>>(render_list)
        .add_basic_renderer::<collections::HashSet<String>>(render_list);
}

type RowResult<T> = Result<T, (usize, &'static str)>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Columns,
    AdditionalPatterns,
    Patterns,
    Exclusions,
    Reports,
    Scopes,
    Arguments,
    Text,
    Servers,
    Plugins,
}

trait Collection: Clone + PartialEq + Send + 'static {
    const KIND: Kind = Kind::Text;
    fn entries(&self) -> Vec<String>;
    fn from_entries(entries: Vec<String>) -> RowResult<Self>;
}

impl Collection for Vec<usize> {
    const KIND: Kind = Kind::Columns;

    fn entries(&self) -> Vec<String> {
        self.iter().map(usize::to_string).collect()
    }

    fn from_entries(entries: Vec<String>) -> RowResult<Self> {
        entries
            .into_iter()
            .enumerate()
            .map(|(index, text)| {
                text.trim()
                    .parse::<NonZero<usize>>()
                    .map(NonZero::get)
                    .map_err(|_| (index, ui::t("Enter a positive whole number.")))
            })
            .collect()
    }
}

impl Collection for Vec<String> {
    fn entries(&self) -> Vec<String> {
        self.clone()
    }

    fn from_entries(entries: Vec<String>) -> RowResult<Self> {
        Ok(entries)
    }
}

impl Collection for SplicingVec {
    const KIND: Kind = Kind::Patterns;

    fn entries(&self) -> Vec<String> {
        self.0.clone()
    }

    fn from_entries(entries: Vec<String>) -> RowResult<Self> {
        Ok(Self(entries))
    }
}

impl Collection for ExtendingVec<String> {
    const KIND: Kind = Kind::AdditionalPatterns;

    fn entries(&self) -> Vec<String> {
        self.0.clone()
    }

    fn from_entries(entries: Vec<String>) -> RowResult<Self> {
        Ok(Self(entries))
    }
}

impl Collection for Vec<FontFamilyName> {
    fn entries(&self) -> Vec<String> {
        self.iter().map(|font| font.0.to_string()).collect()
    }

    fn from_entries(entries: Vec<String>) -> RowResult<Self> {
        Ok(entries.into_iter().map(FontFamilyName::from).collect())
    }
}

impl Collection for Vec<ConfiguredLanguageServer> {
    const KIND: Kind = Kind::Servers;

    fn entries(&self) -> Vec<String> {
        self.iter()
            .map(|server| {
                if server.disabled {
                    format!("!{}", server.name)
                } else {
                    server.name.to_string()
                }
            })
            .collect()
    }

    fn from_entries(entries: Vec<String>) -> RowResult<Self> {
        entries
            .iter()
            .enumerate()
            .map(|(index, text)| {
                let server = ConfiguredLanguageServer::from(text.as_str());
                if server.name.trim().is_empty() {
                    Err((index, ui::t("Enter a server name after !.")))
                } else {
                    Ok(server)
                }
            })
            .collect()
    }
}

impl Collection for collections::HashSet<String> {
    const KIND: Kind = Kind::Plugins;

    fn entries(&self) -> Vec<String> {
        let mut names: Vec<_> = self.iter().cloned().collect();
        names.sort_unstable();
        names
    }

    fn from_entries(entries: Vec<String>) -> RowResult<Self> {
        let mut plugins = Self::default();
        for (index, name) in entries.into_iter().enumerate() {
            if !plugins.insert(name) {
                return Err((index, ui::t("Each plugin can appear only once.")));
            }
        }
        Ok(plugins)
    }
}

fn parse<T: Collection>(entries: Vec<String>, kind: Kind) -> RowResult<T> {
    // Quoting, whitespace, and even the empty string are part of a shell argument.
    for (index, value) in entries.iter().enumerate() {
        if value.contains('\0') {
            return Err((index, ui::t("Remove the null character.")));
        }
        if kind != Kind::Arguments && value.trim().is_empty() {
            return Err((index, ui::t("Enter a value or remove the empty row.")));
        }
        if kind == Kind::Reports
            && !project::java_quality::Input::valid_report_path(std::path::Path::new(value))
        {
            return Err((
                index,
                ui::t("Enter a worktree-relative XML or JSON report path."),
            ));
        }
    }
    if matches!(
        kind,
        Kind::AdditionalPatterns | Kind::Patterns | Kind::Exclusions
    ) && let Err(error) = util::paths::PathMatcher::new(&entries, PathStyle::local())
    {
        let index = entries
            .iter()
            .position(|entry| error.glob() == Some(entry.as_str()))
            .unwrap_or_default();
        return Err((index, ui::t("Enter a valid file pattern.")));
    }
    T::from_entries(entries)
}

impl Kind {
    fn for_field<T: Collection>(path: Option<&str>) -> Self {
        match path {
            Some("terminal.shell.args") => Self::Arguments,
            Some("code_quality.exclude") => Self::Exclusions,
            Some("code_quality.java_reports") => Self::Reports,
            Some("languages.$(language).edit_predictions_disabled_in") => Self::Scopes,
            _ => T::KIND,
        }
    }

    fn bound_value<'a, T: Collection>(
        self,
        changes: &'a SettingsChanges,
        field: SettingField<T>,
        file: &SettingsUiFile,
        cx: &'a App,
    ) -> (settings::SettingsFile, Option<&'a T>) {
        match self {
            // Private patterns extend the lower scope. Shell arguments can carry
            // sensitive values that must never seed another scope's editor.
            Self::AdditionalPatterns | Self::Arguments => (
                file.to_settings(),
                changes.content(file, cx).and_then(field.pick),
            ),
            _ => changes.value(file, field.pick, cx),
        }
    }

    fn for_editing<T: Collection>(
        self,
        changes: &SettingsChanges,
        field: SettingField<T>,
        file: &SettingsUiFile,
        cx: &App,
    ) -> Option<Vec<String>> {
        self.bound_value(changes, field, file, cx)
            .1
            .map(Collection::entries)
    }

    fn add(self) -> &'static str {
        if self == Self::Columns {
            ui::t("Add column")
        } else {
            ui::t("Add")
        }
    }

    fn hint(self) -> Option<&'static str> {
        match self {
            Self::AdditionalPatterns => Some(ui::t("These patterns extend the inherited list.")),
            Self::Patterns | Self::Scopes => Some(ui::t("Use ... to include inherited entries.")),
            Self::Servers => Some(ui::t(
                "Use ! to disable a server and ... to include the rest.",
            )),
            _ => None,
        }
    }

    fn summary(self, entries: &[String]) -> String {
        if self == Self::Reports {
            return if entries.is_empty() {
                ui::t("Disabled").to_owned()
            } else {
                format!("{} · {}", ui::t("Reports"), entries.len())
            };
        }
        let Some(first) = entries.first() else {
            return self.add().to_owned();
        };
        if self == Self::Arguments {
            return format!("{} · {}", ui::t("Arguments"), entries.len());
        }
        if self == Self::Columns && entries.len() <= 3 {
            return entries.join(", ");
        }
        let first = if first.is_empty() {
            ui::t("Edit").to_owned()
        } else {
            util::truncate_and_trailoff(first, 14)
        };
        if entries.len() == 1 {
            first
        } else {
            format!("{first} +{}", entries.len() - 1)
        }
    }
}

#[derive(PartialEq)]
struct ListValues<T> {
    visible: (settings::SettingsFile, Option<T>),
    stored: (settings::SettingsFile, Option<T>),
}

impl<T: Collection> ListValues<T> {
    fn read(
        changes: &SettingsChanges,
        field: SettingField<T>,
        file: &SettingsUiFile,
        cx: &App,
    ) -> Self {
        let read = |changes: &SettingsChanges| {
            let (origin, value) =
                Kind::for_field::<T>(field.json_path).bound_value(changes, field, file, cx);
            (origin, value.cloned())
        };
        // A draft masks incoming store updates, including changes to this exact field.
        Self {
            visible: read(changes),
            stored: read(&SettingsChanges::default()),
        }
    }
}

fn open_list<T: Collection>(
    title: &'static str,
    field: SettingField<T>,
    file: SettingsUiFile,
    language: Option<SharedString>,
    window: &mut Window,
    cx: &mut App,
) -> Option<Entity<CollectionEditor>> {
    let owner = window.root::<SettingsWindow>().flatten()?;
    let is_current = |owner: &SettingsWindow| {
        !file.is_server()
            && !owner.changes.saving
            && owner.current_file == file
            && owner.current_language() == language
    };
    let settings = owner.read(cx);
    if !is_current(settings) {
        return None;
    }
    let opened = with_language(language.clone(), || {
        ListValues::read(&settings.changes, field, &file, cx)
    });
    let entries = opened
        .visible
        .1
        .as_ref()
        .map(Collection::entries)
        .unwrap_or_default();
    let kind = Kind::for_field::<T>(field.json_path);
    let owner = owner.downgrade();
    let write = move |rows, window: &mut Window, cx: &mut App| {
        let stale = (0, ui::t("Settings changed. Reopen this list."));
        let settings = window
            .root::<SettingsWindow>()
            .flatten()
            .filter(|settings| settings.downgrade() == owner)
            .ok_or(stale)?;
        settings.update(cx, |settings, cx| {
            if settings.current_file != file || settings.current_language() != language || settings.changes.saving {
                return Err(stale);
            }
            with_language(language.clone(), || {
                if ListValues::read(&settings.changes, field, &file, cx) != opened {
                    return Err(stale);
                }
                let value = parse::<T>(rows, kind)?;
                // Validate and stage in the same owner update. Deferring the write would
                // allow a second settings reload to replace the list after validation.
                telemetry::event!("Settings Change", setting = field.json_path, type = file.setting_type());
                settings.stage_field(file.clone(), field.json_path, |content, app| (field.write)(content, Some(value), app), cx);
                Ok(())
            })
        })
    };
    Some(cx.new(|cx| CollectionEditor::new(title, kind, &entries, write, window, cx)))
}

fn render_list<T: Collection>(
    changes: &SettingsChanges,
    field: SettingField<T>,
    file: SettingsUiFile,
    _: Option<&SettingsFieldMetadata>,
    title: &'static str,
    description: &'static str,
    _: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let kind = Kind::for_field::<T>(field.json_path);
    let values = kind.for_editing(changes, field, &file, cx);
    let summary = if kind == Kind::Reports && values.is_none() {
        ui::t("Automatic").to_owned()
    } else {
        kind.summary(values.as_deref().unwrap_or_default())
    };
    let entries = values.unwrap_or_default();
    let path = field.json_path.unwrap_or(title);
    let disabled = changes.saving || file.is_server();
    let language = capture_language();
    let handle = ui::PopoverMenuHandle::default();
    let trigger = Button::new("edit-list", summary.clone())
        .aria_label(title)
        .aria_value(summary)
        .aria_description(description)
        .disabled(disabled)
        .tab_index(0_isize)
        .style(ButtonStyle::Outlined)
        .size(ButtonSize::Medium)
        .truncate(true)
        .end_icon(
            Icon::new(if entries.is_empty() && kind != Kind::Reports {
                IconName::Plus
            } else {
                IconName::Pencil
            })
            .size(IconSize::Small)
            .color(Color::Muted),
        );
    div()
        .debug_selector(move || format!("settings-list-{path}"))
        .max_w(rems(9.5))
        .flex_none()
        .child(
            PopoverMenu::new(path)
                .trigger(wire_picker_trigger_a11y(trigger, handle.clone()))
                .menu(move |window, cx| {
                    open_list(title, field, file.clone(), language.clone(), window, cx)
                })
                .anchor(gpui::Anchor::TopRight)
                .offset(point(px(0.), px(2.)))
                .with_handle(handle),
        )
        .into_any_element()
}

struct CollectionEditor {
    title: &'static str,
    kind: Kind,
    initial: Vec<String>,
    rows: Vec<Entity<Editor>>,
    scope: FocusHandle,
    add: FocusHandle,
    done: FocusHandle,
    scroll: ScrollHandle,
    issue: Option<(usize, &'static str)>,
    write: Box<dyn Fn(Vec<String>, &mut Window, &mut App) -> RowResult<()>>,
}

impl EventEmitter<DismissEvent> for CollectionEditor {}

impl Focusable for CollectionEditor {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.rows
            .first()
            .map(|input| input.focus_handle(cx))
            .unwrap_or_else(|| self.add.clone())
    }
}

impl CollectionEditor {
    fn new(
        title: &'static str,
        kind: Kind,
        entries: &[String],
        write: impl 'static + Fn(Vec<String>, &mut Window, &mut App) -> RowResult<()>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut this = Self {
            title,
            kind,
            initial: entries.to_vec(),
            rows: Vec::new(),
            scope: cx.focus_handle(),
            add: cx.focus_handle().tab_index(0).tab_stop(true),
            done: cx.focus_handle().tab_index(0).tab_stop(true),
            scroll: ScrollHandle::new(),
            issue: None,
            write: Box::new(write),
        };
        for entry in entries {
            this.push(entry, window, cx);
        }
        if entries.is_empty() {
            this.push("", window, cx);
        }
        this
    }

    fn push(&mut self, value: &str, window: &mut Window, cx: &mut Context<Self>) {
        let editor = cx.new(|cx| {
            let mut input = Editor::single_line(window, cx);
            input.set_placeholder_text(
                match self.kind {
                    Kind::Columns => ui::t("Column"),
                    Kind::Arguments => ui::t("Empty argument"),
                    _ => ui::t("Value"),
                },
                window,
                cx,
            );
            if !value.is_empty() {
                input.set_text(value, window, cx);
            }
            input
        });
        cx.subscribe(&editor, |this, _, event, cx| {
            if matches!(event, EditorEvent::Edited { .. }) && this.issue.take().is_some() {
                cx.notify();
            }
        })
        .detach();
        let id = editor.entity_id();
        cx.on_focus(&editor.focus_handle(cx), window, move |this, _, cx| {
            if let Some(index) = this.rows.iter().position(|row| row.entity_id() == id) {
                this.scroll.scroll_to_item(index);
                cx.notify();
            }
        })
        .detach();
        self.rows.push(editor);
    }

    fn focus_row(&self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(input) = self.rows.get(index) {
            window.focus(&input.focus_handle(cx), cx);
            self.scroll.scroll_to_item(index);
        } else {
            window.focus(&self.add, cx);
        }
        cx.notify();
    }

    fn add_row(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.push("", window, cx);
        self.focus_row(self.rows.len() - 1, window, cx);
    }

    fn remove_row(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index < self.rows.len() {
            self.rows.remove(index);
            self.issue = None;
            self.focus_row(index.min(self.rows.len().saturating_sub(1)), window, cx);
        }
    }

    fn move_row(&mut self, from: usize, to: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.kind != Kind::Plugins && from < self.rows.len() && to < self.rows.len() {
            self.rows.swap(from, to);
            self.issue = None;
            self.focus_row(to, window, cx);
        }
    }

    fn dismiss(&self, window: &mut Window, cx: &mut Context<Self>) {
        // PopoverMenu restores focus through the handle it focused when opening.
        if self.scope.contains_focused(window, cx) {
            window.focus(&self.focus_handle(cx), cx);
        }
        cx.emit(DismissEvent);
    }

    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let values: Vec<_> = self.rows.iter().map(|row| row.read(cx).text(cx)).collect();
        // Reaching zero rows requires an explicit removal. In particular,
        // java_reports: [] turns off discovery, while an absent key enables it.
        if (values.is_empty() || values != self.initial)
            && let Err(error) = (self.write)(values, window, cx)
        {
            self.issue = Some(error);
            self.focus_row(error.0, window, cx);
            return false;
        }
        self.dismiss(window, cx);
        true
    }

    fn cycle(&self, backwards: bool, window: &mut Window, cx: &mut Context<Self>) {
        if backwards {
            window.focus_prev(cx);
        } else {
            window.focus_next(cx);
        }
        if !self.scope.contains_focused(window, cx) {
            let focus = if backwards {
                self.done.clone()
            } else {
                self.focus_handle(cx)
            };
            window.focus(&focus, cx);
        }
    }

    fn render_row(
        &self,
        index: usize,
        input: &Entity<Editor>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let id = input.entity_id();
        let invalid = self.issue.is_some_and(|(row, _)| row == index);
        let (value, runs) = text_field_a11y_state(("collection-value", id), input, window, cx);
        let colors = cx.theme().colors();
        let border = if invalid {
            cx.theme().status().error_border
        } else if input.focus_handle(cx).is_focused(window) {
            colors.border_focused
        } else {
            colors.border
        };
        let control = |name: &'static str, icon, label: &'static str| {
            IconButton::new((name, id), icon)
                .shape(IconButtonShape::Square)
                .aria_label(format!("{label} · {} {}", self.title, index + 1))
                .tooltip(Tooltip::text(label))
                .tab_index(0_isize)
                .icon_color(Color::Muted)
        };
        h_flex()
            .id(("collection-row", id))
            .w_full()
            .gap_1()
            .flex_none()
            .child(
                h_flex()
                    .id(("collection-input", id))
                    .debug_selector(move || format!("collection-input-{index}"))
                    .role(Role::TextInput)
                    .aria_label(format!("{} {}", self.title, index + 1))
                    .aria_value(value)
                    .a11y_synthetic_children(runs)
                    .on_a11y_action(gpui::AccessibleAction::SetValue, {
                        let input = input.clone();
                        move |data, window, cx| {
                            if let Some(gpui::accesskit::ActionData::Value(value)) = data {
                                input.update(cx, |input, cx| {
                                    input.set_text(value.to_string(), window, cx)
                                });
                            }
                        }
                    })
                    .track_focus(&input.focus_handle(cx).tab_index(0).tab_stop(true))
                    .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| {
                        this.confirm(window, cx);
                    }))
                    .flex_1()
                    .min_w_0()
                    .px_2()
                    .py_1()
                    .h_8()
                    .rounded_md()
                    .border_1()
                    .border_color(border)
                    .bg(colors.editor_background)
                    .child(input.clone()),
            )
            .when(self.kind != Kind::Plugins, |row| {
                row.child(
                    control("move-up", IconName::ArrowUp, ui::t("Move Up"))
                        .disabled(index == 0)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.move_row(index, index.saturating_sub(1), window, cx);
                        })),
                )
                .child(
                    control("move-down", IconName::ArrowDown, ui::t("Move Down"))
                        .disabled(index + 1 == self.rows.len())
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.move_row(index, index + 1, window, cx);
                        })),
                )
            })
            .child(
                control("remove", IconName::Trash, ui::t("Remove")).on_click(cx.listener(
                    move |this, _, window, cx| {
                        this.remove_row(index, window, cx);
                    },
                )),
            )
    }
}

impl Render for CollectionEditor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let width = if self.kind == Kind::Columns {
            rems(19.)
        } else {
            rems(28.)
        };
        let rows = v_flex()
            .id("collection-rows")
            .w_full()
            .min_h_0()
            .gap_1()
            .pr_1()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .when(self.rows.is_empty(), |list| {
                list.child(
                    Label::new(if self.kind == Kind::Reports {
                        ui::t("Report discovery disabled")
                    } else {
                        ui::t("No entries")
                    })
                    .color(Color::Muted)
                    .size(LabelSize::Small),
                )
            })
            .children(
                self.rows
                    .iter()
                    .enumerate()
                    .map(|(index, input)| self.render_row(index, input, window, cx)),
            );
        v_flex()
            .id("collection-editor")
            .debug_selector(|| "settings-collection-editor".into())
            .role(Role::Dialog)
            .aria_label(self.title)
            .key_context("SettingsCollection")
            .track_focus(&self.scope)
            .tab_group()
            .w(width
                .to_pixels(window.rem_size())
                .min(window.viewport_size().width - px(24.)))
            .max_h(window.viewport_size().height * 0.72)
            .elevation_3(cx)
            .overflow_hidden()
            .gap_2()
            .p_3()
            .on_action(cx.listener(|this, _: &menu::Cancel, window, cx| this.dismiss(window, cx)))
            .on_action(
                cx.listener(|this, _: &workspace::CloseWindow, window, cx| {
                    this.dismiss(window, cx)
                }),
            )
            .on_action(cx.listener(|this, _: &ApplySettings, window, cx| {
                if this.confirm(window, cx) {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &AcceptSettings, window, cx| {
                if this.confirm(window, cx) {
                    cx.propagate();
                }
            }))
            .on_action(
                cx.listener(|this, _: &menu::SelectNext, window, cx| this.cycle(false, window, cx)),
            )
            .on_action(cx.listener(|this, _: &menu::SelectPrevious, window, cx| {
                this.cycle(true, window, cx)
            }))
            .on_mouse_down_out(cx.listener(|this, _, window, cx| {
                if this.issue.is_some() {
                    window.prevent_default();
                    cx.stop_propagation();
                } else {
                    this.dismiss(window, cx);
                }
            }))
            .child(Label::new(self.title).weight(gpui::FontWeight::SEMIBOLD))
            .when_some(self.kind.hint(), |view, hint| {
                view.child(Label::new(hint).size(LabelSize::Small).color(Color::Muted))
            })
            .child(rows.vertical_scrollbar_for(&self.scroll, window, cx))
            .when_some(self.issue, |view, (_, message)| {
                view.child(
                    div()
                        .id("collection-error")
                        .role(Role::Alert)
                        .aria_label(message)
                        .child(
                            Label::new(message)
                                .size(LabelSize::Small)
                                .color(Color::Error),
                        ),
                )
            })
            .child(
                h_flex()
                    .w_full()
                    .flex_none()
                    .gap_1()
                    .child(
                        Button::new("add-entry", self.kind.add())
                            .track_focus(&self.add)
                            .start_icon(Icon::new(IconName::Plus).size(IconSize::Small))
                            .on_click(cx.listener(|this, _, window, cx| this.add_row(window, cx))),
                    )
                    .when(
                        self.kind == Kind::Reports || self.rows.len() > 1,
                        |footer| {
                            let title = if self.kind == Kind::Reports {
                                ui::t("Disable Discovery")
                            } else {
                                ui::t("Clear")
                            };
                            footer.child(
                                Button::new("clear-entries", title)
                                    .tab_index(0_isize)
                                    .disabled(self.rows.is_empty())
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.rows.clear();
                                        this.issue = None;
                                        window.focus(&this.done, cx);
                                        cx.notify();
                                    })),
                            )
                        },
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("cancel", ui::t("Cancel"))
                            .tab_index(0_isize)
                            .on_click(cx.listener(|this, _, window, cx| this.dismiss(window, cx))),
                    )
                    .child(
                        Button::new("done", ui::t("Done"))
                            .track_focus(&self.done)
                            .style(ButtonStyle::Tinted(ui::TintColor::Accent))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.confirm(window, cx);
                            })),
                    ),
            )
    }
}

#[cfg(test)]
mod tests;
