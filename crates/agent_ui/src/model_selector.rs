use std::{rc::Rc, sync::Arc};

use acp_thread::{
    AgentModelIcon, AgentModelId, AgentModelInfo, AgentModelList, AgentModelSelector,
};

use anyhow::Result;
use collections::{HashMap, HashSet, IndexMap};
use futures::FutureExt;
use fuzzy_nucleo::StringMatchCandidate;
use gpui::{
    Action, AsyncWindowContext, BackgroundExecutor, DismissEvent, FocusHandle, Subscription, Task,
    TaskExt, WeakEntity,
};
use itertools::{Either, Itertools};
use picker::{Picker, PickerDelegate};
use settings::SettingsStore;
use ui::{DocumentationAside, IntoElement, prelude::*};
use util::ResultExt;
use zed_actions::agent::OpenSettings;

use crate::model_search;
use crate::ui::{
    ModelSelectorFooter, ModelSelectorHeader, ModelSelectorListItem, documentation_aside_side,
};

pub type ModelSelector = Picker<ModelPickerDelegate>;

pub fn acp_model_selector(
    selector: Rc<dyn AgentModelSelector>,
    focus_handle: FocusHandle,
    window: &mut Window,
    cx: &mut Context<ModelSelector>,
) -> ModelSelector {
    let delegate = ModelPickerDelegate::new(selector, focus_handle, window, cx);
    Picker::list(delegate, window, cx)
        .show_scrollbar(true)
        .initial_width(rems(23.))
}

enum ModelPickerEntry {
    Separator(SharedString),
    Model {
        info: AgentModelInfo,
        is_favorite: bool,
        source: Option<SharedString>,
    },
}

pub struct ModelPickerDelegate {
    selector: Rc<dyn AgentModelSelector>,
    filtered_entries: Vec<ModelPickerEntry>,
    models: Option<AgentModelList>,
    model_groups: HashMap<AgentModelId, SharedString>,
    load_failed: bool,
    selected_index: usize,
    selected_description: Option<(usize, SharedString)>,
    selected_model: Option<AgentModelInfo>,
    favorites: HashSet<AgentModelId>,
    _refresh_models_task: Task<()>,
    _refresh_selected_model_task: Task<()>,
    _settings_subscription: Subscription,
    focus_handle: FocusHandle,
}

impl ModelPickerDelegate {
    fn new(
        selector: Rc<dyn AgentModelSelector>,
        focus_handle: FocusHandle,
        window: &mut Window,
        cx: &mut Context<ModelSelector>,
    ) -> Self {
        let rx = selector.watch(cx);
        let refresh_models_task = {
            cx.spawn_in(window, {
                async move |this, cx| {
                    async fn refresh(
                        this: &WeakEntity<Picker<ModelPickerDelegate>>,
                        cx: &mut AsyncWindowContext,
                    ) -> Result<()> {
                        let (models_task, selected_model_task) = this.update(cx, |this, cx| {
                            (
                                this.delegate.selector.list_models(cx),
                                this.delegate.selector.selected_model(cx),
                            )
                        })?;

                        let (models, selected_model) =
                            futures::join!(models_task, selected_model_task);

                        this.update_in(cx, |this, window, cx| {
                            this.delegate.load_failed = models.is_err();
                            this.delegate.model_groups = model_groups(models.as_ref().ok());
                            this.delegate.models = models.ok();
                            this.delegate.selected_model = selected_model.ok();
                            this.refresh(window, cx)
                        })
                    }

                    refresh(&this, cx).await.log_err();
                    if let Some(mut rx) = rx {
                        while let Ok(()) = rx.recv().await {
                            refresh(&this, cx).await.log_err();
                        }
                    }
                }
            })
        };

        let selector_for_subscription = selector.clone();
        let settings_subscription =
            cx.observe_global_in::<SettingsStore>(window, move |picker, window, cx| {
                // Only refresh if the favorites actually changed to avoid redundant work
                // when other settings are modified (e.g., user editing settings.json)
                let new_favorites = selector_for_subscription.favorite_model_ids(cx);
                if new_favorites != picker.delegate.favorites {
                    picker.delegate.favorites = new_favorites;
                    picker.refresh(window, cx);
                }
            });
        let favorites = selector.favorite_model_ids(cx);

        Self {
            selector,
            filtered_entries: Vec::new(),
            models: None,
            model_groups: HashMap::default(),
            load_failed: false,
            selected_model: None,
            selected_index: 0,
            selected_description: None,
            favorites,
            _refresh_models_task: refresh_models_task,
            _refresh_selected_model_task: Task::ready(()),
            _settings_subscription: settings_subscription,
            focus_handle,
        }
    }

    pub fn active_model(&self) -> Option<&AgentModelInfo> {
        self.selected_model.as_ref()
    }

    pub fn refresh_selected_model(&mut self, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let selected_model = self.selector.selected_model(cx);
        // Replacing the task drops a refresh that is still waiting, so an older
        // one can't land after a newer one.
        self._refresh_selected_model_task = cx.spawn_in(window, async move |this, cx| {
            let selected_model = selected_model.await.ok();
            this.update_in(cx, |this, window, cx| {
                let delegate = &mut this.delegate;
                let model_changed = delegate.selected_model.as_ref().map(|model| &model.id)
                    != selected_model.as_ref().map(|model| &model.id);
                delegate.selected_model = selected_model;
                // The highlighted row is what Enter picks, so it has to follow the
                // model, and be in view when the picker opens again.
                if model_changed && let Some(index) = delegate.selected_model_index() {
                    this.set_selected_index(index, None, true, window, cx);
                }
                cx.notify();
            })
            .ok();
        });
    }

    fn selected_model_index(&self) -> Option<usize> {
        let selected_model = self.selected_model.as_ref()?;
        self.filtered_entries.iter().position(|entry| {
            matches!(entry, ModelPickerEntry::Model { info: model_info, .. } if model_info.id == selected_model.id)
        })
    }

    pub fn favorites_count(&self) -> usize {
        self.models.as_ref().map_or(0, |models| {
            favorite_models(models, &self.favorites)
                .filter(|model| model.disabled.is_none())
                .count()
        })
    }

    pub fn cycle_favorite_models(&mut self, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let Some(models) = &self.models else { return };
        let favorites = favorite_models(models, &self.favorites).collect_vec();
        let start = self
            .active_model()
            .and_then(|active| favorites.iter().position(|model| active.id == model.id))
            .map_or(0, |index| index + 1);
        let Some(next_model) = favorites
            .iter()
            .copied()
            .cycle()
            .skip(start)
            .take(favorites.len())
            .find(|model| model.disabled.is_none())
            .cloned()
        else {
            return;
        };

        self.selector
            .select_model(next_model.id.clone(), cx)
            .detach_and_log_err(cx);

        self.selected_model = Some(next_model);

        // Keep the picker selection aligned with the newly-selected model
        if let Some(new_index) = self.selected_model_index() {
            self.set_selected_index(new_index, window, cx);
        } else {
            cx.notify();
        }
    }
}

impl PickerDelegate for ModelPickerDelegate {
    type ListItem = AnyElement;

    fn name() -> &'static str {
        "model selector"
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
            Some(ModelPickerEntry::Model { .. }) => true,
            Some(ModelPickerEntry::Separator(_)) | None => false,
        }
    }

    fn placeholder_text(&self, _window: &mut Window, _cx: &mut App) -> Arc<str> {
        ui::t("Select a model…").into()
    }

    fn no_matches_text(&self, _window: &mut Window, _cx: &mut App) -> Option<SharedString> {
        let text = match &self.models {
            None if self.load_failed => ui::t("Models unavailable"),
            None => ui::t("Loading models…"),
            Some(models) if models.is_empty() => ui::t("No models available"),
            Some(_) => ui::t("No matches"),
        };
        Some(text.into())
    }

    fn update_matches(
        &mut self,
        query: String,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        let favorites = self.favorites.clone();

        cx.spawn_in(window, async move |this, cx| {
            let filtered_models = match this
                .read_with(cx, |this, cx| {
                    this.delegate.models.clone().map(move |models| {
                        fuzzy_search(models, query, cx.background_executor().clone())
                    })
                })
                .ok()
                .flatten()
            {
                Some(task) => task.await,
                None => AgentModelList::Flat(vec![]),
            };

            this.update_in(cx, |this, window, cx| {
                this.delegate.filtered_entries = info_list_to_picker_entries(
                    filtered_models,
                    &favorites,
                    &this.delegate.model_groups,
                );
                let new_index = this.delegate.selected_model_index().unwrap_or(0);
                this.set_selected_index(new_index, Some(picker::Direction::Down), true, window, cx);
                cx.notify();
            })
            .ok();
        })
    }

    fn confirm(&mut self, secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        if let Some(ModelPickerEntry::Model {
            info: model_info, ..
        }) = self.filtered_entries.get(self.selected_index)
            && model_info.disabled.is_none()
        {
            if secondary {
                self.selector.mark_thread_only(cx);
            }
            self.selector
                .select_model(model_info.id.clone(), cx)
                .detach_and_log_err(cx);
            self.selected_model = Some(model_info.clone());
            let current_index = self.selected_index;
            self.set_selected_index(current_index, window, cx);

            cx.emit(DismissEvent);
        }
    }

    fn dismissed(&mut self, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        cx.defer_in(window, |picker, window, cx| {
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
            ModelPickerEntry::Separator(title) => {
                let title = if title == "Recommended" {
                    ui::t("Recommended").into()
                } else {
                    title.clone()
                };
                Some(ModelSelectorHeader::new(title, ix > 0).into_any_element())
            }
            ModelPickerEntry::Model {
                info: model_info,
                is_favorite,
                source,
            } => {
                let is_selected = self
                    .active_model()
                    .is_some_and(|active| active.id == model_info.id);
                let provider = self.model_groups.get(&model_info.id);
                let description = model_info.description.as_ref().filter(|text| {
                    !text.trim().is_empty()
                        && !provider.is_some_and(|provider| {
                            provider.trim().eq_ignore_ascii_case(text.trim())
                        })
                });
                let subtitle = match (source, description) {
                    (Some(source), Some(description)) => {
                        Some(format!("{source} · {description}").into())
                    }
                    (Some(source), None) => Some(source.clone()),
                    (None, Some(description)) => Some(description.clone()),
                    (None, None) => (provider.is_none()
                        && !model_info
                            .id
                            .as_str()
                            .eq_ignore_ascii_case(&model_info.name))
                    .then(|| model_info.id.to_string().into()),
                };

                let is_favorite = *is_favorite;
                let handle_action_click = {
                    let model_id = model_info.id.clone();
                    let selector = self.selector.clone();

                    cx.listener(move |_, _, _, cx| {
                        selector.toggle_favorite_model(model_id.clone(), !is_favorite, cx);
                    })
                };

                let model_cost = model_info.cost.clone();

                Some(
                    div()
                        .id(("model-picker-menu-child", ix))
                        .when_some(description.cloned(), |this, description| {
                            this.on_hover(cx.listener(move |menu, hovered, _, cx| {
                                if *hovered {
                                    menu.delegate.selected_description =
                                        Some((ix, description.clone()));
                                } else if matches!(menu.delegate.selected_description, Some((id, _)) if id == ix) {
                                    menu.delegate.selected_description = None;
                                }
                                cx.notify();
                            }))
                        })
                        .child(
                            ModelSelectorListItem::new(ix, model_info.name.clone())
                                .map(|this| match &model_info.icon {
                                    Some(AgentModelIcon::Path(path)) => this.icon_path(path.clone()),
                                    Some(AgentModelIcon::Named(icon)) => this.icon(*icon),
                                    None => this,
                                })
                                .when_some(subtitle, |this, subtitle| this.description(subtitle))
                                .disabled(model_info.disabled.clone())
                                .is_selected(is_selected)
                                .is_focused(selected)
                                .is_latest(model_info.is_latest)
                                .is_favorite(is_favorite)
                                .on_toggle_favorite(handle_action_click)
                                .cost_info(model_cost)
                        )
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

            let side = documentation_aside_side(cx);

            DocumentationAside::new(
                side,
                Rc::new(move |_| Label::new(description.clone()).into_any_element()),
            )
        })
    }

    fn documentation_aside_index(&self) -> Option<usize> {
        self.selected_description.as_ref().map(|(ix, _)| *ix)
    }

    fn render_footer(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) -> Option<AnyElement> {
        let focus_handle = self.focus_handle.clone();

        if !self.selector.should_render_footer() {
            return None;
        }

        let candidate = self
            .filtered_entries
            .get(self.selected_index)
            .and_then(|entry| {
                let ModelPickerEntry::Model { info: model, .. } = entry else {
                    return None;
                };
                Some(match &model.disabled {
                    Some(reason) => reason.0.clone(),
                    None => model.id.to_string().into(),
                })
            });
        Some(
            ModelSelectorFooter::new(OpenSettings.boxed_clone(), focus_handle)
                .when_some(candidate, |footer, detail| footer.detail(detail))
                .into_any_element(),
        )
    }
}

fn model_groups(models: Option<&AgentModelList>) -> HashMap<AgentModelId, SharedString> {
    let Some(AgentModelList::Grouped(groups)) = models else {
        return HashMap::default();
    };
    // The recommendation group can contain copies of models from several providers.
    groups
        .iter()
        .filter(|(name, _)| name.0 != "Recommended")
        .flat_map(|(group, models)| {
            models
                .iter()
                .map(|model| (model.id.clone(), group.0.clone()))
        })
        .collect()
}

fn favorite_models<'a>(
    models: &'a AgentModelList,
    favorites: &'a HashSet<AgentModelId>,
) -> impl Iterator<Item = &'a AgentModelInfo> {
    let models = match models {
        AgentModelList::Flat(list) => Either::Left(list.iter()),
        AgentModelList::Grouped(groups) => Either::Right(groups.values().flatten()),
    };
    models
        .filter(|model| favorites.contains(&model.id))
        .unique_by(|model| &model.id)
        .take(favorites.len())
}

fn info_list_to_picker_entries(
    model_list: AgentModelList,
    favorites: &HashSet<AgentModelId>,
    providers: &HashMap<AgentModelId, SharedString>,
) -> Vec<ModelPickerEntry> {
    let mut entries = Vec::new();
    let rows = |models: Vec<AgentModelInfo>| {
        let mixed = !models
            .iter()
            .map(|model| providers.get(&model.id))
            .all_equal();
        models.into_iter().map(move |info| ModelPickerEntry::Model {
            source: providers.get(&info.id).filter(|_| mixed).cloned(),
            is_favorite: favorites.contains(&info.id),
            info,
        })
    };
    let favorite_models = favorite_models(&model_list, favorites)
        .cloned()
        .collect_vec();
    let has_favorites = !favorite_models.is_empty();
    if has_favorites {
        entries.push(ModelPickerEntry::Separator(ui::t("Favorite").into()));
        entries.extend(rows(favorite_models));
    }

    match model_list {
        AgentModelList::Flat(list) => {
            if has_favorites {
                entries.push(ModelPickerEntry::Separator(ui::t("All").into()));
            }
            entries.extend(rows(list));
        }
        AgentModelList::Grouped(index_map) => {
            for (group_name, models) in index_map {
                entries.push(ModelPickerEntry::Separator(group_name.0));
                entries.extend(rows(models));
            }
        }
    }

    entries
}

async fn fuzzy_search(
    model_list: AgentModelList,
    query: String,
    executor: BackgroundExecutor,
) -> AgentModelList {
    async fn fuzzy_search_list(
        model_list: Vec<AgentModelInfo>,
        group_name: Option<SharedString>,
        query: &str,
        executor: BackgroundExecutor,
    ) -> Vec<AgentModelInfo> {
        model_search::search(model_list, query, executor, move |index, model| {
            (
                StringMatchCandidate::new(index, model.name.clone()),
                StringMatchCandidate::new(
                    index,
                    format!(
                        "{} {}",
                        model.name,
                        group_name.as_deref().unwrap_or_default()
                    ),
                ),
            )
        })
        .await
    }

    match model_list {
        AgentModelList::Flat(model_list) => {
            AgentModelList::Flat(fuzzy_search_list(model_list, None, &query, executor).await)
        }
        AgentModelList::Grouped(index_map) => {
            let groups =
                futures::future::join_all(index_map.into_iter().map(|(group_name, models)| {
                    fuzzy_search_list(models, Some(group_name.0.clone()), &query, executor.clone())
                        .map(|results| (group_name, results))
                }))
                .await;
            AgentModelList::Grouped(IndexMap::from_iter(
                groups
                    .into_iter()
                    .filter(|(_, results)| !results.is_empty()),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use gpui::{App, TestAppContext, VisualTestContext};
    use std::cell::{Cell, RefCell};

    use super::*;

    fn create_model_list(grouped_models: Vec<(&str, Vec<&str>)>) -> AgentModelList {
        AgentModelList::Grouped(IndexMap::from_iter(grouped_models.into_iter().map(
            |(group, models)| {
                (
                    acp_thread::AgentModelGroupName(group.to_string().into()),
                    models
                        .into_iter()
                        .map(|model| acp_thread::AgentModelInfo {
                            id: AgentModelId::new(model),
                            name: model.to_string().into(),
                            description: None,
                            icon: None,
                            is_latest: false,
                            disabled: None,
                            cost: None,
                        })
                        .collect::<Vec<_>>(),
                )
            },
        )))
    }

    fn assert_models_eq(result: AgentModelList, expected: Vec<(&str, Vec<&str>)>) {
        let AgentModelList::Grouped(groups) = result else {
            panic!("Expected LanguageModelInfoList::Grouped, got {:?}", result);
        };

        assert_eq!(
            groups.len(),
            expected.len(),
            "Number of groups doesn't match"
        );

        for (i, (expected_group, expected_models)) in expected.iter().enumerate() {
            let (actual_group, actual_models) = groups.get_index(i).unwrap();
            assert_eq!(
                actual_group.0.as_ref(),
                *expected_group,
                "Group at position {} doesn't match expected group",
                i
            );
            assert_eq!(
                actual_models.len(),
                expected_models.len(),
                "Number of models in group {} doesn't match",
                expected_group
            );

            for (j, expected_model_name) in expected_models.iter().enumerate() {
                assert_eq!(
                    actual_models[j].name, *expected_model_name,
                    "Model at position {} in group {} doesn't match expected model",
                    j, expected_group
                );
            }
        }
    }

    fn create_favorites(models: Vec<&str>) -> HashSet<AgentModelId> {
        models.into_iter().map(AgentModelId::new).collect()
    }

    fn entries_for_models(
        models: AgentModelList,
        favorites: &HashSet<AgentModelId>,
    ) -> Vec<ModelPickerEntry> {
        let groups = model_groups(Some(&models));
        info_list_to_picker_entries(models, favorites, &groups)
    }

    fn get_entry_model_ids(entries: &[ModelPickerEntry]) -> Vec<&str> {
        entries
            .iter()
            .filter_map(|entry| match entry {
                ModelPickerEntry::Model { info, .. } => Some(info.id.as_ref()),
                _ => None,
            })
            .collect()
    }

    #[gpui::test]
    fn disabled_favorites_cannot_be_applied_to_a_session(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
        });

        let mut selector = TestModelSelector::with_extra_models(1);
        let manual = selector.models.get_mut(1).expect("manual model");
        manual.disabled = Some(language_model::DisabledReason::new("Unavailable"));
        let selector = Rc::new(selector);
        let (picker, cx) = cx.add_window_view({
            let selector = selector.clone();
            move |window, cx| acp_model_selector(selector, cx.focus_handle(), window, cx)
        });
        cx.run_until_parked();
        let row = cx
            .debug_bounds("selector-row-1")
            .expect("unavailable model");
        cx.simulate_click(row.center(), gpui::Modifiers::default());
        cx.run_until_parked();

        picker.update_in(cx, |picker, window, cx| {
            let delegate = &mut picker.delegate;
            delegate.set_selected_index(1, window, cx);
            delegate.confirm(false, window, cx);
            delegate.confirm(true, window, cx);
            delegate.favorites = create_favorites(vec!["manual"]);
            delegate.cycle_favorite_models(window, cx);
            assert!(selector.selected_models.borrow().is_empty());
            assert_eq!(selector.thread_only_marks.get(), 0);
            assert_eq!(
                delegate.active_model().map(|model| model.id.as_ref()),
                Some("auto")
            );
            delegate.favorites = create_favorites(vec!["auto", "manual", "extra-0"]);
            assert_eq!(delegate.favorites_count(), 2);
            delegate.cycle_favorite_models(window, cx);
            delegate.cycle_favorite_models(window, cx);
            assert_eq!(
                selector.selected_models.borrow().as_slice(),
                &[AgentModelId::new("extra-0"), AgentModelId::new("auto")]
            );
        });
    }

    #[gpui::test]
    fn moving_to_a_candidate_and_favoriting_it_preserves_the_current_model(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
        });

        let mut selector = TestModelSelector::new();
        selector.models.first_mut().expect("auto model").description =
            Some("Updated metadata for the same model".into());
        let selector = Rc::new(selector);
        let (picker, cx) = cx.add_window_view({
            let selector = selector.clone();
            move |window, cx| acp_model_selector(selector, cx.focus_handle(), window, cx)
        });
        cx.run_until_parked();
        picker.update_in(cx, |picker, window, cx| {
            picker.set_selected_index(1, None, true, window, cx);
        });
        cx.run_until_parked();
        let current = cx
            .debug_bounds("selector-current-0")
            .expect("current check");
        let candidate = cx.debug_bounds("selector-row-1").expect("candidate");
        assert!(current.bottom() <= candidate.top());
        assert!(cx.debug_bounds("selector-current-1").is_none());

        let star = cx.debug_bounds("ICON-Star").expect("favorite action");
        assert!(candidate.contains(&star.center()));
        cx.simulate_click(star.center(), gpui::Modifiers::default());
        cx.run_until_parked();
        assert_eq!(
            selector.favorite_changes.borrow().as_slice(),
            &[(AgentModelId::new("manual"), true)]
        );
        assert!(selector.selected_models.borrow().is_empty());
    }

    #[test]
    fn recommendations_keep_the_provider_of_each_model() {
        let models = create_model_list(vec![
            ("Recommended", vec!["first/model", "second/model"]),
            ("First", vec!["first/model"]),
            ("Second", vec!["second/model"]),
        ]);
        let entries = entries_for_models(models.clone(), &create_favorites(vec!["first/model"]));
        let sources = entries
            .iter()
            .filter_map(|entry| match entry {
                ModelPickerEntry::Model { source, .. } => Some(source.as_deref()),
                ModelPickerEntry::Separator(_) => None,
            })
            .collect_vec();
        assert_eq!(sources, [None, Some("First"), Some("Second"), None, None]);
        let groups = model_groups(Some(&models));
        assert_eq!(
            groups
                .get(&AgentModelId::new("first/model"))
                .map(|group| group.as_ref()),
            Some("First")
        );
        assert_eq!(
            groups
                .get(&AgentModelId::new("second/model"))
                .map(|group| group.as_ref()),
            Some("Second")
        );
    }

    #[gpui::test]
    fn provider_rows_are_compact_without_losing_model_descriptions(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
        });

        let selector = Rc::new(TestModelSelector::new());
        let (picker, cx) = cx.add_window_view(move |window, cx| {
            acp_model_selector(selector, cx.focus_handle(), window, cx)
        });
        cx.run_until_parked();
        let provider = "ChatGPT Subscription";
        let mut models = create_model_list(vec![(
            provider,
            vec![
                "subscription/sol",
                "subscription/reasoner",
                "subscription/fast",
            ],
        )]);
        let AgentModelList::Grouped(groups) = &mut models else {
            panic!("expected grouped models");
        };
        let rows = groups.values_mut().next().expect("provider");
        rows.first_mut().expect("first model").name = "6.1 Sol".into();
        rows.get_mut(1).expect("second model").description = Some("In-depth reasoning".into());
        rows.get_mut(2).expect("third model").description = Some(provider.into());
        picker.update_in(cx, |picker, window, cx| {
            picker.delegate.model_groups = model_groups(Some(&models));
            picker.delegate.models = Some(models);
            picker.refresh(window, cx);
        });
        cx.run_until_parked();
        let compact = cx.debug_bounds("selector-row-1").expect("provider row");
        let described = cx.debug_bounds("selector-row-2").expect("described row");
        let repeated = cx
            .debug_bounds("selector-row-3")
            .expect("repeated provider row");
        assert!(compact.size.height < described.size.height);
        assert_eq!(compact.size.height, repeated.size.height);
    }

    #[gpui::test]
    fn language_model_picker_reflects_saved_favorites_without_a_provider_refresh(
        cx: &mut TestAppContext,
    ) {
        use gpui::UpdateGlobal as _;

        let model = cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            language_model::LanguageModelRegistry::test(cx).model("fake")
        });
        let cx = cx.add_empty_window();
        let picker = cx.new_window_entity(|window, cx| {
            language_model_selector::language_model_picker(
                |_| None,
                |_, _| {},
                |_, _, _| {},
                true,
                cx.focus_handle(),
                window,
                cx,
            )
        });
        cx.run_until_parked();
        picker.update_in(cx, |picker, window, cx| {
            picker.set_query("fake", window, cx)
        });
        cx.run_until_parked();
        for favorite in [true, false] {
            cx.update(|_, cx| {
                SettingsStore::update_global(cx, |store, cx| {
                    store.update_user_settings(cx, |settings| {
                        let agent = settings.agent.get_or_insert_default();
                        let selection = agent_settings::language_model_to_selection(&model, None);
                        if favorite {
                            agent.add_favorite_model(selection);
                        } else {
                            agent.remove_favorite_model(&selection);
                        }
                    });
                });
            });
            cx.run_until_parked();
            assert_eq!(
                picker.read_with(cx, |picker, _| picker.delegate.favorites_count()),
                usize::from(favorite)
            );
            assert_eq!(picker.read_with(cx, |picker, cx| picker.query(cx)), "fake");
        }
    }

    #[gpui::test]
    fn confirming_model_selects_it_and_secondary_makes_the_thread_thread_only(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
        });

        let model_selector = Rc::new(TestModelSelector::new());

        let window_handle = cx.add_window({
            let model_selector = model_selector.clone();
            move |window, cx| {
                let selector: Rc<dyn AgentModelSelector> = model_selector;
                acp_model_selector(selector, cx.focus_handle(), window, cx)
            }
        });
        cx.run_until_parked();

        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        for (secondary, expected_thread_only_marks) in [(false, 0), (true, 1)] {
            window_handle
                .update(&mut cx, |picker, window, cx| {
                    picker.delegate.set_selected_index(1, window, cx);
                    picker.delegate.confirm(secondary, window, cx);
                })
                .unwrap();

            assert_eq!(
                model_selector.selected_models.borrow_mut().split_off(0),
                [AgentModelId::new("manual")]
            );
            assert_eq!(
                model_selector.thread_only_marks.get(),
                expected_thread_only_marks
            );
        }
    }

    #[gpui::test]
    fn highlighted_row_follows_a_model_changed_outside_the_picker(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
        });

        // Enough models that the list has to scroll to show the last one.
        let model_selector = Rc::new(TestModelSelector::with_extra_models(100));
        let last_index = model_selector.models.len() - 1;

        let window_handle = cx.add_window({
            let model_selector = model_selector.clone();
            move |window, cx| {
                let selector: Rc<dyn AgentModelSelector> = model_selector;
                acp_model_selector(selector, cx.focus_handle(), window, cx)
            }
        });
        cx.run_until_parked();

        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        window_handle
            .update(&mut cx, |picker, window, cx| {
                picker.set_selected_index(last_index, None, true, window, cx);
                picker.delegate.confirm(false, window, cx);
            })
            .unwrap();
        cx.run_until_parked();
        window_handle
            .update(&mut cx, |picker, _window, _cx| {
                assert!(picker.logical_scroll_top_index() > 0);
            })
            .unwrap();

        *model_selector.selected_model.borrow_mut() = model_selector.models[0].clone();
        window_handle
            .update(&mut cx, |picker, window, cx| {
                picker.delegate.refresh_selected_model(window, cx);
            })
            .unwrap();
        cx.run_until_parked();

        window_handle
            .update(&mut cx, |picker, _window, _cx| {
                let delegate = &picker.delegate;
                assert_eq!(
                    delegate.active_model().map(|model| &model.id),
                    Some(&AgentModelId::new("auto"))
                );
                assert!(matches!(
                    delegate.filtered_entries.get(delegate.selected_index),
                    Some(ModelPickerEntry::Model { info: model, .. }) if model.id == AgentModelId::new("auto")
                ));
                assert_eq!(picker.logical_scroll_top_index(), 0);
            })
            .unwrap();
    }

    struct TestModelSelector {
        models: Vec<AgentModelInfo>,
        selected_model: RefCell<AgentModelInfo>,
        selected_models: RefCell<Vec<AgentModelId>>,
        favorite_changes: RefCell<Vec<(AgentModelId, bool)>>,
        thread_only_marks: Cell<usize>,
    }

    impl TestModelSelector {
        fn new() -> Self {
            Self::with_extra_models(0)
        }

        fn with_extra_models(count: usize) -> Self {
            let mut models = vec![
                AgentModelInfo {
                    id: AgentModelId::new("auto"),
                    name: "Auto".into(),
                    description: None,
                    icon: None,
                    is_latest: false,
                    disabled: None,
                    cost: None,
                },
                AgentModelInfo {
                    id: AgentModelId::new("manual"),
                    name: "Manual".into(),
                    description: None,
                    icon: None,
                    is_latest: false,
                    disabled: None,
                    cost: None,
                },
            ];
            models.extend((0..count).map(|index| AgentModelInfo {
                id: AgentModelId::new(format!("extra-{index}")),
                name: format!("Extra {index}").into(),
                description: None,
                icon: None,
                is_latest: false,
                disabled: None,
                cost: None,
            }));

            Self {
                selected_model: RefCell::new(models[0].clone()),
                models,
                selected_models: RefCell::new(Vec::new()),
                favorite_changes: RefCell::default(),
                thread_only_marks: Cell::new(0),
            }
        }
    }

    impl AgentModelSelector for TestModelSelector {
        fn toggle_favorite_model(&self, model_id: AgentModelId, favorite: bool, _: &App) {
            self.favorite_changes
                .borrow_mut()
                .push((model_id, favorite));
        }

        fn list_models(&self, _cx: &mut App) -> Task<Result<AgentModelList>> {
            Task::ready(Ok(AgentModelList::Flat(self.models.clone())))
        }

        fn select_model(&self, model_id: AgentModelId, _cx: &mut App) -> Task<Result<()>> {
            self.selected_models.borrow_mut().push(model_id.clone());
            if let Some(model) = self.models.iter().find(|model| model.id == model_id) {
                *self.selected_model.borrow_mut() = model.clone();
            }
            Task::ready(Ok(()))
        }

        fn mark_thread_only(&self, _cx: &mut App) {
            self.thread_only_marks.set(self.thread_only_marks.get() + 1);
        }

        fn selected_model(&self, _cx: &mut App) -> Task<Result<AgentModelInfo>> {
            Task::ready(Ok(self.selected_model.borrow().clone()))
        }
    }

    fn get_entry_labels(entries: &[ModelPickerEntry]) -> Vec<&str> {
        entries
            .iter()
            .map(|entry| match entry {
                ModelPickerEntry::Model { info, .. } => info.id.as_ref(),
                ModelPickerEntry::Separator(s) => &s,
            })
            .collect()
    }

    #[gpui::test]
    async fn test_fuzzy_match(cx: &mut TestAppContext) {
        let models = create_model_list(vec![
            (
                "zed",
                vec![
                    "Claude 3.7 Sonnet",
                    "Claude 3.7 Sonnet Thinking",
                    "gpt-5",
                    "gpt-5-mini",
                ],
            ),
            ("openai", vec!["gpt-3.5-turbo", "gpt-5", "gpt-5-mini"]),
            ("ollama", vec!["mistral", "deepseek"]),
        ]);

        // Results should preserve models order whenever possible.
        // In the case below, `zed/gpt-5-mini` and `openai/gpt-5-mini` have identical
        // similarity scores, but `zed/gpt-5-mini` was higher in the models list,
        // so it should appear first in the results.
        let results = fuzzy_search(models.clone(), "mini".into(), cx.executor()).await;
        assert_models_eq(
            results,
            vec![("zed", vec!["gpt-5-mini"]), ("openai", vec!["gpt-5-mini"])],
        );

        // Fuzzy search - test with specific model name
        let results = fuzzy_search(models.clone(), "mistral".into(), cx.executor()).await;
        assert_models_eq(results, vec![("ollama", vec!["mistral"])]);

        let models = create_model_list(vec![
            ("OpenAI", vec!["GPT-5.6 Sol"]),
            ("Anthropic", vec!["Claude Sonnet 4"]),
        ]);
        let results = fuzzy_search(models.clone(), "GPT 5.6".into(), cx.executor()).await;
        assert_models_eq(results, vec![("OpenAI", vec!["GPT-5.6 Sol"])]);

        let results = fuzzy_search(models.clone(), "openai 5.6".into(), cx.executor()).await;
        assert_models_eq(results, vec![("OpenAI", vec!["GPT-5.6 Sol"])]);

        let results = fuzzy_search(models, "openai".into(), cx.executor()).await;
        assert_models_eq(results, vec![("OpenAI", vec!["GPT-5.6 Sol"])]);
    }

    #[gpui::test]
    async fn test_fuzzy_match_prioritizes_names_over_group(cx: &mut TestAppContext) {
        let models = create_model_list(vec![(
            "High Provider",
            vec!["Reasoner", "Extra High", "High"],
        )]);

        let results = fuzzy_search(models, "high".into(), cx.executor()).await;
        assert_models_eq(
            results,
            vec![("High Provider", vec!["High", "Extra High", "Reasoner"])],
        );
    }

    #[gpui::test(iterations = 20)]
    async fn test_model_search_builds_candidates_in_background(executor: BackgroundExecutor) {
        let background_executor = executor.clone();
        let results = model_search::search(
            vec!["High".to_string()],
            "high",
            executor,
            move |index, name| {
                assert!(!background_executor.is_main_thread());
                (
                    StringMatchCandidate::new(index, name.clone()),
                    StringMatchCandidate::new(index, name.clone()),
                )
            },
        )
        .await;

        assert_eq!(results, ["High"]);
    }

    #[gpui::test]
    fn test_favorites_section_appears_when_favorites_exist(_cx: &mut TestAppContext) {
        let models = create_model_list(vec![
            ("zed", vec!["zed/claude", "zed/gemini"]),
            ("openai", vec!["openai/gpt-5"]),
        ]);
        let favorites = create_favorites(vec!["zed/gemini"]);

        let entries = entries_for_models(models, &favorites);

        assert!(matches!(
            entries.first(),
            Some(ModelPickerEntry::Separator(s)) if s == "Favorite"
        ));

        let model_ids = get_entry_model_ids(&entries);
        assert_eq!(model_ids[0], "zed/gemini");
    }

    #[gpui::test]
    fn test_no_favorites_section_when_no_favorites(_cx: &mut TestAppContext) {
        let models = create_model_list(vec![("zed", vec!["zed/claude", "zed/gemini"])]);
        let favorites = create_favorites(vec![]);

        let entries = entries_for_models(models, &favorites);

        assert!(matches!(
            entries.first(),
            Some(ModelPickerEntry::Separator(s)) if s == "zed"
        ));
    }

    #[gpui::test]
    fn test_models_have_correct_actions(_cx: &mut TestAppContext) {
        let models = create_model_list(vec![
            ("zed", vec!["zed/claude", "zed/gemini"]),
            ("openai", vec!["openai/gpt-5"]),
        ]);
        let favorites = create_favorites(vec!["zed/claude"]);

        let entries = entries_for_models(models, &favorites);

        for entry in &entries {
            if let ModelPickerEntry::Model {
                info, is_favorite, ..
            } = entry
            {
                if info.id.as_ref() == "zed/claude" {
                    assert!(is_favorite, "zed/claude should be a favorite");
                } else {
                    assert!(!is_favorite, "{} should not be a favorite", info.id);
                }
            }
        }
    }

    #[gpui::test]
    fn test_favorites_appear_in_both_sections(_cx: &mut TestAppContext) {
        let models = create_model_list(vec![
            ("zed", vec!["zed/claude", "zed/gemini"]),
            ("openai", vec!["openai/gpt-5", "openai/gpt-4"]),
        ]);
        let favorites = create_favorites(vec!["zed/gemini", "openai/gpt-5"]);

        let entries = entries_for_models(models, &favorites);
        let model_ids = get_entry_model_ids(&entries);

        assert_eq!(model_ids[0], "zed/gemini");
        assert_eq!(model_ids[1], "openai/gpt-5");

        assert!(model_ids[2..].contains(&"zed/gemini"));
        assert!(model_ids[2..].contains(&"openai/gpt-5"));
    }

    #[gpui::test]
    fn test_favorites_are_not_duplicated_when_repeated_in_other_sections(_cx: &mut TestAppContext) {
        let models = create_model_list(vec![
            ("Recommended", vec!["zed/claude", "anthropic/claude"]),
            ("Zed", vec!["zed/claude", "zed/gpt-5"]),
            ("Antropic", vec!["anthropic/claude"]),
            ("OpenAI", vec!["openai/gpt-5"]),
        ]);

        let favorites = create_favorites(vec!["zed/claude"]);

        let entries = entries_for_models(models, &favorites);
        let labels = get_entry_labels(&entries);

        assert_eq!(
            labels,
            vec![
                "Favorite",
                "zed/claude",
                "Recommended",
                "zed/claude",
                "anthropic/claude",
                "Zed",
                "zed/claude",
                "zed/gpt-5",
                "Antropic",
                "anthropic/claude",
                "OpenAI",
                "openai/gpt-5"
            ]
        );
    }

    #[gpui::test]
    fn test_flat_model_list_with_favorites(_cx: &mut TestAppContext) {
        let models = AgentModelList::Flat(vec![
            acp_thread::AgentModelInfo {
                id: AgentModelId::new("zed/claude"),
                name: "Claude".into(),
                description: None,
                icon: None,
                is_latest: false,
                disabled: None,
                cost: None,
            },
            acp_thread::AgentModelInfo {
                id: AgentModelId::new("zed/gemini"),
                name: "Gemini".into(),
                description: None,
                icon: None,
                is_latest: false,
                disabled: None,
                cost: None,
            },
        ]);
        let favorites = create_favorites(vec!["zed/gemini"]);

        let entries = entries_for_models(models, &favorites);

        assert!(matches!(
            entries.first(),
            Some(ModelPickerEntry::Separator(s)) if s == "Favorite"
        ));

        assert!(entries.iter().any(|e| matches!(
            e,
            ModelPickerEntry::Separator(s) if s == "All"
        )));
    }

    #[gpui::test]
    fn test_favorites_count_returns_correct_count(_cx: &mut TestAppContext) {
        let empty_favorites: HashSet<AgentModelId> = HashSet::default();
        assert_eq!(empty_favorites.len(), 0);

        let one_favorite = create_favorites(vec!["model-a"]);
        assert_eq!(one_favorite.len(), 1);

        let multiple_favorites = create_favorites(vec!["model-a", "model-b", "model-c"]);
        assert_eq!(multiple_favorites.len(), 3);

        let with_duplicates = create_favorites(vec!["model-a", "model-a", "model-b"]);
        assert_eq!(with_duplicates.len(), 2);
    }

    #[gpui::test]
    fn test_is_favorite_flag_set_correctly_in_entries(_cx: &mut TestAppContext) {
        let models = AgentModelList::Flat(vec![
            acp_thread::AgentModelInfo {
                id: AgentModelId::new("favorite-model"),
                name: "Favorite".into(),
                description: None,
                icon: None,
                is_latest: false,
                disabled: None,
                cost: None,
            },
            acp_thread::AgentModelInfo {
                id: AgentModelId::new("regular-model"),
                name: "Regular".into(),
                description: None,
                icon: None,
                is_latest: false,
                disabled: None,
                cost: None,
            },
        ]);
        let favorites = create_favorites(vec!["favorite-model"]);

        let entries = entries_for_models(models, &favorites);

        for entry in &entries {
            if let ModelPickerEntry::Model {
                info, is_favorite, ..
            } = entry
            {
                if info.id.as_ref() == "favorite-model" {
                    assert!(*is_favorite, "favorite-model should have is_favorite=true");
                } else if info.id.as_ref() == "regular-model" {
                    assert!(!*is_favorite, "regular-model should have is_favorite=false");
                }
            }
        }
    }
}
