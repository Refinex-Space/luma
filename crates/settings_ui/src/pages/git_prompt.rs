use std::cell::OnceCell;

use agent_settings::{GitPromptKind, language_model_to_selection};
use editor::{CurrentLineHighlight, Editor, EditorEvent};
use gpui::{
    Anchor, Entity, Focusable as _, PromptButton, PromptLevel, ReadGlobal as _, ScrollHandle,
};
use language::{Buffer, language_settings::SoftWrap};
use language_model::LanguageModelRegistry;
use settings::{LanguageModelSelection, SettingsContent, SettingsStore, UiLanguage};
use ui::{
    ContextMenu, Divider, IconPosition, PopoverMenu, SwitchField, ToggleState, Tooltip,
    WithScrollbar, prelude::*,
};
use util::ResultExt as _;

use crate::components::EnumVariantDropdown;

#[derive(Default)]
pub(crate) struct GitPromptPages {
    commit: OnceCell<Entity<GitPromptPage>>,
    pull_request: OnceCell<Entity<GitPromptPage>>,
}

impl GitPromptPages {
    pub(crate) fn render(
        &self,
        kind: GitPromptKind,
        window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        let page = match kind {
            GitPromptKind::Commit => &self.commit,
            GitPromptKind::PullRequest => &self.pull_request,
        };
        page.get_or_init(|| cx.new(|cx| GitPromptPage::new(kind, window, cx)))
            .clone()
            .into_any_element()
    }
}

enum Change {
    Prompt(Option<String>),
    Language(Option<UiLanguage>),
    Model(Option<LanguageModelSelection>),
    Rules(bool),
}

impl Change {
    fn apply(self, kind: GitPromptKind, settings: &mut SettingsContent) {
        let agent = settings.agent.get_or_insert_default();
        match (kind, self) {
            (GitPromptKind::Commit, Self::Prompt(prompt)) => agent.commit_message_prompt = prompt,
            (GitPromptKind::PullRequest, Self::Prompt(prompt)) => {
                agent.pull_request_prompt = prompt
            }
            (GitPromptKind::Commit, Self::Language(language)) => {
                agent.commit_message_language = language
            }
            (GitPromptKind::PullRequest, Self::Language(language)) => {
                agent.pull_request_language = language
            }
            (GitPromptKind::Commit, Self::Model(model)) => agent.commit_message_model = model,
            (GitPromptKind::PullRequest, Self::Model(model)) => agent.pull_request_model = model,
            (GitPromptKind::Commit, Self::Rules(include)) => {
                agent.commit_message_include_project_rules = Some(include)
            }
            (GitPromptKind::PullRequest, Self::Rules(include)) => {
                agent.pull_request_include_project_rules = Some(include)
            }
        }
    }
}

struct GitPromptPage {
    kind: GitPromptKind,
    editor: Entity<Editor>,
    saved_prompt: String,
    scroll: ScrollHandle,
    saving: bool,
    save_failed: bool,
}

struct PromptSettings {
    prompt: Option<String>,
    model: Option<LanguageModelSelection>,
    language: Option<UiLanguage>,
    include_rules: bool,
}

impl PromptSettings {
    fn read(kind: GitPromptKind, cx: &App) -> Self {
        let agent = SettingsStore::global(cx)
            .raw_user_settings()
            .and_then(|user| user.content.agent.as_ref());
        match kind {
            GitPromptKind::Commit => Self {
                prompt: agent.and_then(|agent| agent.commit_message_prompt.clone()),
                model: agent.and_then(|agent| agent.commit_message_model.clone()),
                language: agent.and_then(|agent| agent.commit_message_language),
                include_rules: agent
                    .and_then(|agent| agent.commit_message_include_project_rules)
                    .unwrap_or(true),
            },
            GitPromptKind::PullRequest => Self {
                prompt: agent.and_then(|agent| agent.pull_request_prompt.clone()),
                model: agent.and_then(|agent| agent.pull_request_model.clone()),
                language: agent.and_then(|agent| agent.pull_request_language),
                include_rules: agent
                    .and_then(|agent| agent.pull_request_include_project_rules)
                    .unwrap_or(true),
            },
        }
    }
}

impl GitPromptPage {
    fn new(kind: GitPromptKind, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let saved_prompt = PromptSettings::read(kind, cx)
            .prompt
            .filter(|text| !text.trim().is_empty())
            .unwrap_or_else(|| kind.default_prompt(ui::is_chinese()).to_owned());
        let editor = cx.new(|cx| {
            let buffer = cx.new(|cx| Buffer::local(saved_prompt.clone(), cx));
            let mut editor = Editor::for_buffer(buffer, None, window, cx);
            editor.set_soft_wrap_mode(SoftWrap::EditorWidth, cx);
            editor.set_show_gutter(false, cx);
            editor.set_show_wrap_guides(false, cx);
            editor.set_show_indent_guides(false, cx);
            editor.set_current_line_highlight(Some(CurrentLineHighlight::None));
            editor
        });
        cx.subscribe(&editor, |_, _, event: &EditorEvent, cx| {
            if matches!(event, EditorEvent::Edited { .. }) {
                cx.notify();
            }
        })
        .detach();
        cx.observe_global_in::<SettingsStore>(window, |this, window, cx| {
            let prompt = PromptSettings::read(this.kind, cx)
                .prompt
                .filter(|text| !text.trim().is_empty())
                .unwrap_or_else(|| this.kind.default_prompt(ui::is_chinese()).to_owned());
            if prompt != this.saved_prompt {
                if this.editor.read(cx).text(cx) == this.saved_prompt {
                    this.editor
                        .update(cx, |editor, cx| editor.set_text(prompt.clone(), window, cx));
                }
                this.saved_prompt = prompt;
            }
            cx.notify();
        })
        .detach();
        Self {
            kind,
            editor,
            saved_prompt,
            scroll: ScrollHandle::new(),
            saving: false,
            save_failed: false,
        }
    }

    fn save(&mut self, change: Change, window: &mut Window, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        let kind = self.kind;
        let reset_draft =
            matches!(change, Change::Prompt(None)).then(|| self.editor.read(cx).text(cx));
        self.saving = true;
        self.save_failed = false;
        let completion = SettingsStore::global(cx)
            .update_settings_file_with_completion(<dyn fs::Fs>::global(cx), move |settings, _| {
                change.apply(kind, settings)
            });
        cx.spawn_in(window, async move |this, cx| {
            let success = matches!(completion.await, Ok(Ok(())));
            if let Some(this) = this.upgrade() {
                this.update_in(cx, |this, window, cx| {
                    this.saving = false;
                    this.save_failed = !success;
                    if success
                        && let Some(draft) = reset_draft
                        && draft == this.editor.read(cx).text(cx)
                    {
                        this.editor.update(cx, |editor, cx| {
                            editor.set_text(kind.default_prompt(ui::is_chinese()), window, cx)
                        });
                    }
                    cx.notify();
                })
                .log_err();
            }
        })
        .detach();
        cx.notify();
    }

    fn save_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.editor.read(cx).text(cx);
        if text.trim().is_empty() || text == self.saved_prompt {
            return;
        }
        let prompt = (text != self.kind.default_prompt(ui::is_chinese())).then_some(text);
        self.save(Change::Prompt(prompt), window, cx);
    }

    fn restore_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let answer = window.prompt(
            PromptLevel::Warning,
            ui::t("Restore the default prompt?"),
            Some(ui::t(
                "This will replace your custom prompt and discard unsaved edits.",
            )),
            &[
                PromptButton::new(ui::t("Restore Default")),
                PromptButton::cancel(ui::t("Cancel")),
            ],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            if answer.await == Ok(0)
                && let Some(this) = this.upgrade()
            {
                this.update_in(cx, |this, window, cx| {
                    this.save(Change::Prompt(None), window, cx)
                })
                .log_err();
            }
        })
        .detach();
    }

    fn model_menu(
        &self,
        selected: Option<LanguageModelSelection>,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let label = selected
            .as_ref()
            .map(|model| format!("{} / {}", model.provider.0, model.model))
            .unwrap_or_else(|| ui::t("Default Model").to_owned());
        let page = cx.weak_entity();
        PopoverMenu::new("git-prompt-model")
            .trigger(
                Button::new("model", label.clone())
                    .style(ButtonStyle::Outlined)
                    .size(ButtonSize::Medium)
                    .tab_index(0_isize)
                    .aria_label(format!("{} {label}", ui::t("Model")))
                    .tooltip(Tooltip::text(label))
                    .disabled(self.saving)
                    .truncate(true)
                    .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::Small)),
            )
            .menu(move |window, cx| {
                let select = {
                    let page = page.clone();
                    move |model, window: &mut Window, cx: &mut App| {
                        if let Some(page) = page.upgrade() {
                            page.update(cx, |page, cx| page.save(Change::Model(model), window, cx));
                        }
                    }
                };
                Some(ContextMenu::build(window, cx, |menu, _, cx| {
                    let mut menu = menu.toggleable_entry(
                        ui::t("Default Model"),
                        selected.is_none(),
                        IconPosition::End,
                        None,
                        {
                            let select = select.clone();
                            move |window, cx| select(None, window, cx)
                        },
                    );
                    let mut last_provider = None;
                    for model in LanguageModelRegistry::global(cx)
                        .read(cx)
                        .available_models(cx)
                    {
                        if last_provider.as_ref() != Some(&model.provider_id) {
                            menu = menu.separator().header(model.provider_name.0.clone());
                            last_provider = Some(model.provider_id.clone());
                        }
                        let active = selected.as_ref().is_some_and(|choice| {
                            choice.provider.0 == model.provider_id.0 && choice.model == model.id.0
                        });
                        let select = select.clone();
                        let choice = language_model_to_selection(&model, selected.as_ref());
                        menu = menu.toggleable_entry_disabled_when(
                            model.name.0,
                            active,
                            model.disabled_reason.is_some(),
                            IconPosition::End,
                            None,
                            move |window, cx| {
                                if !active {
                                    select(Some(choice.clone()), window, cx);
                                }
                            },
                        );
                    }
                    if last_provider.is_none() {
                        menu = menu.separator().label(ui::t("No models configured"));
                    }
                    menu
                }))
            })
            .anchor(Anchor::TopRight)
    }

    fn variables_menu(&self) -> impl IntoElement {
        let variables = self.kind.variables();
        let editor = self.editor.clone();
        PopoverMenu::new("git-prompt-variables")
            .trigger(
                Button::new("variables", ui::t("Context Variables"))
                    .style(ButtonStyle::Subtle)
                    .tab_index(0_isize)
                    .label_size(LabelSize::Small)
                    .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::Small)),
            )
            .menu(move |window, cx| {
                Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                    for &variable in variables {
                        let editor = editor.clone();
                        menu = menu.entry(variable, None, move |window, cx| {
                            editor.update(cx, |editor, cx| editor.insert(variable, window, cx));
                            window.focus(&editor.focus_handle(cx), cx);
                        });
                    }
                    menu.separator()
                        .label(ui::t("Available context is added automatically."))
                }))
            })
            .anchor(Anchor::TopRight)
    }
}

impl Render for GitPromptPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let settings = PromptSettings::read(self.kind, cx);
        let text = self.editor.read(cx).text(cx);
        let dirty = self.saved_prompt != text;
        let empty = text.trim().is_empty();
        let custom = settings.prompt.is_some();
        let language = match settings.language {
            None => 0,
            Some(UiLanguage::SimplifiedChinese) => 1,
            Some(UiLanguage::English) => 2,
        };
        let set_language = cx.listener(|this, index: &usize, window, cx| {
            let language = match index {
                1 => Some(UiLanguage::SimplifiedChinese),
                2 => Some(UiLanguage::English),
                _ => None,
            };
            this.save(Change::Language(language), window, cx);
        });
        let focus = self
            .editor
            .focus_handle(cx)
            .tab_index(0_isize)
            .tab_stop(true);
        let border = if empty {
            cx.theme().status().error_border
        } else if focus.contains_focused(window, cx) {
            cx.theme().colors().border_focused
        } else {
            cx.theme().colors().border
        };
        let (status, color) = if self.save_failed {
            (ui::t("Could not save Git AI settings."), Color::Error)
        } else if empty {
            (ui::t("The prompt cannot be empty."), Color::Error)
        } else if self.saving {
            (ui::t("Saving…"), Color::Muted)
        } else if dirty {
            (ui::t("Unsaved changes"), Color::Warning)
        } else if custom {
            (ui::t("Custom"), Color::Muted)
        } else {
            (ui::t("Default"), Color::Muted)
        };
        v_flex()
            .size_full()
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .vertical_scrollbar_for(&self.scroll, window, cx)
                    .child(
                        v_flex()
                            .id("git-prompt-form")
                            .size_full()
                            .overflow_y_scroll()
                            .track_scroll(&self.scroll)
                            .gap_4()
                            .px_8()
                            .py_4()
                            .child(
                                h_flex()
                                    .justify_between()
                                    .gap_4()
                                    .child(Label::new(ui::t("Model")))
                                    .child(
                                        div()
                                            .min_w_0()
                                            .max_w_2_3()
                                            .child(self.model_menu(settings.model, cx)),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .justify_between()
                                    .gap_4()
                                    .flex_wrap()
                                    .child(Label::new(ui::t("Output Language")))
                                    .child(
                                        EnumVariantDropdown::new_indexed(
                                            "output-language",
                                            language,
                                            &["Follow Display Language", "简体中文", "English"],
                                            move |index, window, cx| {
                                                set_language(&index, window, cx)
                                            },
                                        )
                                        .title_case(false)
                                        .tab_index(0_isize)
                                        .aria_label(ui::t("Output Language"))
                                        .disabled(self.saving),
                                    ),
                            )
                            .child(
                                SwitchField::new(
                                    "include-rules",
                                    Some(ui::t("Include Project Rules")),
                                    None,
                                    settings.include_rules,
                                    cx.listener(|this, state: &ToggleState, window, cx| {
                                        this.save(
                                            Change::Rules(*state == ToggleState::Selected),
                                            window,
                                            cx,
                                        );
                                    }),
                                )
                                .tab_index(0_isize)
                                .disabled(self.saving),
                            )
                            .child(Divider::horizontal())
                            .child(
                                v_flex()
                                    .gap_2()
                                    .flex_grow_1()
                                    .flex_shrink_0()
                                    .child(
                                        h_flex()
                                            .justify_between()
                                            .flex_wrap()
                                            .gap_2()
                                            .child(Label::new(ui::t("Prompt Template")))
                                            .child(self.variables_menu()),
                                    )
                                    .child(
                                        div()
                                            .w_full()
                                            .flex_1()
                                            .min_h(rems(12.))
                                            .p_2p5()
                                            .rounded_md()
                                            .border_1()
                                            .border_color(border)
                                            .bg(cx.theme().colors().editor_background)
                                            .track_focus(&focus)
                                            .overflow_hidden()
                                            .child(self.editor.clone()),
                                    ),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .border_t_1()
                    .border_color(cx.theme().colors().border_variant)
                    .w_full()
                    .px_8()
                    .py_3()
                    .gap_2()
                    .justify_between()
                    .flex_wrap()
                    .child(Label::new(status).color(color).size(LabelSize::Small))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Button::new("restore-default", ui::t("Restore Default"))
                                    .style(ButtonStyle::OutlinedGhost)
                                    .tab_index(0_isize)
                                    .disabled(self.saving || !(dirty || custom))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.restore_prompt(window, cx)
                                    })),
                            )
                            .child(
                                Button::new("save-prompt", ui::t("Save"))
                                    .style(ButtonStyle::Filled)
                                    .tab_index(0_isize)
                                    .disabled(self.saving || !dirty || empty)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.save_prompt(window, cx)
                                    })),
                            ),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs::Fs as _;
    use settings::Settings as _;
    use workspace::AppState;

    #[gpui::test]
    async fn git_prompt_preserves_drafts_and_only_resets_the_selected_prompt(
        cx: &mut gpui::TestAppContext,
    ) {
        let app = cx.update(|cx| {
            crate::test::register_settings(cx);
            let app = AppState::test(cx);
            AppState::set_global(app.clone(), cx);
            app
        });
        let fs = app.fs.as_fake();
        fs.create_dir(paths::settings_file().parent().expect("settings directory"))
            .await
            .expect("fake directory");
        fs.insert_file(
            paths::settings_file(),
            br#"{"agent":{"commit_message_prompt":"keep","commit_message_instructions":"legacy"}}"#
                .to_vec(),
        )
        .await;
        let kind = GitPromptKind::PullRequest;
        let (page, cx) = cx.add_window_view(|window, cx| GitPromptPage::new(kind, window, cx));
        let draft = "  自定义\n{{commits}}  ";
        page.update_in(cx, |page, window, cx| {
            page.editor
                .update(cx, |editor, cx| editor.set_text(" \n", window, cx));
            page.save_prompt(window, cx);
            assert!(!page.saving);
            page.editor
                .update(cx, |editor, cx| editor.set_text(draft, window, cx));
            page.save(Change::Language(Some(UiLanguage::English)), window, cx);
        });
        cx.run_until_parked();
        page.update_in(cx, |page, window, cx| {
            assert!(!page.save_failed);
            assert_eq!(page.editor.read(cx).text(cx), draft);
            assert_eq!(PromptSettings::read(kind, cx).prompt, None);
            page.save_prompt(window, cx);
        });
        cx.run_until_parked();
        page.update_in(cx, |page, window, cx| {
            assert_eq!(
                PromptSettings::read(kind, cx).prompt.as_deref(),
                Some(draft)
            );
            let saved = agent_settings::GitGenerationSettings::from_settings(
                &SettingsStore::global(cx)
                    .raw_user_settings()
                    .expect("user settings")
                    .content,
            );
            for chinese in [true, false] {
                assert_eq!(saved.prompt(kind, chinese), draft);
                assert!(saved.output_instruction(kind, chinese).contains("English"));
            }
            page.restore_prompt(window, cx);
        });
        cx.cx.simulate_prompt_answer(ui::t("Cancel"));
        cx.run_until_parked();
        page.update_in(cx, |page, window, cx| {
            assert_eq!(page.editor.read(cx).text(cx), draft);
            assert_eq!(
                PromptSettings::read(kind, cx).prompt.as_deref(),
                Some(draft)
            );
            page.restore_prompt(window, cx);
        });
        cx.cx.simulate_prompt_answer(ui::t("Restore Default"));
        cx.run_until_parked();
        page.read_with(cx, |page, cx| {
            assert_eq!(
                page.editor.read(cx).text(cx),
                kind.default_prompt(ui::is_chinese())
            );
            let agent = SettingsStore::global(cx)
                .raw_user_settings()
                .and_then(|settings| settings.content.agent.as_ref())
                .expect("agent settings");
            let restored = agent_settings::GitGenerationSettings::from_settings(
                &SettingsStore::global(cx)
                    .raw_user_settings()
                    .expect("user settings")
                    .content,
            );
            for chinese in [true, false] {
                assert_eq!(restored.prompt(kind, chinese), kind.default_prompt(chinese));
                assert!(
                    restored
                        .output_instruction(kind, chinese)
                        .contains("English")
                );
            }
            assert_eq!(agent.pull_request_prompt, None);
            assert_eq!(agent.pull_request_language, Some(UiLanguage::English));
            assert_eq!(agent.commit_message_prompt.as_deref(), Some("keep"));
            assert_eq!(agent.commit_message_instructions.as_deref(), Some("legacy"));
        });

        fs.insert_file(paths::settings_file(), b"invalid json".to_vec())
            .await;
        page.update_in(cx, |page, window, cx| {
            page.editor
                .update(cx, |editor, cx| editor.set_text(draft, window, cx));
            page.save_prompt(window, cx);
        });
        cx.run_until_parked();
        page.read_with(cx, |page, cx| {
            assert!(page.save_failed);
            assert_eq!(page.editor.read(cx).text(cx), draft);
            assert_eq!(PromptSettings::read(kind, cx).prompt, None);
        });
    }
}
