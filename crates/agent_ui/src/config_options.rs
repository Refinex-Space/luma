pub(crate) mod codex;

use std::{rc::Rc, sync::Arc};

use acp_thread::AgentSessionConfigOptions;
use agent_client_protocol::v2::schema as acp;
use agent_servers::AgentServer;

use collections::HashSet;
use fs::Fs;
use fuzzy_nucleo::StringMatchCandidate;
use gpui::{
    App, BackgroundExecutor, Context, DismissEvent, Entity, Focusable as _, Subscription, Task,
    Window, prelude::*,
};
use itertools::Itertools as _;
use language_model_selector::{ModelSelectorHeader, ModelSelectorListItem, selector_trigger};
use menu::SelectParent;
use picker::popover_menu::PickerPopoverMenu;
use picker::{Picker, PickerDelegate};
use settings::{AgentConfigOptionValue, SettingsStore};
use ui::{
    ContextMenu, ContextMenuEntry, IconButton, KeyBinding, LabelLike, PopoverMenu,
    PopoverMenuHandle, Tooltip, prelude::*,
};
use unicode_segmentation::UnicodeSegmentation;
use util::ResultExt as _;
use workspace::Workspace;
use zed_actions::agent::ToggleModelSelector;

use crate::model_search;
use crate::ui::{description_tooltip, documentation_aside_side, fast_mode_button};
use crate::{
    CycleFavoriteModels, CycleModeSelector, CycleThinkingEffort, ToggleFastMode,
    ToggleProfileSelector, ToggleThinkingEffortMenu,
};

const PICKER_THRESHOLD: usize = 5;

fn option_icon(
    category: Option<&acp::SessionConfigOptionCategory>,
    server: &dyn AgentServer,
) -> IconName {
    use acp::SessionConfigOptionCategory::*;
    match category {
        Some(Model) if server.agent_id().as_ref() == agent_servers::CODEX_ID => IconName::AiOpenAi,
        Some(Model) => agent_servers::NativeProvider::from_id(&server.agent_id())
            .map(|provider| provider.logo())
            .unwrap_or(IconName::AgentModel),
        Some(ThoughtLevel) => IconName::ThinkingMode,
        Some(Mode) => IconName::AgentHand,
        Some(Speed) => IconName::FastForward,
        _ => IconName::Settings,
    }
}

fn toolbar_category(
    option: &acp::SessionConfigOption,
) -> Option<&acp::SessionConfigOptionCategory> {
    use acp::SessionConfigOptionCategory::*;

    let category = option.category.as_ref()?;
    match (&option.kind, category) {
        (acp::SessionConfigKind::Select(_), ModelConfig)
            if option.config_id.0.as_ref() == "variant" && count_config_options(option) > 0 =>
        {
            Some(category)
        }
        (acp::SessionConfigKind::Select(_), Model | ThoughtLevel | Mode | Speed)
            if count_config_options(option) > 0 =>
        {
            Some(category)
        }
        (acp::SessionConfigKind::Boolean(_), Speed) => Some(category),
        _ => None,
    }
}

fn model_setting(option: &acp::SessionConfigOption) -> bool {
    use acp::SessionConfigOptionCategory::*;
    matches!(toolbar_category(option), Some(Model | ThoughtLevel | Speed))
        || toolbar_category(option) == Some(&Mode)
            && option
                .meta
                .as_ref()
                .and_then(|meta| meta.get("luma.dev/modelSetting"))
                .is_some_and(|flag| flag == true)
        || (option.config_id.0.as_ref() == "variant" && count_config_options(option) > 0)
}

fn split_config_options(
    options: Vec<acp::SessionConfigOption>,
    read_only: bool,
) -> (Vec<acp::SessionConfigOption>, Vec<acp::SessionConfigOption>) {
    use acp::SessionConfigOptionCategory::*;

    let mut options: Vec<_> = options
        .into_iter()
        .filter(|option| match &option.kind {
            acp::SessionConfigKind::Select(_) => read_only || count_config_options(option) > 0,
            acp::SessionConfigKind::Boolean(_) => true,
            _ => false,
        })
        .collect();
    if read_only {
        options.reverse();
        return (options, Vec::new());
    }

    let mut toolbar: Vec<_> = [Mode, Speed, Model, ThoughtLevel]
        .iter()
        .filter_map(|category| {
            let index = options
                .iter()
                .position(|option| toolbar_category(option) == Some(category))?;
            Some(options.remove(index))
        })
        .collect();
    if toolbar.iter().any(|option| option.category == Some(Model)) {
        toolbar.retain(|option| option.category != Some(Mode) || !model_setting(option));
        options.retain(|option| option.config_id.0.as_ref() != "variant" || !model_setting(option));
    }
    (toolbar, options)
}

pub struct ConfigOptionsView {
    config_options: Rc<dyn AgentSessionConfigOptions>,
    selectors: Vec<Entity<ConfigOptionSelector>>,
    has_overflow: bool,
    overflow_menu: PopoverMenuHandle<ContextMenu>,
    agent_server: Rc<dyn AgentServer>,
    fs: Arc<dyn Fs>,
    _refresh_task: Task<()>,
}

impl ConfigOptionsView {
    pub fn new(
        config_options: Rc<dyn AgentSessionConfigOptions>,
        agent_server: Rc<dyn AgentServer>,
        fs: Arc<dyn Fs>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (selectors, has_overflow) =
            Self::build_selectors(&config_options, &agent_server, &fs, window, cx);

        let rx = config_options.watch(cx);
        let refresh_task = cx.spawn_in(window, async move |this, cx| {
            if let Some(mut rx) = rx {
                while let Ok(()) = rx.recv().await {
                    this.update_in(cx, |this, window, cx| {
                        this.rebuild_selectors(window, cx);
                    })
                    .log_err();
                }
            }
        });

        Self {
            config_options,
            selectors,
            has_overflow,
            overflow_menu: PopoverMenuHandle::default(),
            agent_server,
            fs,
            _refresh_task: refresh_task,
        }
    }

    pub fn is_read_only(&self) -> bool {
        self.config_options.is_read_only()
    }

    pub(crate) fn response_controls<'a>(
        &'a self,
        cx: &'a App,
    ) -> impl Iterator<Item = AnyElement> + 'a {
        // The selectors already track catalog changes. Rebuilding all model
        // choices just to decide on a second row is costly during streaming.
        let grouped = self
            .selectors
            .iter()
            .any(|selector| selector.read(cx).model_panel);
        self.selectors
            .iter()
            .filter(move |selector| !grouped && selector.read(cx).is_response_control)
            .map(|selector| selector.clone().into_any_element())
    }

    pub(crate) fn selected_label(
        &self,
        category: acp::SessionConfigOptionCategory,
    ) -> Option<String> {
        self.config_options
            .config_options()
            .iter()
            .find_map(|option| {
                if toolbar_category(option) != Some(&category) {
                    return None;
                }
                if let acp::SessionConfigKind::Boolean(speed) = &option.kind
                    && category == acp::SessionConfigOptionCategory::Speed
                    && self.agent_server.agent_id() == agent_servers::NativeProvider::Claude.id()
                {
                    return Some(
                        if speed.current_value {
                            ui::t("Fast mode")
                        } else {
                            ui::t("Standard")
                        }
                        .to_owned(),
                    );
                }
                let acp::SessionConfigKind::Select(select) = &option.kind else {
                    return None;
                };
                find_option_name(&select.options, &select.current_value)
            })
    }

    pub fn selected_id(&self, category: acp::SessionConfigOptionCategory) -> Option<String> {
        self.config_options
            .config_options()
            .iter()
            .find_map(|option| {
                if toolbar_category(option) != Some(&category) {
                    return None;
                }
                let acp::SessionConfigKind::Select(select) = &option.kind else {
                    return None;
                };
                Some(select.current_value.0.to_string())
            })
    }

    pub(crate) fn can_select(&self, category: acp::SessionConfigOptionCategory) -> bool {
        !self.is_read_only()
            && self.config_options.config_options().iter().any(|option| {
                toolbar_category(option) == Some(&category)
                    && matches!(&option.kind, acp::SessionConfigKind::Select(_))
            })
    }

    pub fn toggle_category_picker(
        &mut self,
        category: acp::SessionConfigOptionCategory,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(option) = self
            .config_options
            .config_options()
            .into_iter()
            .find(|option| {
                toolbar_category(option) == Some(&category)
                    && matches!(&option.kind, acp::SessionConfigKind::Select(_))
            })
        else {
            return false;
        };

        let grouped = model_setting(&option) && category != acp::SessionConfigOptionCategory::Model;
        let config_id = option.config_id;
        if grouped
            && let Some(model) = self
                .selectors
                .iter()
                .find(|selector| selector.read(cx).model_panel)
        {
            return model.update(cx, |model, cx| {
                let Some(picker) = model.picker.as_ref() else {
                    return false;
                };
                let open = model
                    .picker_handle
                    .as_ref()
                    .is_some_and(|handle| handle.is_deployed());
                if open && picker.read(cx).delegate.config_id == config_id {
                    return model.toggle_picker(window, cx);
                }
                ConfigOptionPickerDelegate::choose_setting(picker, config_id, window, cx);
                open || model.toggle_picker(window, cx)
            });
        }
        let Some(selector) = self.selector_for_config_id(&config_id, cx) else {
            return false;
        };

        selector.update(cx, |selector, cx| selector.toggle_picker(window, cx))
    }

    pub fn toggle_fast_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(option) = self
            .config_options
            .config_options()
            .into_iter()
            .find(|option| {
                option.category == Some(acp::SessionConfigOptionCategory::Speed)
                    && matches!(option.kind, acp::SessionConfigKind::Boolean(_))
            })
        else {
            // A catalog may have several paid options. Let the user pick the exact tier.
            self.toggle_category_picker(acp::SessionConfigOptionCategory::Speed, window, cx);
            return;
        };

        toggle_boolean_config_option(
            self.config_options.clone(),
            self.agent_server.clone(),
            option.config_id,
            self.fs.clone(),
            window,
            cx,
        );
    }

    pub fn cycle_category_option(
        &mut self,
        category: acp::SessionConfigOptionCategory,
        favorites_only: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.config_options.is_read_only() {
            return false;
        }
        let Some(config_id) = self
            .config_options
            .config_options()
            .into_iter()
            .filter(|option| {
                option.category.as_ref() == Some(&category)
                    && match &option.kind {
                        acp::SessionConfigKind::Select(_) => count_config_options(option) > 0,
                        acp::SessionConfigKind::Boolean(_) => !favorites_only,
                        _ => false,
                    }
            })
            .min_by_key(|option| toolbar_category(option).is_none())
            .map(|option| option.config_id)
        else {
            return false;
        };

        let Some(next_value) = self.next_value_for_config(&config_id, favorites_only, cx) else {
            return false;
        };
        set_config_option_and_default(
            self.config_options.clone(),
            self.agent_server.clone(),
            config_id,
            next_value,
            self.fs.clone(),
            window,
            cx,
        )
        .detach_and_log_err(cx);

        true
    }

    fn selector_for_config_id(
        &self,
        config_id: &acp::SessionConfigId,
        cx: &App,
    ) -> Option<Entity<ConfigOptionSelector>> {
        self.selectors
            .iter()
            .find(|selector| selector.read(cx).config_id() == config_id)
            .cloned()
    }

    fn next_value_for_config(
        &self,
        config_id: &acp::SessionConfigId,
        favorites_only: bool,
        cx: &mut Context<Self>,
    ) -> Option<acp::SessionConfigOptionValue> {
        let option = self
            .config_options
            .config_options()
            .into_iter()
            .find(|option| &option.config_id == config_id)?;

        match &option.kind {
            acp::SessionConfigKind::Select(_) => {
                let mut options = extract_options(&self.config_options, config_id);
                if options.is_empty() {
                    return None;
                }

                if favorites_only {
                    let favorites = self
                        .agent_server
                        .favorite_config_option_value_ids(config_id, cx);
                    options.retain(|option| favorites.contains(&option.value));
                    if options.is_empty() {
                        return None;
                    }
                }

                let current_value = get_current_select_value(&self.config_options, config_id);
                let current_index = current_value
                    .as_ref()
                    .and_then(|current| options.iter().position(|option| &option.value == current))
                    .unwrap_or(usize::MAX);

                let next_index = if current_index == usize::MAX {
                    0
                } else {
                    (current_index + 1) % options.len()
                };

                Some(acp::SessionConfigOptionValue::id(
                    options[next_index].value.clone(),
                ))
            }
            acp::SessionConfigKind::Boolean(boolean) => {
                if favorites_only {
                    None
                } else {
                    Some(acp::SessionConfigOptionValue::boolean(
                        !boolean.current_value,
                    ))
                }
            }
            _ => None,
        }
    }

    fn rebuild_selectors(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Config option updates can mutate option values for existing IDs (for example,
        // reasoning levels after a model switch). Rebuild to refresh cached picker entries.
        self.overflow_menu.hide(cx);
        for selector in &self.selectors {
            if let Some(handle) = &selector.read(cx).picker_handle {
                handle.clone().hide(cx);
            }
        }
        (self.selectors, self.has_overflow) = Self::build_selectors(
            &self.config_options,
            &self.agent_server,
            &self.fs,
            window,
            cx,
        );
        cx.notify();
    }

    fn build_selectors(
        config_options: &Rc<dyn AgentSessionConfigOptions>,
        agent_server: &Rc<dyn AgentServer>,
        fs: &Arc<dyn Fs>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Vec<Entity<ConfigOptionSelector>>, bool) {
        let (mut toolbar, overflow) = split_config_options(
            config_options.config_options(),
            config_options.is_read_only(),
        );
        if config_options.is_read_only()
            && agent_server.agent_id() == agent_servers::NativeProvider::OpenCode.id()
            && toolbar
                .iter()
                .any(|option| option.category == Some(acp::SessionConfigOptionCategory::Model))
        {
            // Keep the model summary in place while the running turn locks the settings.
            toolbar
                .retain(|option| option.category == Some(acp::SessionConfigOptionCategory::Model));
        }
        let selectors = toolbar
            .into_iter()
            .map(|option| {
                let config_options = config_options.clone();
                let agent_server = agent_server.clone();
                let fs = fs.clone();
                cx.new(|cx| {
                    ConfigOptionSelector::new(config_options, option, agent_server, fs, window, cx)
                })
            })
            .collect();
        (selectors, !overflow.is_empty())
    }

    fn build_overflow_menu(
        &self,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Entity<ContextMenu>> {
        let (_, overflow) =
            split_config_options(self.config_options.config_options(), self.is_read_only());
        if overflow.is_empty() {
            return None;
        }

        let format = self.config_options.description_format();
        Some(ContextMenu::build(window, cx, |mut menu, _, cx| {
            menu = menu.header(ui::t("Agent Options"));
            for option in overflow {
                let config_options = self.config_options.clone();
                let agent_server = self.agent_server.clone();
                let fs = self.fs.clone();
                let config_id = option.config_id.clone();
                let icon = option_icon(option.category.as_ref(), agent_server.as_ref());

                match &option.kind {
                    acp::SessionConfigKind::Boolean(boolean) => {
                        let entry = ContextMenuEntry::new(option.name)
                            .icon(icon)
                            .icon_size(IconSize::Medium)
                            .toggleable(IconPosition::End, boolean.current_value)
                            .handler(move |window, cx| {
                                toggle_boolean_config_option(
                                    config_options.clone(),
                                    agent_server.clone(),
                                    config_id.clone(),
                                    fs.clone(),
                                    window,
                                    cx,
                                );
                            })
                            .when_some(option.description, |entry, description| {
                                entry.documentation_aside(documentation_aside_side(cx), move |_| {
                                    crate::ui::description(&description, format)
                                })
                            });
                        menu = menu.item(entry);
                    }
                    acp::SessionConfigKind::Select(select) => {
                        let label = find_option_name(&select.options, &select.current_value)
                            .map_or_else(
                                || option.name.clone(),
                                |value| format!("{}: {}", option.name, truncate_value_name(&value)),
                            );
                        menu = menu.submenu_with_icon(label, icon, move |menu, window, cx| {
                            let Some(option) =
                                config_options.config_options().into_iter().find(|option| {
                                    option.config_id == config_id
                                        && count_config_options(option) > 0
                                })
                            else {
                                return menu;
                            };
                            let picker = build_config_option_picker(
                                config_options.clone(),
                                &option,
                                agent_server.clone(),
                                fs.clone(),
                                true,
                                window,
                                cx,
                            );
                            cx.subscribe_in(
                                &picker,
                                window,
                                |menu, _, _: &DismissEvent, window, cx| {
                                    menu.select_submenu_parent(&SelectParent, window, cx);
                                },
                            )
                            .detach();
                            let focus_handle = picker.focus_handle(cx);
                            menu.embedded_view(picker).focus_content(focus_handle)
                        });
                    }
                    _ => {}
                }
            }
            menu
        }))
    }

    fn render_overflow_menu(&self, cx: &Context<Self>) -> PopoverMenu<ContextMenu> {
        let view = cx.weak_entity();
        PopoverMenu::new("agent-options-menu")
            .trigger_with_tooltip(
                IconButton::new("agent-options", IconName::Filter)
                    .size(ButtonSize::Medium)
                    .icon_size(IconSize::Medium)
                    .icon_color(Color::Muted)
                    .selected_style(ButtonStyle::Tinted(ui::TintColor::Accent))
                    .tab_index(0isize)
                    .aria_label(ui::t("Agent Options")),
                Tooltip::text(ui::t("Agent Options")),
            )
            .anchor(gpui::Anchor::BottomRight)
            .offset(gpui::point(px(0.), px(-2.)))
            .with_handle(self.overflow_menu.clone())
            .menu(move |window, cx| {
                view.upgrade()?
                    .update(cx, |view, cx| view.build_overflow_menu(window, cx))
            })
    }
}

impl Render for ConfigOptionsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .min_w_0()
            .flex_wrap()
            .gap_1()
            .when(self.has_overflow, |this| {
                this.child(self.render_overflow_menu(cx))
            })
            .children(
                self.selectors
                    .iter()
                    .filter(|selector| !selector.read(cx).is_response_control)
                    .cloned(),
            )
    }
}

struct ConfigOptionSelector {
    config_options: Rc<dyn AgentSessionConfigOptions>,
    config_id: acp::SessionConfigId,
    is_response_control: bool,
    model_panel: bool,
    agent_server: Rc<dyn AgentServer>,
    fs: Arc<dyn Fs>,
    picker_handle: Option<PopoverMenuHandle<Picker<ConfigOptionPickerDelegate>>>,
    picker: Option<Entity<Picker<ConfigOptionPickerDelegate>>>,
}

impl ConfigOptionSelector {
    fn new(
        config_options: Rc<dyn AgentSessionConfigOptions>,
        option: acp::SessionConfigOption,
        agent_server: Rc<dyn AgentServer>,
        fs: Arc<dyn Fs>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let read_only = config_options.is_read_only();
        let model_panel = !read_only
            && toolbar_category(&option) == Some(&acp::SessionConfigOptionCategory::Model);
        let is_response_control = !read_only
            && match toolbar_category(&option) {
                Some(acp::SessionConfigOptionCategory::Speed) => {
                    matches!(option.kind, acp::SessionConfigKind::Boolean(_))
                        || config_options.config_options().iter().any(|other| {
                            toolbar_category(other)
                                == Some(&acp::SessionConfigOptionCategory::Model)
                        })
                        || agent_servers::NativeProvider::from_id(&agent_server.agent_id())
                            .is_some()
                }
                Some(acp::SessionConfigOptionCategory::ThoughtLevel) => true,
                _ => false,
            };
        let (picker_handle, picker) =
            if !read_only && matches!(&option.kind, acp::SessionConfigKind::Select(_)) {
                let picker = build_config_option_picker(
                    config_options.clone(),
                    &option,
                    agent_server.clone(),
                    fs.clone(),
                    false,
                    window,
                    cx,
                );
                (Some(PopoverMenuHandle::default()), Some(picker))
            } else {
                (None, None)
            };

        Self {
            config_options,
            config_id: option.config_id,
            is_response_control,
            model_panel,
            agent_server,
            fs,
            picker_handle,
            picker,
        }
    }

    fn current_option(&self) -> Option<acp::SessionConfigOption> {
        self.config_options
            .config_options()
            .into_iter()
            .find(|opt| opt.config_id == self.config_id)
    }

    fn config_id(&self) -> &acp::SessionConfigId {
        &self.config_id
    }

    fn toggle_picker(&self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.config_options.is_read_only()
            || !self
                .current_option()
                .is_some_and(|option| count_config_options(&option) > 0)
        {
            return false;
        }

        if let Some(picker_handle) = &self.picker_handle {
            picker_handle.toggle(window, cx);
            true
        } else {
            false
        }
    }
}

impl Render for ConfigOptionSelector {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(option) = self.current_option() else {
            return div().into_any_element();
        };

        let format = self.config_options.description_format();
        let icon = option_icon(option.category.as_ref(), self.agent_server.as_ref());
        let zoomed_open_code = option.category == Some(acp::SessionConfigOptionCategory::Model)
            && self.agent_server.agent_id() == agent_servers::NativeProvider::OpenCode.id()
            && window.rem_size() > px(17.);
        let width = if zoomed_open_code {
            px(94.)
        } else if option.category == Some(acp::SessionConfigOptionCategory::Model) {
            if window.rem_size() > px(17.) {
                px(115.)
            } else {
                px(142.)
            }
        } else {
            px(128.)
        };
        if self.config_options.is_read_only() {
            let value = match &option.kind {
                acp::SessionConfigKind::Select(select) => {
                    find_option_name(&select.options, &select.current_value)
                        .unwrap_or_else(|| ui::t("Unknown").to_string())
                }
                acp::SessionConfigKind::Boolean(boolean) => {
                    format!(
                        "{}: {}",
                        option.name,
                        if boolean.current_value {
                            ui::t("On")
                        } else {
                            ui::t("Off")
                        }
                    )
                }
                _ => return div().into_any_element(),
            };
            return h_flex()
                .id(ElementId::Name(
                    format!("config-option-{}", option.config_id.0).into(),
                ))
                .role(gpui::Role::Label)
                .aria_label(format!("{} · {value}", option.name))
                .when_some(option.description.as_ref(), |row, description| {
                    row.aria_description(description.clone())
                })
                .gap_1()
                .min_w_0()
                .max_w(width)
                .h(px(28.))
                .px_1()
                .when(!zoomed_open_code, |row| {
                    row.child(Icon::new(icon).size(IconSize::Medium).color(Color::Muted))
                })
                .child(
                    Label::new(value.clone())
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .map(|label| {
                            if zoomed_open_code {
                                label.truncate_middle()
                            } else {
                                label.truncate()
                            }
                        }),
                )
                .tooltip(Tooltip::element(move |_, _| {
                    v_flex()
                        .gap_1()
                        .max_w(rems(24.))
                        .child(Label::new(option.name.clone()))
                        .child(Label::new(value.clone()).size(LabelSize::Small))
                        .when_some(option.description.as_ref(), |this, description| {
                            this.child(crate::ui::description(description, format))
                        })
                        .into_any()
                }))
                .into_any_element();
        }

        match &option.kind {
            acp::SessionConfigKind::Select(select) => {
                let (Some(picker), Some(picker_handle)) =
                    (self.picker.clone(), self.picker_handle.clone())
                else {
                    return div().into_any_element();
                };

                let id = ElementId::Name(format!("config-option-{}", option.config_id.0).into());
                let value_name = find_option_name(&select.options, &select.current_value);
                let value_name = value_name.as_deref().unwrap_or(&option.name);
                let aria_label = format!("{}: {value_name}", option.name);
                let label = truncate_value_name(value_name);
                let menu_open = picker_handle.is_deployed();

                let option_category = option.category.clone();
                let option_name = aria_label.clone();
                let option_description = option.description;

                let tooltip = Tooltip::element(move |_window, cx| {
                    let mut content = v_flex()
                        .gap_1()
                        .max_w(rems(24.))
                        .child(Label::new(option_name.clone()).line_clamp(3));
                    if let Some(desc) = option_description.as_ref() {
                        content = content.child(
                            LabelLike::new()
                                .size(LabelSize::Small)
                                .color(Color::Muted)
                                .child(crate::ui::description(desc, format)),
                        );
                    }

                    let action_tooltip_container = |label: &str, keybinding: KeyBinding| {
                        h_flex()
                            .pt_1()
                            .gap_2()
                            .justify_between()
                            .border_t_1()
                            .border_color(cx.theme().colors().border_variant)
                            .child(Label::new(label))
                            .child(keybinding)
                    };

                    if let Some(category) = &option_category {
                        match category {
                            acp::SessionConfigOptionCategory::Speed => {
                                content = content.child(action_tooltip_container(
                                    ui::t("Response speed"),
                                    KeyBinding::for_action(&ToggleFastMode, cx),
                                ));
                            }
                            acp::SessionConfigOptionCategory::Mode => {
                                content = content
                                    .child(action_tooltip_container(
                                        ui::t("Change Mode"),
                                        KeyBinding::for_action(&ToggleProfileSelector, cx),
                                    ))
                                    .child(action_tooltip_container(
                                        ui::t("Cycle Through Modes"),
                                        KeyBinding::for_action(&CycleModeSelector, cx),
                                    ));
                            }
                            acp::SessionConfigOptionCategory::Model => {
                                content = content
                                    .child(action_tooltip_container(
                                        ui::t("Change Model"),
                                        KeyBinding::for_action(&ToggleModelSelector, cx),
                                    ))
                                    .child(action_tooltip_container(
                                        ui::t("Cycle Favorite Models"),
                                        KeyBinding::for_action(&CycleFavoriteModels, cx),
                                    ));
                            }
                            acp::SessionConfigOptionCategory::ThoughtLevel => {
                                content = content
                                    .child(action_tooltip_container(
                                        ui::t("Change Thinking Effort"),
                                        KeyBinding::for_action(&ToggleThinkingEffortMenu, cx),
                                    ))
                                    .child(action_tooltip_container(
                                        ui::t("Cycle Thinking Effort"),
                                        KeyBinding::for_action(&CycleThinkingEffort, cx),
                                    ));
                            }
                            _ => {}
                        }
                    }
                    content.into_any()
                });

                let trigger = if self.model_panel && window.rem_size() > px(17.) {
                    // At increased type sizes the repeated logo would squeeze
                    // away the suffix distinguishing models in the same family.
                    let value_name = if self.agent_server.agent_id()
                        == agent_servers::NativeProvider::Claude.id()
                    {
                        value_name
                            .strip_prefix("Claude ")
                            .filter(|name| !name.is_empty())
                            .unwrap_or(value_name)
                    } else {
                        value_name
                    };
                    ui::ButtonLike::new(id.clone())
                        .size(ButtonSize::None)
                        .height(px(28.).into())
                        .aria_expanded(menu_open)
                        .child(
                            h_flex()
                                .debug_selector(|| format!("selector-trigger-{id}"))
                                .h_full()
                                .max_w(width)
                                .min_w_0()
                                .px_1()
                                .gap_0p5()
                                .child(
                                    Label::new(value_name.to_owned())
                                        .size(LabelSize::Small)
                                        .truncate_middle(),
                                )
                                .when(!zoomed_open_code, |row| {
                                    row.child(
                                        Icon::new(IconName::ChevronDown)
                                            .size(IconSize::XSmall)
                                            .color(Color::Muted),
                                    )
                                }),
                        )
                } else {
                    selector_trigger(
                        id,
                        label,
                        Icon::new(icon).color(if self.is_response_control || menu_open {
                            Color::Accent
                        } else {
                            Color::Muted
                        }),
                        menu_open,
                        width,
                        cx,
                    )
                }
                .tab_index(0isize)
                .aria_label(aria_label);
                let anchor = if self.is_response_control {
                    gpui::Anchor::BottomLeft
                } else {
                    gpui::Anchor::BottomRight
                };
                PickerPopoverMenu::new(picker, trigger, tooltip, anchor, cx)
                    .with_handle(picker_handle)
                    .render(window, cx)
                    .into_any_element()
            }
            acp::SessionConfigKind::Boolean(boolean) => {
                let (action, state) = if boolean.current_value {
                    (ui::t("Disable"), ui::t("On"))
                } else {
                    (ui::t("Enable"), ui::t("Off"))
                };
                let label = format!("{}: {state}", option.name);
                let tooltip_label = format!("{action} {}", option.name);
                let option_description = option.description;

                fast_mode_button(
                    ElementId::Name(format!("config-option-{}", option.config_id.0).into()),
                    boolean.current_value,
                    cx,
                )
                .aria_label(label)
                .tooltip(Tooltip::element(move |_window, cx| {
                    v_flex()
                        .gap_1()
                        .child(
                            h_flex()
                                .gap_2()
                                .justify_between()
                                .child(Label::new(tooltip_label.clone()))
                                .child(KeyBinding::for_action(&ToggleFastMode, cx)),
                        )
                        .when_some(option_description.as_ref(), |this, description| {
                            this.child(
                                LabelLike::new()
                                    .size(LabelSize::Small)
                                    .color(Color::Muted)
                                    .child(crate::ui::description(description, format)),
                            )
                        })
                        .into_any()
                }))
                .on_click(cx.listener(|this, _, window, cx| {
                    toggle_boolean_config_option(
                        this.config_options.clone(),
                        this.agent_server.clone(),
                        this.config_id.clone(),
                        this.fs.clone(),
                        window,
                        cx,
                    );
                }))
                .into_any_element()
            }
            _ => div().into_any_element(),
        }
    }
}

fn truncate_value_name(value_name: &str) -> String {
    let mut graphemes = value_name.graphemes(true);
    let mut truncated = graphemes.by_ref().take(32).collect::<String>();
    if graphemes.next().is_some() {
        truncated.push('…');
    }
    truncated
}

fn build_config_option_picker(
    config_options: Rc<dyn AgentSessionConfigOptions>,
    option: &acp::SessionConfigOption,
    agent_server: Rc<dyn AgentServer>,
    fs: Arc<dyn Fs>,
    embedded: bool,
    window: &mut Window,
    cx: &mut App,
) -> Entity<Picker<ConfigOptionPickerDelegate>> {
    let model_panel =
        !embedded && toolbar_category(option) == Some(&acp::SessionConfigOptionCategory::Model);
    let searchable = model_panel || count_config_options(option) >= PICKER_THRESHOLD;
    cx.new(|cx| {
        let mut delegate =
            ConfigOptionPickerDelegate::new(config_options, option, agent_server, fs, window, cx);
        delegate.model_panel = model_panel;
        // Overflow pickers have no toolbar trigger to show the option's description.
        if embedded {
            delegate.option_description = option.description.clone().map(Into::into);
        } else if !searchable {
            delegate.heading = Some(option.name.clone().into());
        }
        let picker = if searchable {
            Picker::list(delegate, window, cx)
        } else {
            Picker::nonsearchable_list(delegate, window, cx)
        }
        .show_scrollbar(true)
        .initial_width(
            if option.category == Some(acp::SessionConfigOptionCategory::Model) {
                rems(23.)
            } else {
                rems(20.)
            },
        );
        if embedded {
            picker.embedded().reopenable(false, cx)
        } else {
            picker
        }
    })
}

#[derive(Clone)]
enum ConfigOptionPickerEntry {
    Separator(SharedString),
    Option {
        option: ConfigOptionValue,
        show_group: bool,
    },
}

#[derive(Clone)]
struct ConfigOptionValue {
    value: acp::SessionConfigValueId,
    name: String,
    description: Option<String>,
    group: Option<String>,
}

struct ConfigOptionPickerDelegate {
    config_options: Rc<dyn AgentSessionConfigOptions>,
    config_id: acp::SessionConfigId,
    agent_server: Rc<dyn AgentServer>,
    fs: Arc<dyn Fs>,
    filtered_entries: Vec<ConfigOptionPickerEntry>,
    all_options: Vec<ConfigOptionValue>,
    icon: IconName,
    heading: Option<SharedString>,
    model_panel: bool,
    option_description: Option<SharedString>,
    selected_index: usize,
    selected_description: Option<(usize, SharedString)>,
    favorites: HashSet<acp::SessionConfigValueId>,
    _settings_subscription: Subscription,
}

impl ConfigOptionPickerDelegate {
    fn new(
        config_options: Rc<dyn AgentSessionConfigOptions>,
        option: &acp::SessionConfigOption,
        agent_server: Rc<dyn AgentServer>,
        fs: Arc<dyn Fs>,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Self {
        let config_id = option.config_id.clone();
        let favorites = agent_server.favorite_config_option_value_ids(&config_id, cx);

        let all_options = extract_options(&config_options, &config_id);
        let filtered_entries = options_to_picker_entries(&all_options, &favorites);

        let current_value = get_current_select_value(&config_options, &config_id);
        let selected_index = current_value
            .and_then(|current| {
                filtered_entries.iter().position(|entry| {
                    matches!(entry, ConfigOptionPickerEntry::Option { option, .. } if option.value == current)
                })
            })
            .unwrap_or(0);

        let agent_server_for_subscription = agent_server.clone();

        let settings_subscription =
            cx.observe_global_in::<SettingsStore>(window, move |picker, window, cx| {
                let new_favorites = agent_server_for_subscription
                    .favorite_config_option_value_ids(&picker.delegate.config_id, cx);
                if new_favorites != picker.delegate.favorites {
                    picker.delegate.favorites = new_favorites;
                    picker.refresh(window, cx);
                }
            });

        cx.notify();

        let icon = option_icon(option.category.as_ref(), agent_server.as_ref());
        Self {
            config_options,
            config_id,
            agent_server,
            fs,
            filtered_entries,
            all_options,
            icon,
            heading: None,
            model_panel: false,
            option_description: None,
            selected_index,
            selected_description: None,
            favorites,
            _settings_subscription: settings_subscription,
        }
    }

    fn choose_setting(
        picker: &Entity<Picker<Self>>,
        id: acp::SessionConfigId,
        window: &mut Window,
        cx: &mut App,
    ) {
        picker.update(cx, |picker, cx| {
            let delegate = &mut picker.delegate;
            let Some(option) = delegate
                .config_options
                .config_options()
                .into_iter()
                .find(|option| option.config_id == id && model_setting(option))
            else {
                return;
            };
            if delegate.config_options.is_read_only() {
                return;
            }
            if matches!(option.kind, acp::SessionConfigKind::Boolean(_)) {
                toggle_boolean_config_option(
                    delegate.config_options.clone(),
                    delegate.agent_server.clone(),
                    id,
                    delegate.fs.clone(),
                    window,
                    cx,
                );
                return;
            }
            delegate.config_id = id;
            delegate.icon = option_icon(option.category.as_ref(), delegate.agent_server.as_ref());
            delegate.favorites = delegate
                .agent_server
                .favorite_config_option_value_ids(&delegate.config_id, cx);
            delegate.all_options = extract_options(&delegate.config_options, &delegate.config_id);
            delegate.filtered_entries =
                options_to_picker_entries(&delegate.all_options, &delegate.favorites);
            delegate.selected_index = 0;
            delegate.selected_description = None;
            picker.set_query("", window, cx);
            picker.refresh(window, cx);
            cx.notify();
        })
    }

    fn settings_header(&self, cx: &mut Context<Picker<Self>>) -> AnyElement {
        let agent = crate::Agent::from(self.agent_server.agent_id()).label();
        let options = self.config_options.config_options();
        let claude = self.agent_server.agent_id() == agent_servers::NativeProvider::Claude.id();
        let settings = options.into_iter().filter(model_setting).map(|option| {
            let id = option.config_id;
            let toggle = claude && matches!(option.kind, acp::SessionConfigKind::Boolean(_));
            let active = id == self.config_id
                || toggle && matches!(&option.kind, acp::SessionConfigKind::Boolean(state) if state.current_value);
            let value = match option.kind {
                acp::SessionConfigKind::Select(select) => {
                    find_option_name(&select.options, &select.current_value)
                        .unwrap_or_else(|| select.current_value.0.to_string())
                }
                acp::SessionConfigKind::Boolean(state) => if state.current_value {
                    ui::t("On")
                } else {
                    ui::t("Off")
                }
                .to_owned(),
                _ => String::new(),
            };
            let picker = cx.weak_entity();
            let selector = format!("model-setting-{}", id.0);
            let description = format!("{} · {value}", option.name);
            let title = if option.category == Some(acp::SessionConfigOptionCategory::Model) {
                ui::t("Model").to_owned()
            } else if toggle {
                description.clone()
            } else {
                option.name
            };
            div()
                .debug_selector({
                    let selector = selector.clone();
                    move || selector.clone()
                })
                .child(
                    ui::Button::new(ElementId::Name(selector.into()), title)
                        .size(ButtonSize::Medium)
                        .label_size(LabelSize::Small)
                        .tab_index(0isize)
                        .aria_label(description.clone())
                        .toggle_state(active)
                        .selected_style(ButtonStyle::Filled)
                        .tooltip(Tooltip::text(description))
                        .on_click(move |_, window, cx| {
                            if let Some(picker) = picker.upgrade() {
                                Self::choose_setting(&picker, id.clone(), window, cx);
                            }
                        }),
                )
        });
        v_flex()
            .px_2()
            .py_1p5()
            .gap_1()
            .min_w_0()
            .child(
                Label::new(agent)
                    .size(LabelSize::Small)
                    .color(Color::Muted)
                    .truncate(),
            )
            .child(h_flex().w_full().flex_wrap().gap_1().children(settings))
            .into_any_element()
    }

    fn current_value(&self) -> Option<acp::SessionConfigValueId> {
        get_current_select_value(&self.config_options, &self.config_id)
    }
}

impl PickerDelegate for ConfigOptionPickerDelegate {
    type ListItem = AnyElement;

    fn name() -> &'static str {
        "config options"
    }

    fn match_count(&self) -> usize {
        self.filtered_entries.len()
    }

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn set_selected_index(&mut self, ix: usize, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.selected_index = ix.min(self.filtered_entries.len().saturating_sub(1));
        cx.notify();
    }

    fn can_select(&self, ix: usize, _window: &mut Window, _cx: &mut Context<Picker<Self>>) -> bool {
        match self.filtered_entries.get(ix) {
            Some(ConfigOptionPickerEntry::Option { option, .. }) => {
                extract_options(&self.config_options, &self.config_id)
                    .iter()
                    .any(|current| current.value == option.value)
            }
            Some(ConfigOptionPickerEntry::Separator(_)) | None => false,
        }
    }

    fn placeholder_text(&self, _window: &mut Window, _cx: &mut App) -> Arc<str> {
        ui::t("Select an option…").into()
    }

    fn render_header(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) -> Option<AnyElement> {
        if self.model_panel {
            return Some(self.settings_header(_cx));
        }
        if let Some(heading) = &self.heading {
            return Some(ModelSelectorHeader::new(heading.clone(), false).into_any_element());
        }
        let description = self.option_description.clone()?;
        let format = self.config_options.description_format();
        Some(
            div()
                .id("config-option-description")
                .debug_selector(|| "config-option-description".into())
                .px_2()
                .py_1()
                .tooltip(description_tooltip(description.clone(), format))
                .child(
                    LabelLike::new()
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .line_clamp(3)
                        .child(crate::ui::description(description, format)),
                )
                .into_any_element(),
        )
    }

    fn update_matches(
        &mut self,
        query: String,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        let all_options = self.all_options.clone();
        let requested = self.config_id.clone();

        cx.spawn_in(window, async move |this, cx| {
            let filtered_options = match this
                .read_with(cx, |_, cx| {
                    if query.is_empty() {
                        None
                    } else {
                        Some((all_options.clone(), query.clone(), cx.background_executor().clone()))
                    }
                })
                .ok()
                .flatten()
            {
                Some((options, q, executor)) => fuzzy_search_options(options, &q, executor).await,
                None => all_options,
            };

            this.update_in(cx, |this, window, cx| {
                if this.delegate.config_id != requested { return; }
                this.delegate.filtered_entries =
                    options_to_picker_entries(&filtered_options, &this.delegate.favorites);

                let current_value = this.delegate.current_value();
                let new_index = current_value
                    .and_then(|current| {
                        this.delegate.filtered_entries.iter().position(|entry| {
                            matches!(entry, ConfigOptionPickerEntry::Option { option, .. } if option.value == current)
                        })
                    })
                    .unwrap_or(0);

                this.set_selected_index(new_index, Some(picker::Direction::Down), true, window, cx);
                cx.notify();
            })
            .ok();
        })
    }

    fn confirm(&mut self, _secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        if let Some(ConfigOptionPickerEntry::Option { option, .. }) =
            self.filtered_entries.get(self.selected_index)
        {
            // A deployed picker may outlive the option kind or choices that created it.
            if !extract_options(&self.config_options, &self.config_id)
                .iter()
                .any(|current| current.value == option.value)
            {
                return;
            }

            set_config_option_and_default(
                self.config_options.clone(),
                self.agent_server.clone(),
                self.config_id.clone(),
                acp::SessionConfigOptionValue::id(option.value.clone()),
                self.fs.clone(),
                window,
                cx,
            )
            .detach_and_log_err(cx);

            cx.emit(DismissEvent);
        }
    }

    fn dismissed(&mut self, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        cx.defer_in(window, |picker, window, cx| {
            if picker.delegate.model_panel
                && let Some(option) = picker
                    .delegate
                    .config_options
                    .config_options()
                    .into_iter()
                    .find(|option| option.category == Some(acp::SessionConfigOptionCategory::Model))
            {
                picker.delegate.config_id = option.config_id;
                picker.delegate.icon = option_icon(
                    option.category.as_ref(),
                    picker.delegate.agent_server.as_ref(),
                );
                picker.delegate.favorites = picker
                    .delegate
                    .agent_server
                    .favorite_config_option_value_ids(&picker.delegate.config_id, cx);
                picker.delegate.all_options =
                    extract_options(&picker.delegate.config_options, &picker.delegate.config_id);
                picker.delegate.selected_description = None;
                picker.refresh(window, cx);
            }
            picker.set_query("", window, cx);
        });
    }

    fn render_match(
        &self,
        ix: usize,
        selected: bool,
        _: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        match self.filtered_entries.get(ix)? {
            ConfigOptionPickerEntry::Separator(title) => {
                Some(ModelSelectorHeader::new(title.clone(), ix > 0).into_any_element())
            }
            ConfigOptionPickerEntry::Option { option, show_group } => {
                let is_selected = self.current_value().as_ref() == Some(&option.value);
                let is_favorite = self.favorites.contains(&option.value);
                let config_id = self.config_id.clone();
                let value_id = option.value.clone();
                let agent_server = self.agent_server.clone();
                let fs = self.fs.clone();
                let config_options = self.config_options.clone();
                let format = config_options.description_format();
                let description = option.description.as_deref().map(str::trim).filter(|text| {
                    !text.is_empty()
                        && !option
                            .group
                            .as_deref()
                            .is_some_and(|group| group.trim().eq_ignore_ascii_case(text))
                });
                let source = option.group.as_ref().filter(|_| *show_group);
                let item = ModelSelectorListItem::new(ix, option.name.clone())
                    .icon(self.icon)
                    .is_focused(selected)
                    .is_selected(is_selected)
                    .is_favorite(is_favorite)
                    .map(
                        |item| match (source, description.and_then(|text| text.lines().next())) {
                            (Some(group), Some(summary)) => item.description(
                                h_flex()
                                    .child(SharedString::from(format!("{group} · ")))
                                    .child(crate::ui::description(summary, format)),
                            ),
                            (None, Some(summary)) => {
                                item.description(crate::ui::description(summary, format))
                            }
                            (Some(group), None) => {
                                item.description(SharedString::from(group.clone()))
                            }
                            (None, None) => item,
                        },
                    )
                    .on_toggle_favorite(move |_, _, cx| {
                        if !extract_options(&config_options, &config_id)
                            .iter()
                            .any(|current| current.value == value_id)
                        {
                            return;
                        }

                        agent_server.toggle_favorite_config_option_value(
                            config_id.clone(),
                            value_id.clone(),
                            !is_favorite,
                            fs.clone(),
                            cx,
                        );
                    });
                Some(
                    div()
                        .id(("config-option-picker-item", ix))
                        .when_some(description, |this, description| {
                            let description = SharedString::from(description.to_owned());
                            this.on_hover(cx.listener(move |menu, hovered, _, cx| {
                                if *hovered {
                                    menu.delegate.selected_description = Some((ix, description.clone()));
                                } else if matches!(menu.delegate.selected_description, Some((id, _)) if id == ix)
                                {
                                    menu.delegate.selected_description = None;
                                }
                                cx.notify();
                            }))
                        })
                        .child(item)
                        .into_any_element(),
                )
            }
        }
    }

    fn documentation_aside(
        &self,
        _window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<ui::DocumentationAside> {
        self.selected_description.as_ref().map(|(_, description)| {
            let description = description.clone();
            let format = self.config_options.description_format();

            let side = documentation_aside_side(cx);

            ui::DocumentationAside::new(
                side,
                Rc::new(move |_| crate::ui::description(description.clone(), format)),
            )
        })
    }

    fn documentation_aside_index(&self) -> Option<usize> {
        self.selected_description.as_ref().map(|(ix, _)| *ix)
    }
}

fn extract_options(
    config_options: &Rc<dyn AgentSessionConfigOptions>,
    config_id: &acp::SessionConfigId,
) -> Vec<ConfigOptionValue> {
    let Some(option) = config_options
        .config_options()
        .into_iter()
        .find(|opt| &opt.config_id == config_id)
    else {
        return Vec::new();
    };

    match &option.kind {
        acp::SessionConfigKind::Select(select) => match &select.options {
            acp::SessionConfigSelectOptions::Ungrouped(options) => options
                .iter()
                .map(|opt| ConfigOptionValue {
                    value: opt.value.clone(),
                    name: opt.name.clone(),
                    description: opt.description.clone(),
                    group: None,
                })
                .collect(),
            acp::SessionConfigSelectOptions::Grouped(groups) => groups
                .iter()
                .flat_map(|group| {
                    group.options.iter().map(|opt| ConfigOptionValue {
                        value: opt.value.clone(),
                        name: opt.name.clone(),
                        description: opt.description.clone(),
                        group: Some(group.name.clone()),
                    })
                })
                .collect(),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

fn get_current_select_value(
    config_options: &Rc<dyn AgentSessionConfigOptions>,
    config_id: &acp::SessionConfigId,
) -> Option<acp::SessionConfigValueId> {
    config_options
        .config_options()
        .into_iter()
        .find(|opt| &opt.config_id == config_id)
        .and_then(|opt| match &opt.kind {
            acp::SessionConfigKind::Select(select) => Some(select.current_value.clone()),
            _ => None,
        })
}

fn set_config_option_and_default(
    config_options: Rc<dyn AgentSessionConfigOptions>,
    agent_server: Rc<dyn AgentServer>,
    config_id: acp::SessionConfigId,
    value: acp::SessionConfigOptionValue,
    fs: Arc<dyn Fs>,
    window: &Window,
    cx: &mut App,
) -> Task<anyhow::Result<()>> {
    if config_options.is_read_only() {
        return Task::ready(Err(anyhow::anyhow!("Session configuration is read-only")));
    }
    let workspace = Workspace::for_window(window, cx).map(|workspace| workspace.downgrade());
    let response = config_options.set_config_option(config_id.clone(), value, cx);
    cx.spawn(async move |cx| {
        let options = match response.await {
            Ok(options) => options,
            Err(error) => {
                if let Some(workspace) = workspace.and_then(|workspace| workspace.upgrade()) {
                    workspace.update(cx, |workspace, cx| {
                        workspace.show_error(
                            anyhow::anyhow!("Could not change agent option: {error:#}"),
                            cx,
                        );
                    });
                }
                return Err(error);
            }
        };
        // Saving the request would make rejected or normalized choices future defaults.
        if let Some(value) = options
            .iter()
            .find(|option| option.config_id == config_id)
            .and_then(setting_value_for_config_option)
        {
            cx.update(|cx| {
                agent_server.set_default_config_option(config_id.0.as_ref(), Some(value), fs, cx);
            });
        }
        Ok(())
    })
}

fn toggle_boolean_config_option(
    config_options: Rc<dyn AgentSessionConfigOptions>,
    agent_server: Rc<dyn AgentServer>,
    config_id: acp::SessionConfigId,
    fs: Arc<dyn Fs>,
    window: &Window,
    cx: &mut App,
) {
    if config_options.is_read_only() {
        return;
    }
    let Some(acp::SessionConfigKind::Boolean(boolean)) = config_options
        .config_options()
        .into_iter()
        .find(|option| option.config_id == config_id)
        .map(|option| option.kind)
    else {
        return;
    };
    set_config_option_and_default(
        config_options,
        agent_server,
        config_id,
        acp::SessionConfigOptionValue::boolean(!boolean.current_value),
        fs,
        window,
        cx,
    )
    .detach_and_log_err(cx);
}

fn setting_value_for_config_option(
    option: &acp::SessionConfigOption,
) -> Option<AgentConfigOptionValue> {
    match &option.kind {
        acp::SessionConfigKind::Select(select)
            if find_option_name(&select.options, &select.current_value).is_some() =>
        {
            Some(AgentConfigOptionValue::ValueId(
                select.current_value.0.to_string(),
            ))
        }
        acp::SessionConfigKind::Boolean(boolean) => {
            Some(AgentConfigOptionValue::Boolean(boolean.current_value))
        }
        _ => None,
    }
}

fn options_to_picker_entries(
    options: &[ConfigOptionValue],
    favorites: &HashSet<acp::SessionConfigValueId>,
) -> Vec<ConfigOptionPickerEntry> {
    let mut entries = Vec::new();

    let mut favorite_options = Vec::new();

    for option in options {
        if favorites.contains(&option.value) {
            favorite_options.push(option.clone());
        }
    }

    if !favorite_options.is_empty() {
        entries.push(ConfigOptionPickerEntry::Separator(
            ui::t("Favorites").into(),
        ));
        let show_group = !favorite_options
            .iter()
            .map(|option| &option.group)
            .all_equal();
        for option in favorite_options {
            entries.push(ConfigOptionPickerEntry::Option { option, show_group });
        }

        // If the remaining list would start ungrouped (group == None), insert a separator so
        // Favorites doesn't visually run into the main list.
        if let Some(option) = options.first()
            && option.group.is_none()
        {
            entries.push(ConfigOptionPickerEntry::Separator(
                ui::t("All Options").into(),
            ));
        }
    }

    let mut current_group: Option<String> = None;
    for option in options {
        if option.group != current_group {
            if let Some(group_name) = &option.group {
                entries.push(ConfigOptionPickerEntry::Separator(
                    group_name.clone().into(),
                ));
            }
            current_group = option.group.clone();
        }
        entries.push(ConfigOptionPickerEntry::Option {
            option: option.clone(),
            show_group: false,
        });
    }

    entries
}

async fn fuzzy_search_options(
    options: Vec<ConfigOptionValue>,
    query: &str,
    executor: BackgroundExecutor,
) -> Vec<ConfigOptionValue> {
    model_search::search(options, query, executor, |index, option| {
        (
            StringMatchCandidate::new(index, option.name.clone()),
            StringMatchCandidate::new(
                index,
                format!(
                    "{} {} {} {}",
                    option.name,
                    option.group.as_deref().unwrap_or_default(),
                    option.description.as_deref().unwrap_or_default(),
                    option.value.0,
                ),
            ),
        )
    })
    .await
}

// Codex ACP publishes this as a warning title without a structured model field.
// Recognize only the complete advisory, never free-form messages or extra details.
pub(super) fn codex_resume_models(notice: &acp::Notice) -> Option<(&str, &str)> {
    if !matches!(notice.severity, acp::NoticeSeverity::Warning)
        || notice.description.is_some()
        || notice.meta.is_some()
    {
        return None;
    }
    let (recorded, rest) = notice
        .title
        .strip_prefix("This session was recorded with model `")?
        .split_once("` but is resuming with `")?;
    let (resumed, recommended) = rest.split_once("`. Consider switching back to `")?;
    let recommended = recommended.strip_suffix("` as it may affect Codex performance.")?;
    let valid_id = |id: &str| {
        !id.is_empty()
            && id.len() <= 128
            && id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    };
    (recorded == recommended && recorded != resumed && valid_id(recorded) && valid_id(resumed))
        .then_some((recorded, resumed))
}

fn codex_model_selection(
    options: &[acp::SessionConfigOption],
) -> Option<&acp::SessionConfigSelect> {
    let option = options.iter().find(|option| {
        option.config_id.0.as_ref() == "model"
            && option.category == Some(acp::SessionConfigOptionCategory::Model)
    })?;
    match &option.kind {
        acp::SessionConfigKind::Select(selection) => Some(selection),
        _ => None,
    }
}

pub(super) fn restore_codex_model(
    agent_id: &str,
    notices: &[(usize, acp::Notice)],
    config: &dyn AgentSessionConfigOptions,
    cx: &mut App,
) -> Option<Task<Option<usize>>> {
    if agent_id != agent_servers::CODEX_ID || config.is_read_only() {
        return None;
    }
    let (notice_id, (recorded, resumed)) = notices
        .iter()
        .rev()
        .find_map(|(id, notice)| codex_resume_models(notice).map(|models| (*id, models)))?;
    let options = config.config_options();
    let selection = codex_model_selection(&options)?;
    let original = acp::SessionConfigValueId::new(recorded.to_owned());
    if selection.current_value == original {
        return Some(Task::ready(Some(notice_id)));
    }
    if selection.current_value.0.as_ref() != resumed
        || find_option_name(&selection.options, &original).is_none()
    {
        return None;
    }
    // A restored choice belongs only to this session. The regular picker also saves a default.
    let response = config.set_config_option(
        "model".into(),
        acp::SessionConfigOptionValue::id(original.clone()),
        cx,
    );
    Some(cx.spawn(async move |_| {
        let Ok(updated) = response.await else {
            return None;
        };
        (codex_model_selection(&updated)?.current_value == original).then_some(notice_id)
    }))
}

fn find_option_name(
    options: &acp::SessionConfigSelectOptions,
    value_id: &acp::SessionConfigValueId,
) -> Option<String> {
    match options {
        acp::SessionConfigSelectOptions::Ungrouped(opts) => opts
            .iter()
            .find(|o| &o.value == value_id)
            .map(|o| o.name.clone()),
        acp::SessionConfigSelectOptions::Grouped(groups) => groups.iter().find_map(|group| {
            group
                .options
                .iter()
                .find(|o| &o.value == value_id)
                .map(|o| o.name.clone())
        }),
        _ => None,
    }
}

fn count_config_options(option: &acp::SessionConfigOption) -> usize {
    match &option.kind {
        acp::SessionConfigKind::Select(select) => match &select.options {
            acp::SessionConfigSelectOptions::Ungrouped(options) => options.len(),
            acp::SessionConfigSelectOptions::Grouped(groups) => {
                groups.iter().map(|g| g.options.len()).sum()
            }
            _ => 0,
        },
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use acp_thread::AgentConnection;
    use fs::FakeFs;
    use gpui::{Modifiers, TestAppContext, VisualTestContext};
    use parking_lot::Mutex;
    use project::{AgentId, Project};
    use std::{any::Any, cell::RefCell};

    #[test]
    fn composer_uses_the_first_matching_option_for_each_toolbar_control() {
        use acp::SessionConfigOptionCategory::*;

        let select = |id, category| {
            acp::SessionConfigOption::select(
                id,
                id,
                "value",
                vec![acp::SessionConfigSelectOption::new("value", "Value")],
            )
            .category(category)
        };
        let (toolbar, overflow) = split_config_options(
            vec![
                select("model", Model),
                acp::SessionConfigOption::boolean("extra-mode", "Extra Mode", true).category(Mode),
                select("effort", ThoughtLevel),
                select("another-model", Model),
                select("speed-select", Speed),
                acp::SessionConfigOption::boolean("fast-mode", "Fast Mode", true).category(Speed),
                acp::SessionConfigOption::boolean("tools", "Tools", true),
                acp::SessionConfigOption::select(
                    "empty-mode",
                    "Empty",
                    "none",
                    Vec::<acp::SessionConfigSelectOption>::new(),
                )
                .category(Mode),
                select("mode", Mode),
            ],
            false,
        );
        let ids = |options: Vec<acp::SessionConfigOption>| {
            options
                .into_iter()
                .map(|option| option.config_id.to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(toolbar), ["mode", "speed-select", "model", "effort"]);
        assert_eq!(
            ids(overflow),
            ["extra-mode", "another-model", "fast-mode", "tools"]
        );
    }

    #[gpui::test]
    fn long_model_labels_fit_the_toolbar_and_keep_the_full_selection(cx: &mut TestAppContext) {
        cx.update(init_test_ui);
        let long_label = "自定义模型🧑‍💻".repeat(16);
        let config_options = Rc::new(TestSessionConfigOptions::new(vec![
            acp::SessionConfigOption::select(
                "model",
                "Model",
                "long",
                vec![acp::SessionConfigSelectOption::new(
                    "long",
                    long_label.clone(),
                )],
            )
            .category(acp::SessionConfigOptionCategory::Model),
        ]));
        let fs: Arc<dyn Fs> = FakeFs::new(cx.executor());
        let (view, cx) = cx.add_window_view(move |window, cx| {
            ConfigOptionsView::new(
                config_options,
                Rc::new(TestAgentServer::default()),
                fs,
                window,
                cx,
            )
        });
        cx.run_until_parked();
        let trigger = cx
            .debug_bounds("selector-trigger-config-option-model")
            .expect("model trigger");
        assert_eq!(trigger.size.height, px(28.));
        assert!(trigger.size.width <= px(154.));
        assert_eq!(
            view.read_with(cx, |view, _| view
                .selected_label(acp::SessionConfigOptionCategory::Model)),
            Some(long_label)
        );
        cx.simulate_click(trigger.center(), Modifiers::default());
        draw_menu_frames(cx);
        assert!(cx.debug_bounds("selector-current-0").is_some());
        cx.dispatch_action(menu::Cancel);
        cx.run_until_parked();
    }

    #[gpui::test]
    fn model_options_dismiss_on_blank_space_with_or_without_search(cx: &mut TestAppContext) {
        cx.update(init_test_ui);
        for count in [2, PICKER_THRESHOLD] {
            let config_options = Rc::new(TestSessionConfigOptions::new(vec![
                acp::SessionConfigOption::select(
                    "model",
                    "Model",
                    "model-0",
                    (0..count)
                        .map(|index| {
                            acp::SessionConfigSelectOption::new(
                                format!("model-{index}"),
                                format!("Model {index}"),
                            )
                        })
                        .collect::<Vec<_>>(),
                )
                .category(acp::SessionConfigOptionCategory::Model),
            ]));
            let fs: Arc<dyn Fs> = FakeFs::new(cx.executor());
            let (view, cx) = cx.add_window_view({
                let config_options = config_options.clone();
                move |window, cx| {
                    ConfigOptionsView::new(
                        config_options,
                        Rc::new(TestAgentServer::default()),
                        fs,
                        window,
                        cx,
                    )
                }
            });
            cx.run_until_parked();
            let handle = view.read_with(cx, |view, cx| {
                view.selector_for_config_id(&"model".into(), cx)
                    .and_then(|selector| selector.read(cx).picker_handle.clone())
                    .expect("model picker")
            });
            let trigger = cx
                .debug_bounds("selector-trigger-config-option-model")
                .expect("model trigger")
                .center();
            let viewport = cx.update(|window, _| window.viewport_size());
            let blank = gpui::point(viewport.width - px(4.), viewport.height - px(4.));
            let original_focus = cx.update(|window, cx| {
                let original_focus = cx.focus_handle();
                window.focus(&original_focus, cx);
                original_focus
            });
            cx.simulate_click(trigger, Modifiers::default());
            cx.update(|window, cx| window.draw(cx).clear(cx));
            assert!(handle.is_deployed());
            cx.simulate_click(blank, Modifiers::default());
            draw_menu_frames(cx);
            assert!(!handle.is_deployed());
            assert!(
                cx.update(|window, _| original_focus.is_focused(window)),
                "closing before the next frame must not focus a hidden picker"
            );
            cx.simulate_click(trigger, Modifiers::default());
            draw_menu_frames(cx);
            assert!(cx.update(|window, cx| handle.is_focused(window, cx)));
            if count >= PICKER_THRESHOLD {
                cx.simulate_input("Model 1");
                cx.run_until_parked();
                assert!(cx.debug_bounds("selector-row-1").is_none());
            }
            cx.simulate_click(blank, Modifiers::default());
            cx.run_until_parked();
            assert!(
                !handle.is_deployed(),
                "blank click did not dismiss {count} models"
            );
            assert!(cx.update(|window, _| original_focus.is_focused(window)));
            cx.simulate_click(trigger, Modifiers::default());
            draw_menu_frames(cx);
            assert!(cx.debug_bounds("selector-row-1").is_some());
            let star = cx.debug_bounds("ICON-Star").expect("favorite action");
            cx.simulate_mouse_move(star.center(), None, Modifiers::default());
            cx.run_until_parked();
            cx.simulate_click(star.center(), Modifiers::default());
            cx.run_until_parked();
            assert!(
                handle.is_deployed(),
                "favorite action must keep the picker open"
            );
            cx.simulate_click(trigger, Modifiers::default());
            cx.run_until_parked();
            assert!(!handle.is_deployed(), "toggle must not reopen the picker");
            let next_focus = cx.update(|window, cx| {
                let next_focus = cx.focus_handle();
                window.focus(&next_focus, cx);
                next_focus
            });
            cx.simulate_click(trigger, Modifiers::default());
            draw_menu_frames(cx);
            assert!(handle.is_deployed());
            cx.dispatch_action(menu::Cancel);
            cx.run_until_parked();
            assert!(!handle.is_deployed());
            assert!(
                cx.update(|window, _| next_focus.is_focused(window)),
                "a reused picker must restore focus to its most recent opener"
            );
            assert!(config_options.set_values.borrow().is_empty());
        }
    }

    fn codex_models(current: &str) -> acp::SessionConfigOption {
        acp::SessionConfigOption::select(
            "model",
            "Model",
            current.to_owned(),
            vec![acp::SessionConfigSelectGroup::new(
                "models",
                "Models",
                vec![
                    acp::SessionConfigSelectOption::new("gpt-6.1-sol", "6.1 Sol"),
                    acp::SessionConfigSelectOption::new("gpt-6.3-astra", "6.3 Astra"),
                ],
            )],
        )
        .category(acp::SessionConfigOptionCategory::Model)
    }

    const RESUME_ADVISORY: &str = "This session was recorded with model `gpt-6.1-sol` but is resuming with `gpt-6.3-astra`. Consider switching back to `gpt-6.1-sol` as it may affect Codex performance.";

    #[gpui::test]
    async fn codex_resume_restores_only_an_offered_model_and_waits_for_confirmation(
        cx: &mut TestAppContext,
    ) {
        let notices = [
            (
                3,
                acp::Notice::new(acp::NoticeSeverity::Warning, "Other warning"),
            ),
            (
                7,
                acp::Notice::new(acp::NoticeSeverity::Warning, RESUME_ADVISORY),
            ),
        ];
        let options = TestSessionConfigOptions::new(vec![codex_models("gpt-6.3-astra")]);
        let _receiver = options.updates.borrow().receiver();
        let restore = |cx: &mut TestAppContext| {
            cx.update(|cx| {
                restore_codex_model(agent_servers::CODEX_ID, &notices, &options, cx)
                    .expect("model mismatch")
            })
        };

        let refused = options.defer_next_response();
        let pending = restore(cx);
        refused
            .send(Ok(vec![codex_models("gpt-6.3-astra")]))
            .expect("receiver");
        assert_eq!(pending.await, None);

        assert_eq!(restore(cx).await, Some(7));
        let expected = acp::SessionConfigOptionValue::id("gpt-6.1-sol");
        assert_eq!(
            options.set_values.borrow().as_slice(),
            &[
                ("model".to_owned(), expected.clone()),
                ("model".to_owned(), expected)
            ]
        );
        assert_eq!(restore(cx).await, Some(7));
        assert_eq!(options.set_values.borrow().len(), 2);
    }

    #[gpui::test]
    fn codex_resume_does_not_follow_stale_unavailable_or_unrelated_notices(
        cx: &mut TestAppContext,
    ) {
        let warning = acp::Notice::new(acp::NoticeSeverity::Warning, RESUME_ADVISORY);
        let mut options = TestSessionConfigOptions::new(vec![codex_models("gpt-6.3-astra")]);
        cx.update(|cx| {
            let mut skip = |id: &str, notice, options: &TestSessionConfigOptions| {
                assert!(restore_codex_model(id, &[(1, notice)], options, cx).is_none());
                assert!(options.set_values.borrow().is_empty());
            };
            let codex = agent_servers::CODEX_ID;
            skip("custom", warning.clone(), &options);
            skip(
                codex,
                acp::Notice::new(acp::NoticeSeverity::Error, RESUME_ADVISORY),
                &options,
            );
            skip(
                codex,
                warning.clone().description("Additional information"),
                &options,
            );
            for title in [
                RESUME_ADVISORY.replacen("sol", "other", 1),
                RESUME_ADVISORY.replace("gpt-6.1-sol", "unlisted"),
                RESUME_ADVISORY.replace("gpt-6.3-astra", "stale"),
                format!("{RESUME_ADVISORY} extra"),
            ] {
                skip(
                    codex,
                    acp::Notice::new(acp::NoticeSeverity::Warning, title),
                    &options,
                );
            }
            options.read_only = true;
            skip(codex, warning, &options);
        });
    }

    #[gpui::test]
    fn codex_model_icon_uses_server_identity_in_the_trigger_and_picker(cx: &mut TestAppContext) {
        cx.update(init_test_ui);
        for (server, expected) in [
            (agent_servers::CODEX_ID, IconName::AiOpenAi),
            ("luma.native.codex", IconName::AiCodex),
            ("luma.native.claude", IconName::AiClaude),
            ("luma.native.opencode", IconName::AiOpenCode),
            ("custom", IconName::AgentModel),
        ] {
            let config_options = Rc::new(TestSessionConfigOptions::new(vec![
                acp::SessionConfigOption::select(
                    "model",
                    "Model",
                    "sol",
                    vec![acp::SessionConfigSelectGroup::new(
                        "provider",
                        "OpenAI",
                        vec![
                            acp::SessionConfigSelectOption::new("sol", "6.1 Sol"),
                            acp::SessionConfigSelectOption::new("alternative", "GPT-5")
                                .description("For extended reasoning"),
                        ],
                    )],
                )
                .category(acp::SessionConfigOptionCategory::Model),
            ]));
            let agent_server = Rc::new(TestAgentServer {
                id: Some(AgentId::new(server)),
                ..Default::default()
            });
            let fs: Arc<dyn Fs> = FakeFs::new(cx.executor());
            let (view, cx) = cx.add_window_view(move |window, cx| {
                ConfigOptionsView::new(config_options, agent_server, fs, window, cx)
            });
            cx.run_until_parked();
            let trigger = cx
                .debug_bounds("selector-trigger-config-option-model")
                .expect("model trigger");
            cx.simulate_click(trigger.center(), Modifiers::default());
            draw_menu_frames(cx);
            let compact = cx.debug_bounds("selector-row-1").expect("model row");
            let described = cx.debug_bounds("selector-row-2").expect("described row");
            assert!(compact.size.height < described.size.height);
            assert!(described.top() - compact.bottom() >= gpui::px(2.));
            view.read_with(cx, |view, cx| {
                let selector = view
                    .selector_for_config_id(&"model".into(), cx)
                    .expect("model selector");
                let picker = selector.read(cx).picker.as_ref().expect("model picker");
                assert_eq!(picker.read(cx).delegate.icon, expected);
            });
        }
    }

    #[gpui::test]
    fn open_code_keyboard_selects_agent_variant_and_speed_in_the_model_panel(
        cx: &mut TestAppContext,
    ) {
        use acp::SessionConfigOptionCategory::{Mode, ModelConfig, Speed, ThoughtLevel};
        cx.update(init_test_ui);
        let option = |id: &'static str,
                      name: &'static str,
                      category,
                      first: &'static str,
                      last: &'static str| {
            acp::SessionConfigOption::select(
                id,
                name,
                first,
                vec![
                    acp::SessionConfigSelectOption::new(first, first),
                    acp::SessionConfigSelectOption::new(last, last),
                ],
            )
            .category(category)
        };
        let config = Rc::new(TestSessionConfigOptions::new(vec![
            option("agent", "Agent", Mode, "build", "plan").meta(acp::Meta::from_iter([(
                "luma.dev/modelSetting".to_owned(),
                serde_json::json!(true),
            )])),
            option(
                "model",
                "Model",
                acp::SessionConfigOptionCategory::Model,
                "team/base",
                "team/turbo",
            ),
            option(
                "variant",
                "Variant",
                ModelConfig,
                "provider-default",
                "variant:default",
            ),
            option("speed", "Response speed", Speed, "team/base", "team/turbo"),
        ]));
        let server = Rc::new(agent_servers::NativeProvider::OpenCode);
        let fs: Arc<dyn Fs> = FakeFs::new(cx.executor());
        let (view, cx) = cx.add_window_view({
            let config = config.clone();
            move |window, cx| ConfigOptionsView::new(config, server, fs, window, cx)
        });
        cx.simulate_resize(gpui::size(px(320.), px(800.)));
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("selector-trigger-config-option-agent")
                .is_none()
        );
        assert!(
            cx.debug_bounds("selector-trigger-config-option-model")
                .is_some()
        );
        for (index, (category, selected)) in [
            (Mode, "plan"),
            (ModelConfig, "variant:default"),
            (Speed, "team/turbo"),
        ]
        .into_iter()
        .enumerate()
        {
            view.update_in(cx, |view, window, cx| {
                assert!(!view.can_select(ThoughtLevel));
                assert!(view.toggle_category_picker(category.clone(), window, cx));
            });
            draw_menu_frames(cx);
            cx.run_until_parked();
            for trigger in [
                "model-setting-model",
                "model-setting-agent",
                "model-setting-variant",
                "model-setting-speed",
            ] {
                let bounds = cx.debug_bounds(trigger).expect("setting trigger");
                assert!(
                    bounds.left() >= px(0.) && bounds.right() <= px(320.),
                    "{trigger} {bounds:?}"
                );
            }
            assert_eq!(config.set_values.borrow().len(), index);
            cx.dispatch_action(menu::SelectLast);
            cx.dispatch_action(menu::Confirm);
            cx.run_until_parked();
            view.read_with(cx, |view, _| {
                assert_eq!(view.selected_id(category).as_deref(), Some(selected));
            });
        }
        assert_eq!(config.set_values.borrow().len(), 3);
    }

    #[gpui::test]
    fn model_panel_switches_variant_without_inventing_effort_or_sending_a_prompt(
        cx: &mut TestAppContext,
    ) {
        cx.update(init_test_ui);
        let config = Rc::new(TestSessionConfigOptions::new(vec![
            codex_models("gpt-6.1-sol"),
            acp::SessionConfigOption::select(
                "variant",
                "Variant",
                "balanced",
                vec![
                    acp::SessionConfigSelectOption::new("balanced", "Balanced"),
                    acp::SessionConfigSelectOption::new("upstream:variant-7", "Deep"),
                ],
            ),
        ]));
        let fs: Arc<dyn Fs> = FakeFs::new(cx.executor());
        let (_view, cx) = cx.add_window_view({
            let config = config.clone();
            move |window, cx| {
                ConfigOptionsView::new(config, Rc::new(TestAgentServer::default()), fs, window, cx)
            }
        });
        cx.run_until_parked();
        let trigger = cx
            .debug_bounds("selector-trigger-config-option-model")
            .expect("model");
        cx.simulate_click(trigger.center(), Modifiers::none());
        draw_menu_frames(cx);
        let variant = cx.debug_bounds("model-setting-variant").expect("variant");
        assert!(cx.debug_bounds("model-setting-effort").is_none());
        cx.simulate_click(variant.center(), Modifiers::none());
        draw_menu_frames(cx);
        cx.run_until_parked();
        assert!(config.set_values.borrow().is_empty());
        cx.dispatch_action(menu::SelectLast);
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();
        assert_eq!(
            config.set_values.borrow().as_slice(),
            &[(
                "variant".into(),
                acp::SessionConfigOptionValue::id("upstream:variant-7")
            )]
        );
    }

    #[gpui::test]
    fn claude_speed_tracks_the_catalog_and_drops_withdrawn_choices(cx: &mut TestAppContext) {
        use acp::SessionConfigOptionCategory::{Model, Speed};

        cx.update(init_test_ui);
        let model = acp::SessionConfigOption::select(
            "model",
            ui::t("Model"),
            "fixture",
            vec![acp::SessionConfigSelectOption::new("fixture", "Sample")],
        )
        .category(Model);
        let config = Rc::new(TestSessionConfigOptions::new(vec![
            model.clone(),
            acp::SessionConfigOption::boolean("fast", ui::t("Fast mode"), false).category(Speed),
        ]));
        let fs: Arc<dyn Fs> = FakeFs::new(cx.executor());
        let (view, cx) = cx.add_window_view({
            let config = config.clone();
            move |window, cx| {
                ConfigOptionsView::new(
                    config,
                    Rc::new(agent_servers::NativeProvider::Claude),
                    fs,
                    window,
                    cx,
                )
            }
        });
        cx.run_until_parked();
        let speed =
            |cx: &mut VisualTestContext| view.read_with(cx, |view, _| view.selected_label(Speed));
        assert_eq!(speed(cx).as_deref(), Some(ui::t("Standard")));
        let model_trigger = cx
            .debug_bounds("selector-trigger-config-option-model")
            .expect("model button");
        cx.simulate_click(model_trigger.center(), Modifiers::none());
        draw_menu_frames(cx);
        let fast = cx.debug_bounds("model-setting-fast").expect("Fast toggle");
        cx.simulate_click(fast.center(), Modifiers::none());
        cx.run_until_parked();
        assert_eq!(speed(cx).as_deref(), Some(ui::t("Fast mode")));
        config.replace_options(vec![model]);
        cx.run_until_parked();
        assert_eq!(speed(cx), None);
        view.update_in(cx, |view, window, cx| view.toggle_fast_mode(window, cx));
        cx.run_until_parked();
        assert_eq!(
            config.set_values.borrow().as_slice(),
            &[(
                "fast".to_owned(),
                acp::SessionConfigOptionValue::boolean(true)
            )]
        );
    }

    #[gpui::test]
    async fn native_speed_picker_applies_catalog_choice_and_rebuilds_on_model_change(
        cx: &mut TestAppContext,
    ) {
        cx.update(init_test_ui);
        let config = agent_servers::NativeCatalog::test_options();
        let fs: Arc<dyn Fs> = FakeFs::new(cx.executor());
        let (composer, cx) = cx.add_window_view({
            let config = config.clone();
            move |window, cx| {
                let options = cx.new(|cx| {
                    ConfigOptionsView::new(
                        config,
                        Rc::new(agent_servers::NativeProvider::Codex),
                        fs,
                        window,
                        cx,
                    )
                });
                cx.observe(&options, |_, _, cx| cx.notify()).detach();
                TestConfigComposer { options }
            }
        });
        cx.run_until_parked();
        let options = composer.read_with(cx, |composer, _| composer.options.clone());
        assert!(
            cx.debug_bounds("selector-trigger-config-option-speed")
                .is_none()
        );
        let model = cx
            .debug_bounds("selector-trigger-config-option-model")
            .expect("model trigger");
        cx.simulate_click(model.center(), Modifiers::default());
        draw_menu_frames(cx);
        assert!(cx.debug_bounds("model-setting-speed").is_some());
        assert!(cx.debug_bounds("model-setting-effort").is_some());
        cx.dispatch_action(menu::Cancel);
        draw_menu_frames(cx);
        let selected = |cx: &mut VisualTestContext| {
            options.read_with(cx, |view, _| {
                view.selected_id(acp::SessionConfigOptionCategory::Speed)
            })
        };
        assert_eq!(selected(cx).as_deref(), Some("inherit"));
        options.update_in(cx, |view, window, cx| view.toggle_fast_mode(window, cx));
        draw_menu_frames(cx);
        cx.run_until_parked();
        assert_eq!(
            selected(cx).as_deref(),
            Some("inherit"),
            "opening must not change the tier"
        );
        assert!(cx.debug_bounds("selector-current-0").is_some());
        cx.dispatch_action(menu::SelectLast);
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();
        assert_eq!(selected(cx).as_deref(), Some("turn:group-7"));
        cx.update(|_, cx| {
            config.set_config_option(
                "model".into(),
                acp::SessionConfigOptionValue::id("standard-only"),
                cx,
            )
        })
        .await
        .expect("change model");
        cx.run_until_parked();
        assert_eq!(selected(cx).as_deref(), Some("reset"));
        assert!(
            cx.debug_bounds("selector-trigger-config-option-effort")
                .is_none()
        );
        cx.update(|_, cx| {
            let choices = extract_options(&config, &"speed".into());
            assert!(choices.iter().all(|choice| !choice.name.contains("Batch")));
            assert!(!options.read(cx).is_read_only());
        });
    }

    #[gpui::test]
    fn response_controls_render_separately_from_other_options(cx: &mut TestAppContext) {
        cx.update(init_test_ui);
        let config_options = Rc::new(TestSessionConfigOptions::new(Vec::new()));
        let agent_server = Rc::new(TestAgentServer::default());
        let fs: Arc<dyn Fs> = FakeFs::new(cx.executor());
        let (composer, cx) = cx.add_window_view({
            let config_options = config_options.clone();
            move |window, cx| {
                let options = cx
                    .new(|cx| ConfigOptionsView::new(config_options, agent_server, fs, window, cx));
                cx.observe(&options, |_, _, cx| cx.notify()).detach();
                TestConfigComposer { options }
            }
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("ICON-FastForwardOff").is_none());

        config_options.replace_options(vec![
            acp::SessionConfigOption::boolean("fast", "Fast Mode", false)
                .category(acp::SessionConfigOptionCategory::Speed),
            acp::SessionConfigOption::select(
                "effort",
                "Effort",
                "medium",
                vec![
                    acp::SessionConfigSelectOption::new("medium", "Medium"),
                    acp::SessionConfigSelectOption::new("high", "High"),
                ],
            )
            .category(acp::SessionConfigOptionCategory::ThoughtLevel),
            acp::SessionConfigOption::boolean("tools", "Tools", false),
        ]);
        cx.run_until_parked();

        let response = cx
            .debug_bounds("ICON-FastForwardOff")
            .expect("fast mode control");
        let overflow = cx
            .debug_bounds("ICON-Filter")
            .expect("Agent Options button");
        assert!(response.right() < overflow.left());
        cx.simulate_click(response.center(), Modifiers::default());
        assert_eq!(
            config_options.set_values.borrow().as_slice(),
            &[("fast".into(), acp::SessionConfigOptionValue::boolean(true))]
        );

        let options = composer.read_with(cx, |composer, _| composer.options.clone());
        let effort_picker_deployed = options.update_in(cx, |options, window, cx| {
            options.toggle_category_picker(
                acp::SessionConfigOptionCategory::ThoughtLevel,
                window,
                cx,
            );
            options
                .selector_for_config_id(&"effort".into(), cx)
                .and_then(|selector| selector.read(cx).picker_handle.clone())
                .is_some_and(|handle| handle.is_deployed())
        });
        assert!(effort_picker_deployed);
        cx.dispatch_action(menu::Cancel);
        cx.run_until_parked();

        config_options.replace_options(vec![
            acp::SessionConfigOption::select(
                "speed",
                "Response Speed",
                "standard",
                vec![
                    acp::SessionConfigSelectOption::new("standard", "Standard"),
                    acp::SessionConfigSelectOption::new("quick", "Quick"),
                ],
            )
            .category(acp::SessionConfigOptionCategory::Speed),
        ]);
        cx.run_until_parked();
        assert!(cx.debug_bounds("ICON-Filter").is_none());
        let speed = cx.debug_bounds("model-controls").expect("speed selector");
        cx.simulate_click(speed.center(), Modifiers::default());
        draw_menu_frames(cx);
        cx.dispatch_action(menu::SelectLast);
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();
        assert_eq!(
            config_options.set_values.borrow().last(),
            Some(&("speed".into(), acp::SessionConfigOptionValue::id("quick"))),
        );
    }

    #[gpui::test]
    fn overflow_options_stay_editable_after_a_config_update(cx: &mut TestAppContext) {
        cx.update(init_test_ui);
        let fast_mode = acp::SessionConfigOption::boolean("fast-mode", "Fast Mode", false)
            .category(acp::SessionConfigOptionCategory::Speed);
        let config_options = Rc::new(TestSessionConfigOptions::new(vec![fast_mode.clone()]));
        let agent_server = Rc::new(TestAgentServer::default());
        let fs: Arc<dyn Fs> = FakeFs::new(cx.executor());
        let (view, cx) = cx.add_window_view({
            let config_options = config_options.clone();
            let agent_server = agent_server.clone();
            move |window, cx| ConfigOptionsView::new(config_options, agent_server, fs, window, cx)
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("ICON-Filter").is_none());
        assert!(cx.debug_bounds("ICON-FastForwardOff").is_none());
        let initial_config_owners = Rc::strong_count(&config_options);

        config_options.replace_options(vec![
            fast_mode.clone(),
            acp::SessionConfigOption::boolean("web-search", "Web Search", false),
            acp::SessionConfigOption::select(
                "scope",
                "Scope",
                "choice-0",
                (0..PICKER_THRESHOLD)
                    .map(|index| {
                        acp::SessionConfigSelectOption::new(
                            format!("choice-{index}"),
                            format!("Choice {index}"),
                        )
                    })
                    .collect::<Vec<_>>(),
            )
            .description("| Scope |\n| --- |\n| Folders the agent can see |"),
        ]);
        cx.run_until_parked();

        let overflow = cx
            .debug_bounds("ICON-Filter")
            .expect("Agent Options button");
        cx.simulate_click(overflow.center(), Modifiers::default());
        draw_menu_frames(cx);
        let boolean = cx
            .debug_bounds("MENU_ITEM-Web Search")
            .expect("overflow boolean row");
        cx.simulate_click(boolean.center(), Modifiers::default());
        cx.run_until_parked();

        cx.simulate_click(overflow.center(), Modifiers::default());
        draw_menu_frames(cx);
        assert!(cx.update(|window, cx| view.read(cx).overflow_menu.is_focused(window, cx)));
        cx.dispatch_action(menu::SelectLast);
        cx.dispatch_action(menu::Confirm);
        draw_menu_frames(cx);
        cx.run_until_parked();
        assert!(cx.debug_bounds("config-option-description").is_some());
        assert!(
            cx.debug_bounds("markdown_table").is_some(),
            "option description renders as Markdown"
        );
        cx.simulate_input("Choice 4");
        cx.dispatch_action(menu::Confirm);
        cx.run_until_parked();

        assert_eq!(
            config_options.set_values.borrow().as_slice(),
            &[
                (
                    "web-search".into(),
                    acp::SessionConfigOptionValue::boolean(true)
                ),
                (
                    "scope".into(),
                    acp::SessionConfigOptionValue::id("choice-4")
                ),
            ]
        );
        assert_eq!(
            agent_server.saved_defaults.lock().as_slice(),
            &[
                (
                    "web-search".into(),
                    Some(AgentConfigOptionValue::Boolean(true))
                ),
                (
                    "scope".into(),
                    Some(AgentConfigOptionValue::ValueId("choice-4".into()))
                ),
            ]
        );

        cx.simulate_click(overflow.center(), Modifiers::default());
        draw_menu_frames(cx);
        assert!(cx.update(|window, cx| view.read(cx).overflow_menu.is_focused(window, cx)));
        cx.dispatch_action(menu::SelectLast);
        cx.dispatch_action(menu::Confirm);
        draw_menu_frames(cx);
        assert!(cx.update(|window, cx| {
            let menu = &view.read(cx).overflow_menu;
            menu.is_deployed() && !menu.is_focused(window, cx) && window.focused(cx).is_some()
        }));
        config_options.replace_options(vec![fast_mode]);
        cx.run_until_parked();
        draw_menu_frames(cx);
        assert!(cx.debug_bounds("ICON-Filter").is_none());
        assert_eq!(
            Rc::strong_count(&config_options),
            initial_config_owners,
            "removing options must also release the open overflow menu and its picker"
        );
    }

    fn option_names(options: Vec<ConfigOptionValue>) -> Vec<String> {
        options.into_iter().map(|option| option.name).collect()
    }

    #[gpui::test]
    async fn config_option_search_matches_all_searchable_fields(executor: BackgroundExecutor) {
        let options = vec![
            ConfigOptionValue {
                value: acp::SessionConfigValueId::new("openai/gpt-5.6-sol"),
                name: "GPT-5.6 Sol".to_string(),
                description: Some("Flagship reasoning model".to_string()),
                group: Some("OpenAI".to_string()),
            },
            ConfigOptionValue {
                value: acp::SessionConfigValueId::new("anthropic/claude-sonnet-4"),
                name: "Claude Sonnet 4".to_string(),
                description: None,
                group: Some("Anthropic".to_string()),
            },
        ];

        for query in [
            "GPT 5.6",
            "GPT-5.6",
            "gpt5.6 sol",
            "openai",
            "openai/gpt-5.6-sol",
            "flagship",
            "openai reasoning",
        ] {
            assert_eq!(
                option_names(fuzzy_search_options(options.clone(), query, executor.clone()).await),
                ["GPT-5.6 Sol"],
                "query {query:?} should match the GPT model",
            );
        }
    }

    #[gpui::test]
    async fn config_option_search_ranks_names_before_metadata(executor: BackgroundExecutor) {
        let options = vec![
            ConfigOptionValue {
                value: acp::SessionConfigValueId::new("reasoner"),
                name: "Reasoner".to_string(),
                description: Some("High reasoning effort".to_string()),
                group: None,
            },
            ConfigOptionValue {
                value: acp::SessionConfigValueId::new("xhigh"),
                name: "Extra High".to_string(),
                description: None,
                group: None,
            },
            ConfigOptionValue {
                value: acp::SessionConfigValueId::new("high"),
                name: "High".to_string(),
                description: Some(
                    "High effort with advanced reasoning for complex tasks.".to_string(),
                ),
                group: None,
            },
        ];

        assert_eq!(
            option_names(fuzzy_search_options(options, "high", executor).await),
            ["High", "Extra High", "Reasoner"],
        );
    }

    #[gpui::test]
    async fn config_option_search_preserves_name_order_with_different_metadata(
        executor: BackgroundExecutor,
    ) {
        let options = vec![
            ConfigOptionValue {
                value: acp::SessionConfigValueId::new("model-a"),
                name: "Model A".to_string(),
                description: Some("Advanced reasoning for complex tasks".to_string()),
                group: Some("Provider A".to_string()),
            },
            ConfigOptionValue {
                value: acp::SessionConfigValueId::new("b"),
                name: "Model B".to_string(),
                description: None,
                group: None,
            },
        ];

        assert_eq!(
            option_names(fuzzy_search_options(options, "model", executor).await),
            ["Model A", "Model B"],
        );
    }

    #[gpui::test]
    async fn config_option_search_returns_more_than_one_hundred_matches(
        executor: BackgroundExecutor,
    ) {
        let options = (0..101)
            .map(|index| ConfigOptionValue {
                value: acp::SessionConfigValueId::new(format!("model-{index}")),
                name: format!("Model {index}"),
                description: None,
                group: None,
            })
            .collect::<Vec<_>>();

        assert_eq!(
            fuzzy_search_options(options, "model", executor).await.len(),
            101
        );
    }

    #[gpui::test]
    fn config_defaults_wait_for_authoritative_response(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        for boolean in [false, true] {
            let agent_server = Rc::new(TestAgentServer::default());
            let offered = if boolean {
                acp::SessionConfigOption::boolean("config", "Config", false)
            } else {
                acp::SessionConfigOption::select(
                    "config",
                    "Config",
                    "auto",
                    vec![
                        acp::SessionConfigSelectOption::new("auto", "Auto"),
                        acp::SessionConfigSelectOption::new("manual", "Manual"),
                    ],
                )
            }
            .category(acp::SessionConfigOptionCategory::ModelConfig);
            let config_options = Rc::new(TestSessionConfigOptions::new(vec![offered.clone()]));
            let _updates = config_options.updates.borrow().receiver();
            let fs: Arc<dyn Fs> = FakeFs::new(cx.executor());
            let view = cx.update(|window, cx| {
                cx.new(|cx| {
                    ConfigOptionsView::new(
                        config_options.clone(),
                        agent_server.clone(),
                        fs,
                        window,
                        cx,
                    )
                })
            });
            let rejected = config_options.defer_next_response();
            view.update_in(cx, |view, window, cx| {
                assert!(view.cycle_category_option(
                    acp::SessionConfigOptionCategory::ModelConfig,
                    false,
                    window,
                    cx
                ));
            });
            assert!(
                agent_server.saved_defaults.lock().is_empty(),
                "do not persist before acceptance"
            );
            rejected
                .send(Err(anyhow::anyhow!("rejected")))
                .expect("config response");
            cx.run_until_parked();
            assert!(
                agent_server.saved_defaults.lock().is_empty(),
                "rejection preserves preferences"
            );

            let accepted = config_options.defer_next_response();
            view.update_in(cx, |view, window, cx| {
                assert!(view.cycle_category_option(
                    acp::SessionConfigOptionCategory::ModelConfig,
                    false,
                    window,
                    cx
                ));
            });
            config_options.replace_options(vec![offered.clone()]);
            accepted
                .send(Ok(vec![offered]))
                .expect("authoritative response");
            cx.run_until_parked();
            let expected = if boolean {
                AgentConfigOptionValue::Boolean(false)
            } else {
                AgentConfigOptionValue::ValueId("auto".into())
            };
            assert_eq!(
                agent_server.saved_defaults.lock().as_slice(),
                &[("config".into(), Some(expected))]
            );

            let removed = config_options.defer_next_response();
            view.update_in(cx, |view, window, cx| {
                assert!(view.cycle_category_option(
                    acp::SessionConfigOptionCategory::ModelConfig,
                    false,
                    window,
                    cx
                ));
            });
            config_options.replace_options(Vec::new());
            removed.send(Ok(Vec::new())).expect("option removed");
            cx.run_until_parked();
            assert_eq!(
                agent_server.saved_defaults.lock().len(),
                1,
                "do not save an absent option"
            );
        }
    }

    #[gpui::test]
    fn cycling_preferred_config_option_saves_selected_value_as_default(cx: &mut TestAppContext) {
        cx.update(init_test_ui);
        let agent_server = Rc::new(TestAgentServer::default());
        let config_options = Rc::new(TestSessionConfigOptions::new(vec![
            acp::SessionConfigOption::boolean("extra_mode", "Extra Mode", false)
                .category(acp::SessionConfigOptionCategory::Mode),
            acp::SessionConfigOption::select(
                "mode",
                "Mode",
                "auto",
                vec![
                    acp::SessionConfigSelectOption::new("auto", "Auto"),
                    acp::SessionConfigSelectOption::new("manual", "Manual"),
                ],
            )
            .category(acp::SessionConfigOptionCategory::Mode),
        ]));
        let fs: Arc<dyn Fs> = FakeFs::new(cx.executor());
        let cx = cx.add_empty_window();

        cx.update(|window, cx| {
            let view = cx.new(|cx| {
                ConfigOptionsView::new(config_options.clone(), agent_server.clone(), fs, window, cx)
            });

            assert!(view.update(cx, |view, cx| {
                view.cycle_category_option(
                    acp::SessionConfigOptionCategory::Mode,
                    false,
                    window,
                    cx,
                )
            }));
        });
        cx.run_until_parked();

        assert_eq!(
            agent_server.saved_defaults.lock().as_slice(),
            &[(
                "mode".to_string(),
                Some(AgentConfigOptionValue::ValueId("manual".to_string()))
            )]
        );
        assert_eq!(
            config_options.set_values.borrow().as_slice(),
            &[(
                "mode".to_string(),
                acp::SessionConfigOptionValue::id("manual")
            )]
        );
    }

    #[gpui::test]
    fn cycling_category_falls_back_to_boolean_if_it_has_no_selector(cx: &mut TestAppContext) {
        let agent_server = Rc::new(TestAgentServer::default());
        let config_options = Rc::new(TestSessionConfigOptions::new(vec![
            acp::SessionConfigOption::boolean("web_search", "Web Search", false)
                .category(acp::SessionConfigOptionCategory::ThoughtLevel),
        ]));
        let fs: Arc<dyn Fs> = FakeFs::new(cx.executor());
        let cx = cx.add_empty_window();

        cx.update(|window, cx| {
            let view = cx.new(|cx| {
                ConfigOptionsView::new(config_options.clone(), agent_server.clone(), fs, window, cx)
            });

            assert!(view.update(cx, |view, cx| {
                view.cycle_category_option(
                    acp::SessionConfigOptionCategory::ThoughtLevel,
                    false,
                    window,
                    cx,
                )
            }));
        });
        cx.run_until_parked();

        assert_eq!(
            agent_server.saved_defaults.lock().as_slice(),
            &[(
                "web_search".to_string(),
                Some(AgentConfigOptionValue::Boolean(true))
            )]
        );
        assert_eq!(
            config_options.set_values.borrow().as_slice(),
            &[(
                "web_search".to_string(),
                acp::SessionConfigOptionValue::boolean(true)
            )]
        );
    }

    #[gpui::test]
    fn toggling_fast_mode_uses_the_boolean_speed_option(cx: &mut TestAppContext) {
        let agent_server = Rc::new(TestAgentServer::default());
        let config_options = Rc::new(TestSessionConfigOptions::new(vec![
            acp::SessionConfigOption::select(
                "speed",
                "Speed",
                "standard",
                vec![acp::SessionConfigSelectOption::new("standard", "Standard")],
            )
            .category(acp::SessionConfigOptionCategory::Speed),
            acp::SessionConfigOption::boolean("web_search", "Web Search", false)
                .category(acp::SessionConfigOptionCategory::ModelConfig),
            acp::SessionConfigOption::boolean("fast_mode", "Fast Mode", false)
                .category(acp::SessionConfigOptionCategory::Speed),
        ]));
        let fs: Arc<dyn Fs> = FakeFs::new(cx.executor());
        let cx = cx.add_empty_window();

        cx.update(|window, cx| {
            let view = cx.new(|cx| {
                ConfigOptionsView::new(config_options.clone(), agent_server.clone(), fs, window, cx)
            });
            view.update(cx, |view, cx| view.toggle_fast_mode(window, cx));
        });
        cx.run_until_parked();

        assert_eq!(
            agent_server.saved_defaults.lock().as_slice(),
            &[(
                "fast_mode".to_string(),
                Some(AgentConfigOptionValue::Boolean(true))
            )]
        );
        assert_eq!(
            config_options.set_values.borrow().as_slice(),
            &[(
                "fast_mode".to_string(),
                acp::SessionConfigOptionValue::boolean(true)
            )]
        );
    }

    #[gpui::test]
    fn toggling_category_picker_without_select_config_option_is_unhandled(cx: &mut TestAppContext) {
        let agent_server = Rc::new(TestAgentServer::default());
        let config_options = Rc::new(TestSessionConfigOptions::new(vec![
            acp::SessionConfigOption::boolean("web_search", "Web Search", false)
                .category(acp::SessionConfigOptionCategory::Model),
        ]));
        let fs: Arc<dyn Fs> = FakeFs::new(cx.executor());
        let cx = cx.add_empty_window();
        let view = cx.update({
            move |window, cx| {
                let config_options: Rc<dyn AgentSessionConfigOptions> = config_options;
                let agent_server: Rc<dyn AgentServer> = agent_server;
                cx.new(|cx| ConfigOptionsView::new(config_options, agent_server, fs, window, cx))
            }
        });

        let handled = cx.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.toggle_category_picker(acp::SessionConfigOptionCategory::Model, window, cx)
            })
        });

        assert!(!handled);
    }

    #[gpui::test]
    fn unknown_config_options_survive_live_selector_updates(cx: &mut TestAppContext) {
        cx.update(init_test_ui);
        let category = acp::SessionConfigOptionCategory::Mode;
        let unknown = acp::SessionConfigOption::new(
            "mode",
            "Mode",
            acp::SessionConfigKind::Other(acp::OtherSessionConfigKind::new(
                "_future",
                agent_client_protocol::schema::IndexMap::from([(
                    "currentValue".to_string(),
                    serde_json::json!({"opaque": [1, true]}),
                )]),
            )),
        )
        .category(category.clone());
        let config_options = Rc::new(TestSessionConfigOptions::new(vec![unknown.clone()]));
        let agent_server = Rc::new(TestAgentServer::default());
        let fs: Arc<dyn Fs> = FakeFs::new(cx.executor());
        let cx = cx.add_empty_window();
        let view = cx.update(|window, cx| {
            let config_options: Rc<dyn AgentSessionConfigOptions> = config_options.clone();
            let agent_server: Rc<dyn AgentServer> = agent_server.clone();
            cx.new(|cx| ConfigOptionsView::new(config_options, agent_server, fs, window, cx))
        });
        cx.update(|window, cx| {
            view.update(cx, |view, cx| {
                assert!(view.selectors.is_empty());
                assert!(!view.has_overflow);
                assert!(!view.toggle_category_picker(category.clone(), window, cx));
                assert!(!view.cycle_category_option(category.clone(), false, window, cx));
            });
        });
        assert_eq!(config_options.config_options(), vec![unknown.clone()]);

        config_options.replace_options(vec![
            acp::SessionConfigOption::select(
                "mode",
                "Mode",
                "auto",
                vec![
                    acp::SessionConfigSelectOption::new("auto", "Auto"),
                    acp::SessionConfigSelectOption::new("manual", "Manual"),
                ],
            )
            .category(category.clone()),
        ]);
        cx.run_until_parked();
        let selector = cx.update(|window, cx| {
            view.update(cx, |view, cx| {
                assert_eq!(view.selectors.len(), 1);
                assert!(view.toggle_category_picker(category.clone(), window, cx));
                assert!(view.cycle_category_option(category.clone(), false, window, cx));
                view.selectors.first().expect("select control").clone()
            })
        });
        let picker = cx.update(|_, cx| selector.read(cx).picker.clone().expect("select picker"));

        config_options.replace_options(vec![unknown.clone()]);
        cx.run_until_parked();
        cx.update(|window, cx| {
            view.update(cx, |view, cx| {
                assert!(view.selectors.is_empty());
                assert!(!view.toggle_category_picker(category.clone(), window, cx));
                assert!(!view.cycle_category_option(category.clone(), false, window, cx));
            });
            assert!(!selector.update(cx, |selector, cx| selector.toggle_picker(window, cx)));
            picker.update(cx, |picker, cx| {
                assert!(!picker.delegate.can_select(0, window, cx));
                picker.delegate.confirm(false, window, cx);
            });
        });
        assert_eq!(config_options.config_options(), vec![unknown]);
        assert_eq!(
            config_options.set_values.borrow().as_slice(),
            &[(
                "mode".to_string(),
                acp::SessionConfigOptionValue::id("manual")
            )]
        );
        assert_eq!(
            agent_server.saved_defaults.lock().as_slice(),
            &[(
                "mode".to_string(),
                Some(AgentConfigOptionValue::ValueId("manual".to_string()))
            )]
        );
    }

    #[gpui::test]
    async fn read_only_config_options_do_not_set_values_or_defaults(cx: &mut TestAppContext) {
        let agent_server = Rc::new(TestAgentServer::default());
        let config_options = Rc::new(TestSessionConfigOptions {
            read_only: true,
            ..TestSessionConfigOptions::new(vec![
                acp::SessionConfigOption::select(
                    "model",
                    "Model",
                    "child",
                    vec![acp::SessionConfigSelectOption::new("child", "Child model")],
                )
                .category(acp::SessionConfigOptionCategory::Model),
                acp::SessionConfigOption::boolean("fast", "Fast", true)
                    .category(acp::SessionConfigOptionCategory::Speed),
            ])
        });
        let fs: Arc<dyn Fs> = FakeFs::new(cx.executor());
        let cx = cx.add_empty_window();
        let view = cx.update(|window, cx| {
            cx.new(|cx| {
                ConfigOptionsView::new(
                    config_options.clone(),
                    agent_server.clone(),
                    fs.clone(),
                    window,
                    cx,
                )
            })
        });
        cx.update(|window, cx| {
            view.update(cx, |view, cx| {
                assert_eq!(view.selectors.len(), 2);
                assert!(!view.has_overflow);
                assert!(!view.toggle_category_picker(
                    acp::SessionConfigOptionCategory::Model,
                    window,
                    cx,
                ));
                for category in [
                    acp::SessionConfigOptionCategory::Model,
                    acp::SessionConfigOptionCategory::Speed,
                ] {
                    assert!(!view.cycle_category_option(category, false, window, cx));
                }
                view.toggle_fast_mode(window, cx);
            });
        });
        let error = cx
            .update(|window, cx| {
                set_config_option_and_default(
                    config_options.clone(),
                    agent_server.clone(),
                    "fast".into(),
                    acp::SessionConfigOptionValue::boolean(false),
                    fs,
                    window,
                    cx,
                )
            })
            .await
            .expect_err("even a stale picker cannot set a read-only value");
        assert!(error.to_string().contains("read-only"));
        assert!(config_options.set_values.borrow().is_empty());
        assert!(agent_server.saved_defaults.lock().is_empty());

        config_options.replace_options(vec![acp::SessionConfigOption::boolean(
            "fast", "Fast", false,
        )]);
        cx.run_until_parked();
        view.read_with(cx, |view, cx| {
            assert_eq!(view.selectors.len(), 1);
            assert!(matches!(
                view.selectors.first().expect("updated selector").read(cx).current_option()
                    .expect("updated option").kind,
                acp::SessionConfigKind::Boolean(boolean) if !boolean.current_value
            ));
        });
    }

    fn init_test_ui(cx: &mut App) {
        let settings_store = SettingsStore::test(cx);
        cx.set_global(settings_store);
        theme_settings::init(theme::LoadThemes::JustBase, cx);
        editor::init(cx);
    }

    fn draw_menu_frames(cx: &mut VisualTestContext) {
        for _ in 0..3 {
            cx.update(|window, cx| {
                window.simulate_next_frame(cx);
                window.draw(cx).clear(cx);
            });
        }
    }

    struct TestConfigComposer {
        options: Entity<ConfigOptionsView>,
    }

    impl Render for TestConfigComposer {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            h_flex()
                .w_full()
                .justify_between()
                .child(h_flex().children(self.options.read(cx).response_controls(cx)))
                .child(
                    h_flex()
                        .debug_selector(|| "model-controls".into())
                        .child(self.options.clone()),
                )
        }
    }

    #[derive(Default)]
    struct TestAgentServer {
        id: Option<AgentId>,
        saved_defaults: Arc<Mutex<Vec<(String, Option<AgentConfigOptionValue>)>>>,
    }

    impl AgentServer for TestAgentServer {
        fn logo(&self) -> IconName {
            IconName::LumaAssistant
        }

        fn agent_id(&self) -> AgentId {
            self.id
                .clone()
                .unwrap_or_else(|| AgentId::new("test-agent"))
        }

        fn connect(
            &self,
            _delegate: agent_servers::AgentServerDelegate,
            _project: Entity<Project>,
            _cx: &mut App,
        ) -> Task<anyhow::Result<Rc<dyn AgentConnection>>> {
            Task::ready(Err(anyhow::anyhow!("test agent server cannot connect")))
        }

        fn into_any(self: Rc<Self>) -> Rc<dyn Any> {
            self
        }

        fn set_default_config_option(
            &self,
            config_id: &str,
            value: Option<AgentConfigOptionValue>,
            _fs: Arc<dyn Fs>,
            _cx: &mut App,
        ) {
            self.saved_defaults
                .lock()
                .push((config_id.to_string(), value));
        }
    }

    struct TestSessionConfigOptions {
        read_only: bool,
        options: RefCell<Vec<acp::SessionConfigOption>>,
        set_values: RefCell<Vec<(String, acp::SessionConfigOptionValue)>>,
        updates: RefCell<watch::Sender<()>>,
        next_response: RefCell<
            Option<
                futures::channel::oneshot::Receiver<anyhow::Result<Vec<acp::SessionConfigOption>>>,
            >,
        >,
    }

    impl TestSessionConfigOptions {
        fn new(options: Vec<acp::SessionConfigOption>) -> Self {
            Self {
                read_only: false,
                options: RefCell::new(options),
                set_values: RefCell::new(Vec::new()),
                updates: RefCell::new(watch::channel(()).0),
                next_response: RefCell::new(None),
            }
        }

        fn defer_next_response(
            &self,
        ) -> futures::channel::oneshot::Sender<anyhow::Result<Vec<acp::SessionConfigOption>>>
        {
            let (sender, receiver) = futures::channel::oneshot::channel();
            assert!(self.next_response.borrow_mut().replace(receiver).is_none());
            sender
        }

        fn replace_options(&self, options: Vec<acp::SessionConfigOption>) {
            *self.options.borrow_mut() = options;
            self.updates.borrow_mut().send(()).expect("config watcher");
        }
    }

    impl AgentSessionConfigOptions for TestSessionConfigOptions {
        fn description_format(&self) -> acp_thread::AgentDescriptionFormat {
            acp_thread::AgentDescriptionFormat::Markdown
        }

        fn config_options(&self) -> Vec<acp::SessionConfigOption> {
            self.options.borrow().clone()
        }

        fn is_read_only(&self) -> bool {
            self.read_only
        }

        fn set_config_option(
            &self,
            config_id: acp::SessionConfigId,
            value: acp::SessionConfigOptionValue,
            cx: &mut App,
        ) -> Task<anyhow::Result<Vec<acp::SessionConfigOption>>> {
            self.set_values
                .borrow_mut()
                .push((config_id.0.to_string(), value.clone()));

            if let Some(response) = self.next_response.borrow_mut().take() {
                return cx.spawn(async move |_| response.await?);
            }
            let options = {
                let mut options = self.options.borrow_mut();
                if let Some(option) = options
                    .iter_mut()
                    .find(|option| option.config_id == config_id)
                {
                    match (&mut option.kind, value) {
                        (
                            acp::SessionConfigKind::Select(select),
                            acp::SessionConfigOptionValue::Id { value },
                        ) => {
                            select.current_value = value;
                        }
                        (
                            acp::SessionConfigKind::Boolean(boolean),
                            acp::SessionConfigOptionValue::Boolean { value },
                        ) => {
                            boolean.current_value = value;
                        }
                        _ => {}
                    }
                }
                options.clone()
            };

            self.updates.borrow_mut().send(()).expect("config watcher");
            Task::ready(Ok(options))
        }

        fn watch(&self, _cx: &mut App) -> Option<watch::Receiver<()>> {
            Some(self.updates.borrow().receiver())
        }
    }
}
