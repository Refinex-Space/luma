mod changes;
mod choice_fields;
mod collection_fields;
mod components;
mod jdk_manager;

mod map_fields;
mod maven_settings;
mod page_data;
pub mod pages;

use agent_skills::SkillIndex;
use anyhow::{Context as _, Result};
use changes::{ProjectSettingsUpdateQueue, SettingsChanges, update_settings_file};
use cloud_api_types::OrganizationConfiguration;
use editor::{Editor, EditorEvent};
use futures::{StreamExt, channel::mpsc};
use fuzzy::StringMatchCandidate;
use gpui::{
    Action, App, AsyncApp, AvailableSpace, ClipboardItem, DEFAULT_ADDITIONAL_WINDOW_SIZE, Div,
    Entity, FocusHandle, Focusable, Global, KeyContext, ListState, ReadGlobal as _, Role,
    ScrollHandle, Stateful, Subscription, Task, TitlebarOptions, UniformListScrollHandle,
    WeakEntity, Window, WindowBounds, WindowHandle, WindowOptions, actions, container_query, div,
    list, point, prelude::*, px, uniform_list,
};

use platform_title_bar::PlatformTitleBar;
use project::{DisableAiSettings, Project, ProjectPath, Worktree, WorktreeId};
use release_channel::ReleaseChannel;
use schemars::JsonSchema;
use serde::Deserialize;
use settings::{
    IntoGpui, Settings, SettingsContent, SettingsStore, UserSettingsLayer,
    initial_project_settings_content,
};
use std::{
    any::{Any, TypeId, type_name},
    cell::RefCell,
    collections::{HashMap, HashSet},
    num::{NonZero, NonZeroU32},
    ops::Range,
    path::PathBuf,
    rc::Rc,
    sync::Arc,
    time::Duration,
};
use theme_settings::ThemeSettings;
use ui::{
    Banner, ContextMenu, Divider, DropdownMenu, DropdownStyle, IconButtonShape, KeyBinding,
    KeybindingHint, PopoverMenu, Scrollbars, Switch, Tooltip, TreeViewItem, WithScrollbar,
    prelude::*,
};

use util::{ResultExt as _, paths::PathStyle, rel_path::RelPath};
use workspace::{
    AppState, MultiWorkspace, OpenOptions, OpenVisible, Workspace, WorkspaceSettings,
    client_side_decorations,
};
use zed_actions::{
    AGENT_SKILLS_SETTINGS_PATH, OpenProjectSettings, OpenSettings, OpenSettingsAt,
    OpenSettingsAtTarget, OpenSettingsPage,
};

use crate::components::{
    EnumVariantDropdown, NumberField, NumberFieldMode, NumberFieldType, SettingsInputField,
    SettingsSectionHeader, font_picker, icon_theme_picker, render_ollama_model_picker,
    text_field_a11y_state, theme_picker,
};
use crate::pages::{
    AgentCatalog, AgentCatalogKind, CustomAgentForm, LlmProviderForm, McpServerForm,
    render_input_audio_device_dropdown, render_output_audio_device_dropdown,
};

const NAVBAR_CONTAINER_TAB_INDEX: isize = 0;
const NAVBAR_GROUP_TAB_INDEX: isize = 1;

const HEADER_CONTAINER_TAB_INDEX: isize = 2;
const HEADER_GROUP_TAB_INDEX: isize = 3;

const CONTENT_CONTAINER_TAB_INDEX: isize = 4;
const CONTENT_GROUP_TAB_INDEX: isize = 5;

const SIDEBAR_WIDTH: Pixels = px(226.);
const CONTENT_MIN_WIDTH: Pixels = px(400.);

actions!(
    settings_editor,
    [
        /// Applies pending settings without closing the window.
        ApplySettings,
        /// Applies pending settings and closes the window on success.
        AcceptSettings,
        /// Minimizes the settings UI window.
        Minimize,
        /// Toggles focus between the navbar and the main content.
        ToggleFocusNav,
        /// Expands the navigation entry.
        ExpandNavEntry,
        /// Collapses the navigation entry.
        CollapseNavEntry,
        /// Focuses the next file in the file list.
        FocusNextFile,
        /// Focuses the previous file in the file list.
        FocusPreviousFile,
        /// Opens an editor for the current file
        OpenCurrentFile,
        /// Focuses the previous root navigation entry.
        FocusPreviousRootNavEntry,
        /// Focuses the next root navigation entry.
        FocusNextRootNavEntry,
        /// Focuses the first navigation entry.
        FocusFirstNavEntry,
        /// Focuses the last navigation entry.
        FocusLastNavEntry,
        /// Focuses and opens the next navigation entry without moving focus to content.
        FocusNextNavEntry,
        /// Focuses and opens the previous navigation entry without moving focus to content.
        FocusPreviousNavEntry
    ]
);

#[derive(Action, PartialEq, Eq, Clone, Copy, Debug, JsonSchema, Deserialize)]
#[action(namespace = settings_editor)]
struct FocusFile(pub u32);

struct SettingField<T: 'static> {
    pick: fn(&SettingsContent) -> Option<&T>,
    write: fn(&mut SettingsContent, Option<T>, &App),
    /// Tells us whether the setting is overridden by the currently selected
    /// organization's settings. Takes the organization configuration and the
    /// resolved settings value, and returns `Some(...)` if the organization
    /// overrides the setting, otherwise `None`.
    organization_override: Option<fn(&OrganizationConfiguration) -> Option<&T>>,

    /// A json-path-like string that gives a unique-ish string that identifies
    /// where in the JSON the setting is defined.
    ///
    /// The syntax is `jq`-like, but modified slightly to be URL-safe (and
    /// without the leading dot), e.g. `foo.bar`.
    ///
    /// They are URL-safe (this is important since links are the main use-case
    /// for these paths).
    ///
    /// There are a couple of special cases:
    /// - discrimminants are represented with a trailing `$`, for example
    /// `terminal.working_directory$`. This is to distinguish the discrimminant
    /// setting (i.e. the setting that changes whether the value is a string or
    /// an object) from the setting in the case that it is a string.
    /// - language fields share an internal prefix. Public links use a
    /// percent-encoded name, for example `languages/Rust/tab_size`.
    json_path: Option<&'static str>,
}

impl<T: 'static> Clone for SettingField<T> {
    fn clone(&self) -> Self {
        *self
    }
}

// manual impl because derive puts a Copy bound on T, which is inaccurate in our case
impl<T: 'static> Copy for SettingField<T> {}

impl<T: 'static> SettingField<T> {
    // Effective values drive the preview. Reset, dirty markers and editors of
    // private maps must only act on values owned by the selected layer.
    fn explicit_value<'a>(&self, content: &'a SettingsContent) -> Option<&'a T> {
        let previous = EXPLICIT_FIELD.replace(true);
        let _restore = util::defer(move || EXPLICIT_FIELD.set(previous));
        (self.pick)(content)
    }
}

impl<T: Send + 'static> SettingField<T> {
    fn writer(
        self,
        file: SettingsUiFile,
    ) -> impl Fn(Option<T>, &mut Window, &mut App) -> Result<()> + Clone + 'static {
        let language = capture_language();
        move |value, window, cx| {
            let language = language.clone();
            update_settings_file(
                file.clone(),
                self.json_path,
                window,
                cx,
                move |settings, app| {
                    with_language(language, || (self.write)(settings, value, app));
                },
            )
        }
    }
}

trait AnySettingField {
    fn as_any(&self) -> &dyn Any;
    fn type_name(&self) -> &'static str;
    fn type_id(&self) -> TypeId;
    // Returns the file this value was set in and true, or File::Default and false to indicate it was not found in any file (missing default)
    fn file_set_in(
        &self,
        file: SettingsUiFile,
        changes: &SettingsChanges,
        cx: &App,
    ) -> (settings::SettingsFile, bool);
    fn reset_to_default_fn(
        &self,
        current_file: &SettingsUiFile,
        file_set_in: &settings::SettingsFile,
        cx: &App,
    ) -> Option<Box<dyn Fn(&mut Window, &mut App)>>;

    fn json_path(&self) -> Option<&'static str>;

    fn modified(&self, file: &SettingsUiFile, changes: &SettingsChanges, cx: &App) -> bool;
    fn explicit(&self, file: &SettingsUiFile, changes: &SettingsChanges, cx: &App) -> bool;

    fn is_overridden_by_organization(&self, cx: &App) -> bool;
}

impl<T: PartialEq + Clone + Send + Sync + 'static> AnySettingField for SettingField<T> {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn type_name(&self) -> &'static str {
        type_name::<T>()
    }

    fn type_id(&self) -> TypeId {
        TypeId::of::<T>()
    }

    fn file_set_in(
        &self,
        file: SettingsUiFile,
        changes: &SettingsChanges,
        cx: &App,
    ) -> (settings::SettingsFile, bool) {
        let (file, value) = changes.value(&file, self.pick, cx);
        return (file, value.is_some());
    }

    fn reset_to_default_fn(
        &self,
        current_file: &SettingsUiFile,
        file_set_in: &settings::SettingsFile,
        cx: &App,
    ) -> Option<Box<dyn Fn(&mut Window, &mut App)>> {
        if file_set_in == &settings::SettingsFile::Default {
            return None;
        }
        if file_set_in != &current_file.to_settings() {
            return None;
        }
        if self.is_overridden_by_organization(cx) {
            return None;
        }
        let write = self.writer(current_file.clone());
        Some(Box::new(move |window, cx| {
            write(None, window, cx).log_err();
        }))
    }

    fn modified(&self, file: &SettingsUiFile, changes: &SettingsChanges, cx: &App) -> bool {
        changes.modified(file)
            && changes
                .content(file, cx)
                .and_then(|content| self.explicit_value(content))
                != file
                    .persisted(cx)
                    .and_then(|content| self.explicit_value(content))
    }

    fn explicit(&self, file: &SettingsUiFile, changes: &SettingsChanges, cx: &App) -> bool {
        changes
            .content(file, cx)
            .and_then(|content| self.explicit_value(content))
            .is_some()
    }

    fn json_path(&self) -> Option<&'static str> {
        self.json_path
    }

    fn is_overridden_by_organization(&self, cx: &App) -> bool {
        let Some(org_override) = self.organization_override else {
            return false;
        };

        let user_store = AppState::global(cx).user_store.read(cx);
        let Some(org_config) = user_store.current_organization_configuration() else {
            return false;
        };

        (org_override)(&org_config).is_some()
    }
}

#[derive(Default, Clone)]
struct SettingFieldRenderer {
    renderers: Rc<
        RefCell<
            HashMap<
                TypeId,
                Box<
                    dyn Fn(
                        &SettingsWindow,
                        &SettingItem,
                        SettingsUiFile,
                        Option<&SettingsFieldMetadata>,
                        bool,
                        &mut Window,
                        &mut Context<SettingsWindow>,
                    ) -> Stateful<Div>,
                >,
            >,
        >,
    >,
}

impl Global for SettingFieldRenderer {}

impl SettingFieldRenderer {
    fn add_basic_renderer<T: 'static>(
        &mut self,
        render_control: impl Fn(
            &SettingsChanges,
            SettingField<T>,
            SettingsUiFile,
            Option<&SettingsFieldMetadata>,
            &'static str,
            &'static str,
            &mut Window,
            &mut App,
        ) -> AnyElement
        + 'static,
    ) -> &mut Self {
        self.add_renderer(
            move |settings_window: &SettingsWindow,
                  item: &SettingItem,
                  field: SettingField<T>,
                  settings_file: SettingsUiFile,
                  metadata: Option<&SettingsFieldMetadata>,
                  sub_field: bool,
                  window: &mut Window,
                  cx: &mut Context<SettingsWindow>| {
                let control = render_control(
                    &settings_window.changes,
                    field,
                    settings_file.clone(),
                    metadata,
                    ui::t(item.title),
                    ui::t(item.description),
                    window,
                    cx,
                );
                render_settings_item(settings_window, item, settings_file, control, sub_field, cx)
            },
        )
    }

    fn add_renderer<T: 'static>(
        &mut self,
        renderer: impl Fn(
            &SettingsWindow,
            &SettingItem,
            SettingField<T>,
            SettingsUiFile,
            Option<&SettingsFieldMetadata>,
            bool,
            &mut Window,
            &mut Context<SettingsWindow>,
        ) -> Stateful<Div>
        + 'static,
    ) -> &mut Self {
        self.add_renderer_erased(
            TypeId::of::<T>(),
            Box::new(
                move |settings_window: &SettingsWindow,
                      item: &SettingItem,
                      settings_file: SettingsUiFile,
                      metadata: Option<&SettingsFieldMetadata>,
                      sub_field: bool,
                      window: &mut Window,
                      cx: &mut Context<SettingsWindow>| {
                    let field = *item
                        .field
                        .as_ref()
                        .as_any()
                        .downcast_ref::<SettingField<T>>()
                        .unwrap();
                    renderer(
                        settings_window,
                        item,
                        field,
                        settings_file,
                        metadata,
                        sub_field,
                        window,
                        cx,
                    )
                },
            ),
        )
    }

    fn add_renderer_erased(
        &mut self,
        key: TypeId,
        renderer: Box<
            dyn Fn(
                &SettingsWindow,
                &SettingItem,
                SettingsUiFile,
                Option<&SettingsFieldMetadata>,
                bool,
                &mut Window,
                &mut Context<SettingsWindow>,
            ) -> Stateful<Div>,
        >,
    ) -> &mut Self {
        self.renderers.borrow_mut().insert(key, renderer);
        self
    }
}

struct NonFocusableHandle {
    handle: FocusHandle,
    _subscription: Subscription,
}

impl NonFocusableHandle {
    fn new(tab_index: isize, tab_stop: bool, window: &mut Window, cx: &mut App) -> Entity<Self> {
        let handle = cx.focus_handle().tab_index(tab_index).tab_stop(tab_stop);
        Self::from_handle(handle, window, cx)
    }

    fn from_handle(handle: FocusHandle, window: &mut Window, cx: &mut App) -> Entity<Self> {
        cx.new(|cx| {
            let _subscription = cx.on_focus(&handle, window, {
                move |_, window, cx| {
                    window.focus_next(cx);
                }
            });
            Self {
                handle,
                _subscription,
            }
        })
    }
}

impl Focusable for NonFocusableHandle {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.handle.clone()
    }
}

#[derive(Default)]
struct SettingsFieldMetadata {
    allow_unset: bool,
    placeholder: Option<&'static str>,
    should_do_titlecase: Option<bool>,
    display_confirm_button: bool,
    display_clear_button: bool,
    confirm_on_focus_out: bool,
    treat_missing_text_as_empty: bool,
}

#[cfg(feature = "test-support")]
pub use jdk_manager::ProjectStructurePreview;

#[cfg(feature = "test-support")]
pub fn set_project_structure_preview_size(size: gpui::Size<gpui::Pixels>, cx: &mut gpui::App) {
    cx.set_global(jdk_manager::PreviewSize(size));
}

pub fn init(cx: &mut App) {
    init_renderers(cx);
    let queue = ProjectSettingsUpdateQueue::new(cx);
    cx.set_global(queue);

    cx.on_action(|_: &OpenSettings, cx| {
        let workspace = cx
            .active_window()
            .and_then(|window| window.downcast::<MultiWorkspace>());
        open_settings_editor_at_target(None, Some(SettingsFileTarget::User), workspace, cx);
    });
    cx.on_action(|_: &client::SignIn, cx| {
        let origin = cx.active_window();
        // The cloud provider can dispatch this action from the settings window itself.
        cx.defer(move |cx| {
            let workspace = origin.and_then(|window| {
                window.downcast::<MultiWorkspace>().or_else(|| {
                    window
                        .downcast::<SettingsWindow>()?
                        .read(cx)
                        .ok()?
                        .original_window
                })
            });
            open_settings_editor_to_page("AI", Some(SettingsFileTarget::User), workspace, cx);
        });
    });
    cx.on_action(|_: &zed_actions::assistant::OpenSkillCreator, cx| {
        open_skill_creator(pages::SkillCreatorOpenMode::Form, None, cx);
    });
    cx.on_action(|_: &zed_actions::assistant::CreateSkillFromUrl, cx| {
        let initial_url = pages::skill_url_from_clipboard(cx);
        open_skill_creator(pages::SkillCreatorOpenMode::Url { initial_url }, None, cx);
    });

    cx.observe_new(|workspace: &mut workspace::Workspace, window, cx| {
        if let Some(window) = window {
            jdk_manager::observe_service_failures(workspace, window, cx);
        }
        workspace
            .register_action(jdk_manager::open)
            .register_action(jdk_manager::open_structure)
            .register_action(|_, action: &OpenSettingsAt, window, cx| {
                let window_handle = window.window_handle().downcast::<MultiWorkspace>();
                open_settings_editor_at_target(
                    (!action.path.is_empty()).then_some(action.path.as_str()),
                    action.target.as_ref().map(SettingsFileTarget::from),
                    window_handle,
                    cx,
                );
            })
            .register_action(|_, action: &OpenSettingsPage, window, cx| {
                let window_handle = window.window_handle().downcast::<MultiWorkspace>();
                open_settings_editor_to_page(
                    &action.page,
                    action.target.as_ref().map(SettingsFileTarget::from),
                    window_handle,
                    cx,
                );
            })
            .register_action(|_, _: &OpenSettings, window, cx| {
                let window_handle = window.window_handle().downcast::<MultiWorkspace>();
                open_settings_editor_at_target(
                    None,
                    Some(SettingsFileTarget::User),
                    window_handle,
                    cx,
                );
            })
            .register_action(|workspace, _: &OpenProjectSettings, window, cx| {
                workspace.with_project_directory(window, cx, |_, tree, window, cx| {
                    let window_handle = window.window_handle().downcast::<MultiWorkspace>();
                    if let Some(tree) = tree {
                        open_settings_editor(None, Some(tree.read(cx).id()), window_handle, cx);
                    } else {
                        drop(window.prompt(
                            gpui::PromptLevel::Info,
                            ui::t("This project has no folders open."),
                            None,
                            &[gpui::PromptButton::new(ui::t("OK"))],
                            cx,
                        ));
                    }
                });
            })
            .register_action(
                |_, _: &zed_actions::assistant::OpenSkillCreator, window, cx| {
                    let window_handle = window.window_handle().downcast::<MultiWorkspace>();
                    open_skill_creator(pages::SkillCreatorOpenMode::Form, window_handle, cx);
                },
            )
            .register_action(
                |_, _: &zed_actions::assistant::CreateSkillFromUrl, window, cx| {
                    let window_handle = window.window_handle().downcast::<MultiWorkspace>();
                    let initial_url = pages::skill_url_from_clipboard(cx);
                    open_skill_creator(
                        pages::SkillCreatorOpenMode::Url { initial_url },
                        window_handle,
                        cx,
                    );
                },
            );
    })
    .detach();
}

fn init_renderers(cx: &mut App) {
    choice_fields::register(cx.default_global::<SettingFieldRenderer>());
    collection_fields::register(cx.default_global::<SettingFieldRenderer>());
    map_fields::register(cx.default_global::<SettingFieldRenderer>());
    cx.default_global::<SettingFieldRenderer>()
        .add_basic_renderer::<char>(render_indicator_character)
        .add_basic_renderer::<bool>(|changes, field, file, metadata, title, description, window, cx| {
            if field.json_path == Some("maven.trim_test_stack_trace") {
                maven_settings::test_option(changes, field, file, title, &[false, true], &["Inherit", "Off", "On"], cx)
            } else {
                render_toggle_button(changes, field, file, metadata, title, description, window, cx)
            }
        })
        .add_basic_renderer::<settings::MarkdownOpenMode>(render_markdown_open_mode)
        .add_basic_renderer::<page_data::MarkdownWidth>(render_markdown_width)
        .add_basic_renderer::<page_data::MavenReload>(render_dropdown)
        .add_basic_renderer::<settings::MavenOutput>(render_dropdown)
        .add_basic_renderer::<settings::MavenChecksums>(render_dropdown)
        .add_basic_renderer::<settings::MavenFailure>(render_dropdown)
        .add_renderer::<Vec<PathBuf>>(maven_settings::render_list)
        .add_basic_renderer::<String>(|changes, field, file, metadata, title, description, window, cx| {
            if let Some(path @ ("code_quality.minimum_severity" | "code_quality.log_level")) = field.json_path {
                return render_quality_level(changes, field, file, path, title, description, cx);
            }
            if field.json_path == Some("markdown_preview.image_asset_directory") {
                render_image_location(changes, field, file, title, description, window, cx)
            } else {
                render_text_field(changes, field, file, metadata, title, description, window, cx)
            }
        })
        .add_basic_renderer::<SharedString>(render_text_field)
        .add_basic_renderer::<settings::SaturatingBool>(render_toggle_button)
        .add_basic_renderer::<settings::CursorShape>(render_dropdown)
        .add_basic_renderer::<settings::RestoreOnStartupBehavior>(render_dropdown)
        .add_basic_renderer::<settings::OnNewWindow>(render_dropdown)
        .add_basic_renderer::<settings::BottomDockLayout>(render_dropdown)
        .add_basic_renderer::<settings::OnLastWindowClosed>(render_dropdown)
        .add_basic_renderer::<settings::CliDefaultOpenBehavior>(render_dropdown)
        .add_basic_renderer::<settings::DefaultOpenBehavior>(render_dropdown)
        .add_basic_renderer::<settings::CloseWindowWhenNoItems>(render_dropdown)
        .add_basic_renderer::<settings::TextRenderingMode>(render_dropdown)
        .add_basic_renderer::<settings::FontFamilyName>(render_font_picker)
        .add_basic_renderer::<settings::UiLanguage>(render_dropdown)
        .add_basic_renderer::<settings::MultiCursorModifier>(render_dropdown)
        .add_basic_renderer::<settings::HideMouseMode>(render_dropdown)
        .add_basic_renderer::<settings::ReduceMotionMode>(render_dropdown)
        .add_basic_renderer::<settings::CurrentLineHighlight>(render_dropdown)
        .add_basic_renderer::<settings::ShowWhitespaceSetting>(render_dropdown)
        .add_basic_renderer::<settings::SoftWrap>(render_dropdown)
        .add_basic_renderer::<settings::SoftWrapIndent>(render_dropdown)
        .add_basic_renderer::<settings::AutoIndentMode>(render_dropdown)
        .add_basic_renderer::<settings::ScrollBeyondLastLine>(render_dropdown)
        .add_basic_renderer::<settings::SnippetSortOrder>(render_dropdown)
        .add_basic_renderer::<settings::ClosePosition>(render_dropdown)
        .add_basic_renderer::<settings::DockSide>(render_dropdown)
        .add_basic_renderer::<settings::TerminalDockPosition>(render_dropdown)
        .add_basic_renderer::<settings::DockPosition>(render_dropdown)
        .add_basic_renderer::<settings::SidebarDockPosition>(render_dropdown)
        .add_basic_renderer::<settings::GitGutterSetting>(render_dropdown)
        .add_basic_renderer::<settings::GitDateStyle>(render_dropdown)
        .add_basic_renderer::<settings::GitHunkStyleSetting>(render_dropdown)
        .add_basic_renderer::<settings::GitDiffBaseSetting>(render_dropdown)
        .add_basic_renderer::<settings::GitPathStyle>(render_dropdown)
        .add_basic_renderer::<settings::InlineBlameLocation>(render_dropdown)
        .add_basic_renderer::<settings::DiagnosticSeverityContent>(render_dropdown)
        .add_basic_renderer::<settings::SeedQuerySetting>(render_dropdown)
        .add_basic_renderer::<settings::DoubleClickInMultibuffer>(render_dropdown)
        .add_basic_renderer::<settings::GoToDefinitionFallback>(render_dropdown)
        .add_basic_renderer::<settings::GoToDefinitionScrollStrategy>(render_dropdown)
        .add_basic_renderer::<settings::OpenResultsIn>(render_dropdown)
        .add_basic_renderer::<settings::ActivateOnClose>(render_dropdown)
        .add_basic_renderer::<settings::ShowDiagnostics>(render_dropdown)
        .add_basic_renderer::<settings::ShowCloseButton>(render_dropdown)
        .add_basic_renderer::<settings::FolderIndicator>(render_dropdown)
        .add_basic_renderer::<settings::ProjectPanelEntrySpacing>(render_dropdown)
        .add_basic_renderer::<settings::ProjectPanelSortMode>(render_dropdown)
        .add_basic_renderer::<settings::ProjectPanelSortOrder>(render_dropdown)
        .add_basic_renderer::<settings::RewrapBehavior>(render_dropdown)
        .add_basic_renderer::<settings::FormatOnSave>(render_dropdown)
        .add_basic_renderer::<settings::LineEndingSetting>(render_dropdown)
        .add_basic_renderer::<settings::IndentGuideColoring>(render_dropdown)
        .add_basic_renderer::<settings::IndentGuideBackgroundColoring>(render_dropdown)
        .add_basic_renderer::<settings::ShowDiagnostics>(render_dropdown)
        .add_basic_renderer::<settings::WordsCompletionMode>(render_dropdown)
        .add_basic_renderer::<settings::LspInsertMode>(render_dropdown)
        .add_basic_renderer::<settings::CompletionDetailAlignment>(render_dropdown)
        .add_basic_renderer::<settings::CompletionMenuItemKind>(render_dropdown)
        .add_basic_renderer::<settings::DiffViewStyle>(render_dropdown)
        .add_basic_renderer::<settings::AlternateScroll>(render_dropdown)
        .add_basic_renderer::<settings::TerminalBlink>(render_dropdown)
        .add_basic_renderer::<settings::CursorShapeContent>(render_dropdown)
        .add_basic_renderer::<settings::EditPredictionPromptFormatContent>(render_dropdown)
        .add_basic_renderer::<settings::EditPredictionDataCollectionChoice>(render_dropdown)
        .add_basic_renderer::<f32>(render_editable_number_field)
        .add_basic_renderer::<u32>(|changes, field, file, metadata, title, description, window, cx| {
            if field.json_path == Some("maven.test_reruns") {
                maven_settings::test_option(changes, field, file, title, &[0,1,2,3,4,5,6,7,8,9,10], &["Inherit","0","1","2","3","4","5","6","7","8","9","10"], cx)
            } else if let Some((minimum, maximum)) = quality_limits(field.json_path) {
                let value = changes.value(&file, field.pick, cx).1.copied().unwrap_or(minimum);
                number_control(changes, field, file, value, title, description, window, cx)
                    .min(minimum).max(maximum).into_any_element()
            } else {
                render_editable_number_field(changes, field, file, metadata, title, description, window, cx)
            }
        })
        .add_basic_renderer::<u64>(render_editable_number_field)
        .add_basic_renderer::<usize>(render_editable_number_field)
        .add_basic_renderer::<NonZero<usize>>(render_tab_limit_or_number)
        .add_basic_renderer::<NonZeroU32>(render_editable_number_field)
        .add_basic_renderer::<settings::CodeFade>(render_editable_number_field)
        .add_basic_renderer::<settings::DelayMs>(render_editable_number_field)
        .add_basic_renderer::<settings::FontWeightContent>(render_editable_number_field)
        .add_basic_renderer::<settings::PixelSetting>(render_editable_number_field)
        .add_basic_renderer::<settings::CenteredPaddingSettings>(render_editable_number_field)
        .add_basic_renderer::<settings::InactiveOpacity>(render_editable_number_field)
        .add_basic_renderer::<settings::MinimumContrast>(render_editable_number_field)
        .add_basic_renderer::<settings::ShowScrollbar>(render_dropdown)
        .add_basic_renderer::<settings::ScrollbarDiagnostics>(render_dropdown)
        .add_basic_renderer::<settings::ShowMinimap>(render_dropdown)
        .add_basic_renderer::<settings::DisplayIn>(render_dropdown)
        .add_basic_renderer::<settings::MinimapThumb>(render_dropdown)
        .add_basic_renderer::<settings::MinimapThumbBorder>(render_dropdown)
        .add_basic_renderer::<settings::ModeContent>(render_dropdown)
        .add_basic_renderer::<settings::UseSystemClipboard>(render_dropdown)
        .add_basic_renderer::<settings::VimInsertModeCursorShape>(render_dropdown)
        .add_basic_renderer::<settings::SteppingGranularity>(render_dropdown)
        .add_basic_renderer::<settings::NotifyWhenAgentWaiting>(render_dropdown)
        .add_basic_renderer::<settings::PlaySoundWhenAgentDone>(render_dropdown)
        .add_basic_renderer::<settings::ThinkingBlockDisplay>(render_dropdown)
        .add_basic_renderer::<settings::PredictionEffort>(render_dropdown)
        .add_basic_renderer::<settings::ImageFileSizeUnit>(render_dropdown)
        .add_basic_renderer::<settings::StatusStyle>(render_dropdown)
        .add_basic_renderer::<settings::GitPanelClickBehavior>(render_dropdown)
        .add_basic_renderer::<settings::GitPanelSortBy>(render_dropdown)
        .add_basic_renderer::<settings::GitPanelGroupBy>(render_dropdown)
        .add_basic_renderer::<settings::GitPanelCommitEditor>(render_dropdown)
        .add_basic_renderer::<settings::EncodingDisplayOptions>(render_dropdown)
        .add_basic_renderer::<settings::PaneSplitDirectionHorizontal>(render_dropdown)
        .add_basic_renderer::<settings::PaneSplitDirectionVertical>(render_dropdown)
        .add_basic_renderer::<settings::PaneSplitDirectionVertical>(render_dropdown)
        .add_basic_renderer::<settings::CodeLens>(render_dropdown)
        .add_basic_renderer::<settings::DocumentColorsRenderMode>(render_dropdown)
        .add_basic_renderer::<settings::ThemeSelectionDiscriminants>(render_dropdown)
        .add_basic_renderer::<settings::ThemeAppearanceMode>(render_dropdown)
        .add_basic_renderer::<settings::ThemeName>(render_theme_picker)
        .add_basic_renderer::<settings::IconThemeSelectionDiscriminants>(render_dropdown)
        .add_basic_renderer::<settings::IconThemeName>(render_icon_theme_picker)
        .add_basic_renderer::<settings::BufferLineHeightDiscriminants>(render_dropdown)
        .add_basic_renderer::<settings::GitGutterWidthDiscriminants>(render_dropdown)
        .add_basic_renderer::<settings::ProjectPanelTitleTooltipDelayDiscriminants>(render_dropdown)
        .add_basic_renderer::<settings::AutosaveSettingDiscriminants>(render_dropdown)
        .add_basic_renderer::<settings::WorkingDirectoryDiscriminants>(render_dropdown)
        .add_basic_renderer::<settings::IncludeIgnoredContent>(render_dropdown)
        .add_basic_renderer::<settings::ShowIndentGuides>(render_dropdown)
        .add_basic_renderer::<settings::ShellDiscriminants>(render_dropdown)
        .add_basic_renderer::<settings::EditPredictionsMode>(render_dropdown)
        .add_basic_renderer::<settings::RelativeLineNumbers>(render_dropdown)
        .add_basic_renderer::<settings::WindowDecorations>(render_dropdown)
        .add_basic_renderer::<settings::FullscreenMode>(render_dropdown)
        .add_basic_renderer::<settings::TitleBarVisibility>(render_dropdown)
        .add_basic_renderer::<settings::WindowButtonLayoutContentDiscriminants>(render_dropdown)
        .add_basic_renderer::<settings::ScanSymlinksSetting>(render_dropdown)
        .add_basic_renderer::<settings::FontSize>(render_font_size)
        .add_basic_renderer::<settings::LanguageModelSelection>(render_enhancement_model)
        .add_basic_renderer::<settings::OllamaModelName>(render_ollama_model_picker)
        .add_basic_renderer::<settings::SemanticTokens>(render_dropdown)
        .add_basic_renderer::<settings::DocumentFoldingRanges>(render_dropdown)
        .add_basic_renderer::<settings::DocumentSymbols>(render_dropdown)
        .add_basic_renderer::<settings::AudioInputDeviceName>(render_input_audio_device_dropdown)
        .add_basic_renderer::<settings::AudioOutputDeviceName>(render_output_audio_device_dropdown)
        .add_basic_renderer::<settings::TerminalBell>(render_dropdown)
        // please semicolon stay on next line
        ;
}

#[derive(Clone, Copy)]
enum SettingsFileTarget {
    User,
    Project(WorktreeId),
}

impl From<&OpenSettingsAtTarget> for SettingsFileTarget {
    fn from(target: &OpenSettingsAtTarget) -> Self {
        match target {
            OpenSettingsAtTarget::User => Self::User,
            OpenSettingsAtTarget::Project { worktree_id } => {
                Self::Project(WorktreeId::from_usize(*worktree_id))
            }
        }
    }
}

pub fn open_settings_editor(
    path: Option<&str>,
    target_worktree_id: Option<WorktreeId>,
    workspace_handle: Option<WindowHandle<MultiWorkspace>>,
    cx: &mut App,
) {
    open_settings_editor_at_target(
        path,
        target_worktree_id.map(SettingsFileTarget::Project),
        workspace_handle,
        cx,
    );
}

fn select_settings_file_target(
    target_file: SettingsFileTarget,
    settings_window: &mut SettingsWindow,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) {
    let file_index = settings_window
        .files
        .iter()
        .position(|(file, _)| match target_file {
            SettingsFileTarget::User => matches!(file, SettingsUiFile::User),
            SettingsFileTarget::Project(worktree_id) => matches!(
                file, SettingsUiFile::Project((id, path)) if *id == worktree_id && path.is_empty()
            ),
        });
    if let Some(file_index) = file_index {
        settings_window.change_file(file_index, window, cx);
    }
}

fn open_settings_editor_to_page(
    page: &str,
    target_file: Option<SettingsFileTarget>,
    workspace_handle: Option<WindowHandle<MultiWorkspace>>,
    cx: &mut App,
) {
    let page = page.to_string();
    open_settings_editor_with(workspace_handle, cx, move |settings_window, window, cx| {
        if let Some(target_file) = target_file {
            select_settings_file_target(target_file, settings_window, window, cx);
        }

        settings_window.open_root_page(&page, window, cx);
    });
}

pub(crate) fn open_maven_settings_for_root(
    workspace: &mut Workspace,
    directory: PathBuf,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let target = maven_settings::Target::capture(
        cx.weak_entity(),
        workspace.project().read(cx),
        directory,
        cx,
    );
    let source = window.window_handle().downcast::<MultiWorkspace>();
    open_settings_editor_with(source, cx, move |settings, window, cx| {
        select_settings_file_target(SettingsFileTarget::User, settings, window, cx);
        settings.select_maven_target(target, cx);
        settings.open_root_page("Maven", window, cx);
    });
}

const LANGUAGE_FIELD_PREFIX: &str = "languages.$(language).";

fn language_path(language: &str) -> SharedString {
    let segment = url::form_urlencoded::byte_serialize(language.as_bytes())
        .collect::<String>()
        .replace('+', "%20");
    format!("languages/{segment}").into()
}

fn setting_path(path: &str, language: Option<&str>) -> SharedString {
    if let Some(key) = path.strip_prefix(LANGUAGE_FIELD_PREFIX) {
        if let Some(language) = language {
            return format!("{}/{key}", language_path(language)).into();
        }
        return key.to_owned().into();
    }
    path.strip_suffix("$string")
        .unwrap_or(path)
        .trim_end_matches('$')
        .to_owned()
        .into()
}

fn open_settings_path(
    path: &str,
    settings_window: &mut SettingsWindow,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) {
    if path == agent_settings::CHAT_APPEARANCE_SETTINGS_PATH
        && matches!(settings_window.current_file, SettingsUiFile::User)
    {
        // Chat appearance groups several separate preferences. Keep the AI
        // navigation available instead of filtering by a synthetic JSON key.
        settings_window.open_root_page("AI", window, cx);
        if settings_window.navigate_to_sub_page(path, window, cx) {
            return;
        }
    }

    let query = format!("#{}", setting_path(path, None));
    settings_window.search_task.take();
    let indices = settings_window.filter_by_json_path(&query);

    if settings_window.search_bar.read(cx).text(cx) != query {
        settings_window.opening_link = true;
        settings_window.search_bar.update(cx, |editor, cx| {
            editor.set_text(query.clone(), window, cx);
        });
    }
    // Replacing a page can unmount the focused input or the button that
    // opened this link. Keep keyboard actions attached to the dialog.
    settings_window
        .search_bar
        .focus_handle(cx)
        .focus(window, cx);
    settings_window.apply_match_indices(indices.iter().copied(), &query);

    if indices.len() == 1
        && let Some(search_index) = settings_window.search_index.as_ref()
    {
        let SearchKeyLUTEntry {
            page_index,
            item_index,
            header_index,
            ..
        } = search_index.key_lut[indices[0]];
        let page = &settings_window.pages[page_index];
        let item = &page.items[item_index];

        if settings_window.filter_table[page_index][item_index]
            && let SettingsPageItem::SubPageLink(link) = item
            && let SettingsPageItem::SectionHeader(header) = page.items[header_index]
        {
            settings_window.push_sub_page(link.clone(), SharedString::from(header), window, cx);
        }
    }

    cx.notify();
}

fn open_settings_editor_at_target(
    path: Option<&str>,
    target_file: Option<SettingsFileTarget>,
    workspace_handle: Option<WindowHandle<MultiWorkspace>>,
    cx: &mut App,
) {
    let path = path.map(ToOwned::to_owned);
    open_settings_editor_with(workspace_handle, cx, move |settings_window, window, cx| {
        if let Some(target_file) = target_file {
            select_settings_file_target(target_file, settings_window, window, cx);
        }
        if let Some(path) = path {
            open_settings_path(&path, settings_window, window, cx);
        } else if target_file.is_some() {
            cx.notify();
        }
    });
}

pub fn open_skill_creator(
    open_mode: pages::SkillCreatorOpenMode,
    workspace_handle: Option<WindowHandle<MultiWorkspace>>,
    cx: &mut App,
) {
    open_settings_editor_with(workspace_handle, cx, |settings_window, window, cx| {
        settings_window.navigate_to_skill_creator(open_mode, window, cx);
    });
}

type SettingsOpenRequest = (
    Option<WindowHandle<MultiWorkspace>>,
    Box<dyn FnOnce(&mut SettingsWindow, &mut Window, &mut Context<SettingsWindow>)>,
);

#[derive(Default)]
struct PendingSettingsOpen {
    requests: Vec<SettingsOpenRequest>,
}

impl Global for PendingSettingsOpen {}

fn open_settings_editor_with(
    workspace_handle: Option<WindowHandle<MultiWorkspace>>,
    cx: &mut App,
    callback: impl FnOnce(&mut SettingsWindow, &mut Window, &mut Context<SettingsWindow>) + 'static,
) {
    telemetry::event!("Settings Viewed");

    if cx.has_global::<PendingSettingsOpen>() {
        cx.global_mut::<PendingSettingsOpen>()
            .requests
            .push((workspace_handle, Box::new(callback)));
        return;
    }

    let existing_window = cx
        .windows()
        .into_iter()
        .find_map(|window| window.downcast::<SettingsWindow>());

    if let Some(existing_window) = existing_window {
        // Both the workspace and the settings window can dispatch this action.
        // Wait for GPUI to release the caller before refreshing the tabs.
        cx.defer(move |cx| {
            existing_window
                .update(cx, |settings_window, window, cx| {
                    settings_window.activate_from(workspace_handle, window, cx);
                    callback(settings_window, window, cx);
                })
                .log_err();
        });
        return;
    }

    cx.set_global(PendingSettingsOpen::default());

    // We have to defer this to get the workspace off the stack.
    cx.defer(move |cx| {
        let current_rem_size: f32 = theme_settings::ThemeSettings::get_global(cx)
            .ui_font_size(cx)
            .into();

        let default_bounds = DEFAULT_ADDITIONAL_WINDOW_SIZE;
        let default_rem_size = 16.0;
        let scale_factor = current_rem_size / default_rem_size;
        let scaled_bounds: gpui::Size<Pixels> = default_bounds.map(|axis| axis * scale_factor);
        let display_id = cx.active_display().map(|display| display.id());

        let app_id = ReleaseChannel::global(cx).app_id();
        let window_decorations = match std::env::var("ZED_WINDOW_DECORATIONS") {
            Ok(val) if val == "server" => gpui::WindowDecorations::Server,
            Ok(val) if val == "client" => gpui::WindowDecorations::Client,
            _ => match WorkspaceSettings::get_global(cx).window_decorations {
                settings::WindowDecorations::Server => gpui::WindowDecorations::Server,
                settings::WindowDecorations::Client => gpui::WindowDecorations::Client,
            },
        };

        let visible = jdk_manager::preview_size(cx).is_none();
        let open_window = cx.open_window(
            WindowOptions {
                titlebar: Some(TitlebarOptions {
                    title: Some(ui::t("Luma — Settings").into()),
                    appears_transparent: true,
                    traffic_light_position: Some(point(px(12.0), px(12.0))),
                }),
                focus: visible,
                show: visible,
                is_movable: true,
                kind: gpui::WindowKind::Normal,
                window_background: cx.theme().window_background_appearance(),
                app_id: Some(app_id.to_owned()),
                window_decorations: Some(window_decorations),
                window_min_size: Some(gpui::Size {
                    // Do not make the settings window thinner than this,
                    // otherwise, the space used to display the actual content
                    // gets so small that certain sections grow too tall due
                    // to intense text wrapping.
                    width: SIDEBAR_WIDTH + CONTENT_MIN_WIDTH,
                    height: px(240.0),
                }),
                window_bounds: Some(WindowBounds::centered(display_id, scaled_bounds, cx)),
                display_id,
                ..Default::default()
            },
            move |window, cx| {
                let settings_window =
                    cx.new(|cx| SettingsWindow::new(workspace_handle, window, cx));
                settings_window.update(cx, |settings_window, cx| {
                    callback(settings_window, window, cx);
                });

                settings_window
            },
        );
        cx.spawn(async move |cx| {
            let result = async {
                let settings_window = open_window.await?;
                loop {
                    let requests = cx.update(|cx| {
                        std::mem::take(&mut cx.global_mut::<PendingSettingsOpen>().requests)
                    });
                    if requests.is_empty() {
                        break;
                    }
                    for (workspace_handle, callback) in requests {
                        settings_window.update(cx, |settings_window, window, cx| {
                            settings_window.activate_from(workspace_handle, window, cx);
                            callback(settings_window, window, cx);
                        })?;
                    }
                }
                anyhow::Ok(())
            }
            .await;
            cx.update(|cx| {
                cx.remove_global::<PendingSettingsOpen>();
            });
            result
        })
        .detach_and_log_err(cx);
    });
}

thread_local! {
    static FIELD_LANGUAGE: RefCell<Option<SharedString>> = const { RefCell::new(None) };
    static EXPLICIT_FIELD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

// Field selectors are function pointers shared with the settings store. Scope
// them to this synchronous render or write, never to the lifetime of a window.
struct LanguageScope(Option<SharedString>);

impl LanguageScope {
    fn enter(language: Option<SharedString>) -> Self {
        Self(FIELD_LANGUAGE.replace(language))
    }
}

impl Drop for LanguageScope {
    fn drop(&mut self) {
        FIELD_LANGUAGE.set(self.0.take());
    }
}

fn capture_language() -> Option<SharedString> {
    FIELD_LANGUAGE.with_borrow(Clone::clone)
}

fn with_language<R>(language: Option<SharedString>, callback: impl FnOnce() -> R) -> R {
    let _scope = LanguageScope::enter(language);
    callback()
}

pub struct SettingsWindow {
    maven: maven_settings::State,
    title_bar: Option<Entity<PlatformTitleBar>>,
    original_window: Option<WindowHandle<MultiWorkspace>>,
    unavailable_action_page: Option<&'static str>,
    files: Vec<(SettingsUiFile, FocusHandle)>,
    worktree_root_dirs: HashMap<WorktreeId, String>,
    current_file: SettingsUiFile,
    pages: Vec<SettingsPage>,
    sub_page_stack: Vec<SubPage>,
    opening_link: bool,
    search_bar: Entity<Editor>,
    search_task: Option<Task<()>>,
    changes: SettingsChanges,
    /// Index into navbar_entries
    navbar_entry: usize,
    navbar_entries: Vec<NavBarEntry>,
    navbar_scroll_handle: UniformListScrollHandle,
    /// [page_index][page_item_index] will be false
    /// when the item is filtered out either by searches
    /// or by the current file
    navbar_focus_subscriptions: Vec<gpui::Subscription>,
    filter_table: Vec<Vec<bool>>,
    has_query: bool,
    content_handles: Vec<Vec<Entity<NonFocusableHandle>>>,
    focus_handle: FocusHandle,
    navbar_focus_handle: Entity<NonFocusableHandle>,
    content_focus_handle: Entity<NonFocusableHandle>,
    files_focus_handle: FocusHandle,
    search_index: Option<Arc<SearchIndex>>,
    list_state: ListState,
    bottom_spacer_height: Pixels,
    shown_errors: HashSet<String>,
    pub(crate) hidden_deleted_skills: HashSet<crate::pages::DeletedSkill>,
    pub(crate) regex_validation_error: Option<String>,
    last_copied_link_path: Option<SharedString>,
    /// Cached configuration views per provider, created lazily.
    pub(crate) provider_configuration_views:
        HashMap<language_model::LanguageModelProviderId, gpui::AnyView>,
    /// The provider whose configuration sub-page is currently open, if any.
    pub(crate) configuring_provider: Option<language_model::LanguageModelProviderId>,
    /// Directory path of the skill whose share link was most recently copied,
    /// used to show a transient "copied" checkmark on its share button.
    pub(crate) last_copied_skill_directory_path: Option<PathBuf>,
    /// State for the active "add OpenAI/Anthropic-compatible provider" form sub-page, if open.
    pub(crate) llm_provider_form: Option<LlmProviderForm>,
    /// Stable focus handle for the LLM "Add Provider" button, so it can show a
    /// focus ring when the page auto-focuses it on open (which happens via mouse,
    /// where `focus_visible` styling would otherwise be suppressed).
    pub(crate) llm_provider_add_focus_handle: FocusHandle,
    /// State for the active "add/edit custom MCP server" form sub-page, if open.
    pub(crate) mcp_server_form: Option<McpServerForm>,
    /// Stable focus handle for the MCP "Add Server" button, so it can show a
    /// focus ring when the page auto-focuses it on open (which happens via mouse,
    /// where `focus_visible` styling would otherwise be suppressed).
    pub(crate) mcp_add_server_focus_handle: FocusHandle,
    /// State for the active "add/edit custom external agent" form sub-page, if open.
    pub(crate) custom_agent_form: Option<CustomAgentForm>,
    /// Stable focus handle for the external agents "Add Agent" button, so it can
    /// show a focus ring when the page auto-focuses it on open (which happens via
    /// mouse, where `focus_visible` styling would otherwise be suppressed).
    pub(crate) external_agent_add_focus_handle: FocusHandle,
    skill_creator_page: Option<(Entity<pages::SkillCreatorPage>, Subscription)>,
    git_prompt_pages: pages::GitPromptPages,
}

fn matches_setting_word(word: &str, query: &str) -> bool {
    // Chinese words are not separated by whitespace.
    word.starts_with(query) || (!query.is_ascii() && word.contains(query))
}

struct SearchDocument {
    id: usize,
    words: Vec<String>,
}

struct SearchIndex {
    documents: Vec<SearchDocument>,
    fuzzy_match_candidates: Vec<StringMatchCandidate>,
    key_lut: Vec<SearchKeyLUTEntry>,
}

struct SearchKeyLUTEntry {
    page_index: usize,
    header_index: usize,
    item_index: usize,
    json_path: Option<SharedString>,
}

struct SubPage {
    link: SubPageLink,
    section_header: SharedString,
    scroll_handle: ScrollHandle,
    catalog: Option<AgentCatalog>,
    language_items: Box<[SettingsPageItem]>,
}

impl SubPage {
    fn new(link: SubPageLink, section_header: SharedString) -> Self {
        let language_items = if link.r#type == SubPageType::Language {
            with_language(Some(link.title.clone()), page_data::language_page_items)
        } else {
            Box::default()
        };
        SubPage {
            language_items,
            link,
            section_header,
            scroll_handle: ScrollHandle::new(),
            catalog: None,
        }
    }
}

#[derive(Debug)]
struct NavBarEntry {
    title: &'static str,
    is_root: bool,
    expanded: bool,
    page_index: usize,
    item_index: Option<usize>,
    focus_handle: FocusHandle,
}

struct SettingsPage {
    title: &'static str,
    items: Box<[SettingsPageItem]>,
}

#[derive(PartialEq)]
enum SettingsPageItem {
    SectionHeader(&'static str),
    SettingItem(SettingItem),
    SubPageLink(SubPageLink),
    DynamicItem(DynamicItem),
    ActionLink(ActionLink),
    ZedAccount,
}

impl std::fmt::Debug for SettingsPageItem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SettingsPageItem::ZedAccount => write!(f, "ZedAccount"),
            SettingsPageItem::SectionHeader(header) => write!(f, "SectionHeader({})", header),
            SettingsPageItem::SettingItem(setting_item) => {
                write!(f, "SettingItem({})", setting_item.title)
            }
            SettingsPageItem::SubPageLink(sub_page_link) => {
                write!(f, "SubPageLink({})", sub_page_link.title)
            }
            SettingsPageItem::DynamicItem(dynamic_item) => {
                write!(f, "DynamicItem({})", dynamic_item.discriminant.title)
            }
            SettingsPageItem::ActionLink(action_link) => {
                write!(f, "ActionLink({})", action_link.title)
            }
        }
    }
}

impl SettingsPageItem {
    fn header_text(&self) -> Option<&'static str> {
        match self {
            SettingsPageItem::SectionHeader(header) => Some(header),
            _ => None,
        }
    }

    fn render(
        &self,
        settings_window: &SettingsWindow,
        item_index: usize,
        bottom_border: bool,
        extra_bottom_padding: bool,
        window: &mut Window,
        cx: &mut Context<SettingsWindow>,
    ) -> AnyElement {
        let _scope = LanguageScope::enter(settings_window.current_language());
        let file = settings_window.current_file.clone();

        let apply_padding = |element: Stateful<Div>| -> Stateful<Div> {
            let element = element.pt_4();
            if extra_bottom_padding {
                element.pb_10()
            } else {
                element.pb_4()
            }
        };

        let mut render_setting_item_inner =
            |setting_item: &SettingItem,
             padding: bool,
             sub_field: bool,
             cx: &mut Context<SettingsWindow>| {
                let renderer = cx.default_global::<SettingFieldRenderer>().clone();
                let (_, found) =
                    setting_item
                        .field
                        .file_set_in(file.clone(), &settings_window.changes, cx);

                let renderers = renderer.renderers.borrow();

                let field_renderer =
                    renderers.get(&AnySettingField::type_id(setting_item.field.as_ref()));
                let field_renderer_or_warning =
                    field_renderer.ok_or("NO RENDERER").and_then(|renderer| {
                        if cfg!(debug_assertions)
                            && !found
                            && !setting_item
                                .metadata
                                .as_ref()
                                .is_some_and(|metadata| metadata.allow_unset)
                        {
                            Err("NO DEFAULT")
                        } else {
                            Ok(renderer)
                        }
                    });

                let field = match field_renderer_or_warning {
                    Ok(_) if maven_settings::is_path(setting_item) => {
                        settings_window.render_maven_path(setting_item, window, cx)
                    }
                    Ok(field_renderer) => window.with_id(item_index, |window| {
                        field_renderer(
                            settings_window,
                            setting_item,
                            file.clone(),
                            setting_item.metadata.as_deref(),
                            sub_field,
                            window,
                            cx,
                        )
                    }),
                    Err(warning) => render_settings_item(
                        settings_window,
                        setting_item,
                        file.clone(),
                        Button::new("error-warning", warning)
                            .style(ButtonStyle::Outlined)
                            .size(ButtonSize::Medium)
                            .start_icon(Icon::new(IconName::Debug).color(Color::Error))
                            .tab_index(0_isize)
                            .tooltip(Tooltip::text(setting_item.field.type_name()))
                            .into_any_element(),
                        sub_field,
                        cx,
                    ),
                };

                let field = if padding
                    && setting_item
                        .field
                        .json_path()
                        .is_some_and(|key| key.starts_with("maven."))
                {
                    field.py_2()
                } else if padding {
                    field.map(apply_padding)
                } else {
                    field
                };

                (field, field_renderer_or_warning.is_ok())
            };

        match self {
            SettingsPageItem::SectionHeader("Advanced Maven paths")
                if !settings_window.has_query =>
            {
                settings_window.render_maven_disclosure(cx)
            }
            SettingsPageItem::SectionHeader(header) => {
                SettingsSectionHeader::new(SharedString::new_static(ui::t(header)))
                    .into_any_element()
            }
            SettingsPageItem::SettingItem(setting_item) => {
                let (field_with_padding, _) =
                    render_setting_item_inner(setting_item, true, false, cx);

                v_flex()
                    .group("setting-item")
                    .px_8()
                    .child(field_with_padding)
                    .when(bottom_border, |this| this.child(Divider::horizontal()))
                    .into_any_element()
            }
            SettingsPageItem::SubPageLink(sub_page_link) => v_flex()
                .group("setting-item")
                .px_8()
                .child(
                    h_flex()
                        .id(sub_page_link.title.clone())
                        .w_full()
                        .min_w_0()
                        .justify_between()
                        .map(apply_padding)
                        .child(
                            v_flex()
                                .relative()
                                .w_full()
                                .max_w_1_2()
                                .child(
                                    h_flex()
                                        .gap_1p5()
                                        .when_some(sub_page_link.agent_icon(), |this, icon| {
                                            this.child(Icon::new(icon).color(Color::Muted))
                                        })
                                        .child(Label::new(sub_page_link.display_title())),
                                )
                                .when_some(
                                    sub_page_link.description.as_ref(),
                                    |this, description| {
                                        this.child(
                                            Label::new(ui::t(description).to_owned())
                                                .size(LabelSize::Small)
                                                .color(Color::Muted),
                                        )
                                    },
                                ),
                        )
                        .child(
                            Button::new(
                                ("sub-page".into(), sub_page_link.title.clone()),
                                sub_page_link.action_label(),
                            )
                            .aria_label(format!(
                                "{} {}",
                                sub_page_link.action_label(),
                                sub_page_link.display_title()
                            ))
                            .tab_index(0_isize)
                            .end_icon(
                                Icon::new(IconName::ChevronRight)
                                    .size(IconSize::Small)
                                    .color(Color::Muted),
                            )
                            .style(ButtonStyle::OutlinedGhost)
                            .size(ButtonSize::Medium)
                            .on_click({
                                let sub_page_link = sub_page_link.clone();
                                cx.listener(move |this, _, window, cx| {
                                    let header_text = this
                                        .sub_page_stack
                                        .last()
                                        .map(|sub_page| sub_page.link.title.clone())
                                        .or_else(|| {
                                            this.current_page()
                                                .items
                                                .iter()
                                                .take(item_index)
                                                .rev()
                                                .find_map(|item| {
                                                    item.header_text().map(SharedString::new_static)
                                                })
                                        });

                                    let Some(header) = header_text else {
                                        unreachable!(
                                            "All items always have a section header above them"
                                        )
                                    };

                                    this.push_sub_page(sub_page_link.clone(), header, window, cx)
                                })
                            }),
                        )
                        .child(render_settings_item_link(
                            sub_page_link.title.clone(),
                            sub_page_link.settings_path(),
                            false,
                            settings_window,
                            cx,
                        )),
                )
                .when(bottom_border, |this| this.child(Divider::horizontal()))
                .into_any_element(),
            SettingsPageItem::DynamicItem(DynamicItem {
                discriminant: discriminant_setting_item,
                pick_discriminant,
                fields,
            }) => {
                let discriminant = settings_window
                    .changes
                    .value(&file, *pick_discriminant, cx)
                    .1;

                let (discriminant_element, rendered_ok) =
                    render_setting_item_inner(discriminant_setting_item, true, false, cx);

                let has_sub_fields =
                    rendered_ok && discriminant.is_some_and(|d| !fields[d].is_empty());

                let mut content = v_flex()
                    .id("dynamic-item")
                    .child(
                        div()
                            .group("setting-item")
                            .px_8()
                            .child(discriminant_element.when(has_sub_fields, |this| this.pb_4())),
                    )
                    .when(!has_sub_fields && bottom_border, |this| {
                        this.child(h_flex().px_8().child(Divider::horizontal()))
                    });

                if rendered_ok {
                    let discriminant =
                        discriminant.expect("This should be Some if rendered_ok is true");
                    let sub_fields = &fields[discriminant];
                    let sub_field_count = sub_fields.len();

                    for (index, field) in sub_fields.iter().enumerate() {
                        let is_last_sub_field = index == sub_field_count - 1;
                        let (raw_field, _) = render_setting_item_inner(field, false, true, cx);

                        content = content.child(
                            raw_field
                                .group("setting-sub-item")
                                .mx_8()
                                .p_4()
                                .border_t_1()
                                .when(is_last_sub_field, |this| this.border_b_1())
                                .when(is_last_sub_field && extra_bottom_padding, |this| {
                                    this.mb_8()
                                })
                                .border_dashed()
                                .border_color(cx.theme().colors().border_variant)
                                .bg(cx.theme().colors().element_background.opacity(0.2)),
                        );
                    }
                }

                return content.into_any_element();
            }
            SettingsPageItem::ZedAccount => v_flex()
                .px_8()
                .child(components::zed_account::render(window, cx).map(apply_padding))
                .when(bottom_border, |this| this.child(Divider::horizontal()))
                .into_any_element(),
            SettingsPageItem::ActionLink(action_link) => v_flex()
                .group("setting-item")
                .px_8()
                .child(
                    h_flex()
                        .id(action_link.title.clone())
                        .w_full()
                        .min_w_0()
                        .justify_between()
                        .map(apply_padding)
                        .child(
                            v_flex()
                                .relative()
                                .w_full()
                                .max_w_1_2()
                                .child(Label::new(ui::t(&action_link.title).to_owned()))
                                .when_some(
                                    action_link.description.as_ref(),
                                    |this, description| {
                                        this.child(
                                            Label::new(ui::t(description).to_owned())
                                                .size(LabelSize::Small)
                                                .color(Color::Muted),
                                        )
                                    },
                                ),
                        )
                        .child(
                            Button::new(
                                ("action-link".into(), action_link.title.clone()),
                                ui::t(&action_link.button_text).to_owned(),
                            )
                            .tab_index(0_isize)
                            .end_icon(
                                Icon::new(IconName::ArrowUpRight)
                                    .size(IconSize::Small)
                                    .color(Color::Muted),
                            )
                            .style(ButtonStyle::OutlinedGhost)
                            .size(ButtonSize::Medium)
                            .on_click({
                                let on_click = action_link.on_click.clone();
                                cx.listener(move |this, _, window, cx| {
                                    on_click(this, window, cx);
                                })
                            }),
                        ),
                )
                .when(bottom_border, |this| this.child(Divider::horizontal()))
                .into_any_element(),
        }
    }
}

/// Shared layout for both JSON-backed and non-JSON-backed setting items.
///
/// Renders title + description on the left, control on the right, with
/// optional reset button and copy-link icon.
fn render_settings_item_layout(
    settings_window: &SettingsWindow,
    title: &'static str,
    description: &'static str,
    control: AnyElement,
    reset_fn: Option<Box<dyn Fn(&mut Window, &mut App)>>,
    modified_in: Option<String>,
    field: Option<&dyn AnySettingField>,
    sub_field: bool,
    cx: &mut Context<'_, SettingsWindow>,
) -> Stateful<Div> {
    let modified = field.is_some_and(|field| {
        field.modified(&settings_window.current_file, &settings_window.changes, cx)
    });
    let json_path = field.and_then(AnySettingField::json_path);
    // Note: the row itself is intentionally not exposed as a labeled group.
    // Each control names and describes itself (via the setting title and
    // description), so adding a group with the same label here would make
    // screen readers announce the setting name twice.
    h_flex()
        .id(title)
        .min_w_0()
        .justify_between()
        .child(
            v_flex()
                .relative()
                .w_full()
                .max_w_2_3()
                .min_w_0()
                .child(
                    h_flex()
                        .w_full()
                        .gap_1()
                        .child(
                            Label::new(ui::t(title))
                                .when(modified, |label| label.color(Color::Accent)),
                        )
                        .when_some(reset_fn, |this, reset_to_default| {
                            this.child(
                                IconButton::new("reset-to-default-btn", IconName::Undo)
                                    .icon_color(Color::Muted)
                                    .icon_size(IconSize::Small)
                                    .aria_label(ui::t("Reset to Default"))
                                    .tooltip(Tooltip::text(ui::t("Reset to Default")))
                                    .on_click(move |_, window, cx| {
                                        reset_to_default(window, cx);
                                    }),
                            )
                        })
                        .when_some(modified_in, |this, modified_in| {
                            this.child(
                                Label::new(if ui::is_chinese() {
                                    format!("—  已在「{modified_in}」中修改")
                                } else {
                                    format!("\u{2014}  Modified in {modified_in}")
                                })
                                .color(Color::Muted)
                                .size(LabelSize::Small),
                            )
                        }),
                )
                .when(
                    !description.is_empty()
                        || !json_path.is_some_and(|path| path.starts_with("maven.")),
                    |column| {
                        column.child(
                            Label::new(SharedString::new_static(ui::t(description)))
                                .size(LabelSize::Small)
                                .color(Color::Muted)
                                .render_code_spans(),
                        )
                    },
                ),
        )
        .child(control)
        .when(
            settings_window.sub_page_stack.is_empty() || capture_language().is_some(),
            |this| {
                this.child(render_settings_item_link(
                    description,
                    json_path.map(|path| setting_path(path, capture_language().as_deref())),
                    sub_field,
                    settings_window,
                    cx,
                ))
            },
        )
}

fn render_settings_item(
    settings_window: &SettingsWindow,
    setting_item: &SettingItem,
    file: SettingsUiFile,
    control: AnyElement,
    sub_field: bool,
    cx: &mut Context<'_, SettingsWindow>,
) -> Stateful<Div> {
    let (found_in_file, _) =
        setting_item
            .field
            .file_set_in(file.clone(), &settings_window.changes, cx);
    let file_set_in = SettingsUiFile::from_settings(found_in_file.clone());

    let explicit = setting_item
        .field
        .explicit(&file, &settings_window.changes, cx);
    let reset_fn = if sub_field || !explicit {
        None
    } else {
        setting_item
            .field
            .reset_to_default_fn(&file, &found_in_file, cx)
    };

    let modified_in = file_set_in
        .filter(|f| f != &file && !explicit)
        .and_then(|f| settings_window.display_name(&f));

    let control = if setting_item.field.is_overridden_by_organization(cx) {
        h_flex()
            .gap_2()
            .child(
                div()
                    .id(format!(
                        "{}-organization-configuration-warning",
                        setting_item.title
                    ))
                    .child(
                        Icon::new(IconName::Warning)
                            .size(IconSize::Small)
                            .color(Color::Warning),
                    )
                    .tooltip(|_, cx| {
                        Tooltip::with_meta(
                            ui::t("Overridden by Organization"),
                            None,
                            ui::t("Contact your organization admins to adjust this setting."),
                            cx,
                        )
                    }),
            )
            .child(control)
            .into_any_element()
    } else {
        control
    };

    render_settings_item_layout(
        settings_window,
        setting_item.title,
        setting_item.description,
        control,
        reset_fn,
        modified_in,
        Some(setting_item.field.as_ref()),
        sub_field,
        cx,
    )
}

fn render_settings_item_link(
    id: impl Into<ElementId>,
    json_path: Option<SharedString>,
    sub_field: bool,
    settings_window: &SettingsWindow,
    cx: &mut Context<'_, SettingsWindow>,
) -> impl IntoElement {
    let copied_link_matches =
        json_path.is_some() && json_path == settings_window.last_copied_link_path;

    let (link_icon, link_icon_color) = if copied_link_matches {
        (IconName::Check, Color::Success)
    } else {
        (IconName::Link, Color::Muted)
    };

    div()
        .debug_selector({
            let path = json_path.clone();
            move || format!("settings-link-{}", path.as_deref().unwrap_or_default())
        })
        .absolute()
        .top(rems_from_px(18_f32))
        .map(|this| {
            if sub_field {
                this.visible_on_hover("setting-sub-item")
                    .left(rems_from_px(-8.5_f32))
            } else {
                this.visible_on_hover("setting-item")
                    .left(rems_from_px(-22.0_f32))
            }
        })
        .child(
            IconButton::new((id.into(), "copy-link-btn"), link_icon)
                .icon_color(link_icon_color)
                .icon_size(IconSize::Small)
                .shape(IconButtonShape::Square)
                .aria_label(ui::t("Copy Link"))
                .tooltip(Tooltip::text(ui::t("Copy Link")))
                .when_some(json_path, |this, path| {
                    this.on_click(cx.listener(move |this, _, _, cx| {
                        let link = format!("luma://settings/{}", path);
                        cx.write_to_clipboard(ClipboardItem::new_string(link));
                        this.last_copied_link_path = Some(path.clone());
                        cx.notify();
                    }))
                }),
        )
}

struct SettingItem {
    title: &'static str,
    description: &'static str,
    field: Box<dyn AnySettingField>,
    metadata: Option<Box<SettingsFieldMetadata>>,
    files: FileMask,
}

struct DynamicItem {
    discriminant: SettingItem,
    pick_discriminant: fn(&SettingsContent) -> Option<usize>,
    fields: Vec<Vec<SettingItem>>,
}

impl PartialEq for DynamicItem {
    fn eq(&self, other: &Self) -> bool {
        self.discriminant == other.discriminant && self.fields == other.fields
    }
}

#[derive(PartialEq, Eq, Clone, Copy)]
struct FileMask(u8);

impl std::fmt::Debug for FileMask {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "FileMask(")?;
        let mut items = vec![];

        if self.contains(USER) {
            items.push("USER");
        }
        if self.contains(PROJECT) {
            items.push("LOCAL");
        }
        if self.contains(SERVER) {
            items.push("SERVER");
        }

        write!(f, "{})", items.join(" | "))
    }
}

const USER: FileMask = FileMask(1 << 0);
const PROJECT: FileMask = FileMask(1 << 2);
const SERVER: FileMask = FileMask(1 << 3);

impl std::ops::BitAnd for FileMask {
    type Output = Self;

    fn bitand(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }
}

impl std::ops::BitOr for FileMask {
    type Output = Self;

    fn bitor(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

impl FileMask {
    fn contains(&self, other: FileMask) -> bool {
        self.0 & other.0 != 0
    }
}

impl PartialEq for SettingItem {
    fn eq(&self, other: &Self) -> bool {
        self.title == other.title
            && self.description == other.description
            && (match (&self.metadata, &other.metadata) {
                (None, None) => true,
                (Some(m1), Some(m2)) => m1.placeholder == m2.placeholder,
                _ => false,
            })
    }
}

#[derive(Clone, PartialEq, Default)]
enum SubPageType {
    Language,
    SkillCreator,
    AgentCatalog(AgentCatalogKind),
    #[default]
    Other,
}

#[derive(Clone)]
struct SubPageLink {
    title: SharedString,
    r#type: SubPageType,
    description: Option<SharedString>,
    search_aliases: &'static [&'static str],
    /// See [`SettingField.json_path`]
    json_path: Option<&'static str>,
    /// Whether or not the settings in this sub page are configurable in settings.json
    /// Removes the "Edit in settings.json" button from the page.
    in_json: bool,
    files: FileMask,
    render:
        fn(&SettingsWindow, &ScrollHandle, &mut Window, &mut Context<SettingsWindow>) -> AnyElement,
}

impl SubPageLink {
    fn settings_path(&self) -> Option<SharedString> {
        if self.r#type == SubPageType::Language {
            Some(language_path(&self.title))
        } else {
            self.json_path.map(SharedString::new_static)
        }
    }

    fn action_label(&self) -> &'static str {
        if self.json_path == Some("native_runtimes") {
            ui::t("Open")
        } else {
            ui::t("Configure")
        }
    }

    fn agent_icon(&self) -> Option<IconName> {
        match self.r#type {
            SubPageType::AgentCatalog(kind) => Some(kind.icon()),
            _ => match self.json_path {
                Some("llm_providers") => Some(IconName::AgentModel),
                Some("native_runtimes") => Some(IconName::AgentActivity),
                Some(agent_settings::CHAT_APPEARANCE_SETTINGS_PATH) => Some(IconName::FontSize),
                Some(zed_actions::AGENT_SANDBOX_SETTINGS_PATH) => Some(IconName::Lock),
                _ => None,
            },
        }
    }

    fn display_title(&self) -> SharedString {
        if matches!(self.r#type, SubPageType::Language) {
            self.title.clone()
        } else {
            ui::t(&self.title).to_owned().into()
        }
    }
}

impl PartialEq for SubPageLink {
    fn eq(&self, other: &Self) -> bool {
        self.title == other.title
    }
}

#[derive(Clone)]
struct ActionLink {
    title: SharedString,
    description: Option<SharedString>,
    button_text: SharedString,
    on_click: Arc<dyn Fn(&mut SettingsWindow, &mut Window, &mut App) + Send + Sync>,
    files: FileMask,
}

impl PartialEq for ActionLink {
    fn eq(&self, other: &Self) -> bool {
        self.title == other.title
    }
}

fn all_language_names(cx: &App) -> Vec<SharedString> {
    let state = workspace::AppState::global(cx);
    let mut names = state.languages.language_names();
    // Project Structure can open Java settings before its extension has loaded.
    if !names.iter().any(|name| name.as_ref() == "Java") {
        let index = names.partition_point(|name| name.as_ref().to_lowercase().as_str() < "java");
        names.insert(index, "Java".into());
    }
    names
        .into_iter()
        .filter(|name| name.as_ref() != "Zed Keybind Context")
        .map(Into::into)
        .collect()
}

#[derive(Clone, PartialEq, Debug)]
enum SettingsUiFile {
    Layer(UserSettingsLayer),
    User,                                // Uses all settings.
    Project((WorktreeId, Arc<RelPath>)), // Has a special name, and special set of settings
    Server(&'static str),                // Uses a special name, and the user settings
}

impl SettingsUiFile {
    fn setting_type(&self) -> &'static str {
        match self {
            SettingsUiFile::User => "User",
            SettingsUiFile::Layer(_) => "Override",
            SettingsUiFile::Project(_) => "Project",
            SettingsUiFile::Server(_) => "Server",
        }
    }

    fn is_server(&self) -> bool {
        matches!(self, SettingsUiFile::Server(_))
    }

    fn worktree_id(&self) -> Option<WorktreeId> {
        match self {
            SettingsUiFile::User | SettingsUiFile::Layer(_) => None,
            SettingsUiFile::Project((worktree_id, _)) => Some(*worktree_id),
            SettingsUiFile::Server(_) => None,
        }
    }

    fn from_settings(file: settings::SettingsFile) -> Option<Self> {
        Some(match file {
            settings::SettingsFile::User => SettingsUiFile::User,
            settings::SettingsFile::Project(location) => SettingsUiFile::Project(location),
            settings::SettingsFile::Server => SettingsUiFile::Server("todo: server name"),
            settings::SettingsFile::Default => return None,
            settings::SettingsFile::Global => return None,
        })
    }

    fn to_settings(&self) -> settings::SettingsFile {
        match self {
            SettingsUiFile::User | SettingsUiFile::Layer(_) => settings::SettingsFile::User,
            SettingsUiFile::Project(location) => settings::SettingsFile::Project(location.clone()),
            SettingsUiFile::Server(_) => settings::SettingsFile::Server,
        }
    }

    fn persisted<'a>(&self, cx: &'a App) -> Option<&'a SettingsContent> {
        let store = SettingsStore::global(cx);
        match self {
            Self::Layer(layer) => layer.content(store.raw_user_settings()?),
            _ => store.get_content_for_file(self.to_settings()),
        }
    }

    fn mask(&self) -> FileMask {
        match self {
            SettingsUiFile::User | SettingsUiFile::Layer(_) => USER,
            SettingsUiFile::Project(_) => PROJECT,
            SettingsUiFile::Server(_) => SERVER,
        }
    }
}

impl SettingsWindow {
    fn current_language(&self) -> Option<SharedString> {
        self.sub_page_stack
            .iter()
            .rev()
            .find(|page| page.link.r#type == SubPageType::Language)
            .map(|page| page.link.title.clone())
    }

    #[cfg(feature = "test-support")]
    pub fn chat_appearance_visible(&self) -> bool {
        self.sub_page_stack.last().is_some_and(|page| {
            page.link.json_path == Some(agent_settings::CHAT_APPEARANCE_SETTINGS_PATH)
        })
    }

    #[cfg(feature = "test-support")]
    pub fn test_keymap_items(&self) -> Option<(Vec<String>, gpui::Bounds<gpui::Pixels>)> {
        if self.current_page().title != "Keymap"
            || self.has_query
            || !self.sub_page_stack.is_empty()
        {
            return None;
        }
        let mut labels = Vec::new();
        let mut action = None;
        for (index, (_, item)) in self.visible_page_items().enumerate() {
            let label = match item {
                SettingsPageItem::SectionHeader(title) => *title,
                SettingsPageItem::ActionLink(link) => {
                    // The first list item is the page heading.
                    action = self.list_state.bounds_for_item(index + 1);
                    link.button_text.as_str()
                }
                SettingsPageItem::SettingItem(item) => item.field.json_path()?,
                _ => return None,
            };
            labels.push(label.to_owned());
        }
        Some((labels, action?))
    }

    #[cfg(feature = "test-support")]
    pub fn test_with_workspace(
        original_window: Option<WindowHandle<MultiWorkspace>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new(original_window, window, cx)
    }

    fn new(
        original_window: Option<WindowHandle<MultiWorkspace>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let font_family_cache = theme::FontFamilyCache::global(cx);

        cx.spawn(async move |this, cx| {
            font_family_cache.prefetch(cx).await;
            this.update(cx, |_, cx| {
                cx.notify();
            })
        })
        .detach();

        let current_file = SettingsUiFile::User;
        let search_bar = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text(ui::t("Search settings…"), window, cx);
            editor
        });
        cx.subscribe(&search_bar, |this, _, event: &EditorEvent, cx| {
            let EditorEvent::Edited { transaction_id: _ } = event else {
                return;
            };

            if this.opening_link {
                this.opening_link = false;
                return;
            }
            this.update_matches(cx);
        })
        .detach();

        let mut ui_font_size = ThemeSettings::get_global(cx).ui_font_size(cx);
        cx.observe_global_in::<SettingsStore>(window, move |this, window, cx| {
            this.fetch_files(window, cx);

            // Whenever settings are changed, it's possible that the changed
            // settings affects the rendering of the `SettingsWindow`, like is
            // the case with `ui_font_size`. When that happens, we need to
            // instruct the `ListState` to re-measure the list items, as the
            // list item heights may have changed depending on the new font
            // size.
            let new_ui_font_size = ThemeSettings::get_global(cx).ui_font_size(cx);
            if new_ui_font_size != ui_font_size {
                this.list_state.remeasure();
                ui_font_size = new_ui_font_size;
            }

            cx.notify();
        })
        .detach();

        use feature_flags::FeatureFlagAppExt as _;
        let mut last_is_staff = cx.is_staff();
        cx.observe_global_in::<feature_flags::FeatureFlagStore>(window, move |this, window, cx| {
            let is_staff = cx.is_staff();
            if is_staff != last_is_staff {
                last_is_staff = is_staff;
                this.rebuild_pages(window, cx);
            }
        })
        .detach();

        cx.observe_global_in::<SkillIndex>(window, |this, _window, cx| {
            if let Some(skill_index) = cx.try_global::<SkillIndex>() {
                this.hidden_deleted_skills.retain(|deleted_skill| {
                    let is_deleted_skill = |skill: &agent_skills::Skill| {
                        skill.directory_path == deleted_skill.directory_path
                    };
                    match deleted_skill.remote_project_id {
                        Some(project_id) => skill_index
                            .remote_global_skills
                            .get(&project_id)
                            .is_some_and(|skills| skills.iter().any(is_deleted_skill)),
                        None => skill_index
                            .global_skills
                            .iter()
                            .chain(
                                skill_index
                                    .project_skills
                                    .iter()
                                    .flat_map(|group| group.skills.iter()),
                            )
                            .any(is_deleted_skill),
                    }
                });
            } else {
                this.hidden_deleted_skills.clear();
            }
            cx.notify();
        })
        .detach();

        let language_model_registry = language_model::LanguageModelRegistry::global(cx);
        cx.subscribe(&language_model_registry, |_, _, _event, cx| {
            cx.notify();
        })
        .detach();

        let settings = cx.weak_entity();
        window.on_window_should_close(cx, move |window, cx| {
            settings
                .update(cx, |this, cx| this.confirm_close(window, cx))
                .unwrap_or(true)
        });
        cx.on_window_closed(|cx, _window_id| {
            if let Some(existing_window) = cx
                .windows()
                .into_iter()
                .find_map(|window| window.downcast::<SettingsWindow>())
                && cx.windows().len() == 1
                && existing_window
                    .read(cx)
                    .is_ok_and(|settings| !settings.changes.dirty())
            {
                cx.update_window(*existing_window, |_, window, _| {
                    window.remove_window();
                })
                .ok();

                telemetry::event!("Settings Closed")
            }
        })
        .detach();

        let app_state = AppState::global(cx);
        let workspaces: Vec<Entity<Workspace>> = app_state
            .workspace_store
            .read(cx)
            .workspaces()
            .filter_map(|weak| weak.upgrade())
            .collect();

        for workspace in workspaces {
            let project = workspace.read(cx).project().clone();
            cx.observe_release_in(&project, window, |this, _, window, cx| {
                this.fetch_files(window, cx)
            })
            .detach();
            cx.subscribe_in(&project, window, Self::handle_project_event)
                .detach();
            cx.observe_release_in(&workspace, window, |this, _, window, cx| {
                this.fetch_files(window, cx)
            })
            .detach();
        }

        let this_weak = cx.weak_entity();
        cx.observe_new::<Project>({
            let this_weak = this_weak.clone();

            move |_, window, cx| {
                let project = cx.entity();
                let Some(window) = window else {
                    return;
                };

                this_weak
                    .update(cx, |_, cx| {
                        cx.defer_in(window, |settings_window, window, cx| {
                            settings_window.fetch_files(window, cx)
                        });
                        cx.observe_release_in(&project, window, |_, _, window, cx| {
                            cx.defer_in(window, |this, window, cx| this.fetch_files(window, cx));
                        })
                        .detach();

                        cx.subscribe_in(&project, window, Self::handle_project_event)
                            .detach();
                    })
                    .ok();
            }
        })
        .detach();

        let handle = window.window_handle();
        cx.observe_new::<Workspace>(move |workspace, _, cx| {
            let project = workspace.project().clone();
            let this_weak = this_weak.clone();

            // We defer on the settings window (via `handle`) rather than using
            // the workspace's window from observe_new. When window.defer() runs
            // its callback, it calls handle.update() which temporarily removes
            // that window from cx.windows. If we deferred on the workspace's
            // window, then when fetch_files() tries to read ALL workspaces from
            // the store (including the newly created one), it would fail with
            // "window not found" because that workspace's window would be
            // temporarily removed from cx.windows for the duration of our callback.
            handle
                .update(cx, move |_, window, cx| {
                    window.defer(cx, move |window, cx| {
                        this_weak
                            .update(cx, |this, cx| {
                                this.fetch_files(window, cx);
                                cx.observe_release_in(&project, window, |this, _, window, cx| {
                                    this.fetch_files(window, cx)
                                })
                                .detach();
                            })
                            .ok();
                    });
                })
                .ok();
        })
        .detach();

        let title_bar = if !cfg!(target_os = "macos") {
            Some(cx.new(|cx| PlatformTitleBar::new("settings-title-bar", cx)))
        } else {
            None
        };

        let list_state = gpui::ListState::new(0, gpui::ListAlignment::Top, px(0.0)).measure_all();

        let mut this = Self {
            title_bar,
            original_window,
            unavailable_action_page: None,

            worktree_root_dirs: HashMap::default(),
            files: vec![],

            current_file: current_file,
            changes: SettingsChanges::default(),
            maven: Default::default(),
            pages: vec![],
            sub_page_stack: vec![],
            opening_link: false,
            navbar_entries: vec![],
            navbar_entry: 0,
            navbar_scroll_handle: UniformListScrollHandle::default(),
            search_bar,
            search_task: None,
            filter_table: vec![],
            has_query: false,
            content_handles: vec![],
            focus_handle: cx.focus_handle(),
            navbar_focus_handle: NonFocusableHandle::new(
                NAVBAR_CONTAINER_TAB_INDEX,
                false,
                window,
                cx,
            ),
            navbar_focus_subscriptions: vec![],
            content_focus_handle: NonFocusableHandle::new(
                CONTENT_CONTAINER_TAB_INDEX,
                false,
                window,
                cx,
            ),
            files_focus_handle: cx
                .focus_handle()
                .tab_index(HEADER_CONTAINER_TAB_INDEX)
                .tab_stop(false),
            search_index: None,
            shown_errors: HashSet::default(),
            hidden_deleted_skills: HashSet::default(),
            regex_validation_error: None,
            list_state,
            bottom_spacer_height: px(0.),
            last_copied_link_path: None,
            provider_configuration_views: HashMap::default(),
            configuring_provider: None,
            last_copied_skill_directory_path: None,
            llm_provider_form: None,
            llm_provider_add_focus_handle: cx.focus_handle(),
            mcp_server_form: None,
            mcp_add_server_focus_handle: cx.focus_handle(),
            custom_agent_form: None,
            external_agent_add_focus_handle: cx.focus_handle(),
            skill_creator_page: None,
            git_prompt_pages: Default::default(),
        };

        this.fetch_files(window, cx);
        this.build_ui(window, cx);
        this.build_search_index();

        this.search_bar.update(cx, |editor, cx| {
            editor.focus_handle(cx).focus(window, cx);
        });

        this
    }

    fn open_root_page(&mut self, page: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.opening_link = false;
        self.clear_search(window, cx);
        // Cancel a preceding fuzzy search before it can navigate away again.
        self.update_matches(cx);

        let Some(navbar_entry_index) = self
            .navbar_entries
            .iter()
            .position(|entry| entry.is_root && entry.title.eq_ignore_ascii_case(page))
        else {
            log::error!("settings page not found: {page}");
            return;
        };

        self.open_and_scroll_to_navbar_entry(navbar_entry_index, None, false, window, cx);
        self.list_state.scroll_to(gpui::ListOffset::default());
    }

    fn clear_search(&mut self, window: &mut Window, cx: &mut Context<SettingsWindow>) {
        if !self.search_bar.read(cx).is_empty(cx) {
            self.search_bar.update(cx, |editor, cx| {
                editor.set_text("", window, cx);
            });
        }
    }

    fn handle_project_event(
        &mut self,
        _: &Entity<Project>,
        event: &project::Event,
        window: &mut Window,
        cx: &mut Context<SettingsWindow>,
    ) {
        match event {
            project::Event::WorktreeRemoved(_) | project::Event::WorktreeAdded(_) => {
                cx.defer_in(window, |this, window, cx| {
                    this.fetch_files(window, cx);
                });
            }
            _ => {}
        }
    }

    fn toggle_navbar_entry(&mut self, nav_entry_index: usize) {
        // We can only toggle root entries
        if !self.navbar_entries[nav_entry_index].is_root {
            return;
        }

        let expanded = &mut self.navbar_entries[nav_entry_index].expanded;
        *expanded = !*expanded;
        self.navbar_entry = nav_entry_index;
        self.reset_list_state();
    }

    fn toggle_and_focus_navbar_entry(
        &mut self,
        nav_entry_index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_navbar_entry(nav_entry_index);
        window.focus(&self.navbar_entries[nav_entry_index].focus_handle, cx);
        cx.notify();
    }

    fn toggle_navbar_entry_on_double_click(
        &mut self,
        nav_entry_index: usize,
        event: &gpui::ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(entry) = self.navbar_entries.get(nav_entry_index) else {
            return false;
        };
        if !entry.is_root || event.click_count() != 2 {
            return false;
        }

        self.toggle_and_focus_navbar_entry(nav_entry_index, window, cx);
        true
    }

    fn build_navbar(&mut self, cx: &App) {
        let mut navbar_entries = Vec::new();

        for (page_index, page) in self.pages.iter().enumerate() {
            navbar_entries.push(NavBarEntry {
                title: page.title,
                is_root: true,
                expanded: false,
                page_index,
                item_index: None,
                focus_handle: cx.focus_handle().tab_index(0).tab_stop(true),
            });

            for (item_index, item) in page.items.iter().enumerate() {
                let SettingsPageItem::SectionHeader(title) = item else {
                    continue;
                };
                navbar_entries.push(NavBarEntry {
                    title,
                    is_root: false,
                    expanded: false,
                    page_index,
                    item_index: Some(item_index),
                    focus_handle: cx.focus_handle().tab_index(0).tab_stop(true),
                });
            }
        }

        self.navbar_entries = navbar_entries;
    }

    fn setup_navbar_focus_subscriptions(
        &mut self,
        window: &mut Window,
        cx: &mut Context<SettingsWindow>,
    ) {
        let mut focus_subscriptions = Vec::new();

        for entry_index in 0..self.navbar_entries.len() {
            let focus_handle = self.navbar_entries[entry_index].focus_handle.clone();

            let subscription = cx.on_focus(
                &focus_handle,
                window,
                move |this: &mut SettingsWindow,
                      window: &mut Window,
                      cx: &mut Context<SettingsWindow>| {
                    if this.sub_page_stack.is_empty() {
                        this.open_and_scroll_to_navbar_entry(entry_index, None, false, window, cx);
                    }
                },
            );
            focus_subscriptions.push(subscription);
        }
        self.navbar_focus_subscriptions = focus_subscriptions;
    }

    fn visible_navbar_entries(&self) -> impl Iterator<Item = (usize, &NavBarEntry)> {
        let mut index = 0;
        let entries = &self.navbar_entries;
        let search_matches = &self.filter_table;
        let has_query = self.has_query;
        std::iter::from_fn(move || {
            while index < entries.len() {
                let entry = &entries[index];
                let included_in_search = if let Some(item_index) = entry.item_index {
                    search_matches[entry.page_index][item_index]
                } else {
                    search_matches[entry.page_index].iter().any(|b| *b)
                        || search_matches[entry.page_index].is_empty()
                };
                if included_in_search {
                    break;
                }
                index += 1;
            }
            if index >= self.navbar_entries.len() {
                return None;
            }
            let entry = &entries[index];
            let entry_index = index;

            index += 1;
            if entry.is_root && !entry.expanded && !has_query {
                while index < entries.len() {
                    if entries[index].is_root {
                        break;
                    }
                    index += 1;
                }
            }

            return Some((entry_index, entry));
        })
    }

    fn filter_matches_to_file(&mut self) {
        let current_file = self.current_file.mask();
        for (page, page_filter) in std::iter::zip(&self.pages, &mut self.filter_table) {
            let mut header_index = 0;
            let mut any_found_since_last_header = true;

            for (index, item) in page.items.iter().enumerate() {
                if matches!(self.current_file, SettingsUiFile::Layer(_))
                    && (page.title == "Maven"
                        || !matches!(
                            item,
                            SettingsPageItem::SectionHeader(_)
                                | SettingsPageItem::SettingItem(_)
                                | SettingsPageItem::DynamicItem(_)
                                | SettingsPageItem::SubPageLink(SubPageLink {
                                    r#type: SubPageType::Language,
                                    ..
                                })
                        ))
                {
                    page_filter[index] = false;
                    continue;
                }
                match item {
                    SettingsPageItem::SectionHeader(_) => {
                        if !any_found_since_last_header {
                            page_filter[header_index] = false;
                        }
                        header_index = index;
                        any_found_since_last_header = false;
                    }
                    SettingsPageItem::SettingItem(SettingItem { files, .. })
                    | SettingsPageItem::ActionLink(ActionLink { files, .. })
                    | SettingsPageItem::SubPageLink(SubPageLink { files, .. })
                    | SettingsPageItem::DynamicItem(DynamicItem {
                        discriminant: SettingItem { files, .. },
                        ..
                    }) => {
                        if !files.contains(current_file) {
                            page_filter[index] = false;
                        } else {
                            any_found_since_last_header = true;
                        }
                    }
                    SettingsPageItem::ZedAccount => {
                        if !USER.contains(current_file) {
                            page_filter[index] = false;
                        } else {
                            any_found_since_last_header = true;
                        }
                    }
                }
            }
            if let Some(last_header) = page_filter.get_mut(header_index)
                && !any_found_since_last_header
            {
                *last_header = false;
            }
        }
    }

    fn filter_by_json_path(&self, query: &str) -> Vec<usize> {
        let Some(path) = query.strip_prefix('#') else {
            return vec![];
        };
        let Some(search_index) = self.search_index.as_ref() else {
            return vec![];
        };
        let mut indices = vec![];
        for (index, entry) in search_index.key_lut.iter().enumerate() {
            let Some(key) = entry.json_path.as_deref() else {
                continue;
            };
            let matches = |key: &str| {
                key.strip_prefix(path)
                    .is_some_and(|tail| tail.is_empty() || tail.starts_with('.'))
            };
            if matches(key)
                || key.strip_prefix(LANGUAGE_FIELD_PREFIX).is_some_and(matches)
                || (key.starts_with("languages/")
                    && path
                        .strip_prefix(key)
                        .is_some_and(|tail| tail.starts_with('/')))
            {
                indices.push(index);
                continue;
            }
            // A dynamic field has one searchable row, with different child
            // controls depending on the selected variant.
            if let Some(SettingsPageItem::DynamicItem(group)) = self
                .pages
                .get(entry.page_index)
                .and_then(|page| page.items.get(entry.item_index))
                && group
                    .fields
                    .iter()
                    .flatten()
                    .any(|child| child.field.json_path() == Some(path))
            {
                indices.push(index);
            }
        }
        indices
    }

    fn apply_match_indices(&mut self, match_indices: impl Iterator<Item = usize>, query: &str) {
        let Some(search_index) = self.search_index.as_ref() else {
            return;
        };

        for page in &mut self.filter_table {
            page.fill(false);
        }

        for match_index in match_indices {
            let SearchKeyLUTEntry {
                page_index,
                header_index,
                item_index,
                ..
            } = search_index.key_lut[match_index];
            let page = &mut self.filter_table[page_index];
            page[header_index] = true;
            page[item_index] = true;
        }
        self.has_query = true;
        self.filter_matches_to_file();
        let query_lower = query.to_lowercase();
        let query_words: Vec<&str> = query_lower.split_whitespace().collect();
        self.open_best_matching_nav_page(&query_words);
        self.reset_list_state();
        self.scroll_content_to_best_match(&query_words);
    }

    fn update_matches(&mut self, cx: &mut Context<SettingsWindow>) {
        self.search_task.take();
        let query = self.search_bar.read(cx).text(cx);
        if query.is_empty() || self.search_index.is_none() {
            for page in &mut self.filter_table {
                page.fill(true);
            }
            self.has_query = false;
            self.filter_matches_to_file();
            self.reset_list_state();
            cx.notify();
            return;
        }

        let is_json_link_query = query.starts_with("#");
        if is_json_link_query {
            let indices = self.filter_by_json_path(&query);
            if !indices.is_empty() {
                self.apply_match_indices(indices.into_iter(), &query);
                cx.notify();
                return;
            }
        }

        let search_index = self.search_index.as_ref().unwrap().clone();

        self.search_task = Some(cx.spawn(async move |this, cx| {
            let exact_match_task = cx.background_spawn({
                let search_index = search_index.clone();
                let query = query.clone();
                async move {
                    let query_lower = query.to_lowercase();
                    let query_words: Vec<&str> = query_lower.split_whitespace().collect();
                    if query_words.is_empty() {
                        return Vec::new();
                    }
                    search_index
                        .documents
                        .iter()
                        .filter(|doc| {
                            query_words.iter().all(|query_word| {
                                doc.words
                                    .iter()
                                    .any(|doc_word| matches_setting_word(doc_word, query_word))
                            })
                        })
                        .map(|doc| doc.id)
                        .collect::<Vec<usize>>()
                }
            });
            let cancel_flag = std::sync::atomic::AtomicBool::new(false);
            let fuzzy_search_task = fuzzy::match_strings(
                search_index.fuzzy_match_candidates.as_slice(),
                &query,
                false,
                true,
                search_index.fuzzy_match_candidates.len(),
                &cancel_flag,
                cx.background_executor().clone(),
            );

            let fuzzy_matches = fuzzy_search_task.await;
            let exact_matches = exact_match_task.await;

            this.update(cx, |this, cx| {
                let exact_indices = exact_matches.into_iter();
                let fuzzy_indices = fuzzy_matches
                    .into_iter()
                    .take_while(|fuzzy_match| fuzzy_match.score >= 0.5)
                    .map(|fuzzy_match| fuzzy_match.candidate_id);
                let merged_indices = exact_indices.chain(fuzzy_indices);

                this.apply_match_indices(merged_indices, &query);
                cx.notify();
            })
            .ok();

            cx.background_executor().timer(Duration::from_secs(1)).await;
            telemetry::event!("Settings Searched", query = query)
        }));
    }

    fn build_filter_table(&mut self) {
        self.filter_table = self
            .pages
            .iter()
            .map(|page| vec![true; page.items.len()])
            .collect::<Vec<_>>();
    }

    fn build_search_index(&mut self) {
        fn split_into_words(parts: &[&str]) -> Vec<String> {
            parts
                .iter()
                .flat_map(|&part| std::iter::once(part).chain(ui::i18n::chinese_translation(part)))
                .flat_map(|s| {
                    s.split(|c: char| !c.is_alphanumeric())
                        .filter(|w| !w.is_empty())
                        .map(|w| w.to_lowercase())
                })
                .collect()
        }

        let mut key_lut: Vec<SearchKeyLUTEntry> = vec![];
        let mut documents: Vec<SearchDocument> = Vec::default();
        let mut fuzzy_match_candidates = Vec::default();

        fn push_candidates(
            fuzzy_match_candidates: &mut Vec<StringMatchCandidate>,
            key_index: usize,
            input: &str,
        ) {
            for word in input.split_ascii_whitespace().chain(
                ui::i18n::chinese_translation(input)
                    .into_iter()
                    .flat_map(str::split_ascii_whitespace),
            ) {
                fuzzy_match_candidates.push(StringMatchCandidate::new(key_index, word));
            }
        }

        // PERF: We are currently searching all items even in project files
        // where many settings are filtered out, using the logic in filter_matches_to_file
        // we could only search relevant items based on the current file
        for (page_index, page) in self.pages.iter().enumerate() {
            let mut header_index = 0;
            let mut header_str = "";
            for (item_index, item) in page.items.iter().enumerate() {
                let key_index = key_lut.len();
                let mut json_path = None;
                match item {
                    SettingsPageItem::DynamicItem(DynamicItem {
                        discriminant: item, ..
                    })
                    | SettingsPageItem::SettingItem(item) => {
                        json_path = item
                            .field
                            .json_path()
                            .map(|path| SharedString::new_static(path.trim_end_matches('$')));
                        let mut words = split_into_words(&[
                            page.title,
                            header_str,
                            item.title,
                            item.description,
                        ]);
                        if json_path.as_deref() == Some("ui_language") {
                            words.extend(split_into_words(&[
                                "简体中文 English Chinese 中文 汉化 zh-CN locale",
                            ]));
                        }
                        documents.push(SearchDocument {
                            id: key_index,
                            words,
                        });
                        push_candidates(&mut fuzzy_match_candidates, key_index, item.title);
                        push_candidates(&mut fuzzy_match_candidates, key_index, item.description);
                    }
                    SettingsPageItem::SectionHeader(header) => {
                        documents.push(SearchDocument {
                            id: key_index,
                            words: split_into_words(&[header]),
                        });
                        push_candidates(&mut fuzzy_match_candidates, key_index, header);
                        header_index = item_index;
                        header_str = *header;
                    }
                    SettingsPageItem::SubPageLink(sub_page_link) => {
                        json_path = sub_page_link.settings_path();
                        let mut parts = vec![page.title, header_str, sub_page_link.title.as_ref()];
                        parts.extend(sub_page_link.search_aliases);
                        documents.push(SearchDocument {
                            id: key_index,
                            words: split_into_words(&parts),
                        });
                        push_candidates(
                            &mut fuzzy_match_candidates,
                            key_index,
                            sub_page_link.title.as_ref(),
                        );
                        for alias in sub_page_link.search_aliases {
                            push_candidates(&mut fuzzy_match_candidates, key_index, alias);
                        }
                    }
                    SettingsPageItem::ZedAccount => {
                        let terms = [
                            page.title,
                            header_str,
                            "Zed Account",
                            "Sign In to Zed",
                            "Sign Out of Zed",
                            "Manage Subscription",
                            "Organization",
                            "Agent",
                        ];
                        documents.push(SearchDocument {
                            id: key_index,
                            words: split_into_words(&terms),
                        });
                        for term in terms.iter().skip(2) {
                            push_candidates(&mut fuzzy_match_candidates, key_index, term);
                        }
                    }
                    SettingsPageItem::ActionLink(action_link) => {
                        documents.push(SearchDocument {
                            id: key_index,
                            words: split_into_words(&[
                                page.title,
                                header_str,
                                action_link.title.as_ref(),
                            ]),
                        });
                        push_candidates(
                            &mut fuzzy_match_candidates,
                            key_index,
                            action_link.title.as_ref(),
                        );
                    }
                }
                push_candidates(&mut fuzzy_match_candidates, key_index, page.title);
                push_candidates(&mut fuzzy_match_candidates, key_index, header_str);

                key_lut.push(SearchKeyLUTEntry {
                    page_index,
                    header_index,
                    item_index,
                    json_path,
                });
            }
        }
        self.search_index = Some(Arc::new(SearchIndex {
            documents,
            key_lut,
            fuzzy_match_candidates,
        }));
    }

    fn build_content_handles(&mut self, window: &mut Window, cx: &mut Context<SettingsWindow>) {
        self.content_handles = self
            .pages
            .iter()
            .map(|page| {
                std::iter::repeat_with(|| NonFocusableHandle::new(0, false, window, cx))
                    .take(page.items.len())
                    .collect()
            })
            .collect::<Vec<_>>();
    }

    fn reset_list_state(&mut self) {
        let mut visible_items_count = self.visible_page_items().count();

        if visible_items_count > 0 {
            // Include the page title and a trailing spacer for scrolling final sections to the top.
            visible_items_count += 2;
        }

        self.list_state.reset(visible_items_count);
    }

    fn build_ui(&mut self, window: &mut Window, cx: &mut Context<SettingsWindow>) {
        if self.pages.is_empty() {
            self.pages = page_data::settings_data(cx);
            self.build_navbar(cx);
            self.setup_navbar_focus_subscriptions(window, cx);
            self.build_content_handles(window, cx);
        }
        self.sub_page_stack.clear();
        // PERF: doesn't have to be rebuilt, can just be filled with true. pages is constant once it is built
        self.build_filter_table();
        self.reset_list_state();
        self.update_matches(cx);

        cx.notify();
    }

    fn rebuild_pages(&mut self, window: &mut Window, cx: &mut Context<SettingsWindow>) {
        self.pages.clear();
        self.navbar_entries.clear();
        self.navbar_focus_subscriptions.clear();
        self.content_handles.clear();
        self.build_ui(window, cx);
        self.build_search_index();
    }

    fn activate_from(
        &mut self,
        workspace: Option<WindowHandle<MultiWorkspace>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.maven.reset_target();
        if workspace.is_some() && self.original_window != workspace {
            self.original_window = workspace;
            self.unavailable_action_page = None;
            self.fetch_files(window, cx);
            cx.notify();
        }
        if jdk_manager::preview_size(cx).is_none() {
            window.activate_window();
        }
    }

    #[track_caller]
    fn fetch_files(&mut self, window: &mut Window, cx: &mut Context<SettingsWindow>) {
        let previous_roots = std::mem::take(&mut self.worktree_root_dirs);
        let prev_files = self.files.clone();
        let settings_store = cx.global::<SettingsStore>();
        let mut ui_files = vec![];
        let mut project_roots = HashSet::new();
        let mut all_files = settings_store.get_all_files();
        if !all_files.contains(&settings::SettingsFile::User) {
            all_files.push(settings::SettingsFile::User);
        }
        for file in all_files {
            let Some(settings_ui_file) = SettingsUiFile::from_settings(file) else {
                continue;
            };
            if settings_ui_file.is_server() {
                continue;
            }

            if let Some(worktree_id) = settings_ui_file.worktree_id() {
                let directory_name = all_projects(self.original_window.as_ref(), cx)
                    .find_map(|project| project.read(cx).worktree_for_id(worktree_id, cx))
                    .map(|worktree| worktree.read(cx).root_name());

                let Some(directory_name) = directory_name else {
                    // Scope teardown may trail the last window's close event.
                    continue;
                };

                self.worktree_root_dirs
                    .insert(worktree_id, directory_name.as_unix_str().to_string());
                if matches!(&settings_ui_file, SettingsUiFile::Project((_, path)) if path.is_empty())
                {
                    project_roots.insert(worktree_id);
                }
            }

            let focus_handle = prev_files
                .iter()
                .find_map(|(prev_file, handle)| {
                    (prev_file == &settings_ui_file).then(|| handle.clone())
                })
                .unwrap_or_else(|| cx.focus_handle().tab_index(0).tab_stop(true));
            ui_files.push((settings_ui_file, focus_handle));
        }

        ui_files.reverse();

        if self.original_window.is_some() {
            let mut missing_worktrees = Vec::new();

            for worktree in all_projects(self.original_window.as_ref(), cx)
                .flat_map(|project| project.read(cx).visible_worktrees(cx))
                .filter(|tree| project_roots.insert(tree.read(cx).id()))
            {
                let worktree = worktree.read(cx);
                let worktree_id = worktree.id();
                let Some(directory_name) = worktree.root_dir().and_then(|file| {
                    file.file_name()
                        .map(|os_string| os_string.to_string_lossy().to_string())
                }) else {
                    continue;
                };

                missing_worktrees.push((worktree_id, directory_name));
                let path = RelPath::empty().to_owned().into_arc();

                let settings_ui_file = SettingsUiFile::Project((worktree_id, path));

                let focus_handle = prev_files
                    .iter()
                    .find_map(|(prev_file, handle)| {
                        (prev_file == &settings_ui_file).then(|| handle.clone())
                    })
                    .unwrap_or_else(|| cx.focus_handle().tab_index(0).tab_stop(true));

                ui_files.push((settings_ui_file, focus_handle));
            }

            self.worktree_root_dirs.extend(missing_worktrees);
        }

        // A project may close while its changes are waiting behind another
        // scope. Keep the old identity reachable for Reset without ever
        // attaching it to a different project with the same directory name.
        for (file, handle) in &prev_files {
            if let SettingsUiFile::Project((id, _)) = file
                && self.changes.modified(file)
                && !ui_files.iter().any(|(current, _)| current == file)
            {
                if let Some(name) = previous_roots.get(id) {
                    self.worktree_root_dirs
                        .entry(*id)
                        .or_insert_with(|| name.clone());
                }
                ui_files.push((file.clone(), handle.clone()));
            }
        }

        let mut layers = Vec::new();
        if let Some(user) = settings_store.raw_user_settings() {
            if user.release_channel_overrides.preview.is_some() {
                layers.push(UserSettingsLayer::Preview);
            }
            layers.extend(
                user.profiles
                    .iter()
                    .map(|(name, profile)| UserSettingsLayer::Profile {
                        name: name.clone(),
                        base: profile.base,
                    }),
            );
        }
        // A deleted profile can still have an unsaved draft. Keep it reachable
        // so the user can review and discard it, without ever recreating it.
        for (file, _) in &prev_files {
            if let SettingsUiFile::Layer(layer) = file
                && (self.changes.modified(file)
                    || (*file == self.current_file && matches!(layer, UserSettingsLayer::Preview)))
                && !layers.contains(layer)
            {
                layers.push(layer.clone());
            }
        }
        for layer in layers {
            let file = SettingsUiFile::Layer(layer);
            let focus = prev_files
                .iter()
                .find(|(previous, _)| previous == &file)
                .map(|(_, focus)| focus.clone())
                .unwrap_or_else(|| cx.focus_handle().tab_index(0).tab_stop(true));
            ui_files.push((file, focus));
        }

        self.files = ui_files;
        let current_file_still_exists = self
            .files
            .iter()
            .any(|(file, _)| file == &self.current_file);
        if !current_file_still_exists {
            self.change_file(0, window, cx);
        }
    }

    fn open_navbar_entry_page(&mut self, navbar_entry: usize) {
        // Navigating to another page dismisses the transient "copied share
        // link" checkmark shown on a Skills page row.
        self.last_copied_skill_directory_path = None;

        if !self.is_nav_entry_visible(navbar_entry) {
            self.open_first_nav_page();
        }

        let is_new_page = self.navbar_entries[self.navbar_entry].page_index
            != self.navbar_entries[navbar_entry].page_index;

        self.navbar_entry = navbar_entry;

        // We only need to reset visible items when updating matches
        // and selecting a new page
        if is_new_page {
            self.reset_list_state();
        }

        self.sub_page_stack.clear();
    }

    fn open_best_matching_nav_page(&mut self, query_words: &[&str]) {
        let mut entries = self.visible_navbar_entries().peekable();
        let first_entry = entries.peek().map(|(index, _)| (0, *index));
        let best_match = entries
            .enumerate()
            .filter(|(_, (_, entry))| !entry.is_root)
            .map(|(logical_index, (index, entry))| {
                let title_lower = format!("{} {}", entry.title, ui::t(entry.title)).to_lowercase();
                let matching_words = query_words
                    .iter()
                    .filter(|query_word| {
                        title_lower
                            .split_whitespace()
                            .any(|title_word| matches_setting_word(title_word, query_word))
                    })
                    .count();
                (logical_index, index, matching_words)
            })
            .filter(|(_, _, count)| *count > 0)
            .max_by_key(|(_, _, count)| *count)
            .map(|(logical_index, index, _)| (logical_index, index));
        if let Some((logical_index, navbar_entry_index)) = best_match.or(first_entry) {
            self.open_navbar_entry_page(navbar_entry_index);
            self.navbar_scroll_handle
                .scroll_to_item(logical_index + 1, gpui::ScrollStrategy::Top);
        }
    }

    fn scroll_content_to_best_match(&self, query_words: &[&str]) {
        let position = self
            .visible_page_items()
            .enumerate()
            .find(|(_, (_, item))| match item {
                SettingsPageItem::SectionHeader(title) => {
                    let title_lower = format!("{} {}", title, ui::t(title)).to_lowercase();
                    query_words.iter().all(|query_word| {
                        title_lower
                            .split_whitespace()
                            .any(|title_word| matches_setting_word(title_word, query_word))
                    })
                }
                _ => false,
            })
            .map(|(position, _)| position);
        if let Some(position) = position {
            self.list_state.scroll_to(gpui::ListOffset {
                item_ix: position + 1,
                offset_in_item: px(0.),
            });
        }
    }

    fn open_first_nav_page(&mut self) {
        let Some(first_navbar_entry_index) = self.visible_navbar_entries().next().map(|e| e.0)
        else {
            return;
        };
        self.open_navbar_entry_page(first_navbar_entry_index);
    }

    fn change_file(&mut self, ix: usize, window: &mut Window, cx: &mut Context<SettingsWindow>) {
        if ix >= self.files.len() {
            self.current_file = SettingsUiFile::User;
            self.build_ui(window, cx);
            return;
        }

        if self.files[ix].0 == self.current_file {
            return;
        }
        self.current_file = self.files[ix].0.clone();

        if let SettingsUiFile::Project((_, _)) = &self.current_file {
            telemetry::event!("Setting Project Clicked");
        }

        self.build_ui(window, cx);

        if self
            .visible_navbar_entries()
            .any(|(index, _)| index == self.navbar_entry)
        {
            self.open_and_scroll_to_navbar_entry(self.navbar_entry, None, true, window, cx);
        } else {
            self.open_first_nav_page();
        };
    }

    /// Changes the current settings file like [`Self::change_file`], but keeps
    /// the currently open sub-page stack when every sub-page in it is
    /// available in the new file's scope (e.g. switching a Skills sub-page
    /// between the user scope and a project scope).
    fn change_file_in_sub_page(
        &mut self,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<SettingsWindow>,
    ) {
        if ix >= self.files.len() || self.files[ix].0 == self.current_file {
            return;
        }
        self.current_file = self.files[ix].0.clone();

        if let SettingsUiFile::Project((_, _)) = &self.current_file {
            telemetry::event!("Setting Project Clicked");
        }

        self.last_copied_skill_directory_path = None;

        let sub_page_stack = std::mem::take(&mut self.sub_page_stack);
        self.build_ui(window, cx);

        let file_mask = self.current_file.mask();
        if let Some(first_sub_page) = sub_page_stack.first()
            && sub_page_stack
                .iter()
                .all(|sub_page| sub_page.link.files.contains(file_mask))
        {
            if !self.is_nav_entry_visible(self.navbar_entry) {
                // The previously selected page may be filtered out in the new
                // scope (e.g. after deep-linking into a sub-page). Re-anchor
                // the navbar to the page containing the open sub-page, which
                // is visible because its sub-page link supports this scope.
                let anchor_entry = self
                    .pages
                    .iter()
                    .position(|page| {
                        page.items.iter().any(|item| {
                            matches!(item, SettingsPageItem::SubPageLink(link) if link == &first_sub_page.link)
                        })
                    })
                    .and_then(|page_index| {
                        self.navbar_entries
                            .iter()
                            .position(|entry| entry.is_root && entry.page_index == page_index)
                    });
                if let Some(anchor_entry) = anchor_entry
                    && self.is_nav_entry_visible(anchor_entry)
                {
                    self.open_navbar_entry_page(anchor_entry);
                }
            }
            if self.is_nav_entry_visible(self.navbar_entry) {
                self.sub_page_stack = sub_page_stack;
                cx.notify();
                return;
            }
        }

        if self.is_nav_entry_visible(self.navbar_entry) {
            self.open_and_scroll_to_navbar_entry(self.navbar_entry, None, true, window, cx);
        } else {
            self.open_first_nav_page();
        }
    }

    fn render_files_header(
        &self,
        window: &mut Window,
        cx: &mut Context<SettingsWindow>,
    ) -> impl IntoElement {
        static OVERFLOW_LIMIT: usize = 1;

        let file_button =
            |ix, file: &SettingsUiFile, focus_handle, cx: &mut Context<SettingsWindow>| {
                Button::new(
                    ix,
                    self.display_name(&file)
                        .expect("Files should always have a name"),
                )
                .start_icon(
                    Icon::new(match file {
                        _ if self.changes.modified(file) => IconName::Pencil,
                        SettingsUiFile::User => IconName::Person,
                        SettingsUiFile::Layer(_) => IconName::Settings,
                        SettingsUiFile::Project(_) => IconName::Folder,
                        SettingsUiFile::Server(_) => IconName::Server,
                    })
                    .size(IconSize::Small),
                )
                .toggle_state(file == &self.current_file)
                .selected_style(ButtonStyle::Filled)
                .selected_label_color(Color::Accent)
                .track_focus(focus_handle)
                .on_click(cx.listener({
                    let focus_handle = focus_handle.clone();
                    move |this, _: &gpui::ClickEvent, window, cx| {
                        this.change_file(ix, window, cx);
                        focus_handle.focus(window, cx);
                    }
                }))
            };

        let this = cx.entity();

        let selected_file_ix = self
            .files
            .iter()
            .enumerate()
            .skip(OVERFLOW_LIMIT)
            .find_map(|(ix, (file, _))| {
                if file == &self.current_file {
                    Some(ix)
                } else {
                    None
                }
            })
            .unwrap_or(OVERFLOW_LIMIT);
        let edit_in_json_id = SharedString::new(format!("edit-in-json-{}", selected_file_ix));

        h_flex()
            .id("settings-ui-files-header")
            .role(Role::Group)
            .aria_label(ui::t("Settings File"))
            .w_full()
            .gap_1()
            .justify_between()
            .track_focus(&self.files_focus_handle)
            .tab_group()
            .tab_index(HEADER_GROUP_TAB_INDEX)
            .child(
                h_flex()
                    .gap_1()
                    .children(
                        self.files.iter().enumerate().take(OVERFLOW_LIMIT).map(
                            |(ix, (file, focus_handle))| file_button(ix, file, focus_handle, cx),
                        ),
                    )
                    .when(self.files.len() > OVERFLOW_LIMIT, |div| {
                        let (file, focus_handle) = &self.files[selected_file_ix];

                        div.child(file_button(selected_file_ix, file, focus_handle, cx))
                            .when(self.files.len() > OVERFLOW_LIMIT + 1, |div| {
                                div.child(
                                    DropdownMenu::new(
                                        "more-files",
                                        format!("+{}", self.files.len() - (OVERFLOW_LIMIT + 1)),
                                        ContextMenu::build(window, cx, move |mut menu, _, _| {
                                            for (mut ix, (file, focus_handle)) in self
                                                .files
                                                .iter()
                                                .enumerate()
                                                .skip(OVERFLOW_LIMIT + 1)
                                            {
                                                let (display_name, focus_handle) =
                                                    if selected_file_ix == ix {
                                                        ix = OVERFLOW_LIMIT;
                                                        (
                                                            self.display_name(&self.files[ix].0),
                                                            self.files[ix].1.clone(),
                                                        )
                                                    } else {
                                                        (
                                                            self.display_name(&file),
                                                            focus_handle.clone(),
                                                        )
                                                    };

                                                menu = menu.entry(
                                                    display_name
                                                        .expect("Files should always have a name"),
                                                    None,
                                                    {
                                                        let this = this.clone();
                                                        move |window, cx| {
                                                            this.update(cx, |this, cx| {
                                                                this.change_file(ix, window, cx);
                                                            });
                                                            focus_handle.focus(window, cx);
                                                        }
                                                    },
                                                );
                                            }

                                            menu
                                        }),
                                    )
                                    .style(DropdownStyle::Subtle)
                                    .trigger_tooltip(Tooltip::text(ui::t("View Other Projects")))
                                    .trigger_icon(IconName::ChevronDown)
                                    .attach(gpui::Anchor::BottomLeft)
                                    .offset(gpui::Point {
                                        x: px(0.0),
                                        y: px(2.0),
                                    })
                                    .tab_index(0),
                                )
                            })
                    }),
            )
            .child(
                IconButton::new(edit_in_json_id, IconName::Code)
                    .icon_size(IconSize::Small)
                    .tab_index(0_isize)
                    .aria_label(ui::t("Edit in settings.json"))
                    .tooltip(Tooltip::for_action_title_in(
                        ui::t("Edit in settings.json"),
                        &OpenCurrentFile,
                        &self.focus_handle,
                    ))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.open_current_settings_file(window, cx);
                    })),
            )
    }

    pub(crate) fn display_name(&self, file: &SettingsUiFile) -> Option<String> {
        match file {
            SettingsUiFile::User => Some(ui::t("User").to_string()),
            SettingsUiFile::Layer(UserSettingsLayer::Preview) => {
                Some(ui::t("Preview settings").to_owned())
            }
            SettingsUiFile::Layer(UserSettingsLayer::Profile { name, .. }) => {
                Some(format!("{} · {name}", ui::t("Profile")))
            }
            SettingsUiFile::Project((worktree_id, path)) => self
                .worktree_root_dirs
                .get(&worktree_id)
                .map(|directory_name| {
                    let path_style = PathStyle::local();
                    if path.is_empty() {
                        directory_name.clone()
                    } else {
                        format!(
                            "{}{}{}",
                            directory_name,
                            path_style.primary_separator(),
                            path.display(path_style)
                        )
                    }
                }),
            SettingsUiFile::Server(file) => Some(file.to_string()),
        }
    }

    // TODO:
    //  Reconsider this after preview launch
    // fn file_location_str(&self) -> String {
    //     match &self.current_file {
    //         SettingsUiFile::User => "settings.json".to_string(),
    //         SettingsUiFile::Project((worktree_id, path)) => self
    //             .worktree_root_dirs
    //             .get(&worktree_id)
    //             .map(|directory_name| {
    //                 let path_style = PathStyle::local();
    //                 let file_path = path.join(paths::local_settings_file_relative_path());
    //                 format!(
    //                     "{}{}{}",
    //                     directory_name,
    //                     path_style.separator(),
    //                     file_path.display(path_style)
    //                 )
    //             })
    //             .expect("Current file should always be present in root dir map"),
    //         SettingsUiFile::Server(file) => file.to_string(),
    //     }
    // }

    fn render_search(
        &self,
        window: &mut Window,
        cx: &mut Context<SettingsWindow>,
    ) -> Stateful<Div> {
        let has_query = !self.search_bar.read(cx).is_empty(cx);
        let (a11y_value, a11y_text_runs) =
            text_field_a11y_state("settings-ui-search", &self.search_bar, window, cx);

        h_flex()
            .id("settings-ui-search")
            .role(Role::SearchInput)
            .aria_label(ui::t("Search Settings"))
            .aria_value(a11y_value)
            .track_focus(&self.search_bar.focus_handle(cx))
            .a11y_synthetic_children(a11y_text_runs)
            .py_1()
            .pl_1p5()
            .pr_0p5()
            .h_7()
            .mb_3()
            .gap_1p5()
            .rounded_sm()
            .bg(cx.theme().colors().editor_background)
            .border_1()
            .border_color(cx.theme().colors().border)
            .child(Icon::new(IconName::MagnifyingGlass).color(Color::Muted))
            .child(self.search_bar.clone())
            .when(has_query, |this| {
                this.child(
                    IconButton::new("clear-btn", IconName::Close)
                        .icon_color(Color::Muted)
                        .icon_size(IconSize::Small)
                        .tooltip(Tooltip::text(ui::t("Clear")))
                        .on_click(cx.listener(|settings_window, _, window, cx| {
                            settings_window.clear_search(window, cx);
                        })),
                )
            })
    }

    fn render_nav(
        &self,
        window: &mut Window,
        cx: &mut Context<SettingsWindow>,
    ) -> impl IntoElement {
        let visible_count = self.visible_navbar_entries().count();

        let focus_keybind_label = if self
            .navbar_focus_handle
            .read(cx)
            .handle
            .contains_focused(window, cx)
            || self
                .visible_navbar_entries()
                .any(|(_, entry)| entry.focus_handle.is_focused(window))
        {
            ui::t("Focus Content")
        } else {
            ui::t("Focus Navbar")
        };

        let mut key_context = KeyContext::new_with_defaults(cx.platform_info().os);
        key_context.add("NavigationMenu");
        key_context.add("menu");
        if self.search_bar.focus_handle(cx).is_focused(window) {
            key_context.add("search");
        }

        v_flex()
            .key_context(key_context)
            .on_action(cx.listener(|this, _: &CollapseNavEntry, window, cx| {
                let Some(focused_entry) = this.focused_nav_entry(window, cx) else {
                    return;
                };
                let focused_entry_parent = this.root_entry_containing(focused_entry);
                if this.navbar_entries[focused_entry_parent].expanded {
                    this.toggle_navbar_entry(focused_entry_parent);
                    window.focus(&this.navbar_entries[focused_entry_parent].focus_handle, cx);
                }
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ExpandNavEntry, window, cx| {
                let Some(focused_entry) = this.focused_nav_entry(window, cx) else {
                    return;
                };
                if !this.navbar_entries[focused_entry].is_root {
                    return;
                }
                if !this.navbar_entries[focused_entry].expanded {
                    this.toggle_navbar_entry(focused_entry);
                }
                cx.notify();
            }))
            .on_action(
                cx.listener(|this, _: &FocusPreviousRootNavEntry, window, cx| {
                    let entry_index = this
                        .focused_nav_entry(window, cx)
                        .unwrap_or(this.navbar_entry);
                    let mut root_index = None;
                    for (index, entry) in this.visible_navbar_entries() {
                        if index >= entry_index {
                            break;
                        }
                        if entry.is_root {
                            root_index = Some(index);
                        }
                    }
                    let Some(previous_root_index) = root_index else {
                        return;
                    };
                    this.focus_and_scroll_to_nav_entry(previous_root_index, window, cx);
                }),
            )
            .on_action(cx.listener(|this, _: &FocusNextRootNavEntry, window, cx| {
                let entry_index = this
                    .focused_nav_entry(window, cx)
                    .unwrap_or(this.navbar_entry);
                let mut root_index = None;
                for (index, entry) in this.visible_navbar_entries() {
                    if index <= entry_index {
                        continue;
                    }
                    if entry.is_root {
                        root_index = Some(index);
                        break;
                    }
                }
                let Some(next_root_index) = root_index else {
                    return;
                };
                this.focus_and_scroll_to_nav_entry(next_root_index, window, cx);
            }))
            .on_action(cx.listener(|this, _: &FocusFirstNavEntry, window, cx| {
                if let Some((first_entry_index, _)) = this.visible_navbar_entries().next() {
                    this.focus_and_scroll_to_nav_entry(first_entry_index, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &FocusLastNavEntry, window, cx| {
                if let Some((last_entry_index, _)) = this.visible_navbar_entries().last() {
                    this.focus_and_scroll_to_nav_entry(last_entry_index, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &FocusNextNavEntry, window, cx| {
                let entry_index = this
                    .focused_nav_entry(window, cx)
                    .unwrap_or(this.navbar_entry);
                let mut next_index = None;
                for (index, _) in this.visible_navbar_entries() {
                    if index > entry_index {
                        next_index = Some(index);
                        break;
                    }
                }
                let Some(next_entry_index) = next_index else {
                    return;
                };
                this.open_and_scroll_to_navbar_entry(
                    next_entry_index,
                    Some(gpui::ScrollStrategy::Bottom),
                    false,
                    window,
                    cx,
                );
            }))
            .on_action(cx.listener(|this, _: &FocusPreviousNavEntry, window, cx| {
                let entry_index = this
                    .focused_nav_entry(window, cx)
                    .unwrap_or(this.navbar_entry);
                let mut prev_index = None;
                for (index, _) in this.visible_navbar_entries() {
                    if index >= entry_index {
                        break;
                    }
                    prev_index = Some(index);
                }
                let Some(prev_entry_index) = prev_index else {
                    return;
                };
                this.open_and_scroll_to_navbar_entry(
                    prev_entry_index,
                    Some(gpui::ScrollStrategy::Top),
                    false,
                    window,
                    cx,
                );
            }))
            .w(SIDEBAR_WIDTH)
            .h_full()
            .p_2p5()
            .when(cfg!(target_os = "macos"), |this| this.pt_10())
            .flex_none()
            .border_r_1()
            .border_color(cx.theme().colors().border)
            .bg(cx.theme().colors().panel_background)
            .child(self.render_search(window, cx))
            .child(
                v_flex()
                    .id("settings-ui-nav")
                    .role(Role::Tree)
                    .aria_label(ui::t("Settings Navigation"))
                    .flex_1()
                    .overflow_hidden()
                    .track_focus(&self.navbar_focus_handle.focus_handle(cx))
                    .tab_group()
                    .tab_index(NAVBAR_GROUP_TAB_INDEX)
                    .child(
                        uniform_list(
                            "settings-ui-nav-bar",
                            visible_count + 1,
                            cx.processor(move |this, range: Range<usize>, _, cx| {
                                this.visible_navbar_entries()
                                    .skip(range.start.saturating_sub(1))
                                    .take(range.len())
                                    .map(|(entry_index, entry)| {
                                        let item = TreeViewItem::new(
                                            ("settings-ui-navbar-entry", entry_index),
                                            ui::t(entry.title),
                                        )
                                        .track_focus(&entry.focus_handle)
                                        .root_item(entry.is_root)
                                        .toggle_state(this.is_navbar_entry_selected(entry_index))
                                        .when(entry.is_root, |item| {
                                            item.expanded(entry.expanded || this.has_query)
                                                .on_toggle(cx.listener(
                                                    move |this, _, window, cx| {
                                                        this.toggle_and_focus_navbar_entry(
                                                            entry_index,
                                                            window,
                                                            cx,
                                                        );
                                                    },
                                                ))
                                        })
                                        .on_click({
                                            let category = this.pages[entry.page_index].title;
                                            let subcategory =
                                                (!entry.is_root).then_some(entry.title);

                                            cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                                                if this.toggle_navbar_entry_on_double_click(
                                                        entry_index,
                                                        event,
                                                        window,
                                                        cx,
                                                    )
                                                {
                                                    return;
                                                }

                                                telemetry::event!(
                                                    "Settings Navigation Clicked",
                                                    category = category,
                                                    subcategory = subcategory
                                                );

                                                this.open_and_scroll_to_navbar_entry(
                                                    entry_index,
                                                    None,
                                                    true,
                                                    window,
                                                    cx,
                                                );
                                            })
                                        });
                                        div().debug_selector(move ||format!("settings-nav-{entry_index}"))
                                            .when(!entry.is_root, |row| row.pl_3()).child(item)
                                    })
                                    .collect()
                            }),
                        )
                        .size_full()
                        .track_scroll(&self.navbar_scroll_handle),
                    )
                    .vertical_scrollbar_for(&self.navbar_scroll_handle, window, cx),
            )
            .child(
                h_flex()
                    .w_full()
                    .h_8()
                    .p_2()
                    .pb_0p5()
                    .flex_shrink_0()
                    .border_t_1()
                    .border_color(cx.theme().colors().border_variant)
                    .child(
                        KeybindingHint::new(
                            KeyBinding::for_action_in(
                                &ToggleFocusNav,
                                &self.navbar_focus_handle.focus_handle(cx),
                                cx,
                            ),
                            cx.theme().colors().surface_background.opacity(0.5),
                        )
                        .suffix(focus_keybind_label),
                    ),
            )
    }

    fn open_and_scroll_to_navbar_entry(
        &mut self,
        navbar_entry_index: usize,
        scroll_strategy: Option<gpui::ScrollStrategy>,
        focus_content: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_navbar_entry_page(navbar_entry_index);
        cx.notify();

        let mut handle_to_focus = None;

        if self.navbar_entries[navbar_entry_index].is_root
            || !self.is_nav_entry_visible(navbar_entry_index)
        {
            if let Some(scroll_handle) = self.current_sub_page_scroll_handle() {
                scroll_handle.set_offset(point(px(0.), px(0.)));
            }

            if focus_content {
                let Some(first_item_index) =
                    self.visible_page_items().next().map(|(index, _)| index)
                else {
                    return;
                };
                handle_to_focus = Some(self.focus_handle_for_content_element(first_item_index, cx));
            } else if !self.is_nav_entry_visible(navbar_entry_index) {
                let Some(first_visible_nav_entry_index) =
                    self.visible_navbar_entries().next().map(|(index, _)| index)
                else {
                    return;
                };
                self.focus_and_scroll_to_nav_entry(first_visible_nav_entry_index, window, cx);
            } else {
                handle_to_focus =
                    Some(self.navbar_entries[navbar_entry_index].focus_handle.clone());
            }
        } else {
            let entry_item_index = self.navbar_entries[navbar_entry_index]
                .item_index
                .expect("Non-root items should have an item index");
            self.scroll_to_content_item(entry_item_index, window, cx);
            if focus_content {
                handle_to_focus = Some(self.focus_handle_for_content_element(entry_item_index, cx));
            } else {
                handle_to_focus =
                    Some(self.navbar_entries[navbar_entry_index].focus_handle.clone());
            }
        }

        if let Some(scroll_strategy) = scroll_strategy
            && let Some(logical_entry_index) = self
                .visible_navbar_entries()
                .into_iter()
                .position(|(index, _)| index == navbar_entry_index)
        {
            self.navbar_scroll_handle
                .scroll_to_item(logical_entry_index + 1, scroll_strategy);
        }

        // Page scroll handle updates the active item index
        // in it's next paint call after using scroll_handle.scroll_to_top_of_item
        // The call after that updates the offset of the scroll handle. So to
        // ensure the scroll handle doesn't lag behind we need to render three frames
        // back to back.
        cx.on_next_frame(window, move |_, window, cx| {
            if let Some(handle) = handle_to_focus.as_ref() {
                window.focus(handle, cx);
            }

            cx.on_next_frame(window, |_, _, cx| {
                cx.notify();
            });
            cx.notify();
        });
        cx.notify();
    }

    fn scroll_to_content_item(
        &self,
        content_item_index: usize,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let index = self
            .visible_page_items()
            .position(|(index, _)| index == content_item_index)
            .unwrap_or(0);
        if index == 0 {
            if let Some(scroll_handle) = self.current_sub_page_scroll_handle() {
                scroll_handle.set_offset(point(px(0.), px(0.)));
            }

            self.list_state.scroll_to(gpui::ListOffset::default());
            return;
        }
        self.list_state.scroll_to(gpui::ListOffset {
            item_ix: index + 1,
            offset_in_item: px(0.),
        });
        cx.notify();
    }

    fn is_nav_entry_visible(&self, nav_entry_index: usize) -> bool {
        self.visible_navbar_entries()
            .any(|(index, _)| index == nav_entry_index)
    }

    fn focus_and_scroll_to_first_visible_nav_entry(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(nav_entry_index) = self.visible_navbar_entries().next().map(|(index, _)| index)
        {
            self.focus_and_scroll_to_nav_entry(nav_entry_index, window, cx);
        }
    }

    fn focus_and_scroll_to_nav_entry(
        &self,
        nav_entry_index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(position) = self
            .visible_navbar_entries()
            .position(|(index, _)| index == nav_entry_index)
        else {
            return;
        };
        self.navbar_scroll_handle
            .scroll_to_item(position, gpui::ScrollStrategy::Top);
        window.focus(&self.navbar_entries[nav_entry_index].focus_handle, cx);
        cx.notify();
    }

    fn current_sub_page_scroll_handle(&self) -> Option<&ScrollHandle> {
        self.sub_page_stack.last().map(|page| &page.scroll_handle)
    }

    fn visible_page_items(&self) -> impl Iterator<Item = (usize, &SettingsPageItem)> {
        let page_idx = self.current_page_index();

        self.current_page()
            .items
            .iter()
            .enumerate()
            .filter(move |&(item_index, _)| self.filter_table[page_idx][item_index])
            .filter(move |(_, item)| {
                self.has_query || self.maven.advanced || !maven_settings::is_advanced(item)
            })
    }

    fn render_sub_page_breadcrumbs(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let scope_name: SharedString = self
            .display_name(&self.current_file)
            .unwrap_or_else(|| self.current_file.setting_type().to_string())
            .into();

        // Only offer scopes in which every sub-page in the stack is available.
        let allowed_mask = self
            .sub_page_stack
            .iter()
            .fold(USER | PROJECT | SERVER, |mask, sub_page| {
                mask & sub_page.link.files
            });
        let allowed_file_indices: Vec<usize> = self
            .files
            .iter()
            .enumerate()
            .filter(|(_, (file, _))| allowed_mask.contains(file.mask()))
            .map(|(ix, _)| ix)
            .collect();

        let scope_element = if allowed_file_indices.len() > 1 {
            let this = cx.entity();
            DropdownMenu::new(
                "sub-page-scope-picker",
                scope_name,
                ContextMenu::build(window, cx, move |mut menu, _, _| {
                    menu = menu.header(ui::t("Scope"));

                    for ix in allowed_file_indices {
                        let (file, focus_handle) = &self.files[ix];
                        let display_name = self
                            .display_name(file)
                            .expect("Files should always have a name");

                        menu = menu.toggleable_entry(
                            display_name,
                            file == &self.current_file,
                            IconPosition::End,
                            None,
                            {
                                let this = this.clone();
                                let focus_handle = focus_handle.clone();
                                move |window, cx| {
                                    this.update(cx, |this, cx| {
                                        this.change_file_in_sub_page(ix, window, cx);
                                    });
                                    focus_handle.focus(window, cx);
                                }
                            },
                        );
                    }

                    menu
                }),
            )
            .style(DropdownStyle::Subtle)
            .trigger_tooltip(Tooltip::text(ui::t("Change Scope")))
            .attach(gpui::Anchor::BottomLeft)
            .offset(gpui::Point {
                x: px(0.0),
                y: px(2.0),
            })
            .tab_index(0)
            .into_any_element()
        } else {
            Label::new(scope_name)
                .color(Color::Muted)
                .into_any_element()
        };

        h_flex()
            .min_w_0()
            .gap_1()
            .overflow_x_hidden()
            .child(scope_element)
            .child(Label::new("/").color(Color::Muted))
            .children(
                itertools::intersperse(
                    std::iter::once(SharedString::from(ui::t(self.current_page().title))).chain(
                        self.sub_page_stack
                            .iter()
                            .enumerate()
                            .flat_map(|(index, page)| {
                                (index == 0)
                                    .then(|| {
                                        SharedString::from(ui::t(&page.section_header).to_owned())
                                    })
                                    .into_iter()
                                    .chain(std::iter::once(page.link.display_title()))
                            }),
                    ),
                    "/".into(),
                )
                .map(|item| Label::new(item).color(Color::Muted)),
            )
    }

    fn render_no_results(&self, cx: &App) -> impl IntoElement {
        let search_query = self.search_bar.read(cx).text(cx);

        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_1()
            .child(Label::new(ui::t("No Results")))
            .child(
                Label::new(if ui::is_chinese() {
                    format!("没有匹配“{search_query}”的设置")
                } else {
                    format!("No settings match \"{}\"", search_query)
                })
                .size(LabelSize::Small)
                .color(Color::Muted),
            )
    }

    fn render_current_page_items(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<SettingsWindow>,
    ) -> impl IntoElement {
        let current_page_index = self.current_page_index();
        let mut page_content = v_flex()
            .on_children_prepainted(cx.processor(|settings_window, _, window, cx| {
                let previous_entry = settings_window.navbar_entry;
                settings_window.update_navbar_entry_from_scroll_position(window);
                if settings_window.navbar_entry != previous_entry {
                    cx.defer_in(window, |_, _, cx| cx.notify());
                }
            }))
            .id("settings-ui-page")
            .role(Role::Group)
            .aria_label(ui::t("Settings Content"))
            .size_full();

        let has_active_search = !self.search_bar.read(cx).is_empty(cx);
        let has_no_results = self.visible_page_items().next().is_none() && has_active_search;

        if has_no_results {
            page_content = page_content.child(self.render_no_results(cx))
        } else {
            let last_non_header_index = self
                .visible_page_items()
                .filter_map(|(index, item)| {
                    (!matches!(item, SettingsPageItem::SectionHeader(_))).then_some(index)
                })
                .last();

            let root_nav_label = self
                .navbar_entries
                .iter()
                .find(|entry| entry.is_root && entry.page_index == self.current_page_index())
                .map(|entry| entry.title);

            let render_item = cx.processor(move |settings_window, index, window, cx| {
                if index == 0 {
                    return div()
                        .px_8()
                        .when(settings_window.sub_page_stack.is_empty(), |element| {
                            element.when_some(root_nav_label, |element, title| {
                                element.child(
                                    Label::new(ui::t(title))
                                        .size(LabelSize::Large)
                                        .mt_2()
                                        .mb_3(),
                                )
                            })
                        })
                        .into_any_element();
                }

                let mut visible_items = settings_window.visible_page_items();
                let Some((actual_item_index, item)) = visible_items.nth(index - 1) else {
                    return div()
                        .h(settings_window.bottom_spacer_height)
                        .into_any_element();
                };

                let next_is_header = visible_items
                    .next()
                    .map(|(_, item)| matches!(item, SettingsPageItem::SectionHeader(_)))
                    .unwrap_or(false);

                let is_last = Some(actual_item_index) == last_non_header_index;
                let is_last_in_section = next_is_header || is_last;

                let bottom_border = !is_last_in_section;
                let extra_bottom_padding = is_last_in_section;

                let item_focus_handle = settings_window.content_handles[current_page_index]
                    [actual_item_index]
                    .focus_handle(cx);

                v_flex()
                    .id(("settings-page-item", actual_item_index))
                    .track_focus(&item_focus_handle)
                    .w_full()
                    .min_w_0()
                    .child(item.render(
                        settings_window,
                        actual_item_index,
                        bottom_border,
                        extra_bottom_padding,
                        window,
                        cx,
                    ))
                    .into_any_element()
            });

            let settings_window = cx.entity();
            let list_state = self.list_state.clone();
            page_content = page_content.child(container_query(move |size, window, cx| {
                let count = list_state.item_count();
                let last_index = count.checked_sub(2);
                let mut last_item = last_index.map(|index| render_item(index, window, cx));
                if let Some(last_item) = last_item.as_mut() {
                    let last_item_size = last_item.layout_as_root(
                        gpui::size(
                            AvailableSpace::Definite(size.width),
                            AvailableSpace::MinContent,
                        ),
                        window,
                        cx,
                    );
                    let spacer_height = (size.height - last_item_size.height).max(px(0.));
                    settings_window.update(cx, |settings_window, _| {
                        if list_state
                            .bounds_for_item(count - 2)
                            .is_some_and(|bounds| bounds.size != last_item_size)
                        {
                            list_state.remeasure_items(count - 2..count - 1);
                        }
                        if settings_window.bottom_spacer_height != spacer_height {
                            settings_window.bottom_spacer_height = spacer_height;
                            list_state.remeasure_items(count - 1..count);
                        }
                    });
                }
                list(list_state, move |index, window, cx| {
                    if Some(index) == last_index
                        && let Some(last_item) = last_item.take()
                    {
                        last_item
                    } else {
                        render_item(index, window, cx)
                    }
                })
                .size_full()
            }))
        }
        page_content
    }

    fn render_language_settings(
        &self,
        scroll_handle: &ScrollHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(page) = self.sub_page_stack.last() else {
            return gpui::Empty.into_any_element();
        };
        let query = self.search_bar.read(cx).text(cx);
        let prefix = format!("#{}/", language_path(&page.link.title));
        let requested = query.strip_prefix(&prefix).filter(|path| !path.is_empty());
        let mut rows = Vec::new();
        let mut header = None;
        for (index, item) in page.language_items.iter().enumerate() {
            match item {
                SettingsPageItem::SectionHeader(_) => header = Some((index, item)),
                SettingsPageItem::SettingItem(setting)
                    if setting.files.contains(self.current_file.mask()) =>
                {
                    let Some(key) = setting
                        .field
                        .json_path()
                        .and_then(|path| path.strip_prefix(LANGUAGE_FIELD_PREFIX))
                    else {
                        continue;
                    };
                    if let Some(requested) = requested
                        && requested != key
                    {
                        continue;
                    }
                    if let Some(header) = header.take() {
                        rows.push(header);
                    }
                    rows.push((index, item));
                }
                _ => {}
            }
        }
        self.render_sub_page_items(rows.into_iter(), scroll_handle, window, cx)
            .into_any_element()
    }

    fn render_sub_page_items<'a, Items>(
        &self,
        items: Items,
        scroll_handle: &ScrollHandle,
        window: &mut Window,
        cx: &mut Context<SettingsWindow>,
    ) -> impl IntoElement
    where
        Items: Iterator<Item = (usize, &'a SettingsPageItem)>,
    {
        let page_content = v_flex()
            .id("settings-ui-page")
            .size_full()
            .overflow_y_scroll()
            .track_scroll(scroll_handle);
        self.render_sub_page_items_in(page_content, items, false, window, cx)
    }

    fn render_sub_page_items_section<'a, Items>(
        &self,
        items: Items,
        is_inline_section: bool,
        window: &mut Window,
        cx: &mut Context<SettingsWindow>,
    ) -> impl IntoElement
    where
        Items: Iterator<Item = (usize, &'a SettingsPageItem)>,
    {
        let page_content = v_flex().id("settings-ui-sub-page-section").size_full();
        self.render_sub_page_items_in(page_content, items, is_inline_section, window, cx)
    }

    fn render_sub_page_items_in<'a, Items>(
        &self,
        page_content: Stateful<Div>,
        items: Items,
        is_inline_section: bool,
        window: &mut Window,
        cx: &mut Context<SettingsWindow>,
    ) -> impl IntoElement
    where
        Items: Iterator<Item = (usize, &'a SettingsPageItem)>,
    {
        let items: Vec<_> = items.collect();
        let items_len = items.len();

        let has_active_search = !self.search_bar.read(cx).is_empty(cx);
        let has_no_results = items_len == 0 && has_active_search;

        if has_no_results {
            page_content.child(self.render_no_results(cx))
        } else {
            let last_non_header_index = items
                .iter()
                .enumerate()
                .rev()
                .find(|(_, (_, item))| !matches!(item, SettingsPageItem::SectionHeader(_)))
                .map(|(index, _)| index);

            let root_nav_label = self
                .navbar_entries
                .iter()
                .find(|entry| entry.is_root && entry.page_index == self.current_page_index())
                .map(|entry| entry.title);

            page_content
                .when(self.sub_page_stack.is_empty(), |this| {
                    this.when_some(root_nav_label, |this, title| {
                        this.child(
                            Label::new(ui::t(title))
                                .size(LabelSize::Large)
                                .mt_2()
                                .mb_3(),
                        )
                    })
                })
                .children(items.iter().copied().enumerate().map(
                    |(index, (actual_item_index, item))| {
                        let is_last_item = Some(index) == last_non_header_index;
                        let next_is_header = items.get(index + 1).is_some_and(|(_, next_item)| {
                            matches!(next_item, SettingsPageItem::SectionHeader(_))
                        });
                        let bottom_border = !is_inline_section && !next_is_header && !is_last_item;

                        let extra_bottom_padding =
                            !is_inline_section && (next_is_header || is_last_item);

                        v_flex()
                            .w_full()
                            .min_w_0()
                            .id(("settings-page-item", actual_item_index))
                            .child(item.render(
                                self,
                                actual_item_index,
                                bottom_border,
                                extra_bottom_padding,
                                window,
                                cx,
                            ))
                    },
                ))
        }
    }

    fn render_page(
        &mut self,
        window: &mut Window,
        cx: &mut Context<SettingsWindow>,
    ) -> impl IntoElement {
        let _scope = LanguageScope::enter(self.current_language());
        let page_header;
        let page_content;

        if let Some(current_sub_page) = self.sub_page_stack.last() {
            let is_skills_page =
                current_sub_page.link.r#type == SubPageType::AgentCatalog(AgentCatalogKind::Skills);
            let is_llm_providers_page = current_sub_page.link.json_path == Some("llm_providers")
                && current_sub_page.link.title.as_ref() == "LLM Providers";
            let is_external_agents_page = current_sub_page.link.r#type
                == SubPageType::AgentCatalog(AgentCatalogKind::ExternalAgents);
            let is_mcp_servers_page = current_sub_page.link.r#type
                == SubPageType::AgentCatalog(AgentCatalogKind::McpServers);

            page_header = h_flex()
                .w_full()
                .min_w_0()
                .justify_between()
                .child(
                    h_flex()
                        .min_w_0()
                        .ml_neg_1p5()
                        .gap_1()
                        .child(
                            IconButton::new("back-btn", IconName::ArrowLeft)
                                .icon_size(IconSize::Small)
                                .shape(IconButtonShape::Square)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.pop_sub_page(window, cx);
                                })),
                        )
                        .child(self.render_sub_page_breadcrumbs(window, cx)),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .when(
                            current_sub_page.link.in_json
                                && current_sub_page.link.r#type != SubPageType::Language,
                            |this| {
                                this.child(
                                    Button::new(
                                        "open-in-settings-file",
                                        ui::t("Edit in settings.json"),
                                    )
                                    .tab_index(0_isize)
                                    .style(ButtonStyle::OutlinedGhost)
                                    .tooltip(Tooltip::for_action_title_in(
                                        ui::t("Edit in settings.json"),
                                        &OpenCurrentFile,
                                        &self.focus_handle,
                                    ))
                                    .on_click(cx.listener(
                                        |this, _, window, cx| {
                                            this.open_current_settings_file(window, cx);
                                        },
                                    )),
                                )
                            },
                        )
                        .when(is_llm_providers_page, |this| {
                            this.child(pages::render_add_llm_provider_popover(self, window, cx))
                        })
                        .when(is_skills_page, |this| {
                            this.child(
                                Button::new("open-skill-creator", ui::t("Create Skill"))
                                    .tab_index(0_isize)
                                    .size(ButtonSize::Medium)
                                    .start_icon(Icon::new(IconName::Plus).color(Color::Muted))
                                    .style(ButtonStyle::Outlined)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_skill_creator_sub_page(
                                            pages::SkillCreatorOpenMode::Form,
                                            window,
                                            cx,
                                        );
                                    })),
                            )
                        })
                        .when(is_external_agents_page, |this| {
                            this.child(pages::render_add_agent_popover(self, window, cx))
                        })
                        .when(is_mcp_servers_page, |this| {
                            this.child(pages::render_add_server_popover(self, window, cx))
                        }),
                )
                .into_any_element();

            let active_page_render_fn = &current_sub_page.link.render;
            page_content =
                (active_page_render_fn)(self, &current_sub_page.scroll_handle, window, cx);
        } else {
            page_header = self.render_files_header(window, cx).into_any_element();
            if self.current_page().title == "Maven" && self.current_file == SettingsUiFile::User {
                self.refresh_maven_preview(cx);
            } else {
                self.maven.clear_preview();
            }

            page_content = self
                .render_current_page_items(window, cx)
                .into_any_element();
        }

        let current_sub_page = self.sub_page_stack.last();

        let mut warning_banner = gpui::Empty.into_any_element();
        if let Some(error) =
            SettingsStore::global(cx).error_for_file(self.current_file.to_settings())
        {
            fn banner(
                label: &'static str,
                error: String,
                shown_errors: &mut HashSet<String>,
                cx: &mut Context<SettingsWindow>,
            ) -> impl IntoElement {
                if shown_errors.insert(error.clone()) {
                    telemetry::event!("Settings Error Shown", label = label, error = &error);
                }
                Banner::new()
                    .severity(Severity::Warning)
                    .child(
                        v_flex()
                            .my_0p5()
                            .gap_0p5()
                            .child(Label::new(ui::t(label)))
                            .child(Label::new(error).size(LabelSize::Small).color(Color::Muted)),
                    )
                    .action_slot(
                        div().pr_1().pb_1().child(
                            Button::new("fix-in-json", ui::t("Fix in settings.json"))
                                .tab_index(0_isize)
                                .style(ButtonStyle::Tinted(ui::TintColor::Warning))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_current_settings_file(window, cx);
                                })),
                        ),
                    )
            }

            let parse_error = error.parse_error();
            let parse_failed = parse_error.is_some();

            warning_banner = v_flex()
                .gap_2()
                .when_some(parse_error, |this, err| {
                    this.child(banner(
                        "Failed to load your settings. Some values may be incorrect and changes may be lost.",
                        err,
                        &mut self.shown_errors,
                        cx,
                    ))
                })
                .map(|this| match &error.migration_status {
                    settings::MigrationStatus::Succeeded => this.child(banner(
                        "Your settings are out of date, and need to be updated.",
                        match &self.current_file {
                            SettingsUiFile::User | SettingsUiFile::Layer(_) => ui::t("They can be automatically migrated to the latest version."),
                            SettingsUiFile::Server(_) | SettingsUiFile::Project(_)  => ui::t("They must be manually migrated to the latest version.")
                        }.to_string(),
                        &mut self.shown_errors,
                        cx,
                    )),
                    settings::MigrationStatus::Failed { error: err } if !parse_failed => this
                        .child(banner(
                            "Your settings file is out of date, automatic migration failed",
                            err.clone(),
                            &mut self.shown_errors,
                            cx,
                        )),
                    _ => this,
                })
                .into_any_element()
        }

        let mut restricted_banner = gpui::Empty.into_any_element();
        if let SettingsUiFile::Project((worktree_id, _)) = &self.current_file {
            let worktree_id = *worktree_id;
            let is_restricted = all_projects(self.original_window.as_ref(), cx)
                .find(|project| project.read(cx).worktree_for_id(worktree_id, cx).is_some())
                .map(|project| {
                    let worktree_store = project.read(cx).worktree_store();
                    project::trusted_worktrees::TrustedWorktrees::has_restricted_worktrees(
                        &worktree_store,
                        cx,
                    )
                })
                .unwrap_or(false);

            if is_restricted {
                let original_window = self.original_window;
                restricted_banner = Banner::new()
                    .severity(Severity::Warning)
                    .child(
                        v_flex()
                            .my_0p5()
                            .gap_0p5()
                            .child(Label::new(ui::t("Restricted Mode")))
                            .child(
                                Label::new(
                                    ui::t("This project is in restricted mode. Some project settings may not apply."),
                                )
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                            ),
                    )
                    .action_slot(
                        div().pr_2().pb_1().child(
                            Button::new("manage-trust", ui::t("Manage Trust"))
                                .style(ButtonStyle::Tinted(ui::TintColor::Warning))
                                .on_click(cx.listener(move |_this, _, window, cx| {
                                    if let Some(original_window) = original_window {
                                        original_window
                                            .update(cx, |multi_workspace, window, cx| {
                                                multi_workspace
                                                    .workspace()
                                                    .update(cx, |workspace, cx| {
                                                        workspace
                                                            .show_worktree_trust_security_modal(
                                                                true, window, cx,
                                                            );
                                                    });
                                            })
                                            .log_err();
                                    }
                                    if !_this.changes.dirty() {
                                        window.remove_window();
                                    }
                                })),
                        ),
                    )
                    .into_any_element();
            }
        }

        v_flex()
            .id("settings-ui-page")
            .on_action(cx.listener(|this, _: &menu::SelectNext, window, cx| {
                if !this.sub_page_stack.is_empty() {
                    // Keep Tab navigation within the sub-page content. Global
                    // `focus_next` would otherwise wrap past the last control to
                    // the navbar; instead, when focus leaves the content region we
                    // wrap back to the first content tab stop.
                    let content_handle = this.content_focus_handle.focus_handle(cx);
                    window.focus_next(cx);
                    if !content_handle.contains_focused(window, cx) {
                        content_handle.focus(window, cx);
                        window.focus_next(cx);
                    }
                    return;
                }
                for (logical_index, (actual_index, _)) in this.visible_page_items().enumerate() {
                    let handle = this.content_handles[this.current_page_index()][actual_index]
                        .focus_handle(cx);
                    let mut offset = 1; // for page header

                    if let Some((_, next_item)) = this.visible_page_items().nth(logical_index + 1)
                        && matches!(next_item, SettingsPageItem::SectionHeader(_))
                    {
                        offset += 1;
                    }
                    if handle.contains_focused(window, cx) {
                        let next_logical_index = logical_index + offset + 1;
                        let visible_item_count = this.visible_page_items().count();
                        if next_logical_index <= visible_item_count {
                            this.list_state.scroll_to_reveal_item(next_logical_index);
                        } else if let Some(bounds) =
                            this.list_state.bounds_for_item(visible_item_count)
                        {
                            this.list_state.scroll_by(
                                (bounds.bottom() - this.list_state.viewport_bounds().bottom())
                                    .max(px(0.)),
                            );
                        }
                        // We need to render the next item to ensure it's focus handle is in the element tree
                        cx.on_next_frame(window, |_, window, cx| {
                            cx.notify();
                            cx.on_next_frame(window, |_, window, cx| {
                                window.focus_next(cx);
                                cx.notify();
                            });
                        });
                        cx.notify();
                        return;
                    }
                }
                window.focus_next(cx);
            }))
            .on_action(cx.listener(|this, _: &menu::SelectPrevious, window, cx| {
                if !this.sub_page_stack.is_empty() {
                    window.focus_prev(cx);
                    return;
                }
                let mut prev_was_header = false;
                for (logical_index, (actual_index, item)) in this.visible_page_items().enumerate() {
                    let is_header = matches!(item, SettingsPageItem::SectionHeader(_));
                    let handle = this.content_handles[this.current_page_index()][actual_index]
                        .focus_handle(cx);
                    let mut offset = 1; // for page header

                    if prev_was_header {
                        offset -= 1;
                    }
                    if handle.contains_focused(window, cx) {
                        let next_logical_index = logical_index + offset - 1;
                        this.list_state.scroll_to_reveal_item(next_logical_index);
                        // We need to render the next item to ensure it's focus handle is in the element tree
                        cx.on_next_frame(window, |_, window, cx| {
                            cx.notify();
                            cx.on_next_frame(window, |_, window, cx| {
                                window.focus_prev(cx);
                                cx.notify();
                            });
                        });
                        cx.notify();
                        return;
                    }
                    prev_was_header = is_header;
                }
                window.focus_prev(cx);
            }))
            .track_focus(&self.content_focus_handle.focus_handle(cx))
            .pt_6()
            .gap_4()
            .flex_1()
            .min_w_0()
            .bg(cx.theme().colors().editor_background)
            .child(
                v_flex()
                    .px_8()
                    .gap_2()
                    .child(page_header)
                    .child(warning_banner)
                    .child(restricted_banner)
                    .when(self.unavailable_action_page == Some(self.current_page().title), |body| {
                        let message = if self.current_page().title == "Keymap" {
                            ui::t("The original window is unavailable. Open Settings from a project to edit keybindings.")
                        } else {
                            ui::t("The project is no longer available.")
                        };
                        body.child(
                            div()
                                .id("settings-workspace-action-error")
                                .role(Role::Alert)
                                .aria_label(message)
                                .child(Label::new(message).size(LabelSize::Small).color(Color::Error)),
                        )
                    }),
            )
            .when_some(
                current_sub_page.and_then(|page| page.catalog.as_ref()),
                |this, catalog| this.child(catalog.toolbar(window, cx)),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .size_full()
                    .tab_group()
                    .tab_index(CONTENT_GROUP_TAB_INDEX)
                    .id(format!("settings-content-{:?}-{}", self.current_file, self.current_language().as_deref().unwrap_or_default()))
                    .child(page_content),
            )
            .when(current_sub_page.is_none(), |element| {
                element.vertical_scrollbar_for(&self.list_state, window, cx)
            })
            .when_some(current_sub_page, |element, current_sub_page| {
                element.custom_scrollbars(
                    Scrollbars::new(ui::ScrollAxes::Vertical)
                        .tracked_scroll_handle(&current_sub_page.scroll_handle)
                        .id((current_sub_page.link.title.clone(), 42)),
                    window,
                    cx,
                )
            })
    }

    fn edit_preview_settings(&mut self, window: &mut Window, cx: &mut App) {
        let Some(owner) = window.root::<SettingsWindow>().flatten() else {
            return;
        };
        window.defer(cx, move |window, cx| {
            owner.update(cx, |this, cx| {
                let file = SettingsUiFile::Layer(UserSettingsLayer::Preview);
                let index = this
                    .files
                    .iter()
                    .position(|(target, _)| *target == file)
                    .unwrap_or_else(|| {
                        this.files
                            .push((file, cx.focus_handle().tab_index(0).tab_stop(true)));
                        this.files.len() - 1
                    });
                this.change_file(index, window, cx);
            })
        });
    }

    fn open_workspace_action(&mut self, action: &dyn Action, window: &mut Window, cx: &mut App) {
        let activate = window.is_window_active();
        let opened = self.original_window.is_some_and(|handle| {
            handle
                .update(cx, |multi, source, cx| {
                    // Settings can outlive its project. Target the rendered pane,
                    // not whichever window happens to be active when the event runs.
                    let focus = multi.workspace().focus_handle(cx);
                    if !source.is_action_available_in(action, &focus, cx) {
                        return false;
                    }
                    focus.dispatch_action(action, source, cx);
                    if activate {
                        source.activate_window();
                    }
                    true
                })
                .log_err()
                .unwrap_or(false)
        });
        if opened {
            self.unavailable_action_page = None;
            if !self.changes.dirty() {
                window.remove_window();
            }
        } else {
            self.unavailable_action_page = Some(self.current_page().title);
            window.refresh();
        }
    }

    /// This function will create a new settings file if one doesn't exist
    /// if the current file is a project settings with a valid worktree id
    /// We do this because the settings ui allows initializing project settings
    pub(crate) fn open_current_settings_file(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match &self.current_file {
            SettingsUiFile::User | SettingsUiFile::Layer(_) => {
                let Some(original_window) = self.original_window else {
                    return;
                };
                original_window
                    .update(cx, |multi_workspace, window, cx| {
                        multi_workspace
                            .workspace()
                            .clone()
                            .update(cx, |workspace, cx| {
                                workspace
                                    .with_local_or_wsl_workspace(
                                        window,
                                        cx,
                                        open_user_settings_in_workspace,
                                    )
                                    .detach();
                            });
                    })
                    .ok();

                if !self.changes.dirty() {
                    window.remove_window();
                }
            }
            SettingsUiFile::Project((worktree_id, path)) => {
                let settings_path = path.join(paths::local_settings_file_relative_path());
                let app_state = workspace::AppState::global(cx);

                let Some((workspace_window, worktree, corresponding_workspace)) = app_state
                    .workspace_store
                    .read(cx)
                    .workspaces_with_windows()
                    .filter_map(|(window_handle, weak)| {
                        let workspace = weak.upgrade()?;
                        let window = window_handle.downcast::<MultiWorkspace>()?;
                        Some((window, workspace))
                    })
                    .find_map(|(window, workspace): (_, Entity<Workspace>)| {
                        workspace
                            .read(cx)
                            .project()
                            .read(cx)
                            .worktree_for_id(*worktree_id, cx)
                            .map(|worktree| (window, worktree, workspace))
                    })
                else {
                    log::error!(
                        "No corresponding workspace contains worktree id: {}",
                        worktree_id
                    );

                    return;
                };

                let create_task = if worktree.read(cx).entry_for_path(&settings_path).is_some() {
                    None
                } else {
                    Some(worktree.update(cx, |tree, cx| {
                        tree.create_entry(
                            settings_path.clone().into(),
                            false,
                            Some(initial_project_settings_content().as_bytes().to_vec()),
                            cx,
                        )
                    }))
                };

                let worktree_id = *worktree_id;

                // TODO: move zed::open_local_file() APIs to this crate, and
                // re-implement the "initial_contents" behavior
                let workspace_weak = corresponding_workspace.downgrade();
                workspace_window
                    .update(cx, |_, window, cx| {
                        cx.spawn_in(window, async move |_, cx| {
                            if let Some(create_task) = create_task {
                                create_task.await.ok()?;
                            };

                            workspace_weak
                                .update_in(cx, |workspace, window, cx| {
                                    workspace.open_path(
                                        (worktree_id, settings_path.clone()),
                                        None,
                                        true,
                                        window,
                                        cx,
                                    )
                                })
                                .ok()?
                                .await
                                .log_err()?;

                            workspace_weak
                                .update_in(cx, |_, window, cx| {
                                    window.activate_window();
                                    cx.notify();
                                })
                                .ok();

                            Some(())
                        })
                        .detach();
                    })
                    .ok();

                if !self.changes.dirty() {
                    window.remove_window();
                }
            }
            SettingsUiFile::Server(_) => {
                // Server files are not editable
                return;
            }
        };
    }

    fn current_page_index(&self) -> usize {
        if self.navbar_entries.is_empty() {
            return 0;
        }

        self.navbar_entries[self.navbar_entry].page_index
    }

    fn current_page(&self) -> &SettingsPage {
        &self.pages[self.current_page_index()]
    }

    fn is_navbar_entry_selected(&self, ix: usize) -> bool {
        ix == self.navbar_entry
    }

    fn update_navbar_entry_from_scroll_position(&mut self, window: &Window) {
        if self.navbar_entries.get(self.navbar_entry).is_none() || !self.sub_page_stack.is_empty() {
            return;
        }

        let root_index = self.root_entry_containing(self.navbar_entry);
        if !self.navbar_entries[root_index].expanded && !self.has_query {
            self.navbar_entry = root_index;
            return;
        }

        // The list's first row is the page title, not a settings item.
        let top_index = self
            .list_state
            .logical_scroll_top()
            .item_ix
            .saturating_sub(1);
        let viewport = self.list_state.viewport_bounds();
        let section_index = self
            .visible_page_items()
            .enumerate()
            .filter_map(|(position, (index, item))| {
                if !matches!(item, SettingsPageItem::SectionHeader(_)) {
                    return None;
                }
                let near_top = position <= top_index
                    || self
                        .list_state
                        .bounds_for_item(position + 1)
                        .is_some_and(|bounds| {
                            bounds.intersects(&viewport)
                                && bounds.top() <= viewport.top() + window.rem_size() * 1.5
                        });
                near_top.then_some(index)
            })
            .last();

        self.navbar_entry = section_index
            .and_then(|section_index| {
                self.navbar_entries.iter().position(|entry| {
                    entry.page_index == self.current_page_index()
                        && entry.item_index == Some(section_index)
                })
            })
            .unwrap_or(root_index);
    }

    fn push_sub_page(
        &mut self,
        sub_page_link: SubPageLink,
        section_header: SharedString,
        window: &mut Window,
        cx: &mut Context<SettingsWindow>,
    ) {
        let mut page = SubPage::new(sub_page_link, section_header);
        if let SubPageType::AgentCatalog(kind) = page.link.r#type {
            page.catalog = Some(AgentCatalog::new(
                kind,
                self,
                &page.scroll_handle,
                window,
                cx,
            ));
        }
        self.sub_page_stack.push(page);
        self.retry_llm_provider_authentication(cx);
        self.content_focus_handle.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    /// Push a dynamically-created sub-page with a custom render function.
    /// This is useful for nested sub-pages that aren't defined in the main pages list.
    pub fn push_dynamic_sub_page(
        &mut self,
        title: impl Into<SharedString>,
        section_header: impl Into<SharedString>,
        json_path: Option<&'static str>,
        in_json: bool,
        render: fn(
            &SettingsWindow,
            &ScrollHandle,
            &mut Window,
            &mut Context<SettingsWindow>,
        ) -> AnyElement,
        window: &mut Window,
        cx: &mut Context<SettingsWindow>,
    ) {
        self.regex_validation_error = None;
        let sub_page_link = SubPageLink {
            title: title.into(),
            r#type: SubPageType::default(),
            description: None,
            search_aliases: &[],
            json_path,
            in_json,
            files: USER,
            render,
        };
        self.push_sub_page(sub_page_link, section_header.into(), window, cx);
    }

    pub(crate) fn skill_creator_page(&self) -> Option<Entity<pages::SkillCreatorPage>> {
        self.skill_creator_page
            .as_ref()
            .map(|(page, _)| page.clone())
    }

    /// If the creator is already the active sub-page, the open mode is applied
    /// to the existing form instead
    pub fn open_skill_creator_sub_page(
        &mut self,
        open_mode: pages::SkillCreatorOpenMode,
        window: &mut Window,
        cx: &mut Context<SettingsWindow>,
    ) {
        let creator_is_active_sub_page = self
            .sub_page_stack
            .last()
            .is_some_and(|sub_page| sub_page.link.r#type == SubPageType::SkillCreator);

        if creator_is_active_sub_page && let Some((page, _)) = &self.skill_creator_page {
            let page = page.clone();
            page.update(cx, |page, cx| page.apply_open_mode(open_mode, window, cx));
            return;
        }

        let settings_window = cx.weak_entity();
        let page = cx.new(|cx| pages::SkillCreatorPage::new(settings_window, window, cx));

        let subscription =
            cx.subscribe_in(
                &page,
                window,
                |this, _page, event: &pages::SkillCreatorEvent, window, cx| match event {
                    pages::SkillCreatorEvent::Dismissed | pages::SkillCreatorEvent::Saved => {
                        if this.sub_page_stack.last().is_some_and(|sub_page| {
                            sub_page.link.r#type == SubPageType::SkillCreator
                        }) {
                            this.pop_sub_page(window, cx);
                        }
                    }
                },
            );

        self.skill_creator_page = Some((page.clone(), subscription));

        let sub_page_link = SubPageLink {
            title: "Create Skill".into(),
            r#type: SubPageType::SkillCreator,
            description: None,
            search_aliases: &[],
            json_path: None,
            in_json: false,
            files: USER | PROJECT,
            render: pages::render_skill_creator_page,
        };

        self.push_sub_page(sub_page_link, "Agent".into(), window, cx);

        let creating_from_url = !matches!(open_mode, pages::SkillCreatorOpenMode::Url { .. });
        page.update(cx, |page, cx| {
            page.apply_open_mode(open_mode, window, cx);
        });
        if creating_from_url {
            let name_editor_focus_handle = page.read(cx).name_editor_focus_handle(cx);
            window.focus(&name_editor_focus_handle, cx);
        }
    }

    pub fn navigate_to_skill_creator(
        &mut self,
        open_mode: pages::SkillCreatorOpenMode,
        window: &mut Window,
        cx: &mut Context<SettingsWindow>,
    ) {
        self.sub_page_stack.clear();
        let skills_page_index = self.pages.iter().position(|page| {
            page.items.iter().any(|item| {
                matches!(
                    item,
                    SettingsPageItem::SubPageLink(link)
                        if link.json_path == Some(AGENT_SKILLS_SETTINGS_PATH)
                )
            })
        });
        if let Some(page_index) = skills_page_index
            && let Some(navbar_entry_index) = self
                .navbar_entries
                .iter()
                .position(|entry| entry.page_index == page_index && entry.is_root)
        {
            self.open_navbar_entry_page(navbar_entry_index);
        }
        self.navigate_to_sub_page(AGENT_SKILLS_SETTINGS_PATH, window, cx);
        self.open_skill_creator_sub_page(open_mode, window, cx);
    }

    /// Navigate to a sub-page by its json_path.
    /// Returns true if the sub-page was found and pushed, false otherwise.
    pub fn navigate_to_sub_page(
        &mut self,
        json_path: &str,
        window: &mut Window,
        cx: &mut Context<SettingsWindow>,
    ) -> bool {
        for page in &self.pages {
            for (item_index, item) in page.items.iter().enumerate() {
                if let SettingsPageItem::SubPageLink(sub_page_link) = item {
                    if sub_page_link.settings_path().as_deref() == Some(json_path) {
                        let section_header = page
                            .items
                            .iter()
                            .take(item_index)
                            .rev()
                            .find_map(|item| item.header_text().map(SharedString::new_static))
                            .unwrap_or_else(|| "Settings".into());

                        self.push_sub_page(sub_page_link.clone(), section_header, window, cx);
                        return true;
                    }
                }
            }
        }
        false
    }

    pub(crate) fn pop_sub_page(&mut self, window: &mut Window, cx: &mut Context<SettingsWindow>) {
        self.regex_validation_error = None;
        if let Some(popped) = self.sub_page_stack.pop()
            && popped.link.r#type == SubPageType::SkillCreator
        {
            self.skill_creator_page = None;
        }
        self.retry_llm_provider_authentication(cx);
        self.content_focus_handle.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    fn retry_llm_provider_authentication(&self, cx: &mut Context<Self>) {
        if self.sub_page_stack.last().is_some_and(|sub_page| {
            sub_page.link.json_path == Some("llm_providers")
                && sub_page.link.title.as_ref() == "LLM Providers"
        }) && !DisableAiSettings::get_global(cx).disable_ai
        {
            language_model::LanguageModelRegistry::global(cx)
                .update(cx, |registry, cx| registry.retry_authentication(cx));
        }
    }

    pub(crate) fn active_project(&self, cx: &App) -> Option<Entity<Project>> {
        let original_window = self.original_window.as_ref()?;
        let multi_workspace = original_window.read(cx).ok()?;
        Some(multi_workspace.workspace().read(cx).project().clone())
    }

    fn focus_file_at_index(&mut self, index: usize, window: &mut Window, cx: &mut App) {
        if let Some((_, handle)) = self.files.get(index) {
            handle.focus(window, cx);
        }
    }

    fn focused_file_index(&self, window: &Window, cx: &Context<Self>) -> usize {
        if self.files_focus_handle.contains_focused(window, cx)
            && let Some(index) = self
                .files
                .iter()
                .position(|(_, handle)| handle.is_focused(window))
        {
            return index;
        }
        if let Some(current_file_index) = self
            .files
            .iter()
            .position(|(file, _)| file == &self.current_file)
        {
            return current_file_index;
        }
        0
    }

    fn focus_handle_for_content_element(
        &self,
        actual_item_index: usize,
        cx: &Context<Self>,
    ) -> FocusHandle {
        let page_index = self.current_page_index();
        self.content_handles[page_index][actual_item_index].focus_handle(cx)
    }

    fn focused_nav_entry(&self, window: &Window, cx: &App) -> Option<usize> {
        if !self
            .navbar_focus_handle
            .focus_handle(cx)
            .contains_focused(window, cx)
        {
            return None;
        }
        for (index, entry) in self.navbar_entries.iter().enumerate() {
            if entry.focus_handle.is_focused(window) {
                return Some(index);
            }
        }
        None
    }

    fn root_entry_containing(&self, nav_entry_index: usize) -> usize {
        let mut index = Some(nav_entry_index);
        while let Some(prev_index) = index
            && !self.navbar_entries[prev_index].is_root
        {
            index = prev_index.checked_sub(1);
        }
        return index.expect("No root entry found");
    }
}

impl Render for SettingsWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ui_font = theme_settings::setup_ui_font(window, cx);

        client_side_decorations(
            v_flex()
                .text_color(cx.theme().colors().text)
                .size_full()
                .children(self.title_bar.clone())
                .id("settings-window")
                .key_context("SettingsWindow")
                .track_focus(&self.focus_handle)
                .on_action(
                    cx.listener(|this, _: &ApplySettings, window, cx| {
                        this.submit(false, window, cx)
                    }),
                )
                .on_action(
                    cx.listener(|this, _: &AcceptSettings, window, cx| {
                        this.submit(true, window, cx)
                    }),
                )
                .on_action(cx.listener(|this, _: &menu::Cancel, window, cx| {
                    if !this.search_bar.read(cx).is_empty(cx) {
                        this.clear_search(window, cx);
                        this.update_matches(cx);
                        this.search_bar.focus_handle(cx).focus(window, cx);
                    } else if this.confirm_close(window, cx) {
                        window.remove_window();
                    }
                }))
                .on_action(cx.listener(|this, _: &workspace::CloseWindow, window, cx| {
                    if this.confirm_close(window, cx) {
                        window.remove_window();
                    }
                }))
                .on_action(cx.listener(|this, _: &OpenCurrentFile, window, cx| {
                    this.open_current_settings_file(window, cx);
                }))
                .on_action(|_: &Minimize, window, _cx| {
                    window.minimize_window();
                })
                .on_action(cx.listener(|this, _: &search::FocusSearch, window, cx| {
                    let search = this
                        .sub_page_stack
                        .last()
                        .and_then(|page| page.catalog.as_ref())
                        .filter(|catalog| {
                            this.content_focus_handle
                                .focus_handle(cx)
                                .contains_focused(window, cx)
                                && !catalog.search.focus_handle(cx).is_focused(window)
                        })
                        .map(|catalog| &catalog.search)
                        .unwrap_or(&this.search_bar);
                    search.focus_handle(cx).focus(window, cx);
                }))
                .on_action(cx.listener(|this, _: &ToggleFocusNav, window, cx| {
                    if this
                        .navbar_focus_handle
                        .focus_handle(cx)
                        .contains_focused(window, cx)
                    {
                        this.open_and_scroll_to_navbar_entry(
                            this.navbar_entry,
                            None,
                            true,
                            window,
                            cx,
                        );
                    } else {
                        this.focus_and_scroll_to_nav_entry(this.navbar_entry, window, cx);
                    }
                }))
                .on_action(
                    cx.listener(|this, FocusFile(file_index): &FocusFile, window, cx| {
                        this.focus_file_at_index(*file_index as usize, window, cx);
                    }),
                )
                .on_action(cx.listener(|this, _: &FocusNextFile, window, cx| {
                    let next_index = usize::min(
                        this.focused_file_index(window, cx) + 1,
                        this.files.len().saturating_sub(1),
                    );
                    this.focus_file_at_index(next_index, window, cx);
                }))
                .on_action(cx.listener(|this, _: &FocusPreviousFile, window, cx| {
                    let prev_index = this.focused_file_index(window, cx).saturating_sub(1);
                    this.focus_file_at_index(prev_index, window, cx);
                }))
                .on_action(cx.listener(|this, _: &menu::SelectNext, window, cx| {
                    if this
                        .search_bar
                        .focus_handle(cx)
                        .contains_focused(window, cx)
                    {
                        this.focus_and_scroll_to_first_visible_nav_entry(window, cx);
                    } else {
                        window.focus_next(cx);
                    }
                }))
                .on_action(|_: &menu::SelectPrevious, window, cx| {
                    window.focus_prev(cx);
                })
                .child(
                    div()
                        .id("settings-body")
                        .relative()
                        .flex()
                        .flex_row()
                        .flex_1()
                        .min_h_0()
                        .font(ui_font.clone())
                        .bg(cx.theme().colors().background)
                        .text_color(cx.theme().colors().text)
                        .when(!cfg!(target_os = "macos"), |this| {
                            this.border_t_1().border_color(cx.theme().colors().border)
                        })
                        .child(self.render_nav(window, cx))
                        .child(self.render_page(window, cx))
                        .when(self.changes.saving, |body| {
                            body.child(div().absolute().inset_0().occlude())
                        }),
                )
                .child(div().font(ui_font).child(self.render_changes(cx))),
            window,
            cx,
        )
    }
}

pub(crate) fn all_projects(
    window: Option<&WindowHandle<MultiWorkspace>>,
    cx: &App,
) -> impl Iterator<Item = Entity<Project>> {
    let mut seen_project_ids = std::collections::HashSet::new();
    let app_state = workspace::AppState::global(cx);
    app_state
        .workspace_store
        .read(cx)
        .workspaces()
        .filter_map(|weak| weak.upgrade())
        .map(|workspace: Entity<Workspace>| workspace.read(cx).project().clone())
        .chain(
            window
                .and_then(|handle| handle.read(cx).ok())
                .into_iter()
                .flat_map(|multi_workspace| {
                    multi_workspace
                        .workspaces()
                        .map(|workspace| workspace.read(cx).project().clone())
                        .collect::<Vec<_>>()
                }),
        )
        .filter(move |project| seen_project_ids.insert(project.entity_id()))
}

fn open_user_settings_in_workspace(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let project = workspace.project().clone();

    cx.spawn_in(window, async move |workspace, cx| {
        let (config_dir, settings_file) = project.update(cx, |project, cx| {
            (
                project.try_windows_path_to_wsl(paths::config_dir().as_path(), cx),
                project.try_windows_path_to_wsl(paths::settings_file().as_path(), cx),
            )
        });
        let config_dir = config_dir.await?;
        let settings_file = settings_file.await?;
        project
            .update(cx, |project, cx| {
                project.find_or_create_worktree(&config_dir, false, cx)
            })
            .await
            .ok();
        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_paths(
                    vec![settings_file],
                    OpenOptions {
                        visible: Some(OpenVisible::None),
                        ..Default::default()
                    },
                    None,
                    window,
                    cx,
                )
            })?
            .await;

        workspace.update_in(cx, |_, window, cx| {
            window.activate_window();
            cx.notify();
        })
    })
    .detach();
}

struct CurrentSettingsValue<'a, T> {
    value: &'a T,
    disabled: bool,
}

fn get_current_value<'a, T>(
    changes: &'a SettingsChanges,
    file: &SettingsUiFile,
    field: &'a SettingField<T>,
    cx: &'a App,
) -> Option<CurrentSettingsValue<'a, T>> {
    let user_store = AppState::global(cx).user_store.read(cx);
    let org_config = user_store.current_organization_configuration();

    let (_file, value) = changes.value(file, field.pick, cx);
    let value = value?;

    let org_value = org_config
        .zip(field.organization_override)
        .and_then(|(org_config, org_override)| (org_override)(org_config));

    Some(CurrentSettingsValue {
        disabled: org_value.is_some(),
        value: org_value.unwrap_or(&value),
    })
}

#[derive(Clone, Copy, PartialEq, strum::VariantArray, strum::VariantNames)]
enum ImageLocation {
    #[strum(serialize = "assert/")]
    Assert,
    #[strum(serialize = "assets/")]
    Assets,
    #[strum(serialize = "Document folder")]
    Document,
    #[strum(serialize = "Document name.assets/")]
    Named,
    #[strum(serialize = "Link original file")]
    Reference,
    #[strum(serialize = "Custom folder…")]
    Custom,
}

impl ImageLocation {
    fn directory(self) -> Option<&'static str> {
        match self {
            Self::Assert => Some("assert"),
            Self::Assets => Some("assets"),
            Self::Document => Some("."),
            Self::Named => Some("{stem}.assets"),
            Self::Reference => Some(""),
            Self::Custom => None,
        }
    }

    fn from_directory(directory: &str) -> Self {
        <Self as strum::VariantArray>::VARIANTS
            .iter()
            .copied()
            .find(|choice| choice.directory() == Some(directory))
            .unwrap_or(Self::Custom)
    }
}

fn render_image_location(
    changes: &SettingsChanges,
    field: SettingField<String>,
    file: SettingsUiFile,
    title: &'static str,
    description: &'static str,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let current = get_current_value(changes, &file, &field, cx);
    let directory = current
        .map(|value| value.value.clone())
        .unwrap_or_else(|| "assert".into());
    let stored = ImageLocation::from_directory(&directory);
    // Keep the previous location until a custom path has been confirmed.
    let draft = window.use_keyed_state("image-location-draft", cx, |_, _| false);
    let choice = if *draft.read(cx) {
        ImageLocation::Custom
    } else {
        stored
    };
    let save = move |directory: String, window: &mut Window, cx: &mut App| {
        update_settings_file(
            file.clone(),
            field.json_path,
            window,
            cx,
            move |settings, app| {
                (field.write)(settings, Some(directory), app);
            },
        )
        .log_err();
    };
    let dropdown = EnumVariantDropdown::new(
        "image-location",
        choice,
        <ImageLocation as strum::VariantArray>::VARIANTS,
        <ImageLocation as strum::VariantNames>::VARIANTS,
        {
            let draft = draft.clone();
            let save = save.clone();
            move |choice, window, cx| {
                *draft.as_mut(cx) = choice == ImageLocation::Custom;
                if let Some(directory) = choice.directory() {
                    save(directory.to_owned(), window, cx);
                }
                window.refresh();
            }
        },
    )
    .title_case(false)
    .aria_label(title)
    .aria_description(description)
    .tab_index(0);
    v_flex()
        .gap_2()
        .items_end()
        .flex_none()
        .pl_3()
        .when(choice == ImageLocation::Custom, |field| field.min_w_64())
        .child(dropdown)
        .when(choice == ImageLocation::Custom, |element| {
            element.child(
                SettingsInputField::new("custom-image-directory")
                    .tab_index(0)
                    .aria_label(ui::t("Custom image folder"))
                    .with_placeholder("images/{stem}")
                    .when(stored == ImageLocation::Custom, |input| {
                        input.with_initial_text(directory.to_owned())
                    })
                    .display_confirm_button()
                    .on_confirm(move |value, window, cx| {
                        let Some(directory) = value.filter(|path| !path.is_empty()) else {
                            return;
                        };
                        if let Err(error) = Editor::validate_markdown_image_directory(&directory) {
                            drop(window.prompt(
                                gpui::PromptLevel::Warning,
                                ui::t("Invalid image folder"),
                                Some(&error.to_string()),
                                &["OK"],
                                cx,
                            ));
                            return;
                        }
                        *draft.as_mut(cx) = false;
                        save(directory, window, cx);
                    }),
            )
        })
        .when(
            matches!(stored, ImageLocation::Named | ImageLocation::Custom) && choice == stored,
            |element| {
                element.child(
                    Label::new(format!(
                        "Guide.md → {}/",
                        directory.replace("{stem}", "Guide").trim_end_matches('/')
                    ))
                    .size(LabelSize::Small)
                    .color(Color::Muted)
                    .truncate(),
                )
            },
        )
        .into_any_element()
}

fn render_tab_limit_or_number(
    changes: &SettingsChanges,
    field: SettingField<NonZero<usize>>,
    file: SettingsUiFile,
    metadata: Option<&SettingsFieldMetadata>,
    title: &'static str,
    description: &'static str,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    if field.json_path != Some("max_tabs") {
        return render_editable_number_field(
            changes,
            field,
            file,
            metadata,
            title,
            description,
            window,
            cx,
        );
    }
    let limit = changes.value(&file, field.pick, cx).1.copied();
    let validation =
        changes::ValidatedField::new(file.clone(), "max_tabs", ui::t("Maximum number of tabs"));
    let write = field.writer(file.clone());
    h_flex()
        .gap_2()
        .when_some(limit, |row, limit| {
            row.child(number_control(
                changes,
                field,
                file,
                limit,
                ui::t("Maximum number of tabs"),
                description,
                window,
                cx,
            ))
        })
        .child(
            Switch::new(
                "limit-tabs",
                if limit.is_some() {
                    ToggleState::Selected
                } else {
                    ToggleState::Unselected
                },
            )
            .tab_index(0_isize)
            .aria_label(ui::t("Limit open tabs"))
            .on_click(move |state, window, cx| {
                let next = if *state == ToggleState::Selected {
                    NonZero::new(30)
                } else {
                    None
                };
                validation.validate(None, None, window, cx);
                write(next, window, cx).log_err();
            }),
        )
        .into_any_element()
}

fn render_indicator_character(
    changes: &SettingsChanges,
    field: SettingField<char>,
    file: SettingsUiFile,
    _: Option<&SettingsFieldMetadata>,
    title: &'static str,
    description: &'static str,
    _: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let target = changes::ValidatedField::new(
        file.clone(),
        field.json_path.unwrap_or("whitespace_map"),
        title,
    );
    let current = target
        .text(changes)
        .map(str::to_owned)
        .or_else(|| changes.value(&file, field.pick, cx).1.map(char::to_string));
    let write = field.writer(file);
    let input = SettingsInputField::new(field.json_path.unwrap_or("whitespace-map"))
        .tab_index(0)
        .fill_width()
        .stage_on_edit()
        .aria_label(title)
        .aria_description(description)
        .when_some(current, |input, text| input.with_initial_text(text))
        .on_confirm(move |text, window, cx| {
            let mut chars = text.as_deref().unwrap_or_default().chars();
            let first = chars.next();
            let invalid = first
                .is_some_and(|character| character.is_control() || character.is_whitespace())
                || chars.next().is_some();
            if target.validate(
                text,
                invalid.then_some(ui::t("Enter one visible character.")),
                window,
                cx,
            ) {
                write(first, window, cx).log_err();
            }
        });
    div().w_20().flex_none().child(input).into_any_element()
}

fn render_text_field<T: From<String> + Into<String> + AsRef<str> + Clone + Send>(
    changes: &SettingsChanges,
    field: SettingField<T>,
    file: SettingsUiFile,
    metadata: Option<&SettingsFieldMetadata>,
    title: &'static str,
    description: &'static str,
    _window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let (_, initial_text) = changes.value(&file, field.pick, cx);
    let initial_text = if metadata.is_some_and(|metadata| metadata.treat_missing_text_as_empty) {
        Some(
            initial_text
                .map(|text| text.as_ref().to_string())
                .unwrap_or_default(),
        )
    } else {
        initial_text
            .filter(|text| !text.as_ref().is_empty())
            .map(|text| text.as_ref().to_string())
    };

    // The JSON path uniquely identifies the setting this field edits, making
    // it a stable, collision-free element ID within the page.
    let is_maven_threads = field.json_path == Some("maven.threads");
    let target = changes::ValidatedField::new(file.clone(), "maven.threads", title);
    let initial_text = if is_maven_threads {
        target.text(changes).map(str::to_owned).or(initial_text)
    } else {
        initial_text
    };
    let write = field.writer(file.clone());
    let input = SettingsInputField::new(field.json_path.unwrap_or("settings-text-field"))
        .when(
            !metadata.is_some_and(|metadata| metadata.display_confirm_button),
            |field| field.stage_on_edit(),
        )
        .tab_index(0)
        .aria_label(title)
        .when(is_maven_threads, |editor| {
            editor.fill_width().with_placeholder("4, 1C, 1.5C")
        })
        .when(!description.is_empty(), |editor| {
            editor.aria_description(description)
        })
        .when_some(initial_text, |editor, text| editor.with_initial_text(text))
        .when_some(
            metadata.and_then(|metadata| metadata.placeholder),
            |editor, placeholder| editor.with_placeholder(placeholder),
        )
        .when(
            metadata.is_some_and(|metadata| metadata.display_confirm_button),
            |editor| editor.display_confirm_button(),
        )
        .when(
            metadata.is_some_and(|metadata| metadata.display_clear_button),
            |editor| editor.display_clear_button(),
        )
        .when(
            metadata.is_some_and(|metadata| metadata.confirm_on_focus_out),
            |editor| editor.confirm_on_focus_out(),
        )
        .on_confirm({
            move |mut new_text, window, cx| {
                if is_maven_threads {
                    new_text = new_text
                        .map(|value| value.trim().to_owned())
                        .filter(|value| !value.is_empty());
                    let invalid = new_text
                        .as_deref()
                        .is_some_and(|value| !project::maven::environment::valid_threads(value));
                    if !target.validate(
                        new_text.clone(),
                        invalid.then_some(ui::t("Use a thread count such as 4, 1C or 1.5C.")),
                        window,
                        cx,
                    ) {
                        return;
                    }
                }
                write(new_text.map(Into::into), window, cx).log_err();
            }
        });
    if is_maven_threads {
        div()
            .w(rems_from_px(144_f32))
            .flex_none()
            .child(input)
            .into_any_element()
    } else {
        input.into_any_element()
    }
}

fn render_toggle_button<B: Into<bool> + From<bool> + Copy + Send>(
    changes: &SettingsChanges,
    field: SettingField<B>,
    file: SettingsUiFile,
    _metadata: Option<&SettingsFieldMetadata>,
    title: &'static str,
    description: &'static str,
    _window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let value = get_current_value(changes, &file, &field, cx);
    let (value, disabled) = value
        .map(|current_value| (*current_value.value, current_value.disabled))
        .unwrap_or((false.into(), false));

    let toggle_state = if value.into() {
        ToggleState::Selected
    } else {
        ToggleState::Unselected
    };

    let write = field.writer(file.clone());
    Switch::new("toggle_button", toggle_state)
        .tab_index(0_isize)
        .aria_label(title)
        .when(!description.is_empty(), |this| {
            this.aria_description(description)
        })
        .disabled(disabled)
        .on_click({
            move |state, window, cx| {
                let state = *state == ui::ToggleState::Selected;
                write(Some(state.into()), window, cx).log_err();
            }
        })
        .into_any_element()
}

// Match the runtime limits in diagnostics::code_quality and the project
// report scanner so a saved value is the value the analyzer actually uses.
fn quality_limits(path: Option<&str>) -> Option<(u32, u32)> {
    match path? {
        "code_quality.heap_mb" => Some((384, 4096)),
        "code_quality.max_files" => Some((1, 5000)),
        "code_quality.max_file_kb" => Some((1, 8192)),
        "code_quality.debounce_ms" => Some((100, 10_000)),
        _ => None,
    }
}

fn render_quality_level(
    changes: &SettingsChanges,
    field: SettingField<String>,
    file: SettingsUiFile,
    path: &'static str,
    title: &'static str,
    description: &'static str,
    cx: &App,
) -> AnyElement {
    let (levels, labels): (&'static [&'static str], &'static [&'static str]) = if path
        == "code_quality.minimum_severity"
    {
        let values: &'static [&'static str] = &["INFO", "MINOR", "MAJOR", "CRITICAL", "BLOCKER"];
        (values, values)
    } else {
        (&["warn", "debug"], &["Warning", "Debug"])
    };
    let value = changes.value(&file, field.pick, cx).1;
    let current = levels
        .iter()
        .position(|level| value.is_some_and(|stored| stored.eq_ignore_ascii_case(level)));
    let write = field.writer(file);
    let selector = EnumVariantDropdown::new_indexed(
        path,
        current.unwrap_or_default(),
        labels,
        move |index, window, cx| {
            if Some(index) != current
                && let Some(level) = levels.get(index)
            {
                write(Some((*level).to_owned()), window, cx).log_err();
            }
        },
    )
    .title_case(false)
    .tab_index(0)
    .aria_label(title)
    .aria_description(description);
    div()
        .debug_selector(move || format!("quality-level-{path}"))
        .flex_none()
        .child(selector)
        .into_any_element()
}

fn render_editable_number_field<T: NumberFieldType + Send + Sync>(
    changes: &SettingsChanges,
    field: SettingField<T>,
    file: SettingsUiFile,
    _metadata: Option<&SettingsFieldMetadata>,
    title: &'static str,
    description: &'static str,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let (_, value) = changes.value(&file, field.pick, cx);
    let value = value.copied().unwrap_or_else(T::min_value);
    number_control(changes, field, file, value, title, description, window, cx).into_any_element()
}

fn render_font_size(
    changes: &SettingsChanges,
    field: SettingField<settings::FontSize>,
    file: SettingsUiFile,
    metadata: Option<&SettingsFieldMetadata>,
    title: &'static str,
    description: &'static str,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let size = changes.value(&file, field.pick, cx).1.copied().or_else(|| {
        // Editing an inactive profile must never use the running session's
        // temporary zoom or an override from another profile.
        let ui_size = || {
            changes
                .value(&file, |content| content.theme.ui_font_size, cx)
                .1
        };
        match field.json_path {
            Some("agent_ui_font_size") => ui_size(),
            Some("agent_panel_font_size") => changes
                .value(&file, |content| content.theme.agent_ui_font_size, cx)
                .1
                .or_else(|| ui_size().map(|value| settings::FontSize(value.0 * 0.875))),
            Some("agent_buffer_font_size") => {
                changes
                    .value(&file, |content| content.theme.buffer_font_size, cx)
                    .1
            }
            _ => None,
        }
    });
    if let Some(value) = size {
        number_control(changes, field, file, value, title, description, window, cx)
            .into_any_element()
    } else {
        render_editable_number_field(
            changes,
            field,
            file,
            metadata,
            title,
            description,
            window,
            cx,
        )
    }
}

fn number_control<T: NumberFieldType + Send + Sync>(
    changes: &SettingsChanges,
    field: SettingField<T>,
    file: SettingsUiFile,
    value: T,
    title: &'static str,
    description: &'static str,
    window: &mut Window,
    cx: &mut App,
) -> NumberField<T> {
    let id = field
        .json_path
        .map(|p| format!("numeric_stepper_{}", p))
        .unwrap_or_else(|| "numeric_stepper".to_string());

    let target =
        changes::ValidatedField::new(file.clone(), field.json_path.unwrap_or(title), title);
    let invalid_text = target.text(changes);
    let write = field.writer(file);
    NumberField::new(id, value, window, cx)
        .when(field.json_path == Some("buffer_line_height"), |stepper| {
            stepper.min(T::default_step())
        })
        .mode(NumberFieldMode::Edit, cx)
        .tab_index(0_isize)
        .aria_label(title)
        .when(!description.is_empty(), |this| {
            this.aria_description(description)
        })
        .draft(invalid_text, move |text, edited, window, cx| {
            if target.validate(
                Some(text),
                edited
                    .is_none()
                    .then_some(ui::t("Enter a number within the allowed range.")),
                window,
                cx,
            ) && let Some(edited) = edited
                && edited != value
            {
                write(Some(edited), window, cx).log_err();
            }
        })
}

fn render_markdown_open_mode(
    changes: &SettingsChanges,
    field: SettingField<settings::MarkdownOpenMode>,
    file: SettingsUiFile,
    _: Option<&SettingsFieldMetadata>,
    _: &'static str,
    _: &'static str,
    _: &mut Window,
    cx: &mut App,
) -> AnyElement {
    use settings::MarkdownOpenMode::{Preview, Source, Write};

    let current = get_current_value(changes, &file, &field, cx)
        .map(|value| *value.value)
        .unwrap_or_default();
    let options = [
        (Source, ui::t("Source code")),
        (Write, ui::t("Writing")),
        (Preview, ui::t("Preview")),
    ];
    let selected = options
        .iter()
        .position(|(mode, _)| *mode == current)
        .unwrap_or_default();
    ui::ToggleButtonGroup::single_row(
        "markdown-open-mode",
        options.map(|(mode, label)| {
            let file = file.clone();
            ui::ToggleButtonSimple::new(label, move |_, window, cx| {
                // Selecting a legacy preference again should still remove the old switches.
                update_settings_file(
                    file.clone(),
                    field.json_path,
                    window,
                    cx,
                    move |settings, cx| {
                        (field.write)(settings, Some(mode), cx);
                    },
                )
                .log_err();
            })
        }),
    )
    .tab_index(&mut 0)
    .selected_index(selected)
    .auto_width()
    .style(ui::ToggleButtonGroupStyle::Outlined)
    .into_any_element()
}

fn render_markdown_width(
    changes: &SettingsChanges,
    field: SettingField<page_data::MarkdownWidth>,
    file: SettingsUiFile,
    _: Option<&SettingsFieldMetadata>,
    _: &'static str,
    _: &'static str,
    _: &mut Window,
    cx: &mut App,
) -> AnyElement {
    use page_data::MarkdownWidth;
    let current = get_current_value(changes, &file, &field, cx)
        .map(|value| *value.value)
        .unwrap_or(MarkdownWidth::Default);
    let options = [
        (MarkdownWidth::Default, ui::t("Default")),
        (MarkdownWidth::Wide, ui::t("Wide")),
        (MarkdownWidth::Full, ui::t("Full Width")),
    ];
    // A custom pixel value belongs to the number field, outside the three presets.
    let selected = options
        .iter()
        .position(|(width, _)| *width == current)
        .unwrap_or(options.len());
    ui::ToggleButtonGroup::single_row(
        "markdown-width",
        options.map(|(width, label)| {
            let file = file.clone();
            ui::ToggleButtonSimple::new(label, move |_, window, cx| {
                if width != current {
                    update_settings_file(
                        file.clone(),
                        field.json_path,
                        window,
                        cx,
                        move |settings, cx| {
                            (field.write)(settings, Some(width), cx);
                        },
                    )
                    .log_err();
                }
            })
        }),
    )
    .tab_index(&mut 0)
    .selected_index(selected)
    .auto_width()
    .style(ui::ToggleButtonGroupStyle::Outlined)
    .into_any_element()
}

fn render_dropdown<T>(
    changes: &SettingsChanges,
    field: SettingField<T>,
    file: SettingsUiFile,
    metadata: Option<&SettingsFieldMetadata>,
    title: &'static str,
    description: &'static str,
    _window: &mut Window,
    cx: &mut App,
) -> AnyElement
where
    T: strum::VariantArray + strum::VariantNames + Copy + PartialEq + Send + Sync + 'static,
{
    let variants = || -> &'static [T] { <T as strum::VariantArray>::VARIANTS };
    let labels = || -> &'static [&'static str] { <T as strum::VariantNames>::VARIANTS };
    let should_do_titlecase = metadata
        .and_then(|metadata| metadata.should_do_titlecase)
        .unwrap_or(true);

    let current_value = get_current_value(changes, &file, &field, cx);
    let (current_value, disabled) = current_value
        .map(|current_value| (*current_value.value, current_value.disabled))
        .unwrap_or((variants()[0], false));

    let write = field.writer(file.clone());
    EnumVariantDropdown::new("dropdown", current_value, variants(), labels(), {
        move |value, window, cx| {
            if value == current_value {
                return;
            }
            write(Some(value), window, cx).log_err();
        }
    })
    .aria_label(title)
    .when(!description.is_empty(), |this| {
        this.aria_description(description)
    })
    .disabled(disabled)
    .tab_index(0)
    .title_case(should_do_titlecase)
    .into_any_element()
}

fn model_selection_menu(
    default_label: &'static str,
    selected: Option<&settings::LanguageModelSelection>,
    selection: fn(
        &language_model::LanguageModel,
        Option<&settings::LanguageModelSelection>,
    ) -> settings::LanguageModelSelection,
    select: impl Fn(Option<settings::LanguageModelSelection>, &mut Window, &mut App) + Clone + 'static,
    window: &mut Window,
    cx: &mut App,
) -> Entity<ContextMenu> {
    ContextMenu::build(window, cx, |menu, _, cx| {
        let mut menu = menu.toggleable_entry(
            default_label,
            selected.is_none(),
            ui::IconPosition::End,
            None,
            {
                let select = select.clone();
                move |window, cx| select(None, window, cx)
            },
        );
        let mut last_provider = None;
        for model in language_model::LanguageModelRegistry::global(cx)
            .read(cx)
            .available_models(cx)
        {
            if last_provider.as_ref() != Some(&model.provider_id) {
                menu = menu.separator().header(model.provider_name.0.clone());
                last_provider = Some(model.provider_id.clone());
            }
            let active = selected.is_some_and(|choice| {
                choice.provider.0 == model.provider_id.0 && choice.model == model.id.0
            });
            let select = select.clone();
            let choice = selection(&model, selected);
            menu = menu.toggleable_entry_disabled_when(
                model.name.0,
                active,
                model.disabled_reason.is_some(),
                ui::IconPosition::End,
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
    })
}

fn render_enhancement_model(
    changes: &SettingsChanges,
    field: SettingField<settings::LanguageModelSelection>,
    file: SettingsUiFile,
    _metadata: Option<&SettingsFieldMetadata>,
    title: &'static str,
    description: &'static str,
    _window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let (_, selected) = changes.value(&file, field.pick, cx);
    let selected = selected.cloned();
    let default_label = ui::t("No dedicated model");
    let label = selected
        .as_ref()
        .map(|model| format!("{} / {}", model.provider.0, model.model))
        .unwrap_or_else(|| default_label.to_owned());
    let handle = ui::PopoverMenuHandle::default();
    let trigger = render_picker_trigger_button("enhancement-model".into(), label.into())
        .aria_label(title)
        .aria_description(description)
        .truncate(true);
    PopoverMenu::new("enhancement-model-menu")
        .trigger(wire_picker_trigger_a11y(trigger, handle.clone()))
        .with_handle(handle)
        .anchor(gpui::Anchor::TopRight)
        .menu(move |window, cx| {
            let file = file.clone();
            Some(model_selection_menu(
                default_label,
                selected.as_ref(),
                |model, _| settings::LanguageModelSelection {
                    provider: model.provider_id.0.to_string().into(),
                    model: model.id.0.to_string(),
                    enable_thinking: false,
                    effort: None,
                    speed: None,
                },
                move |value, window, cx| {
                    update_settings_file(
                        file.clone(),
                        field.json_path,
                        window,
                        cx,
                        move |settings, app| (field.write)(settings, value, app),
                    )
                    .log_err();
                },
                window,
                cx,
            ))
        })
        .into_any_element()
}

fn render_picker_trigger_button(id: SharedString, label: SharedString) -> Button {
    Button::new(id, label)
        .aria_role(Role::ComboBox)
        .tab_index(0_isize)
        .style(ButtonStyle::Outlined)
        .size(ButtonSize::Medium)
        .end_icon(
            Icon::new(IconName::ChevronUpDown)
                .size(IconSize::Small)
                .color(Color::Muted),
        )
}

/// Wires the Expand/Collapse accessibility actions on a picker trigger button to
/// the popover handle, so assistive technology can open and close the picker
/// (used by UIA on Windows and AX on macOS; Linux/AT-SPI uses the click action).
fn wire_picker_trigger_a11y<M: gpui::ManagedView>(
    button: Button,
    handle: ui::PopoverMenuHandle<M>,
) -> Button {
    let show_handle = handle.clone();
    let hide_handle = handle;
    button
        .on_a11y_action(gpui::accesskit::Action::Expand, move |_, window, cx| {
            show_handle.show(window, cx);
        })
        .on_a11y_action(gpui::accesskit::Action::Collapse, move |_, _window, cx| {
            hide_handle.hide(cx);
        })
}

fn render_font_picker(
    changes: &SettingsChanges,
    field: SettingField<settings::FontFamilyName>,
    file: SettingsUiFile,
    _metadata: Option<&SettingsFieldMetadata>,
    title: &'static str,
    description: &'static str,
    _window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let current_value = changes
        .value(&file, field.pick, cx)
        .1
        .cloned()
        .map(|value| value.into_gpui())
        .unwrap_or_else(|| match field.json_path {
            Some("agent_ui_font_family") => {
                ThemeSettings::get_global(cx).agent_ui_font_family().clone()
            }
            Some("agent_buffer_font_family") => {
                ThemeSettings::get_global(cx).agent_message_font().family
            }
            _ => SharedString::default(),
        });

    let handle = ui::PopoverMenuHandle::default();
    PopoverMenu::new("font-picker")
        .trigger(wire_picker_trigger_a11y(
            render_picker_trigger_button(
                "font_family_picker_trigger".into(),
                current_value.clone(),
            )
            .aria_label(title)
            .when(!description.is_empty(), |this| {
                this.aria_description(description)
            }),
            handle.clone(),
        ))
        .menu(move |window, cx| {
            let file = file.clone();
            let current_value = current_value.clone();

            Some(cx.new(move |cx| {
                font_picker(
                    current_value,
                    move |font_name, window, cx| {
                        update_settings_file(
                            file.clone(),
                            field.json_path,
                            window,
                            cx,
                            move |settings, app| {
                                (field.write)(settings, Some(font_name.to_string().into()), app);
                            },
                        )
                        .log_err();
                    },
                    window,
                    cx,
                )
            }))
        })
        .anchor(gpui::Anchor::TopLeft)
        .offset(gpui::Point {
            x: px(0.0),
            y: px(2.0),
        })
        .with_handle(handle)
        .into_any_element()
}

fn render_theme_picker(
    changes: &SettingsChanges,
    field: SettingField<settings::ThemeName>,
    file: SettingsUiFile,
    _metadata: Option<&SettingsFieldMetadata>,
    title: &'static str,
    description: &'static str,
    _window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let (_, value) = changes.value(&file, field.pick, cx);
    let current_value = value
        .cloned()
        .map(|theme_name| theme_name.0.into())
        .unwrap_or_else(|| cx.theme().name.clone());

    let handle = ui::PopoverMenuHandle::default();
    PopoverMenu::new("theme-picker")
        .trigger(wire_picker_trigger_a11y(
            render_picker_trigger_button("theme_picker_trigger".into(), current_value.clone())
                .aria_label(title)
                .when(!description.is_empty(), |this| {
                    this.aria_description(description)
                }),
            handle.clone(),
        ))
        .menu(move |window, cx| {
            Some(cx.new(|cx| {
                let file = file.clone();
                let current_value = current_value.clone();
                theme_picker(
                    current_value,
                    move |theme_name, window, cx| {
                        update_settings_file(
                            file.clone(),
                            field.json_path,
                            window,
                            cx,
                            move |settings, app| {
                                (field.write)(
                                    settings,
                                    Some(settings::ThemeName(theme_name.into())),
                                    app,
                                );
                            },
                        )
                        .log_err();
                    },
                    window,
                    cx,
                )
            }))
        })
        .anchor(gpui::Anchor::TopLeft)
        .offset(gpui::Point {
            x: px(0.0),
            y: px(2.0),
        })
        .with_handle(handle)
        .into_any_element()
}

fn render_icon_theme_picker(
    changes: &SettingsChanges,
    field: SettingField<settings::IconThemeName>,
    file: SettingsUiFile,
    _metadata: Option<&SettingsFieldMetadata>,
    title: &'static str,
    description: &'static str,
    _window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let (_, value) = changes.value(&file, field.pick, cx);
    let current_value = value
        .cloned()
        .map(|theme_name| theme_name.0.into())
        .unwrap_or_else(|| cx.theme().name.clone());

    let handle = ui::PopoverMenuHandle::default();
    PopoverMenu::new("icon-theme-picker")
        .trigger(wire_picker_trigger_a11y(
            render_picker_trigger_button("icon_theme_picker_trigger".into(), current_value.clone())
                .aria_label(title)
                .when(!description.is_empty(), |this| {
                    this.aria_description(description)
                }),
            handle.clone(),
        ))
        .menu(move |window, cx| {
            Some(cx.new(|cx| {
                let file = file.clone();
                let current_value = current_value.clone();
                icon_theme_picker(
                    current_value,
                    move |theme_name, window, cx| {
                        update_settings_file(
                            file.clone(),
                            field.json_path,
                            window,
                            cx,
                            move |settings, app| {
                                (field.write)(
                                    settings,
                                    Some(settings::IconThemeName(theme_name.into())),
                                    app,
                                );
                            },
                        )
                        .log_err();
                    },
                    window,
                    cx,
                )
            }))
        })
        .anchor(gpui::Anchor::TopLeft)
        .offset(gpui::Point {
            x: px(0.0),
            y: px(2.0),
        })
        .with_handle(handle)
        .into_any_element()
}

#[cfg(test)]
pub mod test {

    use super::*;
    use credentials_provider::test_support::FakeCredentialsProvider;
    use language_model::{ApiKeyState, EnvVar, LanguageModelProviderState, LanguageModelRegistry};
    use language_models::provider::open_ai_compatible::OpenAiCompatibleLanguageModelProvider;

    impl SettingsWindow {
        fn navbar_entry(&self) -> usize {
            self.navbar_entry
        }

        #[cfg(any(test, feature = "test-support"))]
        pub fn test(window: &mut Window, cx: &mut Context<Self>) -> Self {
            let search_bar = cx.new(|cx| Editor::single_line(window, cx));
            let dummy_page = SettingsPage {
                title: "Test",
                items: Box::new([]),
            };
            Self {
                title_bar: None,
                original_window: None,
                unavailable_action_page: None,
                worktree_root_dirs: HashMap::default(),
                files: Vec::default(),
                current_file: SettingsUiFile::User,
                changes: SettingsChanges::default(),
                maven: Default::default(),
                pages: vec![dummy_page],
                search_bar,
                navbar_entry: 0,
                navbar_entries: Vec::default(),
                navbar_scroll_handle: UniformListScrollHandle::default(),
                navbar_focus_subscriptions: Vec::default(),
                filter_table: Vec::default(),
                has_query: false,
                content_handles: Vec::default(),
                search_task: None,
                sub_page_stack: Vec::default(),
                opening_link: false,
                focus_handle: cx.focus_handle(),
                navbar_focus_handle: NonFocusableHandle::new(
                    NAVBAR_CONTAINER_TAB_INDEX,
                    false,
                    window,
                    cx,
                ),
                content_focus_handle: NonFocusableHandle::new(
                    CONTENT_CONTAINER_TAB_INDEX,
                    false,
                    window,
                    cx,
                ),
                files_focus_handle: cx.focus_handle(),
                search_index: None,
                list_state: ListState::new(0, gpui::ListAlignment::Top, px(0.0)),
                bottom_spacer_height: px(0.),
                shown_errors: HashSet::default(),
                hidden_deleted_skills: HashSet::default(),
                regex_validation_error: None,
                last_copied_link_path: None,
                provider_configuration_views: HashMap::default(),
                configuring_provider: None,
                last_copied_skill_directory_path: None,
                llm_provider_form: None,
                llm_provider_add_focus_handle: cx.focus_handle(),
                mcp_server_form: None,
                mcp_add_server_focus_handle: cx.focus_handle(),
                custom_agent_form: None,
                external_agent_add_focus_handle: cx.focus_handle(),
                skill_creator_page: None,
                git_prompt_pages: Default::default(),
            }
        }
    }

    impl PartialEq for NavBarEntry {
        fn eq(&self, other: &Self) -> bool {
            self.title == other.title
                && self.is_root == other.is_root
                && self.expanded == other.expanded
                && self.page_index == other.page_index
                && self.item_index == other.item_index
            // ignoring focus_handle
        }
    }

    #[test]
    fn markdown_image_location_presets_round_trip() {
        for choice in <ImageLocation as strum::VariantArray>::VARIANTS {
            if let Some(directory) = choice.directory() {
                assert!(ImageLocation::from_directory(directory) == *choice);
            }
        }
        assert!(ImageLocation::from_directory("images/{stem}") == ImageLocation::Custom);
        assert!(ImageLocation::from_directory("") == ImageLocation::Reference);
        assert!(ImageLocation::from_directory("assert") == ImageLocation::Assert);
    }

    #[gpui::test]
    fn built_in_settings_have_chinese_copy(cx: &mut gpui::TestAppContext) {
        fn check(text: &str) {
            assert!(
                text.is_empty() || ui::i18n::chinese_translation(text).is_some(),
                "Missing Chinese translation for {text:?}"
            );
        }

        fn check_field(item: &SettingItem) {
            check(item.title);
            check(item.description);
        }

        cx.update(|cx| {
            register_settings(cx);
            let app_state = AppState::test(cx);
            AppState::set_global(app_state, cx);
            for page in page_data::settings_data(cx) {
                check(page.title);
                for item in &page.items {
                    match item {
                        SettingsPageItem::SectionHeader(title) => check(title),
                        SettingsPageItem::ZedAccount => check("Zed Account"),
                        SettingsPageItem::SettingItem(field) => check_field(field),
                        SettingsPageItem::DynamicItem(item) => {
                            check_field(&item.discriminant);
                            for field in item.fields.iter().flatten() {
                                check_field(field);
                            }
                        }
                        SettingsPageItem::ActionLink(link) => {
                            check(&link.title);
                            check(&link.button_text);
                            if let Some(description) = &link.description {
                                check(description);
                            }
                        }
                        SettingsPageItem::SubPageLink(link) => {
                            if !matches!(link.r#type, SubPageType::Language) {
                                check(&link.title);
                            }
                            if let Some(description) = &link.description {
                                check(description);
                            }
                        }
                    }
                }
            }
        });
    }

    #[gpui::test]
    fn sign_in_opens_user_ai_settings_without_authenticating(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            register_settings(cx);
            release_channel::init("0.0.0".parse().expect("version"), cx);
            cx.set_global(zed_credentials_provider::ZedCredentialsProvider(Arc::new(
                FakeCredentialsProvider::default(),
            )));
            let app_state = AppState::test(cx);
            app_state.client.override_authenticate(|_| {
                panic!("opening account settings must not start browser sign-in")
            });
            AppState::set_global(app_state, cx);
            crate::init(cx);
        });
        let cx = cx.add_empty_window();
        cx.dispatch_action(client::SignIn);
        cx.run_until_parked();
        let settings = cx
            .windows()
            .into_iter()
            .find_map(|window| window.downcast::<SettingsWindow>())
            .expect("sign-in should open settings");
        settings
            .update(cx, |settings, window, cx| {
                assert!(
                    settings
                        .visible_page_items()
                        .any(|(_, item)| matches!(item, SettingsPageItem::ZedAccount))
                );
                settings.current_file = SettingsUiFile::Project((
                    WorktreeId::from_usize(1),
                    RelPath::empty().to_owned().into_arc(),
                ));
                settings.search_bar.update(cx, |editor, cx| {
                    editor.set_text("font", window, cx);
                });
                window.dispatch_action(Box::new(client::SignIn), cx);
            })
            .expect("dispatch from the settings window");
        cx.run_until_parked();
        settings
            .read_with(cx, |settings, cx| {
                assert_eq!(settings.current_file, SettingsUiFile::User);
                assert!(settings.search_bar.read(cx).is_empty(cx));
                assert!(settings.sub_page_stack.is_empty());
                assert!(
                    settings
                        .visible_page_items()
                        .any(|(_, item)| matches!(item, SettingsPageItem::ZedAccount))
                );
                assert_eq!(
                    settings.list_state.logical_scroll_top(),
                    gpui::ListOffset::default()
                );
                assert!(
                    AppState::global(cx)
                        .client
                        .status()
                        .borrow()
                        .is_signed_out()
                );
            })
            .expect("reuse the existing settings window");
    }

    #[gpui::test]
    fn zed_account_is_searchable_only_in_user_ai_settings(cx: &mut gpui::TestAppContext) {
        cx.add_window_view(|window, cx| {
            register_settings(cx);
            let app_state = AppState::test(cx);
            AppState::set_global(app_state, cx);
            let page = page_data::settings_data(cx)
                .into_iter()
                .find(|page| page.title == "AI")
                .expect("AI page");
            let mut settings = settings_window_with_items(Vec::from(page.items), window, cx);
            settings.build_search_index();
            let index = settings.search_index.as_ref().expect("index built");
            let account = settings
                .visible_page_items()
                .find_map(|(index, item)| {
                    matches!(item, SettingsPageItem::ZedAccount).then_some(index)
                })
                .expect("Zed account row");
            let document = index.documents.get(account).expect("account search terms");
            for query in ["zed", "subscription", "登录", "组织", "订阅"] {
                assert!(
                    document
                        .words
                        .iter()
                        .any(|word| matches_setting_word(word, query))
                );
            }
            for file in [
                SettingsUiFile::Project((
                    WorktreeId::from_usize(1),
                    RelPath::empty().to_owned().into_arc(),
                )),
                SettingsUiFile::Server("test"),
                SettingsUiFile::User,
            ] {
                settings.current_file = file;
                settings.build_filter_table();
                settings.filter_matches_to_file();
                assert_eq!(
                    settings
                        .visible_page_items()
                        .any(|(index, _)| index == account),
                    matches!(settings.current_file, SettingsUiFile::User),
                );
            }
            settings
        });
    }

    #[gpui::test]
    fn git_ai_prompts_are_searchable_only_in_user_settings(cx: &mut gpui::TestAppContext) {
        cx.add_window_view(|window, cx| {
            register_settings(cx);
            let app_state = AppState::test(cx);
            AppState::set_global(app_state, cx);
            let page = page_data::settings_data(cx)
                .into_iter()
                .find(|page| page.title == "Version Control")
                .expect("version control page");
            let mut settings = settings_window_with_items(Vec::from(page.items), window, cx);
            settings.build_search_index();
            let index = settings.search_index.as_ref().expect("index built");
            for (path, terms) in [
                ("agent.commit_message_prompt", ["commit", "提交", "提示词"]),
                ("agent.pull_request_prompt", ["pr", "拉取请求", "模板"]),
            ] {
                let document = index.documents.iter().find(|document| {
                    index.key_lut.get(document.id).is_some_and(|key| key.json_path.as_deref() == Some(path))
                }).expect("Git prompt settings");
                for term in terms {
                    assert!(document.words.iter().any(|word| matches_setting_word(word, term)));
                }
            }
            for file in [
                SettingsUiFile::Project((
                    WorktreeId::from_usize(1),
                    RelPath::empty().to_owned().into_arc(),
                )),
                SettingsUiFile::Server("test"),
                SettingsUiFile::User,
            ] {
                settings.current_file = file;
                settings.build_filter_table();
                settings.filter_matches_to_file();
                assert_eq!(
                    settings.visible_page_items().filter(|(_, item)| matches!(
                        item, SettingsPageItem::SubPageLink(link) if matches!(link.json_path, Some("agent.commit_message_prompt" | "agent.pull_request_prompt"))
                    )).count(),
                    if matches!(settings.current_file, SettingsUiFile::User) { 2 } else { 0 },
                );
            }
            settings
        });
    }

    #[gpui::test]
    fn language_search_preserves_the_settings_path(cx: &mut gpui::TestAppContext) {
        cx.add_window_view(|window, cx| {
            register_settings(cx);
            let app_state = AppState::test(cx);
            AppState::set_global(app_state, cx);
            let general = page_data::settings_data(cx)
                .into_iter()
                .find(|page| page.title == "General")
                .expect("general page");
            let mut settings = settings_window_with_items(Vec::from(general.items), window, cx);
            settings.build_search_index();
            let index = settings.search_index.as_ref().expect("index built");
            let document = index
                .documents
                .iter()
                .find(|doc| {
                    index
                        .key_lut
                        .get(doc.id)
                        .is_some_and(|key| key.json_path.as_deref() == Some("ui_language"))
                })
                .expect("language setting");
            for query in ["display", "language", "界面语言", "语言", "中文", "english"] {
                assert!(
                    document
                        .words
                        .iter()
                        .any(|word| matches_setting_word(word, query))
                );
            }
            settings
        });
    }

    pub fn register_settings(cx: &mut App) {
        settings::init(cx);
        theme_settings::init(theme::LoadThemes::JustBase, cx);
        editor::init(cx);
        menu::init();
        language_model::init(cx);
    }

    fn parse(input: &'static str, window: &mut Window, cx: &mut App) -> SettingsWindow {
        struct PageBuilder {
            title: &'static str,
            items: Vec<SettingsPageItem>,
        }
        let mut page_builders: Vec<PageBuilder> = Vec::new();
        let mut expanded_pages = Vec::new();
        let mut selected_idx = None;
        let mut index = 0;
        let mut in_expanded_section = false;

        for mut line in input
            .lines()
            .map(|line| line.trim())
            .filter(|line| !line.is_empty())
        {
            if let Some(pre) = line.strip_suffix('*') {
                assert!(selected_idx.is_none(), "Only one selected entry allowed");
                selected_idx = Some(index);
                line = pre;
            }
            let (kind, title) = line.split_once(" ").unwrap();
            assert_eq!(kind.len(), 1);
            let kind = kind.chars().next().unwrap();
            if kind == 'v' {
                let page_idx = page_builders.len();
                expanded_pages.push(page_idx);
                page_builders.push(PageBuilder {
                    title,
                    items: vec![],
                });
                index += 1;
                in_expanded_section = true;
            } else if kind == '>' {
                page_builders.push(PageBuilder {
                    title,
                    items: vec![],
                });
                index += 1;
                in_expanded_section = false;
            } else if kind == '-' {
                page_builders
                    .last_mut()
                    .unwrap()
                    .items
                    .push(SettingsPageItem::SectionHeader(title));
                if selected_idx == Some(index) && !in_expanded_section {
                    panic!("Items in unexpanded sections cannot be selected");
                }
                index += 1;
            } else {
                panic!(
                    "Entries must start with one of 'v', '>', or '-'\n line: {}",
                    line
                );
            }
        }

        let pages: Vec<SettingsPage> = page_builders
            .into_iter()
            .map(|builder| SettingsPage {
                title: builder.title,
                items: builder.items.into_boxed_slice(),
            })
            .collect();

        let mut settings_window = SettingsWindow {
            title_bar: None,
            original_window: None,
            unavailable_action_page: None,
            worktree_root_dirs: HashMap::default(),
            files: Vec::default(),
            current_file: crate::SettingsUiFile::User,
            changes: SettingsChanges::default(),
            maven: Default::default(),
            pages,
            search_bar: cx.new(|cx| Editor::single_line(window, cx)),
            navbar_entry: selected_idx.expect("Must have a selected navbar entry"),
            navbar_entries: Vec::default(),
            navbar_scroll_handle: UniformListScrollHandle::default(),
            navbar_focus_subscriptions: vec![],
            filter_table: vec![],
            sub_page_stack: vec![],
            opening_link: false,
            has_query: false,
            content_handles: vec![],
            search_task: None,
            focus_handle: cx.focus_handle(),
            navbar_focus_handle: NonFocusableHandle::new(
                NAVBAR_CONTAINER_TAB_INDEX,
                false,
                window,
                cx,
            ),
            content_focus_handle: NonFocusableHandle::new(
                CONTENT_CONTAINER_TAB_INDEX,
                false,
                window,
                cx,
            ),
            files_focus_handle: cx.focus_handle(),
            search_index: None,
            list_state: ListState::new(0, gpui::ListAlignment::Top, px(0.0)),
            bottom_spacer_height: px(0.),
            shown_errors: HashSet::default(),
            hidden_deleted_skills: HashSet::default(),
            regex_validation_error: None,
            last_copied_link_path: None,
            provider_configuration_views: HashMap::default(),
            configuring_provider: None,
            last_copied_skill_directory_path: None,
            llm_provider_form: None,
            llm_provider_add_focus_handle: cx.focus_handle(),
            mcp_server_form: None,
            mcp_add_server_focus_handle: cx.focus_handle(),
            custom_agent_form: None,
            external_agent_add_focus_handle: cx.focus_handle(),
            skill_creator_page: None,
            git_prompt_pages: Default::default(),
        };

        settings_window.build_filter_table();
        settings_window.build_navbar(cx);
        for expanded_page_index in expanded_pages {
            for entry in &mut settings_window.navbar_entries {
                if entry.page_index == expanded_page_index && entry.is_root {
                    entry.expanded = true;
                }
            }
        }
        settings_window
    }

    #[track_caller]
    fn check_navbar_toggle(
        before: &'static str,
        toggle_page: &'static str,
        after: &'static str,
        window: &mut Window,
        cx: &mut App,
    ) {
        let mut settings_window = parse(before, window, cx);
        let toggle_page_idx = settings_window
            .pages
            .iter()
            .position(|page| page.title == toggle_page)
            .expect("page not found");
        let toggle_idx = settings_window
            .navbar_entries
            .iter()
            .position(|entry| entry.page_index == toggle_page_idx)
            .expect("page not found");
        settings_window.toggle_navbar_entry(toggle_idx);

        let expected_settings_window = parse(after, window, cx);

        pretty_assertions::assert_eq!(
            settings_window
                .visible_navbar_entries()
                .map(|(_, entry)| entry)
                .collect::<Vec<_>>(),
            expected_settings_window
                .visible_navbar_entries()
                .map(|(_, entry)| entry)
                .collect::<Vec<_>>(),
        );
        pretty_assertions::assert_eq!(
            settings_window.navbar_entries[settings_window.navbar_entry()],
            expected_settings_window.navbar_entries[expected_settings_window.navbar_entry()],
        );
    }

    macro_rules! check_navbar_toggle {
        ($name:ident, before: $before:expr, toggle_page: $toggle_page:expr, after: $after:expr) => {
            #[gpui::test]
            fn $name(cx: &mut gpui::TestAppContext) {
                let window = cx.add_empty_window();
                window.update(|window, cx| {
                    register_settings(cx);
                    check_navbar_toggle($before, $toggle_page, $after, window, cx);
                });
            }
        };
    }

    #[gpui::test]
    fn scroll_selection_requires_a_visible_header(cx: &mut gpui::TestAppContext) {
        let cx = cx.add_empty_window();
        let settings_window = cx.update(|window, cx| {
            register_settings(cx);
            cx.new(|cx| {
                let mut settings_window = parse("v Test\n- First*\n- Last", window, cx);
                settings_window.build_content_handles(window, cx);
                settings_window.list_state =
                    ListState::new(0, gpui::ListAlignment::Top, px(0.)).measure_all();
                settings_window.reset_list_state();
                settings_window
            })
        });
        let list_state =
            settings_window.read_with(cx, |settings_window, _| settings_window.list_state.clone());
        let view = cx.update(|_, cx| cx.new(|_| TestSettingsPage(settings_window.clone())));
        draw_settings_page(&view, px(400.), px(400.), cx);
        let first_header_height = list_state.bounds_for_item(1).unwrap().size.height;
        for (height, header_top, expected_entry) in [
            (px(0.), px(22.), 1),
            (px(20.), px(22.), 1),
            (px(22.), px(22.), 1),
            (px(23.), px(22.), 2),
            (px(40.), px(24.), 2),
            (px(40.), px(25.), 1),
        ] {
            list_state.scroll_to(gpui::ListOffset {
                item_ix: 1,
                offset_in_item: first_header_height - header_top,
            });
            draw_settings_page(&view, px(400.), height, cx);
            let viewport = list_state.viewport_bounds();
            let last_header = list_state.bounds_for_item(2).unwrap();
            assert_eq!(viewport.size.height, height);
            assert_eq!(last_header.top() - viewport.top(), header_top);
            settings_window.read_with(cx, |settings_window, _| {
                assert_eq!(settings_window.navbar_entry, expected_entry);
            });
        }
    }

    #[gpui::test]
    fn scroll_selection_tracks_reflow_without_spacer_changes(cx: &mut gpui::TestAppContext) {
        let (settings_window, cx) = cx.add_window_view(|window, cx| {
            register_settings(cx);
            let setting = || {
                test_action_link(
                    "Setting",
                    Some("A setting with a long description. ".repeat(100)),
                )
            };
            settings_window_with_items(
                vec![
                    SettingsPageItem::SectionHeader("First"),
                    setting(),
                    SettingsPageItem::SectionHeader("Last"),
                    setting(),
                ],
                window,
                cx,
            )
        });
        cx.simulate_resize(gpui::size(px(900.), px(500.)));
        cx.run_until_parked();
        let list_state =
            settings_window.read_with(cx, |settings_window, _| settings_window.list_state.clone());
        let first_setting_height = list_state.bounds_for_item(2).unwrap().size.height;
        assert!(first_setting_height > list_state.viewport_bounds().size.height);
        settings_window.update(cx, |settings_window, cx| {
            assert_eq!(settings_window.bottom_spacer_height, px(0.));
            list_state.scroll_to(gpui::ListOffset {
                item_ix: 2,
                offset_in_item: first_setting_height - px(22.),
            });
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(
            list_state.bounds_for_item(3).unwrap().top() - list_state.viewport_bounds().top(),
            px(22.)
        );
        settings_window.read_with(cx, |settings_window, _| {
            assert_eq!(settings_window.navbar_entry, 2);
        });

        for (width, expected_entry) in [(px(600.), 1), (px(900.), 2)] {
            cx.simulate_resize(gpui::size(width, px(500.)));
            cx.run_until_parked();
            let header_bounds = list_state.bounds_for_item(3).unwrap();
            let viewport = list_state.viewport_bounds();
            if width == px(600.) {
                assert!(header_bounds.top() > viewport.bottom());
            } else {
                assert_eq!(header_bounds.top() - viewport.top(), px(22.));
            }
            settings_window.read_with(cx, |settings_window, _| {
                assert_eq!(settings_window.bottom_spacer_height, px(0.));
                assert_eq!(settings_window.navbar_entry, expected_entry);
            });
        }

        let last_height = list_state.bounds_for_item(4).unwrap().size.height;
        settings_window.update(cx, |_, cx| {
            list_state.scroll_to(gpui::ListOffset {
                item_ix: 4,
                offset_in_item: last_height / 4.,
            });
            cx.notify();
        });
        assert_eq!(
            list_state.logical_scroll_top().offset_in_item,
            last_height / 4.
        );
        settings_window.update(cx, |settings_window, cx| {
            settings_window.pages[0].items[3] = test_action_link(
                "Setting",
                Some("A setting with a long description. ".repeat(200)),
            );
            list_state.remeasure();
            cx.notify();
        });
        let resized_height = list_state.bounds_for_item(4).unwrap().size.height;
        assert!(resized_height > last_height);
        assert_eq!(list_state.logical_scroll_top().item_ix, 4);
        assert_eq!(
            list_state.logical_scroll_top().offset_in_item,
            resized_height / 4.
        );
    }

    #[gpui::test]
    fn tab_in_last_setting_keeps_focused_control_visible(cx: &mut gpui::TestAppContext) {
        let control_handles = Rc::new(RefCell::new(HashMap::<&'static str, FocusHandle>::new()));
        let (settings_window, cx) = cx.add_window_view(|window, cx| {
            register_settings(cx);
            let app_state = AppState::test(cx);
            AppState::set_global(app_state, cx);
            cx.default_global::<SettingFieldRenderer>()
                .add_basic_renderer::<bool>({
                    let control_handles = control_handles.clone();
                    move |changes, field, file, metadata, title, description, window, cx| {
                        let focus_handle = control_handles
                            .borrow_mut()
                            .entry(title)
                            .or_insert_with(|| cx.focus_handle())
                            .clone();
                        div()
                            .id("test-switch-bounds")
                            .track_focus(&focus_handle)
                            .debug_selector(move || title.to_string())
                            .child(render_toggle_button(
                                changes,
                                field,
                                file,
                                metadata,
                                title,
                                description,
                                window,
                                cx,
                            ))
                            .into_any_element()
                    }
                });
            let git_integration = page_data::settings_data(cx)
                .into_iter()
                .flat_map(|page| Vec::from(page.items))
                .find(|item| match item {
                    SettingsPageItem::DynamicItem(item) => {
                        item.discriminant.title == "Disable Git Integration"
                    }
                    _ => false,
                })
                .unwrap();
            let mut settings_window = settings_window_with_items(
                vec![
                    SettingsPageItem::SectionHeader("First"),
                    test_action_link(
                        "Preceding setting",
                        Some("A setting with a long description. ".repeat(100)),
                    ),
                    SettingsPageItem::SectionHeader("Last"),
                    git_integration,
                    SettingsPageItem::SectionHeader("Hidden"),
                ],
                window,
                cx,
            );
            settings_window.filter_table[0][4] = false;
            settings_window.reset_list_state();
            settings_window.setup_navbar_focus_subscriptions(window, cx);
            window.activate_window();
            settings_window
        });
        let list_state = settings_window.read_with(cx, |settings_window, _| {
            assert_eq!(settings_window.visible_page_items().count(), 4);
            assert_eq!(settings_window.list_state.item_count(), 6);
            settings_window.list_state.clone()
        });
        for (height, clipped) in [(500., false), (500., true), (260., true)] {
            cx.simulate_resize(gpui::size(px(900.), px(height)));
            cx.run_until_parked();
            settings_window.update(cx, |_, cx| {
                list_state.scroll_to_reveal_item(4);
                cx.notify();
            });
            cx.run_until_parked();
            let viewport = list_state.viewport_bounds();
            if clipped {
                let status_bounds = cx.debug_bounds("Enable Git Status").unwrap();
                settings_window.update(cx, |_, cx| {
                    list_state.scroll_by(status_bounds.bottom() - viewport.bottom() + px(1.));
                    cx.notify();
                });
                cx.run_until_parked();
            }
            let status_handle = control_handles.borrow()["Enable Git Status"].clone();
            let diff_handle = control_handles.borrow()["Enable Git Diff"].clone();
            cx.update(|window, cx| {
                status_handle.focus(window, cx);
                window.focus_next(cx);
            });
            cx.run_until_parked();
            cx.update(|window, cx| assert!(status_handle.contains_focused(window, cx)));
            let status_bounds = cx.debug_bounds("Enable Git Status").unwrap();
            let initial_row_bounds = list_state.bounds_for_item(4).unwrap();
            let initial_offset = list_state.scroll_px_offset_for_scrollbar();
            assert!(status_bounds.top() >= viewport.top());
            assert!(status_bounds.bottom() <= viewport.bottom());
            if clipped {
                assert_eq!(status_bounds.bottom(), viewport.bottom() - px(1.));
                assert!(cx.debug_bounds("Enable Git Diff").unwrap().top() > viewport.bottom());
            } else {
                assert!(initial_row_bounds.top() >= viewport.top());
                assert_eq!(initial_row_bounds.bottom(), viewport.bottom());
            }
            if height == 260. {
                assert!(initial_row_bounds.size.height > viewport.size.height);
            }

            cx.dispatch_action(menu::SelectNext);
            if !clipped {
                assert_eq!(list_state.scroll_px_offset_for_scrollbar(), initial_offset);
            }
            for _ in 0..2 {
                cx.update(|window, cx| {
                    window.simulate_next_frame(cx);
                });
                cx.run_until_parked();
            }
            cx.update(|window, cx| assert!(diff_handle.contains_focused(window, cx)));
            let diff_bounds = cx.debug_bounds("Enable Git Diff").unwrap();
            assert_eq!(
                list_state.bounds_for_item(4).unwrap().bottom(),
                viewport.bottom()
            );
            assert!(diff_bounds.top() >= viewport.top());
            assert!(diff_bounds.bottom() <= viewport.bottom());
            if !clipped {
                assert_eq!(list_state.scroll_px_offset_for_scrollbar(), initial_offset);
            }
        }
    }

    #[gpui::test]
    fn last_setting_preserves_focused_input_across_reflow(cx: &mut gpui::TestAppContext) {
        let editors = Rc::new(RefCell::new(Vec::new()));
        let _subscription = cx.update(|cx| {
            cx.observe_new({
                let editors = editors.clone();
                move |_: &mut Editor, _, cx| editors.borrow_mut().push(cx.weak_entity())
            })
        });
        let (settings_window, cx) = cx.add_window_view(|window, cx| {
            register_settings(cx);
            let app_state = AppState::test(cx);
            AppState::set_global(app_state, cx);
            cx.default_global::<SettingFieldRenderer>()
                .add_basic_renderer::<String>(render_text_field);
            let setting = page_data::settings_data(cx)
                .into_iter()
                .flat_map(|page| Vec::from(page.items))
                .find(|item| match item {
                    SettingsPageItem::SettingItem(item) => item.title == "Fallback Branch Name",
                    _ => false,
                })
                .unwrap();
            window.activate_window();
            settings_window_with_items(
                vec![SettingsPageItem::SectionHeader("Last"), setting],
                window,
                cx,
            )
        });
        cx.simulate_resize(gpui::size(px(900.), px(500.)));
        let search_bar =
            settings_window.read_with(cx, |settings_window, _| settings_window.search_bar.clone());
        let editor = editors
            .borrow()
            .iter()
            .filter_map(WeakEntity::upgrade)
            .find(|editor| editor != &search_bar)
            .unwrap();

        editor.update_in(cx, |editor, window, cx| {
            editor.focus_handle(cx).focus(window, cx)
        });
        cx.run_until_parked();
        search_bar.update_in(cx, |search, window, cx| {
            search.focus_handle(cx).focus(window, cx)
        });
        cx.run_until_parked();
        assert!(
            !settings_window.read_with(cx, |settings, _| settings.changes.dirty()),
            "focus traversal must not convert an inherited value into an override"
        );
        editor.update_in(cx, |editor, window, cx| {
            editor.focus_handle(cx).focus(window, cx);
            editor.set_text("unsaved-branch-name", window, cx);
        });
        for (width, height) in [(600., 300.), (900., 600.), (600., 500.)] {
            cx.simulate_resize(gpui::size(px(width), px(height)));
            settings_window.update(cx, |settings_window, cx| {
                settings_window.list_state.remeasure();
                cx.notify();
            });
            cx.run_until_parked();
            assert_eq!(editors.borrow().len(), 2);
            editor.update_in(cx, |editor, window, cx| {
                assert!(editor.is_focused(window));
                assert_eq!(editor.text(cx), "unsaved-branch-name");
            });
        }
        assert!(
            settings_window.read_with(cx, |settings, _| settings.changes.dirty()),
            "Apply must become available while the edited text still has focus"
        );
    }

    #[gpui::test]
    fn search_navigation_reaches_last_section(cx: &mut gpui::TestAppContext) {
        let (settings_window, cx) = cx.add_window_view(|window, cx| {
            register_settings(cx);
            let mut settings_window =
                parse("v First*\n- One\nv Second\n- First\n- Last", window, cx);
            let setting = |title, repetitions| {
                test_action_link(
                    title,
                    Some("Tall content for the preceding section. ".repeat(repetitions)),
                )
            };
            settings_window.pages[0].items = vec![
                SettingsPageItem::SectionHeader("One"),
                setting("Initial setting", 100),
            ]
            .into_boxed_slice();
            settings_window.pages[1].items = vec![
                SettingsPageItem::SectionHeader("First"),
                setting("Last setting", 30),
                SettingsPageItem::SectionHeader("Last"),
                setting("Last setting", 0),
            ]
            .into_boxed_slice();
            settings_window.build_filter_table();
            settings_window.build_navbar(cx);
            settings_window.navbar_entries[2].expanded = true;
            settings_window.build_content_handles(window, cx);
            settings_window.build_search_index();
            settings_window.list_state =
                ListState::new(0, gpui::ListAlignment::Top, px(0.)).measure_all();
            settings_window.reset_list_state();
            settings_window
        });
        cx.simulate_resize(gpui::size(px(900.), px(500.)));
        cx.run_until_parked();
        settings_window.update_in(cx, |settings_window, window, cx| {
            settings_window
                .search_bar
                .update(cx, |editor, cx| editor.set_text("last", window, cx));
            settings_window.update_matches(cx);
        });
        cx.run_until_parked();
        settings_window.read_with(cx, |settings_window, _| {
            assert_eq!(settings_window.navbar_entry, 4);
            let header = settings_window.list_state.bounds_for_item(3).unwrap();
            assert_eq!(
                header.top(),
                settings_window.list_state.viewport_bounds().top()
            );
        });
    }

    #[gpui::test]
    fn navbar_selection_follows_content_scroll(cx: &mut gpui::TestAppContext) {
        let window = cx.add_empty_window();
        window.update(|window, cx| {
            register_settings(cx);
            let mut settings_window = parse(
                r"
                > General
                - General
                v Window & Layout*
                - Status Bar
                - Title Bar
                - Tab Bar
                ",
                window,
                cx,
            );
            let setting = || test_action_link("Setting", None);
            settings_window.pages[1].items = vec![
                SettingsPageItem::SectionHeader("Status Bar"),
                setting(),
                SettingsPageItem::SectionHeader("Title Bar"),
                setting(),
                SettingsPageItem::SectionHeader("Tab Bar"),
                setting(),
            ]
            .into_boxed_slice();
            settings_window.build_filter_table();
            settings_window.build_navbar(cx);
            settings_window.navbar_entries[2].expanded = true;
            settings_window.reset_list_state();

            for (list_index, expected_entry) in [(0, 3), (2, 3), (3, 4), (4, 4), (6, 5), (1, 3)] {
                settings_window.list_state.scroll_to(gpui::ListOffset {
                    item_ix: list_index,
                    offset_in_item: px(0.),
                });
                settings_window.update_navbar_entry_from_scroll_position(window);
                assert_eq!(settings_window.navbar_entry, expected_entry);
            }

            settings_window.filter_table[1][..2].fill(false);
            settings_window.reset_list_state();
            settings_window.update_navbar_entry_from_scroll_position(window);
            assert_eq!(settings_window.navbar_entry, 4);

            settings_window.navbar_entries[2].expanded = false;
            settings_window.update_navbar_entry_from_scroll_position(window);
            assert_eq!(settings_window.navbar_entry, 2);

            settings_window.has_query = true;
            settings_window.update_navbar_entry_from_scroll_position(window);
            assert_eq!(settings_window.navbar_entry, 4);

            settings_window.sub_page_stack.push(SubPage::new(
                SubPageLink {
                    title: "Details".into(),
                    r#type: SubPageType::Other,
                    description: None,
                    search_aliases: &[],
                    json_path: None,
                    in_json: false,
                    files: USER,
                    render: |_, _, _, _| gpui::Empty.into_any_element(),
                },
                "Title Bar".into(),
            ));
            settings_window.list_state.scroll_to(gpui::ListOffset {
                item_ix: 3,
                offset_in_item: px(0.),
            });
            settings_window.update_navbar_entry_from_scroll_position(window);
            assert_eq!(settings_window.navbar_entry, 4);
            settings_window.sub_page_stack.clear();

            settings_window.filter_table[1].fill(false);
            settings_window.reset_list_state();
            settings_window.update_navbar_entry_from_scroll_position(window);
            assert_eq!(settings_window.navbar_entry, 2);
        });
    }

    #[gpui::test]
    fn settings_content_keeps_a_visible_viewport(cx: &mut gpui::TestAppContext) {
        let cx = cx.add_empty_window();
        let settings_window = cx.update(|window, cx| {
            register_settings(cx);
            cx.new(|cx| {
                settings_window_with_items(
                    vec![
                        SettingsPageItem::SectionHeader("First"),
                        SettingsPageItem::SectionHeader("Last"),
                        test_action_link(
                            "Last setting",
                            Some(
                                "A long setting description that wraps as the window narrows. "
                                    .repeat(8),
                            ),
                        ),
                    ],
                    window,
                    cx,
                )
            })
        });
        let list_state =
            settings_window.read_with(cx, |settings_window, _| settings_window.list_state.clone());
        let view = cx.update(|_, cx| cx.new(|_| TestSettingsPage(settings_window.clone())));
        draw_settings_page(&view, px(400.), px(700.), cx);
        let last_height = list_state.bounds_for_item(3).unwrap().size.height;
        draw_settings_page(&view, px(400.), px(600.) + last_height * 2., cx);
        list_state.scroll_to(gpui::ListOffset {
            item_ix: 3,
            offset_in_item: px(0.),
        });
        draw_settings_page(&view, px(400.), px(600.) + last_height * 2., cx);
        draw_settings_page(&view, px(400.), px(600.) + last_height, cx);
        cx.simulate_event(gpui::ScrollEvent {
            position: point(px(200.), px(100.)),
            delta: gpui::ScrollDelta::Pixels(point(px(0.), -last_height)),
            ..gpui::ScrollEvent::default()
        });
        draw_settings_page(&view, px(400.), px(600.), cx);
        let viewport = list_state.viewport_bounds();
        let last_item = list_state.bounds_for_item(3).unwrap();
        assert_eq!(last_item.top(), viewport.top());
        assert_eq!(last_item.size.height, last_height);
        assert_eq!(
            list_state.bounds_for_item(4).unwrap().bottom(),
            viewport.bottom()
        );
        list_state.scroll_to(gpui::ListOffset::default());

        for (width, height) in [
            (px(400.), px(400.)),
            (px(400.), px(250.)),
            (px(400.), px(600.)),
            (px(200.), px(250.)),
            (px(900.), px(600.)),
        ] {
            draw_settings_page(&view, width, height, cx);
            let viewport = list_state.viewport_bounds();
            assert_eq!(viewport.top(), px(40.));
            assert_eq!(viewport.size.height, height);
            let count = list_state.item_count();
            let last_item = list_state.bounds_for_item(count - 2).unwrap();
            let spacer = list_state.bounds_for_item(count - 1).unwrap();
            assert_eq!(
                spacer.size.height,
                (viewport.size.height - last_item.size.height).max(px(0.))
            );
            if width == px(200.) {
                assert_eq!(spacer.size.height, px(0.));
            } else if width == px(900.) {
                assert!(spacer.size.height > px(0.));
            }
            list_state.scroll_to(gpui::ListOffset {
                item_ix: count - 1,
                offset_in_item: px(0.),
            });
            draw_settings_page(&view, width, height, cx);
            assert_eq!(
                list_state.bounds_for_item(count - 2).unwrap().bottom() + spacer.size.height,
                viewport.bottom(),
            );
            list_state.scroll_to(gpui::ListOffset::default());
        }

        draw_settings_page(&view, px(400.), px(1.), cx);
        let last_item = list_state.bounds_for_item(3).unwrap();
        assert!(last_item.top() > list_state.viewport_bounds().bottom());
        settings_window.update(cx, |settings_window, _| {
            settings_window.pages[0].items[2] = test_action_link(
                "Last setting",
                Some("A long setting description that wraps as the window narrows. ".repeat(16)),
            );
        });
        draw_settings_page(&view, px(400.), px(1.), cx);
        assert!(list_state.bounds_for_item(3).unwrap().size.height > last_item.size.height);
    }

    #[gpui::test]
    fn navbar_navigation_reaches_last_section(cx: &mut gpui::TestAppContext) {
        enum ScrollInput {
            Wheel,
            Scrollbar,
            Keyboard,
        }

        let cx = cx.add_empty_window();
        let settings_window = cx.update(|window, cx| {
            register_settings(cx);
            cx.new(|cx| {
                let mut settings_window =
                    parse("v First*\n- One\nv Second\n- First\n- Last", window, cx);
                settings_window.build_content_handles(window, cx);
                settings_window.list_state =
                    ListState::new(0, gpui::ListAlignment::Top, px(0.)).measure_all();
                settings_window.reset_list_state();
                settings_window
            })
        });
        let list_state =
            settings_window.read_with(cx, |settings_window, _| settings_window.list_state.clone());
        let view = cx.update(|_, cx| cx.new(|_| TestSettingsPage(settings_window.clone())));
        for target in [4, 1, 4] {
            settings_window.update_in(cx, |settings_window, window, cx| {
                settings_window.open_and_scroll_to_navbar_entry(target, None, false, window, cx);
            });
            draw_settings_page(&view, px(400.), px(400.), cx);
            settings_window.read_with(cx, |settings_window, _| {
                assert_eq!(settings_window.navbar_entry, target);
                if target == 4 {
                    let header = list_state.bounds_for_item(2).unwrap();
                    assert_eq!(header.top(), list_state.viewport_bounds().top());
                }
            });
        }
        for input in [
            ScrollInput::Wheel,
            ScrollInput::Scrollbar,
            ScrollInput::Keyboard,
        ] {
            list_state.scroll_to(gpui::ListOffset::default());
            draw_settings_page(&view, px(400.), px(400.), cx);
            settings_window.update_in(cx, |settings_window, window, cx| {
                settings_window.scroll_to_content_item(1, window, cx);
            });
            let expected_offset = match input {
                ScrollInput::Wheel => {
                    cx.simulate_event(gpui::ScrollEvent {
                        position: point(px(200.), px(100.)),
                        delta: gpui::ScrollDelta::Pixels(point(px(0.), px(-32.))),
                        ..gpui::ScrollEvent::default()
                    });
                    px(-32.)
                }
                ScrollInput::Scrollbar => {
                    list_state.set_offset_from_scrollbar(point(px(0.), px(-32.)));
                    px(-32.)
                }
                ScrollInput::Keyboard => {
                    list_state.scroll_to_reveal_item(0);
                    px(0.)
                }
            };
            assert_eq!(
                list_state.scroll_px_offset_for_scrollbar().y,
                expected_offset
            );
            draw_settings_page(&view, px(400.), px(500.), cx);
            assert_eq!(
                list_state.scroll_px_offset_for_scrollbar().y,
                expected_offset
            );
        }
        settings_window.read_with(cx, |settings_window, _| {
            assert_eq!(settings_window.navbar_entry, 3)
        });
    }
    #[gpui::test]
    fn navbar_focus_navigation_reaches_last_section(cx: &mut gpui::TestAppContext) {
        let (settings_window, cx) = cx.add_window_view(|window, cx| {
            register_settings(cx);
            let mut this = parse("v First*\n- One\nv Second\n- First\n- Last", window, cx);
            this.pages[0].items = vec![
                SettingsPageItem::SectionHeader("One"),
                test_action_link(
                    "Tall final row",
                    Some("A setting with a long description. ".repeat(8)),
                ),
            ]
            .into_boxed_slice();
            this.build_filter_table();
            this.build_content_handles(window, cx);
            this.list_state = ListState::new(0, gpui::ListAlignment::Top, px(0.)).measure_all();
            this.reset_list_state();
            this.setup_navbar_focus_subscriptions(window, cx);
            window.activate_window();
            this
        });
        cx.simulate_resize(gpui::size(px(900.), px(500.)));
        cx.run_until_parked();
        for target in [4, 1, 4] {
            settings_window.update_in(cx, |settings_window, window, cx| {
                settings_window.navbar_entries[target]
                    .focus_handle
                    .focus(window, cx);
            });
            for _ in 0..2 {
                cx.update(|window, cx| {
                    window.simulate_next_frame(cx);
                });
                cx.run_until_parked();
            }
            settings_window.read_with(cx, |settings_window, _| {
                assert_eq!(settings_window.navbar_entry, target);
                if target == 4 {
                    let header = settings_window.list_state.bounds_for_item(2).unwrap();
                    assert_eq!(
                        header.top(),
                        settings_window.list_state.viewport_bounds().top()
                    );
                }
            });
        }
    }

    check_navbar_toggle!(
        navbar_basic_open,
        before: r"
        v General
        - General
        - Privacy*
        v Project
        - Project Settings
        ",
        toggle_page: "General",
        after: r"
        > General*
        v Project
        - Project Settings
        "
    );

    check_navbar_toggle!(
        navbar_basic_close,
        before: r"
        > General*
        - General
        - Privacy
        v Project
        - Project Settings
        ",
        toggle_page: "General",
        after: r"
        v General*
        - General
        - Privacy
        v Project
        - Project Settings
        "
    );

    check_navbar_toggle!(
        navbar_basic_second_root_entry_close,
        before: r"
        > General
        - General
        - Privacy
        v Project
        - Project Settings*
        ",
        toggle_page: "Project",
        after: r"
        > General
        > Project*
        "
    );

    check_navbar_toggle!(
        navbar_toggle_subroot,
        before: r"
        v General Page
        - General
        - Privacy
        v Project
        - Worktree Settings Content*
        v AI
        - General
        > Appearance & Behavior
        ",
        toggle_page: "Project",
        after: r"
        v General Page
        - General
        - Privacy
        > Project*
        v AI
        - General
        > Appearance & Behavior
        "
    );

    check_navbar_toggle!(
        navbar_toggle_close_propagates_selected_index,
        before: r"
        v General Page
        - General
        - Privacy
        v Project
        - Worktree Settings Content
        v AI
        - General*
        > Appearance & Behavior
        ",
        toggle_page: "General Page",
        after: r"
        > General Page*
        v Project
        - Worktree Settings Content
        v AI
        - General
        > Appearance & Behavior
        "
    );

    check_navbar_toggle!(
        navbar_toggle_expand_propagates_selected_index,
        before: r"
        > General Page
        - General
        - Privacy
        v Project
        - Worktree Settings Content
        v AI
        - General*
        > Appearance & Behavior
        ",
        toggle_page: "General Page",
        after: r"
        v General Page*
        - General
        - Privacy
        v Project
        - Worktree Settings Content
        v AI
        - General
        > Appearance & Behavior
        "
    );

    #[gpui::test]
    fn navbar_double_click_toggle(cx: &mut gpui::TestAppContext) {
        let (settings_window, cx) = cx.add_window_view(|window, cx| {
            register_settings(cx);
            let mut settings_window = parse(
                r"
                > General*
                - General
                - Privacy
                v Project
                - Project Settings
                ",
                window,
                cx,
            );
            settings_window.build_content_handles(window, cx);
            settings_window
        });

        settings_window.update_in(cx, |settings_window, window, cx| {
            let general_idx = settings_window
                .navbar_entries
                .iter()
                .position(|entry| entry.title == "General" && entry.is_root)
                .expect("General root entry should exist");
            let privacy_idx = settings_window
                .navbar_entries
                .iter()
                .position(|entry| entry.title == "Privacy" && !entry.is_root)
                .expect("Privacy nested entry should exist");

            let click_event = |click_count| {
                gpui::ClickEvent::Mouse(gpui::MouseClickEvent {
                    down: gpui::MouseDownEvent {
                        button: gpui::MouseButton::Left,
                        click_count,
                        ..Default::default()
                    },
                    up: gpui::MouseUpEvent {
                        button: gpui::MouseButton::Left,
                        click_count,
                        ..Default::default()
                    },
                })
            };

            assert!(
                !settings_window.toggle_navbar_entry_on_double_click(
                    general_idx,
                    &click_event(1),
                    window,
                    cx,
                ),
                "single-clicks should use the normal navigation path"
            );
            assert!(!settings_window.navbar_entries[general_idx].expanded);

            assert!(settings_window.toggle_navbar_entry_on_double_click(
                general_idx,
                &click_event(2),
                window,
                cx,
            ));
            assert!(settings_window.navbar_entries[general_idx].expanded);

            assert!(
                !settings_window.toggle_navbar_entry_on_double_click(
                    general_idx,
                    &click_event(3),
                    window,
                    cx,
                ),
                "triple-clicks should not toggle the entry again"
            );
            assert!(settings_window.navbar_entries[general_idx].expanded);

            assert!(!settings_window.toggle_navbar_entry_on_double_click(
                privacy_idx,
                &click_event(2),
                window,
                cx,
            ));
        });
    }

    pub(super) async fn keymap_settings_source(
        cx: &mut gpui::TestAppContext,
    ) -> (WindowHandle<MultiWorkspace>, Rc<std::cell::Cell<usize>>) {
        let app = cx.update(|cx| {
            register_settings(cx);
            release_channel::init("0.0.0".parse().expect("test version"), cx);
            crate::init(cx);
            let app = AppState::test(cx);
            AppState::set_global(app.clone(), cx);
            app
        });
        let project = Project::test(app.fs.clone(), [], cx).await;
        let source = cx.add_window(|window, cx| {
            let workspace = cx.new(|cx| Workspace::new(None, project, app, window, cx));
            MultiWorkspace::new(workspace, window, cx)
        });
        let opened = Rc::new(std::cell::Cell::new(0));
        source
            .update(cx, |multi, window, cx| {
                let opened = opened.clone();
                multi.workspace().update(cx, |workspace, cx| {
                    workspace.register_action(move |_, _: &zed_actions::OpenKeymap, _, _| {
                        opened.set(opened.get() + 1);
                    });
                    cx.notify();
                });
                window.focus(&multi.workspace().focus_handle(cx), cx);
            })
            .expect("source window");
        cx.run_until_parked();
        (source, opened)
    }

    #[gpui::test]
    async fn keymap_settings_keyboard_navigation_opens_the_source(cx: &mut gpui::TestAppContext) {
        let (source, opened) = keymap_settings_source(cx).await;
        cx.update(|cx| {
            let bindings = settings::KeymapFile::load_asset_allow_partial_failure(
                settings::DEFAULT_KEYMAP_PATH,
                cx,
            )
            .expect("platform keymap");
            cx.bind_keys(bindings);
        });
        let preferences = cx.add_window(|window, cx| {
            window.activate_window();
            SettingsWindow::new(Some(source), window, cx)
        });
        let mut view = gpui::VisualTestContext::from_window(preferences.into(), cx);
        view.simulate_resize(gpui::size(px(626.), px(680.)));
        view.run_until_parked();
        let toggle = if cfg!(target_os = "macos") {
            "cmd-shift-e"
        } else {
            "ctrl-shift-e"
        };
        for key in [toggle, "pagedown", "pagedown", toggle] {
            view.simulate_keystrokes(key);
            for _ in 0..3 {
                view.update(|window, cx| {
                    window.simulate_next_frame(cx);
                });
                view.run_until_parked();
            }
        }
        preferences
            .update(cx, |settings, window, cx| {
                assert!(window.is_window_active());
                assert_eq!(settings.current_page().title, "Keymap");
                let (index, _) = settings
                    .visible_page_items()
                    .find(|(_, item)| matches!(item, SettingsPageItem::ActionLink(_)))
                    .expect("visible Open Keymap link");
                assert!(
                    settings
                        .focus_handle_for_content_element(index, cx)
                        .contains_focused(window, cx),
                    "keyboard navigation should focus the Open Keymap button"
                );
            })
            .expect("settings window");
        // GPUI buttons activate on release, while simulate_keystrokes sends only key-down.
        view.simulate_keystrokes("enter");
        view.simulate_event(gpui::KeyUpEvent {
            keystroke: gpui::Keystroke::parse("enter").expect("enter key"),
        });
        assert_eq!(opened.get(), 1);
        assert!(preferences.read_with(cx, |_, _| ()).is_err());
    }

    #[gpui::test]
    async fn keymap_settings_dispatch_to_the_source_or_stay_open(cx: &mut gpui::TestAppContext) {
        let (source, opened) = keymap_settings_source(cx).await;
        let open = |original, cx: &mut gpui::TestAppContext| {
            let settings = cx.add_window(|window, cx| SettingsWindow::new(original, window, cx));
            settings
                .update(cx, |settings, window, cx| {
                    settings.open_root_page("Keymap", window, cx);
                    let on_click = settings
                        .current_page()
                        .items
                        .iter()
                        .find_map(|item| {
                            if let SettingsPageItem::ActionLink(link) = item {
                                Some(link.on_click.clone())
                            } else {
                                None
                            }
                        })
                        .expect("Open Keymap action");
                    on_click(settings, window, cx);
                })
                .expect("settings window");
            cx.run_until_parked();
            settings
        };
        let settings = open(Some(source), cx);
        assert_eq!(opened.get(), 1);
        assert!(settings.read_with(cx, |_, _| ()).is_err());
        source
            .update(cx, |_, window, _| window.remove_window())
            .expect("close source");
        cx.run_until_parked();
        for original in [Some(source), None] {
            let settings = open(original, cx);
            let (page, failed) = settings
                .read_with(cx, |settings, _| {
                    (
                        settings.current_page().title,
                        settings.unavailable_action_page == Some("Keymap"),
                    )
                })
                .expect("keep preferences open if the project is unavailable");
            assert_eq!(page, "Keymap");
            assert!(failed, "explain how to reopen the keymap");
            assert_eq!(opened.get(), 1);
            assert_eq!(cx.read(|cx| cx.windows().len()), 1);
            settings
                .update(cx, |_, window, _| window.remove_window())
                .expect("close preferences");
            cx.run_until_parked();
        }
    }

    #[gpui::test]
    async fn settings_actions_select_user_and_project_root_in_one_window(
        cx: &mut gpui::TestAppContext,
    ) {
        let app_state = cx.update(|cx| {
            register_settings(cx);
            release_channel::init("0.0.0".parse().expect("test version"), cx);
            crate::init(cx);
            let app_state = AppState::test(cx);
            AppState::set_global(app_state.clone(), cx);
            app_state
        });
        let root = std::path::Path::new(util::path!("/example"));
        app_state
            .fs
            .as_fake()
            .insert_tree(root, serde_json::json!({"api": {}}))
            .await;
        let project = Project::test(app_state.fs.clone(), [root], cx).await;
        let tree_id = project.read_with(cx, |project, cx| {
            project
                .visible_worktrees(cx)
                .next()
                .expect("test project")
                .read(cx)
                .id()
        });
        let (multi, cx) = cx.add_window_view(|window, cx| {
            let workspace = cx.new(|cx| Workspace::new(None, project, app_state, window, cx));
            MultiWorkspace::new(workspace, window, cx)
        });
        let open = |action: Box<dyn Action>, cx: &mut gpui::VisualTestContext| {
            multi.update_in(cx, |multi, window, cx| {
                window.activate_window();
                window.focus(&multi.workspace().focus_handle(cx), cx);
            });
            cx.run_until_parked();
            multi.update_in(cx, |_, window, cx| window.dispatch_action(action, cx));
            cx.run_until_parked();
            cx.update(|_, cx| {
                let mut windows = cx
                    .windows()
                    .into_iter()
                    .filter_map(|window| window.downcast::<SettingsWindow>());
                let settings = windows.next().expect("settings window");
                assert!(windows.next().is_none());
                settings
            })
        };
        let project_file = SettingsUiFile::Project((tree_id, RelPath::empty().into()));
        cx.cx
            .update(|cx| open_settings_editor(None, None, None, cx));
        cx.run_until_parked();
        let settings = open(Box::new(OpenProjectSettings), cx);
        settings
            .read_with(cx, |window, _| {
                assert_eq!(window.current_file, project_file)
            })
            .expect("project settings");
        let user = open(Box::new(OpenSettings), cx);
        assert_eq!(user.window_id(), settings.window_id());
        user.read_with(cx, |window, _| {
            assert_eq!(window.current_file, SettingsUiFile::User)
        })
        .expect("user settings");

        let nested = RelPath::from_unix_str("api")
            .expect("module path")
            .to_owned()
            .into_arc();
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store
                .set_local_settings(
                    tree_id,
                    settings::LocalSettingsPath::InWorktree(nested.clone()),
                    settings::LocalSettingsKind::Settings,
                    Some(r#"{"tab_size": 2}"#),
                    cx,
                )
                .expect("nested settings");
        });
        cx.run_until_parked();
        let reopened = open(Box::new(OpenProjectSettings), cx);
        assert_eq!(reopened.window_id(), settings.window_id());
        reopened
            .read_with(cx, |window, _| {
                assert_eq!(window.current_file, project_file);
                assert!(
                    window.files.iter().any(
                        |(file, _)| *file == SettingsUiFile::Project((tree_id, nested.clone()))
                    )
                );
            })
            .expect("reopened project settings");
    }

    #[gpui::test]
    async fn test_settings_window_shows_worktrees_from_multiple_workspaces(
        cx: &mut gpui::TestAppContext,
    ) {
        use project::Project;
        use serde_json::json;

        cx.update(|cx| {
            register_settings(cx);
        });

        let app_state = cx.update(|cx| {
            let app_state = AppState::test(cx);
            AppState::set_global(app_state.clone(), cx);
            app_state
        });

        let fake_fs = app_state.fs.as_fake();

        fake_fs
            .insert_tree(
                "/workspace1",
                json!({
                    "worktree_a": {
                        "file1.rs": "fn main() {}"
                    },
                    "worktree_b": {
                        "file2.rs": "fn test() {}"
                    }
                }),
            )
            .await;

        fake_fs
            .insert_tree(
                "/workspace2",
                json!({
                    "worktree_c": {
                        "file3.rs": "fn foo() {}"
                    }
                }),
            )
            .await;

        let project1 = cx.update(|cx| {
            Project::local(
                app_state.client.clone(),
                app_state.managed_resources.clone(),
                app_state.user_store.clone(),
                app_state.languages.clone(),
                app_state.fs.clone(),
                None,
                project::LocalProjectFlags::default(),
                cx,
            )
        });

        project1
            .update(cx, |project, cx| {
                project.find_or_create_worktree("/workspace1/worktree_a", true, cx)
            })
            .await
            .expect("Failed to create worktree_a");
        project1
            .update(cx, |project, cx| {
                project.find_or_create_worktree("/workspace1/worktree_b", true, cx)
            })
            .await
            .expect("Failed to create worktree_b");

        let project2 = cx.update(|cx| {
            Project::local(
                app_state.client.clone(),
                app_state.managed_resources.clone(),
                app_state.user_store.clone(),
                app_state.languages.clone(),
                app_state.fs.clone(),
                None,
                project::LocalProjectFlags::default(),
                cx,
            )
        });

        project2
            .update(cx, |project, cx| {
                project.find_or_create_worktree("/workspace2/worktree_c", true, cx)
            })
            .await
            .expect("Failed to create worktree_c");

        let (_multi_workspace1, cx) = cx.add_window_view(|window, cx| {
            let workspace = cx.new(|cx| {
                Workspace::new(
                    Default::default(),
                    project1.clone(),
                    app_state.clone(),
                    window,
                    cx,
                )
            });
            MultiWorkspace::new(workspace, window, cx)
        });

        let (_multi_workspace2, cx) = cx.add_window_view(|window, cx| {
            let workspace = cx.new(|cx| {
                Workspace::new(
                    Default::default(),
                    project2.clone(),
                    app_state.clone(),
                    window,
                    cx,
                )
            });
            MultiWorkspace::new(workspace, window, cx)
        });

        let workspace2_handle = cx.window_handle().downcast::<MultiWorkspace>().unwrap();

        cx.run_until_parked();

        let (settings_window, cx) = cx
            .add_window_view(|window, cx| SettingsWindow::new(Some(workspace2_handle), window, cx));

        cx.run_until_parked();

        settings_window.read_with(cx, |settings_window, _| {
            let worktree_names: Vec<_> = settings_window
                .worktree_root_dirs
                .values()
                .cloned()
                .collect();

            assert!(
                worktree_names.iter().any(|name| name == "worktree_a"),
                "Should contain worktree_a from workspace1, but found: {:?}",
                worktree_names
            );
            assert!(
                worktree_names.iter().any(|name| name == "worktree_b"),
                "Should contain worktree_b from workspace1, but found: {:?}",
                worktree_names
            );
            assert!(
                worktree_names.iter().any(|name| name == "worktree_c"),
                "Should contain worktree_c from workspace2, but found: {:?}",
                worktree_names
            );

            assert_eq!(
                worktree_names.len(),
                3,
                "Should have exactly 3 worktrees from both workspaces, but found: {:?}",
                worktree_names
            );

            let project_files: Vec<_> = settings_window
                .files
                .iter()
                .filter_map(|(f, _)| match f {
                    SettingsUiFile::Project((worktree_id, _)) => Some(*worktree_id),
                    _ => None,
                })
                .collect();

            let unique_project_files: std::collections::HashSet<_> = project_files.iter().collect();
            assert_eq!(
                project_files.len(),
                unique_project_files.len(),
                "Should have no duplicate project files, but found duplicates. All files: {:?}",
                project_files
            );
        });
    }

    #[gpui::test]
    async fn test_settings_window_updates_when_new_workspace_created(
        cx: &mut gpui::TestAppContext,
    ) {
        use project::Project;
        use serde_json::json;

        cx.update(|cx| {
            register_settings(cx);
        });

        let app_state = cx.update(|cx| {
            let app_state = AppState::test(cx);
            AppState::set_global(app_state.clone(), cx);
            app_state
        });

        let fake_fs = app_state.fs.as_fake();

        fake_fs
            .insert_tree(
                "/workspace1",
                json!({
                    "worktree_a": {
                        "file1.rs": "fn main() {}"
                    }
                }),
            )
            .await;

        fake_fs
            .insert_tree(
                "/workspace2",
                json!({
                    "worktree_b": {
                        "file2.rs": "fn test() {}"
                    }
                }),
            )
            .await;

        let project1 = cx.update(|cx| {
            Project::local(
                app_state.client.clone(),
                app_state.managed_resources.clone(),
                app_state.user_store.clone(),
                app_state.languages.clone(),
                app_state.fs.clone(),
                None,
                project::LocalProjectFlags::default(),
                cx,
            )
        });

        project1
            .update(cx, |project, cx| {
                project.find_or_create_worktree("/workspace1/worktree_a", true, cx)
            })
            .await
            .expect("Failed to create worktree_a");

        let (_multi_workspace1, cx) = cx.add_window_view(|window, cx| {
            let workspace = cx.new(|cx| {
                Workspace::new(
                    Default::default(),
                    project1.clone(),
                    app_state.clone(),
                    window,
                    cx,
                )
            });
            MultiWorkspace::new(workspace, window, cx)
        });

        let workspace1_handle = cx.window_handle().downcast::<MultiWorkspace>().unwrap();

        cx.run_until_parked();

        let (settings_window, cx) = cx
            .add_window_view(|window, cx| SettingsWindow::new(Some(workspace1_handle), window, cx));

        cx.run_until_parked();

        settings_window.read_with(cx, |settings_window, _| {
            assert_eq!(
                settings_window.worktree_root_dirs.len(),
                1,
                "Should have 1 worktree initially"
            );
        });

        let project2 = cx.update(|_, cx| {
            Project::local(
                app_state.client.clone(),
                app_state.managed_resources.clone(),
                app_state.user_store.clone(),
                app_state.languages.clone(),
                app_state.fs.clone(),
                None,
                project::LocalProjectFlags::default(),
                cx,
            )
        });

        project2
            .update(&mut cx.cx, |project, cx| {
                project.find_or_create_worktree("/workspace2/worktree_b", true, cx)
            })
            .await
            .expect("Failed to create worktree_b");

        let (_multi_workspace2, cx) = cx.add_window_view(|window, cx| {
            let workspace = cx.new(|cx| {
                Workspace::new(
                    Default::default(),
                    project2.clone(),
                    app_state.clone(),
                    window,
                    cx,
                )
            });
            MultiWorkspace::new(workspace, window, cx)
        });

        cx.run_until_parked();

        settings_window.read_with(cx, |settings_window, _| {
            let worktree_names: Vec<_> = settings_window
                .worktree_root_dirs
                .values()
                .cloned()
                .collect();

            assert!(
                worktree_names.iter().any(|name| name == "worktree_a"),
                "Should contain worktree_a, but found: {:?}",
                worktree_names
            );
            assert!(
                worktree_names.iter().any(|name| name == "worktree_b"),
                "Should contain worktree_b from newly created workspace, but found: {:?}",
                worktree_names
            );

            assert_eq!(
                worktree_names.len(),
                2,
                "Should have 2 worktrees after new workspace created, but found: {:?}",
                worktree_names
            );

            let project_files: Vec<_> = settings_window
                .files
                .iter()
                .filter_map(|(f, _)| match f {
                    SettingsUiFile::Project((worktree_id, _)) => Some(*worktree_id),
                    _ => None,
                })
                .collect();

            let unique_project_files: std::collections::HashSet<_> = project_files.iter().collect();
            assert_eq!(
                project_files.len(),
                unique_project_files.len(),
                "Should have no duplicate project files, but found duplicates. All files: {:?}",
                project_files
            );
        });
    }

    #[gpui::test]
    async fn test_skills_page_scope_switch_updates_displayed_skills(cx: &mut gpui::TestAppContext) {
        use agent_skills::{
            ProjectSkillGroup, Skill, SkillScopeId, SkillSource, load_skills_from_directory,
        };
        use project::Project;
        use serde_json::json;
        use std::path::Path;

        cx.update(|cx| {
            register_settings(cx);
        });

        let app_state = cx.update(|cx| {
            let app_state = AppState::test(cx);
            AppState::set_global(app_state.clone(), cx);
            app_state
        });

        let fake_fs = app_state.fs.as_fake();

        fake_fs
            .insert_tree(
                "/global-skills",
                json!({
                    "global-skill": {
                        "SKILL.md": "---\nname: global-skill\ndescription: A user level skill\n---\n\nGlobal instructions."
                    }
                }),
            )
            .await;

        fake_fs
            .insert_tree(
                "/project",
                json!({
                    ".agents": {
                        "skills": {
                            "project-skill": {
                                "SKILL.md": "---\nname: project-skill\ndescription: A project level skill\n---\n\nProject instructions."
                            }
                        }
                    },
                    "main.rs": "fn main() {}"
                }),
            )
            .await;

        let project = cx.update(|cx| {
            Project::local(
                app_state.client.clone(),
                app_state.managed_resources.clone(),
                app_state.user_store.clone(),
                app_state.languages.clone(),
                app_state.fs.clone(),
                None,
                project::LocalProjectFlags::default(),
                cx,
            )
        });

        let (worktree, _) = project
            .update(cx, |project, cx| {
                project.find_or_create_worktree("/project", true, cx)
            })
            .await
            .expect("Failed to create worktree");
        let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());

        // Load both skills from the fake filesystem the same way the agent
        // does, then publish them as the global skill index.
        let fs = app_state.fs.clone();
        let global_skills: Vec<Skill> =
            load_skills_from_directory(&fs, Path::new("/global-skills"), SkillSource::Global)
                .await
                .into_iter()
                .map(|result| result.expect("global skill should load"))
                .collect();
        let project_skills: Vec<Skill> = load_skills_from_directory(
            &fs,
            Path::new("/project/.agents/skills"),
            SkillSource::ProjectLocal {
                worktree_id: SkillScopeId(worktree_id.to_usize()),
                worktree_root_name: "project".into(),
            },
        )
        .await
        .into_iter()
        .map(|result| result.expect("project skill should load"))
        .collect();
        assert_eq!(global_skills.len(), 1);
        assert_eq!(project_skills.len(), 1);

        cx.update(|cx| {
            cx.set_global(SkillIndex {
                global_skills,
                remote_global_skills: Default::default(),
                project_skills: vec![ProjectSkillGroup {
                    worktree_id: SkillScopeId(worktree_id.to_usize()),
                    worktree_root_name: "project".into(),
                    skills: project_skills,
                }],
            });
        });

        let (_multi_workspace, cx) = cx.add_window_view(|window, cx| {
            let workspace = cx.new(|cx| {
                Workspace::new(
                    Default::default(),
                    project.clone(),
                    app_state.clone(),
                    window,
                    cx,
                )
            });
            MultiWorkspace::new(workspace, window, cx)
        });
        let workspace_handle = cx.window_handle().downcast::<MultiWorkspace>().unwrap();

        cx.run_until_parked();

        let (settings_window, cx) = cx
            .add_window_view(|window, cx| SettingsWindow::new(Some(workspace_handle), window, cx));

        cx.run_until_parked();

        settings_window.update_in(cx, |settings_window, window, cx| {
            fn displayed_skill_names(settings_window: &SettingsWindow, cx: &App) -> Vec<String> {
                crate::pages::displayed_skills(settings_window, None, cx)
                    .iter()
                    .map(|skill| skill.name.to_string())
                    .collect()
            }

            assert_eq!(settings_window.current_file, SettingsUiFile::User);
            assert!(
                settings_window.navigate_to_sub_page(AGENT_SKILLS_SETTINGS_PATH, window, cx),
                "Skills sub-page should exist"
            );
            assert_eq!(displayed_skill_names(settings_window, cx), ["global-skill"]);

            let project_file_index = settings_window
                .files
                .iter()
                .position(|(file, _)| file.worktree_id() == Some(worktree_id))
                .expect("project settings file should be listed");
            settings_window.change_file_in_sub_page(project_file_index, window, cx);

            assert_eq!(
                settings_window.current_file.worktree_id(),
                Some(worktree_id)
            );
            assert_eq!(
                settings_window.sub_page_stack.len(),
                1,
                "Skills sub-page should stay open when switching scope"
            );
            assert_eq!(settings_window.sub_page_stack[0].link.title, "Skills");
            assert_eq!(
                displayed_skill_names(settings_window, cx),
                ["project-skill"]
            );

            let user_file_index = settings_window
                .files
                .iter()
                .position(|(file, _)| file == &SettingsUiFile::User)
                .expect("user settings file should be listed");
            settings_window.change_file_in_sub_page(user_file_index, window, cx);

            assert_eq!(settings_window.current_file, SettingsUiFile::User);
            assert_eq!(settings_window.sub_page_stack.len(), 1);
            assert_eq!(displayed_skill_names(settings_window, cx), ["global-skill"]);
        });
    }

    /// The project's fs is separate from the host's, so tests can tell which one was used.
    async fn init_project_skill_test(
        cx: &mut gpui::TestAppContext,
    ) -> (
        Entity<SettingsWindow>,
        &mut gpui::VisualTestContext,
        Arc<fs::FakeFs>,
        Arc<fs::FakeFs>,
        project::WorktreeId,
    ) {
        use project::Project;
        use serde_json::json;

        cx.update(|cx| {
            register_settings(cx);
        });
        let app_state = cx.update(|cx| {
            let app_state = AppState::test(cx);
            AppState::set_global(app_state.clone(), cx);
            app_state
        });

        let host_fs = app_state.fs.as_fake();
        host_fs
            .insert_tree(
                "/project",
                json!({ ".agents": { "skills": { "my-skill": { "SKILL.md": "host copy" } } } }),
            )
            .await;
        let project_fs = fs::FakeFs::new(cx.executor());
        project_fs
            .insert_tree(
                "/project",
                json!({ ".agents": { "skills": { "my-skill": { "SKILL.md": "project copy" } } } }),
            )
            .await;

        let project = Project::test(project_fs.clone(), ["/project".as_ref()], cx).await;
        let worktree_id = project.read_with(cx, |project, cx| {
            project.worktrees(cx).next().unwrap().read(cx).id()
        });

        let (_multi_workspace, cx) = cx.add_window_view(|window, cx| {
            let workspace = cx.new(|cx| {
                Workspace::new(
                    Default::default(),
                    project.clone(),
                    app_state.clone(),
                    window,
                    cx,
                )
            });
            MultiWorkspace::new(workspace, window, cx)
        });
        let workspace_handle = cx.window_handle().downcast::<MultiWorkspace>().unwrap();
        cx.run_until_parked();

        let (settings_window, cx) = cx
            .add_window_view(|window, cx| SettingsWindow::new(Some(workspace_handle), window, cx));
        cx.run_until_parked();

        (settings_window, cx, project_fs, host_fs, worktree_id)
    }

    fn project_skill(worktree_id: project::WorktreeId, name: &str) -> agent_skills::Skill {
        let directory_path = PathBuf::from(format!("/project/.agents/skills/{name}"));
        agent_skills::Skill {
            name: name.to_string(),
            description: String::new(),
            source: agent_skills::SkillSource::ProjectLocal {
                worktree_id: agent_skills::SkillScopeId(worktree_id.to_usize()),
                worktree_root_name: "project".into(),
            },
            skill_file_path: directory_path.join("SKILL.md"),
            directory_path,
            load_warnings: Vec::new(),
            disable_model_invocation: false,
            embedded_body: None,
        }
    }

    #[gpui::test]
    async fn settings_navigation_leaves_space_between_tree_items(cx: &mut gpui::TestAppContext) {
        let (settings_window, cx, ..) = init_project_skill_test(cx).await;
        let second = settings_window.read_with(cx, |settings, _| {
            settings
                .visible_navbar_entries()
                .nth(1)
                .expect("second page")
                .0
        });
        let row = cx.debug_bounds("settings-nav-0").expect("row");
        cx.simulate_click(
            gpui::point(row.center().x, row.bottom() + row.size.height - px(1.)),
            gpui::Modifiers::none(),
        );
        cx.run_until_parked();
        settings_window.read_with(cx, |settings, _| {
            assert!(settings.is_navbar_entry_selected(second))
        });
        for expanded in [false, true] {
            settings_window.update(cx, |settings, cx| {
                let root = settings.navbar_entries.first_mut().expect("first page");
                root.expanded = expanded;
                cx.notify();
            });
            cx.run_until_parked();
            settings_window.update_in(cx, |settings, window, _| {
                let state = settings.navbar_scroll_handle.0.borrow();
                let height = state
                    .last_item_size
                    .expect("navigation layout")
                    .contents
                    .height;
                let rows = settings.visible_navbar_entries().count() + 1;
                let hit_area = rems_from_px(28_f32).to_pixels(window.rem_size());
                assert_eq!(height / rows as f32 - hit_area, px(2.));
            });
        }
    }

    #[gpui::test]
    async fn java_support_navigation_opens_the_exact_field_before_install(
        cx: &mut gpui::TestAppContext,
    ) {
        let (settings, cx, _, _, tree) = init_project_skill_test(cx).await;
        for (target, path, expected) in [
            (
                SettingsFileTarget::User,
                "languages/Java/enable_language_server",
                SettingsUiFile::User,
            ),
            (
                SettingsFileTarget::Project(tree),
                "languages/Java/language_servers",
                SettingsUiFile::Project((tree, RelPath::empty().into())),
            ),
        ] {
            settings.update_in(cx, |settings, window, cx| {
                select_settings_file_target(target, settings, window, cx);
                open_settings_path(path, settings, window, cx);
            });
            cx.run_until_parked();
            settings.read_with(cx, |settings, cx| {
                assert_eq!(settings.current_file, expected);
                assert_eq!(settings.current_language().as_deref(), Some("Java"));
                assert_eq!(settings.search_bar.read(cx).text(cx), format!("#{path}"));
                assert_eq!(settings.filter_by_json_path(&format!("#{path}")).len(), 1);
            });
        }
    }

    #[gpui::test]
    async fn chat_appearance_is_searchable_and_opens_from_the_panel(cx: &mut gpui::TestAppContext) {
        let (settings_window, cx, ..) = init_project_skill_test(cx).await;
        let path = agent_settings::CHAT_APPEARANCE_SETTINGS_PATH;
        settings_window.update_in(cx, |settings, window, cx| {
            assert_eq!(settings.filter_by_json_path(&format!("#{path}")).len(), 1);
            settings
                .search_bar
                .update(cx, |editor, cx| editor.set_text("theme", window, cx));
        });
        cx.run_until_parked();
        cx.update(|_, cx| {
            open_settings_editor_at_target(Some(path), Some(SettingsFileTarget::User), None, cx);
        });
        cx.run_until_parked();
        settings_window.read_with(cx, |settings, cx| {
            assert!(settings.search_bar.read(cx).is_empty(cx));
            assert!(!settings.has_query);
            assert_eq!(settings.pages[settings.current_page_index()].title, "AI");
            assert_eq!(
                settings
                    .sub_page_stack
                    .last()
                    .map(|page| page.link.title.as_ref()),
                Some("Chat Appearance")
            );
        });
        cx.run_until_parked();
        settings_window.update_in(cx, |settings, window, cx| {
            settings.pop_sub_page(window, cx);
            assert!(settings.sub_page_stack.is_empty());
        });
    }

    #[gpui::test]
    async fn native_runtimes_have_a_separate_refreshable_page(cx: &mut gpui::TestAppContext) {
        let (settings_window, cx, ..) = init_project_skill_test(cx).await;
        settings_window.update_in(cx, |settings, window, cx| {
            let ai = settings
                .pages
                .iter()
                .find(|page| page.title == "AI")
                .expect("AI settings");
            let links = ai
                .items
                .iter()
                .skip(1)
                .take_while(|item| !matches!(item, SettingsPageItem::SectionHeader(_)))
                .filter_map(|item| match item {
                    SettingsPageItem::SubPageLink(link) => link.json_path,
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(
                links,
                [
                    agent_settings::CHAT_APPEARANCE_SETTINGS_PATH,
                    "native_runtimes",
                    "agent_servers",
                    "context_servers",
                ]
            );
            let assistance = ai
                .items
                .iter()
                .skip_while(|item| {
                    !matches!(item, SettingsPageItem::SectionHeader("AI Assistance"))
                })
                .skip(1)
                .take_while(|item| !matches!(item, SettingsPageItem::SectionHeader(_)))
                .filter_map(|item| match item {
                    SettingsPageItem::SubPageLink(link) => link.json_path,
                    SettingsPageItem::SettingItem(field) => Some(field.title),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(
                assistance,
                [
                    "llm_providers",
                    "IDE Assistance Model",
                    "Prompt Enhancement Model",
                    "Context Summary Model",
                    "Git Commit Message Model"
                ]
            );
            assert!(settings.navigate_to_sub_page("native_runtimes", window, cx));
            let page = settings
                .sub_page_stack
                .last()
                .expect("native runtimes page");
            assert!(!page.link.in_json && page.catalog.is_none());
            assert_eq!(page.link.files, USER);
        });
        cx.run_until_parked();
        for selector in [
            "native-runtime-codex",
            "native-runtime-claude",
            "native-runtime-opencode",
            "test-native-runtime-codex",
            "test-native-runtime-claude",
            "test-native-runtime-opencode",
        ] {
            assert!(cx.debug_bounds(selector).is_some(), "{selector}");
        }
        cx.simulate_resize(gpui::size(px(1120.), px(1300.)));
        cx.run_until_parked();
        assert!(!cx.read(agent_servers::NativeProvider::claude_user_config));
        click_catalog_control(cx, "claude-configuration");
        assert!(cx.cx.has_pending_prompt());
        cx.cx.simulate_prompt_answer(ui::t("Cancel"));
        cx.run_until_parked();
        assert!(!cx.read(agent_servers::NativeProvider::claude_user_config));
        click_catalog_control(cx, "refresh-native-runtimes");
        assert!(cx.debug_bounds("refresh-native-runtimes").is_some());
    }

    #[gpui::test]
    async fn agent_catalog_search_is_local_to_the_open_sub_page(cx: &mut gpui::TestAppContext) {
        let (settings_window, cx, ..) = init_project_skill_test(cx).await;
        settings_window.update_in(cx, |settings, window, cx| {
            for path in [
                AGENT_SKILLS_SETTINGS_PATH,
                "context_servers",
                "agent_servers",
                "agent.tool_permissions",
            ] {
                assert!(settings.navigate_to_sub_page(path, window, cx));
                let search = settings
                    .sub_page_stack
                    .last()
                    .and_then(|page| page.catalog.as_ref())
                    .expect("agent list should have its own search field")
                    .search
                    .clone();
                assert!(search.read(cx).is_empty(cx));
                search.update(cx, |editor, cx| editor.set_text("Review", window, cx));
                assert!(settings.search_bar.read(cx).is_empty(cx));
                settings.push_dynamic_sub_page(
                    "Details",
                    "Agent",
                    Some(path),
                    false,
                    |_, _, _, _| gpui::Empty.into_any_element(),
                    window,
                    cx,
                );
                assert!(
                    settings
                        .sub_page_stack
                        .last()
                        .is_some_and(|page| page.catalog.is_none())
                );
                settings.pop_sub_page(window, cx);
                let catalog = settings
                    .sub_page_stack
                    .last()
                    .and_then(|page| page.catalog.as_ref())
                    .expect("search should survive going back");
                assert_eq!(catalog.search.read(cx).text(cx), "Review");
                settings.pop_sub_page(window, cx);
            }
        });
    }

    fn click_catalog_control(cx: &mut gpui::VisualTestContext, selector: &'static str) {
        let bounds = cx.debug_bounds(selector).expect(selector);
        cx.simulate_click(bounds.center(), Default::default());
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn skills_search_and_filter_reset_restore_visible_cards(cx: &mut gpui::TestAppContext) {
        let (settings_window, cx, _, _, worktree_id) = init_project_skill_test(cx).await;
        let mut review = project_skill(worktree_id, "code-review");
        review.source = agent_skills::SkillSource::Global;
        review.description = "Inspect the latest changes".into();
        let mut notes = project_skill(worktree_id, "release-notes");
        notes.source = agent_skills::SkillSource::Global;
        notes.description = "Summarize a release".into();
        notes.disable_model_invocation = true;
        cx.simulate_resize(gpui::size(px(1000.), px(640.)));
        settings_window.update_in(cx, |settings, window, cx| {
            cx.set_global(SkillIndex {
                global_skills: vec![review, notes],
                ..Default::default()
            });
            window.activate_window();
            assert!(settings.navigate_to_sub_page(AGENT_SKILLS_SETTINGS_PATH, window, cx));
        });
        cx.run_until_parked();
        let first = cx.debug_bounds("skill-code-review").expect("first skill");
        let second = cx
            .debug_bounds("skill-release-notes")
            .expect("second skill");
        assert!(
            first.right() < second.left(),
            "wide layout should use a grid"
        );

        click_catalog_control(cx, "agent-catalog-search");
        cx.simulate_input("inspect");
        assert!(cx.debug_bounds("skill-code-review").is_some());
        assert!(cx.debug_bounds("skill-release-notes").is_none());
        click_catalog_control(cx, "catalog-filter-2");
        assert!(cx.debug_bounds("skill-code-review").is_none());
        assert!(cx.debug_bounds("skill-release-notes").is_none());
        click_catalog_control(cx, "clear-catalog-filters");
        assert!(cx.debug_bounds("skill-code-review").is_some());
        assert!(cx.debug_bounds("skill-release-notes").is_some());
        assert!(cx.debug_bounds("clear-catalog-filters").is_none());
        settings_window.update_in(cx, |settings, window, cx| {
            let search = &settings
                .sub_page_stack
                .last()
                .and_then(|page| page.catalog.as_ref())
                .expect("skill search")
                .search;
            assert!(search.focus_handle(cx).is_focused(window));
            assert!(search.read(cx).is_empty(cx));
        });
        cx.dispatch_action(search::FocusSearch);
        settings_window.update_in(cx, |settings, window, cx| {
            assert!(settings.search_bar.focus_handle(cx).is_focused(window));
        });
        cx.simulate_resize(gpui::size(SIDEBAR_WIDTH + CONTENT_MIN_WIDTH, px(700.)));
        cx.run_until_parked();
        let first = cx.debug_bounds("skill-code-review").expect("first skill");
        let second = cx
            .debug_bounds("skill-release-notes")
            .expect("second skill");
        assert!(first.bottom() < second.top(), "narrow cards must stack");
        click_catalog_control(cx, "catalog-filter-2");
        assert!(cx.debug_bounds("skill-code-review").is_none());
        assert!(cx.debug_bounds("skill-release-notes").is_some());
    }

    #[gpui::test]
    async fn mcp_filters_switch_between_disabled_and_invalid_servers(
        cx: &mut gpui::TestAppContext,
    ) {
        let (settings_window, cx, ..) = init_project_skill_test(cx).await;
        cx.simulate_resize(gpui::size(px(920.), px(680.)));
        settings_window.update_in(cx, |settings, window, cx| {
            init_renderers(cx);
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store
                    .set_user_settings(
                        r#"{"context_servers":{
                    "docs":{"enabled": false, "command": "docs"},
                    "invalid":{"enabled": true, "url": "invalid-url"}
                }}"#,
                        cx,
                    )
                    .expect("test servers");
            });
            window.activate_window();
            assert!(settings.navigate_to_sub_page("context_servers", window, cx));
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("server-docs").is_some());
        assert!(cx.debug_bounds("server-invalid").is_some());
        click_catalog_control(cx, "catalog-filter-2");
        assert!(cx.debug_bounds("server-docs").is_some());
        assert!(cx.debug_bounds("server-invalid").is_none());
        click_catalog_control(cx, "catalog-filter-3");
        assert!(cx.debug_bounds("server-docs").is_none());
        assert!(cx.debug_bounds("server-invalid").is_some());
        click_catalog_control(cx, "ICON-Trash");
        assert!(cx.cx.has_pending_prompt());
        cx.cx.simulate_prompt_answer(ui::t("Cancel"));
        cx.run_until_parked();
        assert!(cx.debug_bounds("server-invalid").is_some());
        click_catalog_control(cx, "catalog-filter-1");
        assert!(cx.debug_bounds("server-docs").is_none());
        assert!(cx.debug_bounds("server-invalid").is_some());
        click_catalog_control(cx, "catalog-filter-0");
        assert!(cx.debug_bounds("server-docs").is_some());
        assert!(cx.debug_bounds("server-invalid").is_some());
    }

    #[gpui::test]
    async fn custom_agent_filter_preserves_configuration_on_cancel(cx: &mut gpui::TestAppContext) {
        let (settings_window, cx, ..) = init_project_skill_test(cx).await;
        cx.simulate_resize(gpui::size(px(780.), px(620.)));
        settings_window.update_in(cx, |settings, window, cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store
                    .set_user_settings(
                        r#"{"agent_servers":{"helper":{"type":"custom","command":"helper"}}}"#,
                        cx,
                    )
                    .expect("custom agent");
            });
            window.activate_window();
            assert!(settings.navigate_to_sub_page("agent_servers", window, cx));
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("external-agent-helper").is_some());
        click_catalog_control(cx, "catalog-filter-1");
        assert!(cx.debug_bounds("clear-catalog-filters").is_some());
        click_catalog_control(cx, "catalog-filter-2");
        assert!(cx.debug_bounds("external-agent-helper").is_some());
        click_catalog_control(cx, "ICON-Trash");
        assert!(cx.cx.has_pending_prompt());
        cx.cx.simulate_prompt_answer(ui::t("Cancel"));
        cx.run_until_parked();
        click_catalog_control(cx, "ICON-Settings");
        settings_window.read_with(cx, |settings, _| {
            assert!(settings.custom_agent_form.is_some());
            assert!(settings.sub_page_stack.last().is_some_and(|page| {
                page.link.title.as_ref() == "Configure External Agent" && page.catalog.is_none()
            }));
        });
    }

    #[gpui::test]
    async fn permission_filters_preserve_defaults_and_open_matching_tool(
        cx: &mut gpui::TestAppContext,
    ) {
        let (settings_window, cx, ..) = init_project_skill_test(cx).await;
        cx.simulate_resize(gpui::size(px(940.), px(740.)));
        settings_window.update_in(cx, |settings, window, cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.set_user_settings(
                    r#"{"agent":{"tool_permissions":{"default":"confirm","tools":{"terminal":{"default":"deny"}}}}}"#,
                    cx,
                ).expect("tool defaults");
            });
            window.activate_window();
            assert!(settings.navigate_to_sub_page("agent.tool_permissions", window, cx));
        });
        cx.run_until_parked();
        click_catalog_control(cx, "catalog-filter-1");
        assert!(cx.debug_bounds("configure-terminal").is_none());
        assert!(cx.debug_bounds("configure-java_context").is_some());
        click_catalog_control(cx, "catalog-filter-3");
        assert!(cx.debug_bounds("configure-java_context").is_none());
        click_catalog_control(cx, "configure-terminal");
        settings_window.read_with(cx, |settings, cx| {
            assert!(settings.sub_page_stack.last().is_some_and(|page| {
                page.link.title.as_ref() == "Terminal" && page.catalog.is_none()
            }));
            assert_eq!(
                agent_settings::AgentSettings::get_global(cx)
                    .tool_permissions
                    .default,
                settings::ToolPermissionMode::Confirm
            );
        });
    }

    #[gpui::test]
    async fn tab_reveals_permission_rows_in_a_short_window(cx: &mut gpui::TestAppContext) {
        let (settings_window, cx, ..) = init_project_skill_test(cx).await;
        cx.simulate_resize(gpui::size(px(810.), px(460.)));
        let scroll = settings_window.update_in(cx, |settings, window, cx| {
            window.activate_window();
            assert!(settings.navigate_to_sub_page("agent.tool_permissions", window, cx));
            settings
                .sub_page_stack
                .last()
                .expect("tool permissions")
                .scroll_handle
                .clone()
        });
        cx.run_until_parked();
        let last_tool = "configure-database";
        assert!(cx.debug_bounds(last_tool).expect("last tool").bottom() > scroll.bounds().bottom());
        click_catalog_control(cx, "agent-catalog-search");
        for _ in 0..20 {
            cx.dispatch_action(menu::SelectNext);
            let bounds = cx.debug_bounds(last_tool).expect("last tool");
            if bounds.bottom() <= scroll.bounds().bottom() {
                assert!(bounds.top() >= scroll.bounds().top());
                return;
            }
        }
        panic!("tab navigation did not bring the last tool into view");
    }

    #[gpui::test]
    async fn test_skills_page_lists_the_remote_global_skills_of_a_remote_project(
        cx: &mut gpui::TestAppContext,
    ) {
        let (settings_window, cx, _project_fs, _host_fs, worktree_id) =
            init_project_skill_test(cx).await;
        let mut local_skill = project_skill(worktree_id, "local-skill");
        local_skill.source = agent_skills::SkillSource::Global;
        let mut remote_skill = project_skill(worktree_id, "remote-skill");
        remote_skill.source = agent_skills::SkillSource::Global;
        // Stands in for a remote project; only its identity matters here.
        let project = settings_window
            .read_with(cx, |settings_window, cx| settings_window.active_project(cx))
            .expect("settings should have the original window's project");
        cx.update(|_window, cx| {
            cx.set_global(SkillIndex {
                global_skills: vec![local_skill],
                remote_global_skills: [(project.entity_id(), vec![remote_skill])]
                    .into_iter()
                    .collect(),
                project_skills: Vec::new(),
            });
        });

        settings_window.read_with(cx, |settings_window, cx| {
            let displayed_names = |remote_project| {
                crate::pages::displayed_skills(settings_window, remote_project, cx)
                    .into_iter()
                    .map(|skill| skill.name)
                    .collect::<Vec<_>>()
            };
            assert_eq!(displayed_names(None), ["local-skill"]);
            assert_eq!(displayed_names(Some(&project)), ["remote-skill"]);
        });
    }

    #[gpui::test]
    async fn test_project_skill_share_link_reads_through_project(cx: &mut gpui::TestAppContext) {
        let (settings_window, cx, _project_fs, _host_fs, worktree_id) =
            init_project_skill_test(cx).await;
        let skill = project_skill(worktree_id, "my-skill");

        settings_window
            .update(cx, |settings_window, cx| {
                crate::pages::copy_skill_share_link(&skill, None, settings_window, cx)
            })
            .await;

        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some(agent_skills::encode_skill_share_link("project copy"))
        );
        settings_window.read_with(cx, |settings_window, _| {
            assert_eq!(
                settings_window.last_copied_skill_directory_path,
                Some(skill.directory_path.clone())
            );
        });
    }

    #[gpui::test]
    async fn test_project_skill_delete_trashes_through_project(cx: &mut gpui::TestAppContext) {
        use fs::Fs as _;

        let (settings_window, cx, project_fs, host_fs, worktree_id) =
            init_project_skill_test(cx).await;
        let skill = project_skill(worktree_id, "my-skill");

        settings_window
            .update(cx, |settings_window, cx| {
                crate::pages::trash_skill(&skill, None, settings_window, cx)
            })
            .await;

        assert!(!project_fs.is_dir(&skill.directory_path).await);
        assert!(host_fs.is_dir(&skill.directory_path).await);
        settings_window.read_with(cx, |settings_window, _| {
            assert!(
                settings_window
                    .hidden_deleted_skills
                    .contains(&crate::pages::DeletedSkill::new(&skill, None))
            );
        });
    }

    #[gpui::test]
    async fn test_project_skill_share_link_skips_project_with_same_worktree_id(
        cx: &mut gpui::TestAppContext,
    ) {
        // Shares the project's worktree id but not its path, as a collab project can.
        let (settings_window, cx, _project_fs, host_fs, worktree_id) =
            init_project_skill_test(cx).await;
        host_fs
            .insert_tree(
                "/elsewhere",
                serde_json::json!({ ".agents": { "skills": { "my-skill": { "SKILL.md": "elsewhere copy" } } } }),
            )
            .await;
        let mut skill = project_skill(worktree_id, "my-skill");
        skill.directory_path = PathBuf::from("/elsewhere/.agents/skills/my-skill");
        skill.skill_file_path = skill.directory_path.join("SKILL.md");

        settings_window
            .update(cx, |settings_window, cx| {
                crate::pages::copy_skill_share_link(&skill, None, settings_window, cx)
            })
            .await;

        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some(agent_skills::encode_skill_share_link("elsewhere copy"))
        );
    }

    #[gpui::test]
    async fn test_project_skill_delete_failure_shows_skill_again(cx: &mut gpui::TestAppContext) {
        let (settings_window, cx, project_fs, _host_fs, worktree_id) =
            init_project_skill_test(cx).await;
        let skill = project_skill(worktree_id, "my-skill");
        project_fs.set_remove_dir_error(&skill.directory_path, "permission denied".into());

        settings_window
            .update(cx, |settings_window, cx| {
                crate::pages::trash_skill(&skill, None, settings_window, cx)
            })
            .await;

        settings_window.read_with(cx, |settings_window, _| {
            assert!(
                !settings_window
                    .hidden_deleted_skills
                    .contains(&crate::pages::DeletedSkill::new(&skill, None))
            );
        });
    }

    #[gpui::test]
    async fn test_project_skill_delete_keeps_already_deleted_skill_hidden(
        cx: &mut gpui::TestAppContext,
    ) {
        let (settings_window, cx, _project_fs, _host_fs, worktree_id) =
            init_project_skill_test(cx).await;
        let skill = project_skill(worktree_id, "deleted-outside-zed");

        settings_window
            .update(cx, |settings_window, cx| {
                crate::pages::trash_skill(&skill, None, settings_window, cx)
            })
            .await;

        settings_window.read_with(cx, |settings_window, _| {
            assert!(
                settings_window
                    .hidden_deleted_skills
                    .contains(&crate::pages::DeletedSkill::new(&skill, None))
            );
        });
    }

    #[gpui::test]
    async fn test_global_skill_delete_uses_the_rows_machine(cx: &mut gpui::TestAppContext) {
        use crate::pages::DeletedSkill;
        use fs::Fs as _;

        let (settings_window, cx, _project_fs, host_fs, worktree_id) =
            init_project_skill_test(cx).await;
        // This machine has a global skill at the same path as the remote's.
        let mut skill = project_skill(worktree_id, "my-skill");
        skill.source = agent_skills::SkillSource::Global;
        // Stands in for the remote project the row was rendered for. It has no
        // remote server, so deleting through it fails rather than reaching
        // this machine.
        let remote_project = settings_window
            .read_with(cx, |settings_window, cx| settings_window.active_project(cx))
            .expect("settings should have the original window's project");

        let trash_task = settings_window.update(cx, |settings_window, cx| {
            crate::pages::trash_skill(&skill, Some(remote_project.clone()), settings_window, cx)
        });
        settings_window.read_with(cx, |settings_window, _| {
            assert!(
                settings_window
                    .hidden_deleted_skills
                    .contains(&DeletedSkill::new(&skill, Some(remote_project.entity_id())))
            );
        });
        trash_task.await;
        assert!(
            host_fs.is_dir(&skill.directory_path).await,
            "a remote row's delete must not touch this machine's skill"
        );
        settings_window.read_with(cx, |settings_window, _| {
            assert!(
                settings_window.hidden_deleted_skills.is_empty(),
                "a failed delete shows the skill again"
            );
        });

        settings_window
            .update(cx, |settings_window, cx| {
                crate::pages::trash_skill(&skill, None, settings_window, cx)
            })
            .await;
        assert!(!host_fs.is_dir(&skill.directory_path).await);
    }

    #[gpui::test]
    async fn test_deleted_remote_global_skill_stays_hidden_only_on_its_machine(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::pages::DeletedSkill;

        let (settings_window, cx, _project_fs, _host_fs, worktree_id) =
            init_project_skill_test(cx).await;
        // The local and remote machines can have a skill at the same path.
        let mut skill = project_skill(worktree_id, "same-path-skill");
        skill.source = agent_skills::SkillSource::Global;
        // Stands in for a remote project; only its identity matters here.
        let project = settings_window
            .read_with(cx, |settings_window, cx| settings_window.active_project(cx))
            .expect("settings should have the original window's project");
        let deleted_skill = DeletedSkill::new(&skill, Some(project.entity_id()));
        settings_window.update(cx, |settings_window, _| {
            settings_window
                .hidden_deleted_skills
                .insert(deleted_skill.clone());
        });

        // An index update can arrive before the remote finishes deleting the skill.
        cx.update(|_window, cx| {
            cx.set_global(SkillIndex {
                global_skills: vec![skill.clone()],
                remote_global_skills: [(project.entity_id(), vec![skill.clone()])]
                    .into_iter()
                    .collect(),
                project_skills: Vec::new(),
            });
        });
        cx.run_until_parked();
        settings_window.read_with(cx, |settings_window, cx| {
            assert!(
                settings_window
                    .hidden_deleted_skills
                    .contains(&deleted_skill)
            );
            assert!(crate::pages::displayed_skills(settings_window, Some(&project), cx).is_empty());
            assert_eq!(
                crate::pages::displayed_skills(settings_window, None, cx).len(),
                1,
                "the local skill at the same path should stay visible"
            );
        });

        // Once the remote no longer lists it, the local copy doesn't keep it hidden.
        cx.update(|_window, cx| {
            cx.set_global(SkillIndex {
                global_skills: vec![skill.clone()],
                remote_global_skills: Default::default(),
                project_skills: Vec::new(),
            });
        });
        cx.run_until_parked();
        settings_window.read_with(cx, |settings_window, _| {
            assert!(
                !settings_window
                    .hidden_deleted_skills
                    .contains(&deleted_skill)
            );
        });
    }

    #[gpui::test]
    async fn test_open_skill_creator_navigates_to_sub_page(cx: &mut gpui::TestAppContext) {
        use project::Project;

        cx.update(|cx| {
            register_settings(cx);
        });

        let app_state = cx.update(|cx| {
            let app_state = AppState::test(cx);
            AppState::set_global(app_state.clone(), cx);
            app_state
        });

        app_state
            .fs
            .as_fake()
            .insert_tree("/project", serde_json::json!({ "main.rs": "fn main() {}" }))
            .await;

        let project = cx.update(|cx| {
            Project::local(
                app_state.client.clone(),
                app_state.managed_resources.clone(),
                app_state.user_store.clone(),
                app_state.languages.clone(),
                app_state.fs.clone(),
                None,
                project::LocalProjectFlags::default(),
                cx,
            )
        });
        project
            .update(cx, |project, cx| {
                project.find_or_create_worktree("/project", true, cx)
            })
            .await
            .expect("Failed to create worktree");

        let (_multi_workspace, cx) = cx.add_window_view(|window, cx| {
            let workspace = cx.new(|cx| {
                Workspace::new(
                    Default::default(),
                    project.clone(),
                    app_state.clone(),
                    window,
                    cx,
                )
            });
            MultiWorkspace::new(workspace, window, cx)
        });
        let workspace_handle = cx.window_handle().downcast::<MultiWorkspace>().unwrap();

        cx.run_until_parked();

        let (settings_window, cx) = cx
            .add_window_view(|window, cx| SettingsWindow::new(Some(workspace_handle), window, cx));

        cx.run_until_parked();

        settings_window.update_in(cx, |settings_window, window, cx| {
            settings_window.navigate_to_skill_creator(
                pages::SkillCreatorOpenMode::Form,
                window,
                cx,
            );
        });

        cx.run_until_parked();

        settings_window.read_with(cx, |settings_window, _| {
            let titles: Vec<_> = settings_window
                .sub_page_stack
                .iter()
                .map(|sub_page| sub_page.link.title.to_string())
                .collect();
            assert_eq!(
                titles,
                ["Skills", "Create Skill"],
                "skill creator should be pushed on top of the skills page"
            );
            assert!(
                settings_window.skill_creator_page().is_some(),
                "skill creator page state should exist"
            );
        });
    }

    #[gpui::test]
    async fn test_open_skill_creator_action_opens_settings_window_at_sub_page(
        cx: &mut gpui::TestAppContext,
    ) {
        use project::Project;

        cx.update(|cx| {
            register_settings(cx);
            release_channel::init("0.0.0".parse().unwrap(), cx);
            crate::init(cx);
        });

        let app_state = cx.update(|cx| {
            let app_state = AppState::test(cx);
            AppState::set_global(app_state.clone(), cx);
            app_state
        });

        app_state
            .fs
            .as_fake()
            .insert_tree("/project", serde_json::json!({ "main.rs": "fn main() {}" }))
            .await;

        let project = cx.update(|cx| {
            Project::local(
                app_state.client.clone(),
                app_state.managed_resources.clone(),
                app_state.user_store.clone(),
                app_state.languages.clone(),
                app_state.fs.clone(),
                None,
                project::LocalProjectFlags::default(),
                cx,
            )
        });
        project
            .update(cx, |project, cx| {
                project.find_or_create_worktree("/project", true, cx)
            })
            .await
            .expect("Failed to create worktree");

        let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
            let workspace = cx.new(|cx| {
                Workspace::new(
                    Default::default(),
                    project.clone(),
                    app_state.clone(),
                    window,
                    cx,
                )
            });
            MultiWorkspace::new(workspace, window, cx)
        });

        cx.run_until_parked();

        // Dispatch the action the way the command palette does: on the
        // workspace window.
        multi_workspace.update_in(cx, |_multi_workspace, window, cx| {
            window.dispatch_action(Box::new(zed_actions::assistant::OpenSkillCreator), cx);
        });

        cx.run_until_parked();

        let settings_window = cx
            .update(|_, cx| {
                cx.windows()
                    .into_iter()
                    .find_map(|window| window.downcast::<SettingsWindow>())
            })
            .expect("dispatching agent::OpenSkillCreator should open the settings window");

        settings_window
            .read_with(cx, |settings_window, _| {
                let titles: Vec<_> = settings_window
                    .sub_page_stack
                    .iter()
                    .map(|sub_page| sub_page.link.title.to_string())
                    .collect();
                assert_eq!(
                    titles,
                    ["Skills", "Create Skill"],
                    "skill creator should be pushed on top of the skills page"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    fn test_llm_provider_authentication_and_settings_retry(cx: &mut gpui::TestAppContext) {
        let url = "https://settings-provider.example/v1";
        let credentials = Arc::new(FakeCredentialsProvider::default());
        let release = credentials.defer_read(url);
        let provider = cx.update(|cx| {
            register_settings(cx);
            let app_state = AppState::test(cx);
            AppState::set_global(app_state.clone(), cx);
            let settings = r#"{"language_models":{"openai_compatible":{
                "settings-retry":{"api_url":"https://settings-provider.example/v1",
                "available_models":[]}
            }}}"#;
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store
                    .set_user_settings(settings, cx)
                    .expect("provider settings");
            });
            let provider = Arc::new(OpenAiCompatibleLanguageModelProvider::new(
                Arc::from("settings-retry"),
                app_state.client.http_client(),
                credentials.clone(),
                cx,
            ));
            let env_var = EnvVar {
                name: SharedString::from("TEST_SETTINGS_API_KEY"),
                value: None,
            };
            let state = provider.observable_entity().expect("provider state");
            state.update(cx, |state, _| {
                state.api_key_state = ApiKeyState::new(SharedString::from(url), env_var);
            });
            LanguageModelRegistry::global(cx).update(cx, |registry, cx| {
                registry.register_provider(provider.clone(), cx);
                registry.authenticate_providers(cx);
            });
            provider
        });
        let (settings_window, cx) =
            cx.add_window_view(|window, cx| SettingsWindow::new(None, window, cx));
        cx.run_until_parked();
        for release in [None, Some(release)] {
            if let Some(release) = release {
                release.send(()).expect("authentication remains live");
                cx.run_until_parked();
            }
            cx.cx.update(|cx| {
                LanguageModelRegistry::global(cx).update(cx, |registry, cx| {
                    registry.register_provider(provider.clone(), cx);
                    registry.authenticate_providers(cx);
                    registry.authenticate_providers(cx);
                });
            });
            cx.run_until_parked();
            credentials.assert_reads(&[url]);
        }
        cx.cx
            .update(|cx| open_settings_editor(Some("llm_providers"), None, None, cx));
        cx.run_until_parked();
        credentials.assert_reads(&[url; 2]);
        settings_window.update(cx, |_, cx| cx.notify());
        cx.draw(
            point(px(0.), px(0.)),
            gpui::size(px(1000.), px(700.)),
            |_, _| settings_window.clone().into_any_element(),
        );
        cx.run_until_parked();
        credentials.assert_reads(&[url; 2]);
    }

    fn settings_window_with_items(
        items: Vec<SettingsPageItem>,
        window: &mut Window,
        cx: &mut Context<SettingsWindow>,
    ) -> SettingsWindow {
        let mut settings_window = SettingsWindow::test(window, cx);
        settings_window.pages[0].items = items.into_boxed_slice();
        settings_window.build_filter_table();
        settings_window.build_navbar(cx);
        settings_window.navbar_entries[0].expanded = true;
        settings_window.build_content_handles(window, cx);
        settings_window.list_state =
            ListState::new(0, gpui::ListAlignment::Top, px(0.)).measure_all();
        settings_window.reset_list_state();
        settings_window
    }

    fn test_action_link(title: &'static str, description: Option<String>) -> SettingsPageItem {
        SettingsPageItem::ActionLink(ActionLink {
            title: SharedString::from(title),
            description: description.map(SharedString::from),
            button_text: SharedString::from("Change"),
            on_click: Arc::new(|_, _, _| {}),
            files: USER,
        })
    }

    fn draw_settings_page(
        view: &Entity<TestSettingsPage>,
        width: Pixels,
        content_height: Pixels,
        cx: &mut gpui::VisualTestContext,
    ) {
        cx.draw(
            point(px(0.), px(0.)),
            gpui::size(width, content_height + px(40.)),
            |_, _| view.clone().into_any_element(),
        );
    }

    struct TestSettingsPage(Entity<SettingsWindow>);

    impl Render for TestSettingsPage {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            v_flex()
                .size_full()
                .child(div().h(px(40.)).flex_shrink_0())
                .child(div().flex_1().min_h_0().size_full().child(self.0.update(
                    cx,
                    |settings_window, cx| {
                        settings_window
                            .render_current_page_items(window, cx)
                            .into_any_element()
                    },
                )))
        }
    }
}

#[cfg(test)]
mod project_settings_update_tests {
    use super::*;
    use crate::changes::{ProjectSettingsTarget, ProjectSettingsUpdateEntry};
    use fs::{FakeFs, Fs as _};
    use gpui::TestAppContext;
    use project::Project;
    use project::trusted_worktrees::{self, PathTrust, TrustedWorktrees};
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TestSetup {
        fs: Arc<FakeFs>,
        project: Entity<Project>,
        worktree_id: WorktreeId,
        worktree: WeakEntity<Worktree>,
        project_path: ProjectPath,
    }

    async fn init_test(cx: &mut TestAppContext, initial_settings: Option<&str>) -> TestSetup {
        cx.update(|cx| {
            let store = settings::SettingsStore::test(cx);
            cx.set_global(store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            menu::init();
            let queue = ProjectSettingsUpdateQueue::new(cx);
            cx.set_global(queue);
        });

        let fs = FakeFs::new(cx.executor());
        let tree = if let Some(settings_content) = initial_settings {
            json!({
                ".zed": {
                    "settings.json": settings_content
                },
                "src": { "main.rs": "" }
            })
        } else {
            json!({ "src": { "main.rs": "" } })
        };
        fs.insert_tree("/project", tree).await;

        cx.update(|cx| trusted_worktrees::init(Default::default(), cx));
        let project =
            Project::test_with_worktree_trust(fs.clone(), ["/project".as_ref()], cx).await;

        let (worktree_id, worktree) = project.read_with(cx, |project, cx| {
            let worktree = project.worktrees(cx).next().unwrap();
            (worktree.read(cx).id(), worktree.downgrade())
        });

        let rel_path: Arc<RelPath> = RelPath::from_unix_str(".zed/settings.json")
            .expect("valid path")
            .into_arc();
        let project_path = ProjectPath {
            worktree_id,
            path: rel_path,
        };

        project.update(cx, |project, cx| {
            TrustedWorktrees::try_get_global(cx)
                .expect("trust store")
                .update(cx, |trust, cx| {
                    trust.trust(
                        &project.worktree_store(),
                        [PathTrust::Worktree(worktree_id)].into_iter().collect(),
                        cx,
                    );
                });
        });
        cx.run_until_parked();
        TestSetup {
            fs,
            project,
            worktree_id,
            worktree,
            project_path,
        }
    }

    impl TestSetup {
        fn entry(
            &self,
            cx: &TestAppContext,
            update: impl FnOnce(&mut SettingsContent, &App) + 'static,
        ) -> ProjectSettingsUpdateEntry {
            ProjectSettingsUpdateEntry {
                target: ProjectSettingsTarget {
                    path: self.project_path.clone(),
                    project: self.project.downgrade(),
                    worktree: self.worktree.clone(),
                    access: self.project.read_with(cx, |project, cx| {
                        ProjectSettingsTarget::grant(project, self.worktree_id, cx)
                    }),
                },
                update: Box::new(move |text, cx| {
                    SettingsStore::global(cx)
                        .new_text_for_update(text.to_owned(), |content| update(content, cx))
                }),
            }
        }
    }

    #[gpui::test]
    async fn test_creates_settings_file_if_missing(cx: &mut TestAppContext) {
        let setup = init_test(cx, None).await;

        let entry = setup.entry(cx, |content, _cx| {
            content.project.all_languages.defaults.tab_size = Some(NonZeroU32::new(4).unwrap());
        });
        let saved = cx.update(|cx| ProjectSettingsUpdateQueue::enqueue(cx, entry));
        assert!(saved.await.expect("queue receipt").is_ok());
        cx.executor().run_until_parked();

        let buffer_store = setup
            .project
            .read_with(cx, |project, _| project.buffer_store().clone());
        let buffer = buffer_store
            .update(cx, |store, cx| store.open_buffer(setup.project_path, cx))
            .await
            .expect("buffer should exist");

        let text = buffer.read_with(cx, |buffer, _| buffer.text());
        assert!(
            text.contains("\"tab_size\": 4"),
            "Expected tab_size setting in: {}",
            text
        );
    }

    #[gpui::test]
    async fn test_updates_existing_settings_file(cx: &mut TestAppContext) {
        let setup = init_test(cx, Some(r#"{ "tab_size": 2 }"#)).await;

        let entry = setup.entry(cx, |content, _cx| {
            content.project.all_languages.defaults.tab_size = Some(NonZeroU32::new(8).unwrap());
        });
        let saved = cx.update(|cx| ProjectSettingsUpdateQueue::enqueue(cx, entry));
        assert!(saved.await.expect("queue receipt").is_ok());
        cx.executor().run_until_parked();

        let buffer_store = setup
            .project
            .read_with(cx, |project, _| project.buffer_store().clone());
        let buffer = buffer_store
            .update(cx, |store, cx| store.open_buffer(setup.project_path, cx))
            .await
            .expect("buffer should exist");

        let text = buffer.read_with(cx, |buffer, _| buffer.text());
        assert!(
            text.contains("\"tab_size\": 8"),
            "Expected updated tab_size in: {}",
            text
        );
    }

    #[gpui::test]
    async fn test_updates_are_serialized(cx: &mut TestAppContext) {
        let setup = init_test(cx, Some("{}")).await;

        let update_order = Arc::new(std::sync::Mutex::new(Vec::new()));

        let mut receipts = Vec::new();
        for i in 1..=3 {
            let update_order = update_order.clone();
            let entry = setup.entry(cx, move |content, _cx| {
                update_order.lock().unwrap().push(i);
                content.project.all_languages.defaults.tab_size = Some(NonZeroU32::new(i).unwrap());
            });
            receipts.push(cx.update(|cx| ProjectSettingsUpdateQueue::enqueue(cx, entry)));
        }

        cx.executor().run_until_parked();

        for receipt in receipts {
            receipt.await.expect("queue receipt").expect("saved");
        }
        let order = update_order.lock().unwrap().clone();
        assert_eq!(order, vec![1, 2, 3], "Updates should be processed in order");

        let buffer_store = setup
            .project
            .read_with(cx, |project, _| project.buffer_store().clone());
        let buffer = buffer_store
            .update(cx, |store, cx| store.open_buffer(setup.project_path, cx))
            .await
            .expect("buffer should exist");

        let text = buffer.read_with(cx, |buffer, _| buffer.text());
        assert!(
            text.contains("\"tab_size\": 3"),
            "Final tab_size should be 3: {}",
            text
        );
    }

    #[gpui::test]
    async fn test_queue_continues_after_failure(cx: &mut TestAppContext) {
        let setup = init_test(cx, Some("{}")).await;

        let successful_updates = Arc::new(AtomicUsize::new(0));
        let mut receipts = Vec::new();

        {
            let successful_updates = successful_updates.clone();
            let entry = setup.entry(cx, move |content, _cx| {
                successful_updates.fetch_add(1, Ordering::SeqCst);
                content.project.all_languages.defaults.tab_size = Some(NonZeroU32::new(2).unwrap());
            });
            receipts.push(cx.update(|cx| ProjectSettingsUpdateQueue::enqueue(cx, entry)));
        }

        {
            let mut entry = setup.entry(cx, |content, _cx| {
                content.project.all_languages.defaults.tab_size =
                    Some(NonZeroU32::new(99).unwrap());
            });
            entry.target.project = WeakEntity::new_invalid();
            receipts.push(cx.update(|cx| ProjectSettingsUpdateQueue::enqueue(cx, entry)));
        }

        {
            let successful_updates = successful_updates.clone();
            let entry = setup.entry(cx, move |content, _cx| {
                successful_updates.fetch_add(1, Ordering::SeqCst);
                content.project.all_languages.defaults.tab_size = Some(NonZeroU32::new(4).unwrap());
            });
            receipts.push(cx.update(|cx| ProjectSettingsUpdateQueue::enqueue(cx, entry)));
        }

        for (index, receipt) in receipts.into_iter().enumerate() {
            assert_eq!(receipt.await.expect("queue receipt").is_ok(), index != 1);
        }
        cx.executor().run_until_parked();

        assert_eq!(
            successful_updates.load(Ordering::SeqCst),
            2,
            "Two updates should have succeeded despite middle failure"
        );

        let buffer_store = setup
            .project
            .read_with(cx, |project, _| project.buffer_store().clone());
        let buffer = buffer_store
            .update(cx, |store, cx| store.open_buffer(setup.project_path, cx))
            .await
            .expect("buffer should exist");

        let text = buffer.read_with(cx, |buffer, _| buffer.text());
        assert!(
            text.contains("\"tab_size\": 4"),
            "Final tab_size should be 4 (third update): {}",
            text
        );
    }

    #[gpui::test]
    async fn test_handles_dropped_worktree(cx: &mut TestAppContext) {
        let setup = init_test(cx, Some("{}")).await;

        let mut entry = setup.entry(cx, |content, _cx| {
            content.project.all_languages.defaults.tab_size = Some(NonZeroU32::new(99).unwrap());
        });
        entry.target.worktree = WeakEntity::new_invalid();
        let saved = cx.update(|cx| ProjectSettingsUpdateQueue::enqueue(cx, entry));
        assert!(saved.await.expect("queue receipt").is_err());
        cx.executor().run_until_parked();

        let file_content = setup
            .fs
            .load("/project/.zed/settings.json".as_ref())
            .await
            .unwrap();
        assert_eq!(
            file_content, "{}",
            "File should be unchanged when worktree is dropped"
        );
    }

    #[gpui::test]
    async fn project_settings_expired_or_cancelled_save_does_not_create_a_file(
        cx: &mut TestAppContext,
    ) {
        let setup = init_test(cx, None).await;
        let path = std::path::Path::new("/project/.zed/settings.json");
        let update = |content: &mut SettingsContent, _: &App| {
            content.project.all_languages.defaults.tab_size = NonZeroU32::new(3);
        };
        let stale = setup.entry(cx, update);
        setup.project.update(cx, |project, cx| {
            let store = project.worktree_store();
            TrustedWorktrees::try_get_global(cx)
                .expect("trust")
                .update(cx, |trust, cx| {
                    trust.restrict(
                        store.downgrade(),
                        [PathTrust::Worktree(setup.worktree_id)]
                            .into_iter()
                            .collect(),
                        cx,
                    );
                    trust.trust(
                        &store,
                        [PathTrust::Worktree(setup.worktree_id)]
                            .into_iter()
                            .collect(),
                        cx,
                    );
                });
        });
        let receipt = cx.update(|cx| ProjectSettingsUpdateQueue::enqueue(cx, stale));
        assert!(receipt.await.expect("receipt").is_err());
        let cancelled = setup.entry(cx, update);
        cx.update(|cx| drop(ProjectSettingsUpdateQueue::enqueue(cx, cancelled)));
        cx.run_until_parked();
        assert!(!setup.fs.is_file(path).await);
        assert_eq!(setup.fs.write_count_for_path(path), 0);
    }

    #[gpui::test]
    async fn project_settings_malformed_json_is_not_saved(cx: &mut TestAppContext) {
        let setup = init_test(cx, Some("{ invalid")).await;
        let path = std::path::Path::new("/project/.zed/settings.json");
        let before = setup.fs.write_count_for_path(path);
        let entry = setup.entry(cx, |content, _| {
            content.project.all_languages.defaults.tab_size = NonZeroU32::new(7);
        });
        let saved = cx.update(|cx| ProjectSettingsUpdateQueue::enqueue(cx, entry));
        assert!(saved.await.expect("queue receipt").is_err());
        cx.executor().run_until_parked();
        assert_eq!(setup.fs.write_count_for_path(path), before);
        assert_eq!(setup.fs.load(path).await.expect("settings"), "{ invalid");
    }

    #[gpui::test]
    async fn project_settings_reject_stale_clean_buffers_before_the_watcher_fires(
        cx: &mut TestAppContext,
    ) {
        for original in [Some(r#"{"tab_size":2}"#), None] {
            let setup = init_test(cx, original).await;
            let path = std::path::Path::new("/project/.zed/settings.json");
            let store = setup
                .project
                .read_with(cx, |project, _| project.buffer_store().clone());
            let buffer = store
                .update(cx, |store, cx| {
                    store.open_buffer(setup.project_path.clone(), cx)
                })
                .await
                .expect("open settings");
            cx.run_until_parked();
            setup.fs.pause_events();
            let external = r#"{"tab_size":8, "external_note":"keep this"}"#;
            setup
                .fs
                .create_dir(path.parent().expect("directory"))
                .await
                .expect("settings directory");
            setup
                .fs
                .insert_file(path, external.as_bytes().to_vec())
                .await;
            let before = setup.fs.write_count_for_path(path);
            for tab_size in [2, 4] {
                let entry = setup.entry(cx, move |content, _| {
                    content.project.all_languages.defaults.tab_size = NonZeroU32::new(tab_size)
                });
                let result = cx
                    .update(|cx| ProjectSettingsUpdateQueue::enqueue(cx, entry))
                    .await
                    .expect("queue receipt");
                assert!(
                    result.is_err(),
                    "stale clean settings must not be reported as applied"
                );
                assert_eq!(setup.fs.load(path).await.expect("disk"), external);
                assert_eq!(setup.fs.write_count_for_path(path), before);
                buffer.read_with(cx, |buffer, _| {
                    assert_eq!(buffer.text(), original.unwrap_or_default());
                    assert!(!buffer.has_unsaved_edits());
                });
            }
            setup.fs.unpause_events_and_flush();
            cx.run_until_parked();
        }
    }

    #[gpui::test]
    async fn project_settings_does_not_replace_an_unsaved_conflict(cx: &mut TestAppContext) {
        let setup = init_test(cx, Some(r#"{ "tab_size": 2 }"#)).await;

        let buffer_store = setup
            .project
            .read_with(cx, |project, _| project.buffer_store().clone());
        let buffer = buffer_store
            .update(cx, |store, cx| {
                store.open_buffer(setup.project_path.clone(), cx)
            })
            .await
            .expect("buffer should exist");

        buffer.update(cx, |buffer, cx| {
            buffer.edit([(0..0, "// comment\n")], None, cx);
        });

        let has_unsaved_edits = buffer.read_with(cx, |buffer, _| buffer.has_unsaved_edits());
        assert!(has_unsaved_edits, "Buffer should have unsaved edits");

        setup
            .fs
            .save(
                "/project/.zed/settings.json".as_ref(),
                &r#"{ "tab_size": 99 }"#.into(),
                Default::default(),
            )
            .await
            .expect("save should succeed");

        cx.executor().run_until_parked();

        let has_conflict = buffer.read_with(cx, |buffer, _| buffer.has_conflict());
        assert!(
            has_conflict,
            "Buffer should have conflict after external modification"
        );

        let entry = setup.entry(cx, |content, _cx| {
            content.project.all_languages.defaults.tab_size = Some(NonZeroU32::new(4).unwrap());
        });
        let saved = cx.update(|cx| ProjectSettingsUpdateQueue::enqueue(cx, entry));
        assert!(saved.await.expect("queue receipt").is_err());
        cx.executor().run_until_parked();

        let text = buffer.read_with(cx, |buffer, _| buffer.text());
        assert_eq!(text, "// comment\n{ \"tab_size\": 2 }");
        assert!(buffer.read_with(cx, |buffer, _| buffer.has_conflict()
            && buffer.has_unsaved_edits()));
        assert_eq!(
            setup
                .fs
                .load("/project/.zed/settings.json".as_ref())
                .await
                .expect("disk contents"),
            r#"{ "tab_size": 99 }"#
        );
    }
}
