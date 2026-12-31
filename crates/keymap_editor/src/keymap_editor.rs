use std::{
    cmp::{self},
    ops::{Not as _, Range},
    rc::Rc,
    sync::Arc,
    time::Duration,
};

mod action_completion_provider;
mod ui_components;

use anyhow::{Context as _, anyhow};
use collections::{HashMap, HashSet};
use editor::{CompletionProvider, Editor, EditorEvent, EditorMode, SizingBehavior};
use fs::Fs;
use fuzzy::{StringMatch, StringMatchCandidate};
use gpui::{
    Action, AppContext as _, AsyncApp, ClickEvent, Context, DismissEvent, Entity, EventEmitter,
    FocusHandle, Focusable, Global, IsZero,
    KeyBindingContextPredicate::{And, Descendant, Equal, Identifier, Not, NotEqual, Or},
    KeyContext, KeybindingKeystroke, MouseButton, PlatformKeyboardMapper, Point, ScrollEvent,
    ScrollStrategy, Stateful, StyledText, Subscription, Task, TextStyleRefinement, WeakEntity,
    actions, anchored, deferred, div,
};
use language::{Language, LanguageConfig, ToOffset as _};

use notifications::status_toast::StatusToast;
use project::{CompletionDisplayOptions, Project};
use settings::{KeybindSource, KeymapFile, Settings as _, SettingsAssets, infer_json_indent_size};
use ui::{
    ActiveTheme as _, App, Banner, BorrowAppContext, ColumnWidthConfig, ContextMenu,
    IconButtonShape, IconPosition, Indicator, Modal, ModalFooter, ModalHeader, ParentElement as _,
    PopoverMenu, RedistributableColumnsState, Render, Section, SharedString, Styled as _, Table,
    TableInteractionState, TableResizeBehavior, Tooltip, Window, prelude::*,
};
use ui_input::InputField;
use util::ResultExt;
use workspace::{
    Item, ModalView, SerializableItem, Workspace, notifications::NotifyTaskExt as _,
    register_serializable_item, with_active_or_new_workspace,
};

pub use ui_components::*;
use zed_actions::{ChangeKeybinding, OpenKeymap};

use crate::{
    action_completion_provider::ActionCompletionProvider,
    persistence::KeybindingEditorDb,
    ui_components::keystroke_input::{
        ClearKeystrokes, KeystrokeInput, StartRecording, StopRecording,
    },
};

const COLS: usize = 5;

actions!(
    keymap_editor,
    [
        /// Edits the selected key binding.
        EditBinding,
        /// Creates a new key binding for the selected action.
        CreateBinding,
        /// Creates a new key binding from scratch, prompting for the action.
        OpenCreateKeybindingModal,
        /// Deletes the selected key binding.
        DeleteBinding,
        /// Copies the action name to clipboard.
        CopyAction,
        /// Copies the context predicate to clipboard.
        CopyContext,
        /// Toggles Conflict Filtering
        ToggleConflictFilter,
        /// Toggles whether NoAction bindings are shown
        ToggleNoActionBindings,
        /// Toggle Keystroke search
        ToggleKeystrokeSearch,
        /// Toggles exact matching for keystroke search
        ToggleExactKeystrokeMatching,
        /// Shows matching keystrokes for the currently selected binding
        ShowMatchingKeybinds
    ]
);

pub fn init(cx: &mut App) {
    let keymap_event_channel = KeymapEventChannel::new();
    cx.set_global(keymap_event_channel);

    fn open_keymap_editor(
        request: Option<ChangeKeybinding>,
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let existing = workspace
            .active_pane()
            .read(cx)
            .items()
            .find_map(|item| item.downcast::<KeymapEditor>());

        let keymap_editor = if let Some(existing) = existing {
            workspace.activate_item(&existing, true, true, window, cx);
            existing
        } else {
            let keymap_editor = cx.new(|cx| KeymapEditor::new(workspace.weak_handle(), window, cx));
            workspace.add_item_to_active_pane(
                Box::new(keymap_editor.clone()),
                None,
                true,
                window,
                cx,
            );
            keymap_editor
        };

        if let Some(request) = request {
            keymap_editor.update(cx, |editor, cx| editor.request_binding(request, window, cx));
        }
    }

    cx.on_action(|_: &OpenKeymap, cx| {
        with_active_or_new_workspace(cx, |workspace, window, cx| {
            open_keymap_editor(None, workspace, window, cx);
        });
    });

    cx.observe_new(|workspace: &mut Workspace, _window, _cx| {
        workspace.register_action(|workspace, _: &OpenKeymap, window, cx| {
            open_keymap_editor(None, workspace, window, cx);
        });
        workspace.register_action(|workspace, action: &ChangeKeybinding, window, cx| {
            open_keymap_editor(Some(action.clone()), workspace, window, cx);
        });
    })
    .detach();

    register_serializable_item::<KeymapEditor>(cx);
}

pub struct KeymapEventChannel {}

impl Global for KeymapEventChannel {}

#[cfg(feature = "test-support")]
pub struct KeymapTestState {
    pub compact: bool,
    pub query: String,
    pub keys: Vec<KeybindingKeystroke>,
    pub rows: Vec<(&'static str, Option<KeybindSource>)>,
    pub selected: Option<&'static str>,
    pub editing: Option<&'static str>,
    pub draft: Vec<KeybindingKeystroke>,
}

#[cfg(feature = "test-support")]
pub fn test_state(workspace: &Workspace, cx: &App) -> Option<KeymapTestState> {
    let active = workspace.active_item_as::<KeymapEditor>(cx)?;
    let editor = active.read(cx);
    let modal = workspace.active_modal::<KeybindingEditorModal>(cx);
    let modal = modal.as_ref().map(|modal| modal.read(cx));
    let rows = editor
        .matches
        .iter()
        .map(|candidate| {
            let binding = editor.keybindings.get(candidate.candidate_id)?;
            Some((binding.action().name, binding.keybind_source()))
        })
        .collect::<Option<Vec<_>>>()?;
    Some(KeymapTestState {
        compact: editor.compact,
        query: editor.current_action_query(cx),
        keys: editor.current_keystroke_query(cx),
        rows,
        selected: editor
            .selected_binding()
            .map(|binding| binding.action().name),
        editing: modal.map(|modal| modal.editing_keybind.action().name),
        draft: modal
            .map(|modal| modal.keybind_editor.read(cx).keystrokes().to_vec())
            .unwrap_or_default(),
    })
}

impl KeymapEventChannel {
    fn new() -> Self {
        Self {}
    }

    pub fn trigger_keymap_changed(cx: &mut App) {
        let Some(_event_channel) = cx.try_global::<Self>() else {
            // don't panic if no global defined. This usually happens in tests
            return;
        };
        cx.update_global(|_event_channel: &mut Self, _| {
            /* triggers observers in KeymapEditors */
        });
    }
}

#[derive(Default, PartialEq, Copy, Clone)]
enum SearchMode {
    #[default]
    Normal,
    KeyStroke {
        exact_match: bool,
    },
}

impl SearchMode {
    fn invert(&self) -> Self {
        match self {
            SearchMode::Normal => SearchMode::KeyStroke { exact_match: true },
            SearchMode::KeyStroke { .. } => SearchMode::Normal,
        }
    }

    fn exact_match(&self) -> bool {
        match self {
            SearchMode::Normal => false,
            SearchMode::KeyStroke { exact_match } => *exact_match,
        }
    }
}

#[derive(Default, PartialEq, Copy, Clone)]
enum FilterState {
    #[default]
    All,
    Conflicts,
}

impl FilterState {
    fn invert(&self) -> Self {
        match self {
            FilterState::All => FilterState::Conflicts,
            FilterState::Conflicts => FilterState::All,
        }
    }
}

#[derive(Default, PartialEq, Eq, Copy, Clone)]
struct SourceFilters {
    user: bool,
    defaults: bool,
    vim_defaults: bool,
}

impl SourceFilters {
    const ALL: Self = Self {
        user: true,
        defaults: true,
        vim_defaults: true,
    };

    fn allows(&self, source: Option<KeybindSource>) -> bool {
        match source {
            Some(KeybindSource::User) => self.user,
            Some(KeybindSource::Vim) => self.vim_defaults,
            Some(KeybindSource::Default | KeybindSource::Unknown) | None => self.defaults,
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq, Clone, Hash)]
struct ActionMapping {
    keystrokes: Rc<[KeybindingKeystroke]>,
    context: Option<SharedString>,
}

#[derive(Debug)]
struct KeybindConflict {
    first_conflict_index: usize,
    remaining_conflict_amount: usize,
}

#[derive(Clone, Copy, PartialEq)]
struct ConflictOrigin {
    override_source: KeybindSource,
    overridden_source: Option<KeybindSource>,
    index: usize,
}

impl ConflictOrigin {
    fn new(source: KeybindSource, index: usize) -> Self {
        Self {
            override_source: source,
            index,
            overridden_source: None,
        }
    }

    fn with_overridden_source(self, source: KeybindSource) -> Self {
        Self {
            overridden_source: Some(source),
            ..self
        }
    }

    fn get_conflict_with(&self, other: &Self) -> Option<Self> {
        if self.override_source == KeybindSource::User
            && other.override_source == KeybindSource::User
        {
            Some(
                Self::new(KeybindSource::User, other.index)
                    .with_overridden_source(self.override_source),
            )
        } else if self.override_source > other.override_source {
            Some(other.with_overridden_source(self.override_source))
        } else {
            None
        }
    }

    fn is_user_keybind_conflict(&self) -> bool {
        self.override_source == KeybindSource::User
            && self.overridden_source == Some(KeybindSource::User)
    }
}

#[derive(Default)]
struct ConflictState {
    conflicts: Vec<Option<ConflictOrigin>>,
    keybind_mapping: ConflictKeybindMapping,
    has_user_conflicts: bool,
}

type ConflictKeybindMapping = HashMap<
    Rc<[KeybindingKeystroke]>,
    Vec<(
        Option<gpui::KeyBindingContextPredicate>,
        Vec<ConflictOrigin>,
    )>,
>;

impl ConflictState {
    fn new(key_bindings: &[ProcessedBinding]) -> Self {
        let mut action_keybind_mapping = ConflictKeybindMapping::default();

        let mut largest_index = 0;
        for (index, binding) in key_bindings
            .iter()
            .enumerate()
            .flat_map(|(index, binding)| Some(index).zip(binding.keybind_information()))
        {
            let mapping = binding.get_action_mapping();
            let predicate = mapping
                .context
                .and_then(|ctx| gpui::KeyBindingContextPredicate::parse(&ctx).ok());
            let entry = action_keybind_mapping
                .entry(mapping.keystrokes)
                .or_default();
            let origin = ConflictOrigin::new(binding.source, index);
            if let Some((_, origins)) =
                entry
                    .iter_mut()
                    .find(|(other_predicate, _)| match (&predicate, other_predicate) {
                        (None, None) => true,
                        (Some(a), Some(b)) => normalized_ctx_eq(a, b),
                        _ => false,
                    })
            {
                origins.push(origin);
            } else {
                entry.push((predicate, vec![origin]));
            }
            largest_index = index;
        }

        let mut conflicts = vec![None; largest_index + 1];
        let mut has_user_conflicts = false;

        for entries in action_keybind_mapping.values_mut() {
            for (_, indices) in entries.iter_mut() {
                indices.sort_unstable_by_key(|origin| origin.override_source);
                let Some((fst, snd)) = indices.get(0).zip(indices.get(1)) else {
                    continue;
                };

                for origin in indices.iter() {
                    conflicts[origin.index] =
                        origin.get_conflict_with(if origin == fst { snd } else { fst })
                }

                has_user_conflicts |= fst.override_source == KeybindSource::User
                    && snd.override_source == KeybindSource::User;
            }
        }

        Self {
            conflicts,
            keybind_mapping: action_keybind_mapping,
            has_user_conflicts,
        }
    }

    fn conflicting_indices_for_mapping(
        &self,
        action_mapping: &ActionMapping,
        keybind_idx: Option<usize>,
    ) -> Option<KeybindConflict> {
        let ActionMapping {
            keystrokes,
            context,
        } = action_mapping;
        let predicate = context
            .as_deref()
            .and_then(|ctx| gpui::KeyBindingContextPredicate::parse(&ctx).ok());
        self.keybind_mapping.get(keystrokes).and_then(|entries| {
            entries
                .iter()
                .find_map(|(other_predicate, indices)| {
                    match (&predicate, other_predicate) {
                        (None, None) => true,
                        (Some(pred), Some(other)) => normalized_ctx_eq(pred, other),
                        _ => false,
                    }
                    .then_some(indices)
                })
                .and_then(|indices| {
                    let mut indices = indices
                        .iter()
                        .filter(|&conflict| Some(conflict.index) != keybind_idx);
                    indices.next().map(|origin| KeybindConflict {
                        first_conflict_index: origin.index,
                        remaining_conflict_amount: indices.count(),
                    })
                })
        })
    }

    fn conflict_for_idx(&self, idx: usize) -> Option<ConflictOrigin> {
        self.conflicts.get(idx).copied().flatten()
    }

    fn has_user_conflict(&self, candidate_idx: usize) -> bool {
        self.conflict_for_idx(candidate_idx)
            .is_some_and(|conflict| conflict.is_user_keybind_conflict())
    }

    fn any_user_binding_conflicts(&self) -> bool {
        self.has_user_conflicts
    }
}

struct KeymapEditor {
    workspace: WeakEntity<Workspace>,
    focus_handle: FocusHandle,
    _keymap_subscription: Subscription,
    reload_task: Option<Task<()>>,
    match_task: Option<Task<()>>,
    pending_change: Option<ChangeKeybinding>,
    results_revision: u64,
    keybindings: Vec<ProcessedBinding>,
    keybinding_conflict_state: ConflictState,
    filter_state: FilterState,
    source_filters: SourceFilters,
    show_no_action_bindings: bool,
    search_mode: SearchMode,
    search_query_debounce: Option<Task<()>>,
    // corresponds 1 to 1 with keybindings
    string_match_candidates: Arc<Vec<StringMatchCandidate>>,
    matches: Vec<StringMatch>,
    table_interaction_state: Entity<TableInteractionState>,
    filter_editor: Entity<Editor>,
    keystroke_editor: Entity<KeystrokeInput>,
    selected_index: Option<usize>,
    context_menu: Option<(Entity<ContextMenu>, Point<Pixels>, Subscription)>,
    previous_edit: Option<PreviousEdit>,
    humanized_action_names: HumanizedActionNameCache,
    current_widths: Entity<RedistributableColumnsState>,
    compact: bool,
    show_hover_menus: bool,
    actions_with_schemas: HashSet<&'static str>,
    /// In order for the JSON LSP to run in the actions arguments editor, we
    /// require a backing file In order to avoid issues (primarily log spam)
    /// with drop order between the buffer, file, worktree, etc, we create a
    /// temporary directory for these backing files in the keymap editor struct
    /// instead of here. This has the added benefit of only having to create a
    /// worktree and directory once, although the perf improvement is negligible.
    action_args_temp_dir_worktree: Option<Entity<project::Worktree>>,
    action_args_temp_dir: Option<tempfile::TempDir>,
}

enum PreviousEdit {
    /// When deleting, we want to maintain the same scroll position
    ScrollBarOffset(Point<Pixels>),
    /// When editing or creating, because the new keybinding could be in a different position in the sort order
    /// we store metadata about the new binding (either the modified version or newly created one)
    /// and upon reload, we search for this binding in the list of keybindings, and if we find the one that matches
    /// this metadata, we set the selected index to it and scroll to it,
    /// and if we don't find it, we scroll to 0 and don't set a selected index
    Keybinding {
        action_mapping: ActionMapping,
        action_name: &'static str,
        arguments: Option<serde_json::Value>,
        /// The scrollbar position to fallback to if we don't find the keybinding during a refresh
        /// this can happen if there's a filter applied to the search and the keybinding modification
        /// filters the binding from the search results
        fallback: Point<Pixels>,
    },
}

impl EventEmitter<()> for KeymapEditor {}

impl Focusable for KeymapEditor {
    fn focus_handle(&self, cx: &App) -> gpui::FocusHandle {
        if self.selected_index.is_some() {
            self.focus_handle.clone()
        } else {
            self.filter_editor.focus_handle(cx)
        }
    }
}
/// Helper function to check if two keystroke sequences match exactly
fn keystrokes_match_exactly(
    keystrokes1: &[KeybindingKeystroke],
    keystrokes2: &[KeybindingKeystroke],
) -> bool {
    keystrokes1.len() == keystrokes2.len()
        && keystrokes1.iter().zip(keystrokes2).all(|(k1, k2)| {
            k1.inner().key == k2.inner().key && k1.inner().modifiers == k2.inner().modifiers
        })
}

fn keystroke_matches_partially(
    query: &KeybindingKeystroke,
    candidate: &KeybindingKeystroke,
) -> bool {
    let query = query.inner();
    let candidate = candidate.inner();
    let key_matches = query.key.is_empty()
        || query.key == candidate.key
        // Releasing a modifier records it as a key. Partial search must still find shortcuts
        // using that modifier, just as it does while the modifier is held.
        || match query.key.as_str() {
            "control" => candidate.modifiers.control,
            "alt" => candidate.modifiers.alt,
            "shift" => candidate.modifiers.shift,
            "platform" => candidate.modifiers.platform,
            "function" => candidate.modifiers.function,
            _ => false,
        };

    query.modifiers.is_subset_of(&candidate.modifiers)
        && key_matches
        && query
            .key_char
            .as_ref()
            .is_none_or(|key_char| key_char == &candidate.key)
}

fn disabled_binding_matches_context(
    disabled_binding: &gpui::KeyBinding,
    binding: &gpui::KeyBinding,
) -> bool {
    match (
        disabled_binding.predicate().as_deref(),
        binding.predicate().as_deref(),
    ) {
        (None, _) => true,
        (Some(_), None) => false,
        (Some(disabled_predicate), Some(predicate)) => disabled_predicate.is_superset(predicate),
    }
}

fn binding_is_unbound_by_unbind(
    binding: &gpui::KeyBinding,
    binding_index: usize,
    all_bindings: &[&gpui::KeyBinding],
) -> bool {
    all_bindings[binding_index + 1..]
        .iter()
        .rev()
        .any(|disabled_binding| {
            gpui::is_unbind(disabled_binding.action())
                && keystrokes_match_exactly(disabled_binding.keystrokes(), binding.keystrokes())
                && disabled_binding
                    .action()
                    .as_any()
                    .downcast_ref::<gpui::Unbind>()
                    .is_some_and(|unbind| unbind.0.as_ref() == binding.action().name())
                && disabled_binding_matches_context(disabled_binding, binding)
        })
}

impl KeymapEditor {
    fn new(workspace: WeakEntity<Workspace>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let _keymap_subscription =
            cx.observe_global_in::<KeymapEventChannel>(window, Self::on_keymap_changed);
        let table_interaction_state = cx.new(|cx| {
            TableInteractionState::new(cx).with_custom_scrollbar(ui::Scrollbars::for_settings::<
                editor::EditorSettingsScrollbarProxy,
            >())
        });

        let keystroke_editor = cx.new(|cx| {
            let mut keystroke_editor = KeystrokeInput::new(None, window, cx);
            keystroke_editor.set_search(true);
            keystroke_editor
        });

        let filter_editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text(ui::t("Filter action names…"), window, cx);
            editor
        });

        cx.on_blur(&filter_editor.focus_handle(cx), window, |this, _, _| {
            this.pending_change = None;
        })
        .detach();
        cx.subscribe_in(
            &filter_editor,
            window,
            |this, _, e: &EditorEvent, window, cx| {
                if !matches!(e, EditorEvent::BufferEdited) {
                    return;
                }

                this.on_query_changed(window, cx);
            },
        )
        .detach();

        cx.subscribe_in(&keystroke_editor, window, |this, _, _, window, cx| {
            if matches!(this.search_mode, SearchMode::Normal) {
                return;
            }

            this.on_query_changed(window, cx);
        })
        .detach();

        cx.spawn({
            let workspace = workspace.clone();
            async move |this, cx| {
                let temp_dir = tempfile::tempdir_in(paths::temp_dir())?;
                let worktree = workspace
                    .update(cx, |ws, cx| {
                        ws.project()
                            .update(cx, |p, cx| p.create_worktree(temp_dir.path(), false, cx))
                    })?
                    .await?;
                this.update(cx, |this, _| {
                    this.action_args_temp_dir = Some(temp_dir);
                    this.action_args_temp_dir_worktree = Some(worktree);
                })
            }
        })
        .detach();

        let mut this = Self {
            workspace,
            keybindings: vec![],
            keybinding_conflict_state: ConflictState::default(),
            filter_state: FilterState::default(),
            source_filters: SourceFilters::ALL,
            reload_task: None,
            match_task: None,
            pending_change: None,
            results_revision: 0,
            show_no_action_bindings: true,
            search_mode: SearchMode::default(),
            string_match_candidates: Arc::new(vec![]),
            matches: vec![],
            focus_handle: cx.focus_handle(),
            _keymap_subscription,
            table_interaction_state,
            filter_editor,
            keystroke_editor,
            selected_index: None,
            context_menu: None,
            previous_edit: None,
            search_query_debounce: None,
            humanized_action_names: HumanizedActionNameCache::new(cx),
            show_hover_menus: true,
            actions_with_schemas: HashSet::default(),
            action_args_temp_dir: None,
            action_args_temp_dir_worktree: None,
            compact: window.viewport_size().width < rems(46.).to_pixels(window.rem_size()),
            current_widths: cx.new(|_cx| {
                RedistributableColumnsState::new(
                    COLS,
                    vec![
                        DefiniteLength::Absolute(AbsoluteLength::Pixels(px(36.))),
                        DefiniteLength::Fraction(0.40),
                        DefiniteLength::Fraction(0.19),
                        DefiniteLength::Fraction(0.31),
                        DefiniteLength::Fraction(0.10),
                    ],
                    vec![
                        TableResizeBehavior::None,
                        TableResizeBehavior::Resizable,
                        TableResizeBehavior::Resizable,
                        TableResizeBehavior::Resizable,
                        TableResizeBehavior::Resizable,
                    ],
                )
            }),
        };

        this.on_keymap_changed(window, cx);

        this
    }

    fn current_action_query(&self, cx: &App) -> String {
        self.filter_editor.read(cx).text(cx)
    }

    fn current_keystroke_query(&self, cx: &App) -> Vec<KeybindingKeystroke> {
        match self.search_mode {
            SearchMode::KeyStroke { .. } => self.keystroke_editor.read(cx).keystrokes().to_vec(),
            SearchMode::Normal => Default::default(),
        }
    }

    fn clear_action_query(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.filter_editor
            .update(cx, |editor, cx| editor.clear(window, cx))
    }

    fn request_binding(
        &mut self,
        request: ChangeKeybinding,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let query = self.humanized_action_names.display(&request.action);
        self.filter_state = FilterState::All;
        self.source_filters = SourceFilters::ALL;
        self.search_mode = SearchMode::Normal;
        self.previous_edit = None;
        self.pending_change = Some(request);
        self.filter_editor
            .update(cx, |editor, cx| editor.set_text(query, window, cx));
        window.focus(&self.filter_editor.focus_handle(cx), cx);
        self.refresh_matches(window, cx);
    }

    fn on_query_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending_change.as_ref().is_some_and(|request| {
            self.filter_state != FilterState::All
                || self.source_filters != SourceFilters::ALL
                || self.search_mode != SearchMode::Normal
                || self.current_action_query(cx)
                    != self
                        .humanized_action_names
                        .display(&request.action)
                        .as_str()
        }) {
            self.pending_change = None;
        }
        let exact_match = self.search_mode.exact_match();
        let by_keystroke = matches!(self.search_mode, SearchMode::KeyStroke { .. });
        let timer = cx.background_executor().timer(Duration::from_secs(1));
        self.search_query_debounce = Some(cx.background_spawn(async move {
            timer.await;
            telemetry::event!(
                "Keystroke Search Completed",
                by_keystroke,
                keystroke_exact_match = exact_match
            );
        }));
        self.refresh_matches(window, cx);
    }

    fn invalidate_matches(&mut self) {
        self.results_revision = self.results_revision.wrapping_add(1);
        self.match_task = None;
        self.selected_index = None;
        self.context_menu = None;
        self.matches.clear();
    }

    fn refresh_matches(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.invalidate_matches();
        if self.reload_task.is_some() {
            return;
        }
        let revision = self.results_revision;
        let candidates = self.string_match_candidates.clone();
        let action_query = self.current_action_query(cx);
        let keystroke_query = self.current_keystroke_query(cx);
        self.match_task = Some(cx.spawn_in(window, async move |this, cx| {
            let query = command_palette::normalize_action_query(&action_query);
            let mut matches = fuzzy::match_strings(
                &candidates,
                &query,
                true,
                true,
                candidates.len(),
                &Default::default(),
                cx.background_executor().clone(),
            )
            .await;
            this.update_in(cx, |this, window, cx| {
                if this.results_revision != revision
                    || !Arc::ptr_eq(&candidates, &this.string_match_candidates)
                    || this.current_action_query(cx) != action_query
                    || this.current_keystroke_query(cx) != keystroke_query
                {
                    return;
                }
                matches.retain(|candidate| {
                    let Some(binding) = this.keybindings.get(candidate.candidate_id) else {
                        return false;
                    };
                    if !this.source_filters.allows(binding.keybind_source())
                        || (!this.show_no_action_bindings && binding.is_no_action())
                        || (this.filter_state == FilterState::Conflicts
                            && !this
                                .keybinding_conflict_state
                                .has_user_conflict(candidate.candidate_id))
                    {
                        return false;
                    }
                    match this.search_mode {
                        SearchMode::Normal => true,
                        SearchMode::KeyStroke { exact_match } => {
                            binding.keystrokes().is_some_and(|keys| {
                                if exact_match {
                                    return keystrokes_match_exactly(&keystroke_query, keys);
                                }
                                // Each part of a chord must follow the preceding part. Trying
                                // a later starting position cannot improve the earliest match.
                                let mut remaining = keys.iter();
                                keystroke_query.iter().all(|query| {
                                    remaining.any(|key| keystroke_matches_partially(query, key))
                                })
                            })
                        }
                    }
                });
                if action_query.is_empty() {
                    matches.sort_by(|left, right| {
                        this.keybindings[left.candidate_id]
                            .cmp(&this.keybindings[right.candidate_id])
                    });
                }
                this.matches = matches;
                if let Some(request) = this.pending_change.take() {
                    this.finish_binding_request(request, window, cx);
                } else if let Some(previous) = this.previous_edit.take() {
                    this.restore_selection(previous, window, cx);
                } else {
                    this.scroll_to_item(0, ScrollStrategy::Top, cx);
                }
                cx.notify();
            })
            .log_err();
        }));
    }

    fn get_conflict(&self, row_index: usize) -> Option<ConflictOrigin> {
        self.matches.get(row_index).and_then(|candidate| {
            self.keybinding_conflict_state
                .conflict_for_idx(candidate.candidate_id)
        })
    }

    fn process_bindings(
        json_language: Arc<Language>,
        zed_keybind_context_language: Arc<Language>,
        humanized_action_names: &HumanizedActionNameCache,
        cx: &mut App,
    ) -> (
        Vec<ProcessedBinding>,
        Vec<StringMatchCandidate>,
        HashSet<&'static str>,
    ) {
        let key_bindings_ptr = cx.key_bindings();
        let lock = key_bindings_ptr.borrow();
        let key_bindings = lock.bindings().collect::<Vec<_>>();
        let mut unmapped_action_names = HashSet::from_iter(cx.all_action_names().iter().copied());
        let action_documentation = cx.action_documentation();
        let mut generator = KeymapFile::action_schema_generator();
        let actions_with_schemas = HashSet::from_iter(
            cx.action_schemas(&mut generator)
                .into_iter()
                .filter_map(|(name, schema)| schema.is_some().then_some(name)),
        );

        let mut processed_bindings = Vec::new();
        let mut string_match_candidates = Vec::new();

        for (binding_index, &key_binding) in key_bindings.iter().enumerate() {
            if gpui::is_unbind(key_binding.action()) {
                continue;
            }

            let source = key_binding
                .meta()
                .map(KeybindSource::from_meta)
                .unwrap_or(KeybindSource::Unknown);

            let keystroke_text = ui::text_for_keybinding_keystrokes(key_binding.keystrokes(), cx);
            let is_no_action = gpui::is_no_action(key_binding.action());
            let is_unbound_by_unbind =
                binding_is_unbound_by_unbind(key_binding, binding_index, &key_bindings);
            let binding = KeyBinding::new(key_binding, source);

            let context = key_binding
                .predicate()
                .map(|predicate| {
                    KeybindContextString::Local(
                        predicate.to_string().into(),
                        zed_keybind_context_language.clone(),
                    )
                })
                .unwrap_or(KeybindContextString::Global);

            let action_name = key_binding.action().name();
            unmapped_action_names.remove(&action_name);

            let action_arguments = key_binding
                .action_input()
                .map(|arguments| SyntaxHighlightedText::new(arguments, json_language.clone()));
            let action_information = ActionInformation::new(
                action_name,
                action_arguments,
                &actions_with_schemas,
                action_documentation,
                humanized_action_names,
            );

            let index = processed_bindings.len();
            let string_match_candidate =
                StringMatchCandidate::new(index, humanized_action_names.searchable(action_name));
            processed_bindings.push(ProcessedBinding::new_mapped(
                keystroke_text,
                binding,
                context,
                source,
                is_no_action,
                is_unbound_by_unbind,
                action_information,
            ));
            string_match_candidates.push(string_match_candidate);
        }

        for action_name in unmapped_action_names.into_iter() {
            let index = processed_bindings.len();
            let action_information = ActionInformation::new(
                action_name,
                None,
                &actions_with_schemas,
                action_documentation,
                humanized_action_names,
            );
            let string_match_candidate =
                StringMatchCandidate::new(index, humanized_action_names.searchable(action_name));

            processed_bindings.push(ProcessedBinding::Unmapped(action_information));
            string_match_candidates.push(string_match_candidate);
        }
        (
            processed_bindings,
            string_match_candidates,
            actions_with_schemas,
        )
    }

    fn on_keymap_changed(&mut self, window: &mut Window, cx: &mut Context<KeymapEditor>) {
        self.pending_change = None;
        self.invalidate_matches();
        let workspace = self.workspace.clone();
        self.reload_task = Some(cx.spawn_in(window, async move |this, cx| {
            let json_language = load_json_language(workspace.clone(), cx).await;
            let context_language = load_keybind_context_language(workspace, cx).await;
            this.update_in(cx, |this, window, cx| {
                let (bindings, candidates, schemas) = Self::process_bindings(
                    json_language,
                    context_language,
                    &this.humanized_action_names,
                    cx,
                );
                this.keybinding_conflict_state = ConflictState::new(&bindings);
                this.keybindings = bindings;
                this.actions_with_schemas = schemas;
                this.string_match_candidates = Arc::new(candidates);
                this.reload_task = None;
                this.refresh_matches(window, cx);
            })
            .log_err();
        }));
        cx.notify();
    }

    fn restore_selection(
        &mut self,
        previous_edit: PreviousEdit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match previous_edit {
            PreviousEdit::ScrollBarOffset(offset) => self
                .table_interaction_state
                .update(cx, |table, _| table.set_scroll_offset(offset)),
            PreviousEdit::Keybinding {
                action_mapping,
                action_name,
                arguments,
                fallback,
            } => {
                let scroll_position = self.matches.iter().enumerate().find_map(|(index, item)| {
                    let binding = self.keybindings.get(item.candidate_id)?;
                    if binding
                        .get_action_mapping()
                        .is_some_and(|binding_mapping| binding_mapping == action_mapping)
                        && binding.action().name == action_name
                        && binding.keybind_source() == Some(KeybindSource::User)
                        && binding.action().arguments.as_ref().and_then(|value| {
                            serde_json::from_str::<serde_json::Value>(&value.text).ok()
                        }) == arguments
                    {
                        Some(index)
                    } else {
                        None
                    }
                });

                if let Some(scroll_position) = scroll_position {
                    self.select_index(scroll_position, Some(ScrollStrategy::Top), window, cx);
                } else {
                    self.table_interaction_state
                        .update(cx, |table, _| table.set_scroll_offset(fallback));
                }
                cx.notify();
            }
        }
    }

    fn finish_binding_request(
        &mut self,
        request: ChangeKeybinding,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A delayed request must never steal focus from another tab or modal.
        let editor = cx.entity();
        if !self
            .filter_editor
            .focus_handle(cx)
            .contains_focused(window, cx)
            || !self
                .workspace
                .read_with(cx, |workspace, cx| {
                    workspace.active_item_as::<KeymapEditor>(cx).as_ref() == Some(&editor)
                })
                .unwrap_or(false)
        {
            return;
        }
        let Some(&action_name) = cx
            .all_action_names()
            .iter()
            .find(|name| **name == request.action)
        else {
            return;
        };
        let mut rows = self
            .matches
            .iter()
            .enumerate()
            .filter_map(|(row, matched)| {
                let binding = self.keybindings.get(matched.candidate_id)?;
                (binding.action().name == action_name
                    && !binding.is_unbound_by_unbind()
                    && match &request.binding {
                        Some(target) => binding.matches_target(target),
                        None => binding.is_unbound(),
                    })
                .then_some(row)
            });
        let first = rows.next();
        if rows.next().is_some() {
            self.notify_binding_error(
                ui::t("Multiple shortcuts match. Select a binding to edit."),
                cx,
            );
            return;
        }
        if let Some(row) = first {
            self.select_index(row, Some(ScrollStrategy::Center), window, cx);
            self.open_edit_keybinding_modal(request.binding.is_none(), window, cx);
        } else if request.binding.is_some() {
            self.notify_binding_error(ui::t("This shortcut has changed. Choose it again."), cx);
        } else if cx.build_action(action_name, None).is_ok() {
            // Bindings for this action may exist in other contexts. They must
            // not supply arguments or a predicate for this new shortcut.
            let action = ActionInformation::new(
                action_name,
                None,
                &self.actions_with_schemas,
                cx.action_documentation(),
                &self.humanized_action_names,
            );
            self.show_binding_modal(ProcessedBinding::Unmapped(action), true, window, cx);
        }
    }

    fn notify_binding_error(&self, message: &'static str, cx: &mut Context<Self>) {
        self.workspace
            .update(cx, |workspace, cx| {
                workspace.show_toast(
                    workspace::Toast::new(
                        workspace::notifications::NotificationId::unique::<ChangeKeybinding>(),
                        message,
                    ),
                    cx,
                )
            })
            .log_err();
    }

    fn key_context(&self, cx: &App) -> KeyContext {
        let mut dispatch_context = KeyContext::new_with_defaults(cx.platform_info().os);
        dispatch_context.add("KeymapEditor");
        dispatch_context.add("menu");

        dispatch_context
    }

    fn scroll_to_item(&self, index: usize, strategy: ScrollStrategy, cx: &mut App) {
        let index = usize::min(index, self.matches.len().saturating_sub(1));
        self.table_interaction_state.update(cx, |this, _cx| {
            this.scroll_handle.scroll_to_item(index, strategy);
        });
    }

    fn focus_search(
        &mut self,
        _: &search::FocusSearch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self
            .filter_editor
            .focus_handle(cx)
            .contains_focused(window, cx)
        {
            window.focus(&self.filter_editor.focus_handle(cx), cx);
        } else {
            self.filter_editor.update(cx, |editor, cx| {
                editor.select_all(&Default::default(), window, cx);
            });
        }
        self.selected_index.take();
    }

    fn selected_keybind_index(&self) -> Option<usize> {
        self.selected_index
            .and_then(|match_index| self.matches.get(match_index))
            .map(|r#match| r#match.candidate_id)
    }

    fn selected_binding(&self) -> Option<&ProcessedBinding> {
        self.selected_keybind_index()
            .and_then(|keybind_index| self.keybindings.get(keybind_index))
    }

    fn select_index(
        &mut self,
        index: usize,
        scroll: Option<ScrollStrategy>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.matches.get(index).is_none() {
            return;
        }
        self.pending_change = None;
        if self.selected_index != Some(index) {
            self.selected_index = Some(index);
            if let Some(scroll_strategy) = scroll {
                self.scroll_to_item(index, scroll_strategy, cx);
            }
            window.focus(&self.focus_handle, cx);
            cx.notify();
        }
    }

    fn create_context_menu(
        &mut self,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.context_menu = self.selected_binding().map(|selected_binding| {
            let selected_binding_has_no_context = selected_binding
                .context()
                .and_then(KeybindContextString::local)
                .is_none();

            let selected_binding_is_unmapped = selected_binding.is_unbound();
            let selected_binding_is_suppressed = selected_binding.is_unbound_by_unbind();
            let selected_binding_is_non_interactable =
                selected_binding_is_unmapped || selected_binding_is_suppressed;

            let context_menu = ContextMenu::build(window, cx, |menu, _window, _cx| {
                menu.context(self.focus_handle.clone())
                    .when(selected_binding_is_unmapped, |this| {
                        this.action(ui::t("Create"), Box::new(CreateBinding))
                    })
                    .action_disabled_when(
                        selected_binding_is_non_interactable,
                        ui::t("Edit"),
                        Box::new(EditBinding),
                    )
                    .action_disabled_when(
                        selected_binding_is_non_interactable,
                        ui::t("Delete"),
                        Box::new(DeleteBinding),
                    )
                    .separator()
                    .action(ui::t("Copy Action"), Box::new(CopyAction))
                    .action_disabled_when(
                        selected_binding_has_no_context,
                        ui::t("Copy Context"),
                        Box::new(CopyContext),
                    )
                    .separator()
                    .action_disabled_when(
                        selected_binding_has_no_context,
                        ui::t("Show Matching Keybindings"),
                        Box::new(ShowMatchingKeybinds),
                    )
            });

            let context_menu_handle = context_menu.focus_handle(cx);
            window.defer(cx, move |window, cx| window.focus(&context_menu_handle, cx));
            let subscription = cx.subscribe_in(
                &context_menu,
                window,
                |this, _, _: &DismissEvent, window, cx| {
                    this.dismiss_context_menu(window, cx);
                },
            );
            (context_menu, position, subscription)
        });

        cx.notify();
    }

    fn dismiss_context_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.context_menu.take();
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    fn context_menu_deployed(&self) -> bool {
        self.context_menu.is_some()
    }

    fn create_row_button(
        &self,
        index: usize,
        conflict: Option<ConflictOrigin>,
        is_unbound_by_unbind: bool,
        cx: &mut Context<Self>,
    ) -> IconButton {
        let revision = self.results_revision;
        if is_unbound_by_unbind {
            base_button_style(index, IconName::Warning)
                .icon_color(Color::Warning)
                .disabled(true)
                .tooltip(Tooltip::text(ui::t("This action is unbound")))
        } else if self.filter_state != FilterState::Conflicts
            && let Some(conflict) = conflict
        {
            if conflict.is_user_keybind_conflict() {
                base_button_style(index, IconName::Warning)
                    .icon_color(Color::Warning)
                    .tooltip(|_window, cx| {
                        Tooltip::with_meta(
                            ui::t("View conflicts"),
                            Some(&ToggleConflictFilter),
                            if ui::is_chinese() {
                                concat!("按住 ", ui::alt_key_name!(), " 并单击以显示所有冲突")
                            } else {
                                concat!("Use ", ui::alt_key_name!(), "+click to show all conflicts")
                            },
                            cx,
                        )
                    })
                    .on_click(cx.listener(move |this, click: &ClickEvent, window, cx| {
                        if this.results_revision != revision {
                            return;
                        }
                        if click.modifiers().alt {
                            this.set_filter_state(FilterState::Conflicts, window, cx);
                        } else {
                            this.select_index(index, None, window, cx);
                            this.open_edit_keybinding_modal(false, window, cx);
                            cx.stop_propagation();
                        }
                    }))
            } else if self.search_mode.exact_match() {
                base_button_style(index, IconName::Info)
                    .tooltip(|_window, cx| {
                        Tooltip::with_meta(
                            ui::t("Edit this binding"),
                            Some(&ShowMatchingKeybinds),
                            ui::t("This binding is overridden by other bindings."),
                            cx,
                        )
                    })
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        if this.results_revision != revision {
                            return;
                        }
                        this.select_index(index, None, window, cx);
                        this.open_edit_keybinding_modal(false, window, cx);
                        cx.stop_propagation();
                    }))
            } else {
                base_button_style(index, IconName::Info)
                    .tooltip(|_window, cx| {
                        Tooltip::with_meta(
                            ui::t("Show matching keybinds"),
                            Some(&ShowMatchingKeybinds),
                            if ui::is_chinese() {
                                concat!(
                                    "此快捷键已被其他绑定覆盖。\n按住 ",
                                    ui::alt_key_name!(),
                                    " 并单击以编辑此快捷键"
                                )
                            } else {
                                concat!(
                                    "This binding is overridden by other bindings.\nUse ",
                                    ui::alt_key_name!(),
                                    "+click to edit this binding"
                                )
                            },
                            cx,
                        )
                    })
                    .on_click(cx.listener(move |this, click: &ClickEvent, window, cx| {
                        if this.results_revision != revision {
                            return;
                        }
                        if click.modifiers().alt {
                            this.select_index(index, None, window, cx);
                            this.open_edit_keybinding_modal(false, window, cx);
                            cx.stop_propagation();
                        } else {
                            this.show_matching_keystrokes(&Default::default(), window, cx);
                        }
                    }))
            }
        } else {
            base_button_style(index, IconName::Pencil)
                .visible_on_hover(if self.selected_index == Some(index) {
                    "".into()
                } else if self.show_hover_menus {
                    row_group_id(index)
                } else {
                    "never-show".into()
                })
                .when(
                    self.show_hover_menus && !self.context_menu_deployed(),
                    |this| {
                        this.tooltip(Tooltip::for_action_title(
                            ui::t("Edit Keybinding"),
                            &EditBinding,
                        ))
                    },
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    if this.results_revision != revision {
                        return;
                    }
                    this.select_index(index, None, window, cx);
                    this.open_edit_keybinding_modal(false, window, cx);
                    cx.stop_propagation();
                }))
        }
    }

    fn render_no_matches_hint(&self, _window: &mut Window, _cx: &App) -> AnyElement {
        let hint = match (self.filter_state, &self.search_mode) {
            (FilterState::Conflicts, _) => {
                if self.keybinding_conflict_state.any_user_binding_conflicts() {
                    ui::t("No conflicting keybinds found that match the provided query")
                } else {
                    ui::t("No conflicting keybinds found")
                }
            }
            (FilterState::All, SearchMode::KeyStroke { .. }) => {
                ui::t("No keybinds found matching the entered keystrokes")
            }
            (FilterState::All, SearchMode::Normal) => {
                ui::t("No matches found for the provided query")
            }
        };

        Label::new(hint).color(Color::Muted).into_any_element()
    }

    fn select_next(&mut self, _: &menu::SelectNext, window: &mut Window, cx: &mut Context<Self>) {
        self.show_hover_menus = false;
        if let Some(selected) = self.selected_index {
            let selected = selected + 1;
            if selected >= self.matches.len() {
                self.select_last(&Default::default(), window, cx);
            } else {
                self.select_index(selected, Some(ScrollStrategy::Center), window, cx);
            }
        } else {
            self.select_first(&Default::default(), window, cx);
        }
    }

    fn select_previous(
        &mut self,
        _: &menu::SelectPrevious,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_hover_menus = false;
        if let Some(selected) = self.selected_index {
            if selected == 0 {
                return;
            }

            let selected = selected - 1;

            if selected >= self.matches.len() {
                self.select_last(&Default::default(), window, cx);
            } else {
                self.select_index(selected, Some(ScrollStrategy::Center), window, cx);
            }
        } else {
            self.select_last(&Default::default(), window, cx);
        }
    }

    fn select_first(&mut self, _: &menu::SelectFirst, window: &mut Window, cx: &mut Context<Self>) {
        self.show_hover_menus = false;
        if self.matches.get(0).is_some() {
            self.select_index(0, Some(ScrollStrategy::Center), window, cx);
        }
    }

    fn select_last(&mut self, _: &menu::SelectLast, window: &mut Window, cx: &mut Context<Self>) {
        self.show_hover_menus = false;
        if self.matches.last().is_some() {
            let index = self.matches.len() - 1;
            self.select_index(index, Some(ScrollStrategy::Center), window, cx);
        }
    }

    fn open_edit_keybinding_modal(
        &mut self,
        create: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_hover_menus = false;
        let Some(keybind) = self.selected_binding().cloned() else {
            return;
        };
        if !create && keybind.is_unbound_by_unbind() {
            return;
        }
        let create = create || keybind.is_unbound();
        self.show_binding_modal(keybind, create, window, cx);
    }

    fn show_binding_modal(
        &mut self,
        keybind: ProcessedBinding,
        create: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let keymap_editor = cx.entity();

        telemetry::event!(
            "Edit Keybinding Modal Opened",
            create,
            source = keybind.keybind_source().as_ref().map(KeybindSource::name),
        );

        let temp_dir = self.action_args_temp_dir.as_ref().map(|dir| dir.path());

        self.workspace
            .update(cx, |workspace, cx| {
                let fs = workspace.app_state().fs.clone();
                let workspace_weak = cx.weak_entity();
                workspace.toggle_modal(window, cx, |window, cx| {
                    let modal = KeybindingEditorModal::new(
                        create,
                        keybind,
                        keymap_editor,
                        temp_dir,
                        workspace_weak,
                        fs,
                        window,
                        cx,
                    );
                    window.focus(&modal.focus_handle(cx), cx);
                    modal
                });
            })
            .log_err();
    }

    fn edit_binding(&mut self, _: &EditBinding, window: &mut Window, cx: &mut Context<Self>) {
        self.open_edit_keybinding_modal(false, window, cx);
    }

    fn create_binding(&mut self, _: &CreateBinding, window: &mut Window, cx: &mut Context<Self>) {
        self.open_edit_keybinding_modal(true, window, cx);
    }

    fn open_create_keybinding_modal(
        &mut self,
        _: &OpenCreateKeybindingModal,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let action_information = ActionInformation::new(
            gpui::NoAction.name(),
            None,
            &HashSet::default(),
            cx.action_documentation(),
            &self.humanized_action_names,
        );

        self.show_binding_modal(
            ProcessedBinding::Unmapped(action_information),
            true,
            window,
            cx,
        );
    }

    fn delete_binding(&mut self, _: &DeleteBinding, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.selected_keybind_index() else {
            return;
        };
        let Some(target) = self.keybindings.get(index) else {
            return;
        };
        if target.is_unbound_by_unbind() || target.is_unbound() {
            return;
        }
        // Candidate ids preserve GPUI registration order, while visible row numbers do not.
        let mut bindings = Vec::new();
        let mut selected = None;
        for (position, binding) in self.keybindings.iter().enumerate() {
            if binding.keybind_source() != target.keybind_source()
                || binding.keystrokes() != target.keystrokes()
                || binding.context().and_then(KeybindContextString::local_str)
                    != target.context().and_then(KeybindContextString::local_str)
            {
                continue;
            }
            if index == position {
                selected = Some(bindings.len());
            }
            bindings.push(binding.clone());
        }
        let Some(selected) = selected else {
            return;
        };
        let std::result::Result::Ok(fs) = self
            .workspace
            .read_with(cx, |workspace, _| workspace.app_state().fs.clone())
        else {
            return;
        };
        self.previous_edit = Some(PreviousEdit::ScrollBarOffset(
            self.table_interaction_state.read(cx).scroll_offset(),
        ));
        let keyboard_mapper = cx.keyboard_mapper().clone();
        let deprecated_aliases = cx.deprecated_actions_to_preferred_actions().clone();
        let os = cx.platform_info().os;
        cx.spawn(async move |_, _| {
            remove_keybinding(
                &bindings,
                selected,
                &fs,
                keyboard_mapper.as_ref(),
                &deprecated_aliases,
                os,
            )
            .await
        })
        .detach_and_notify_err(self.workspace.clone(), window, cx);
    }

    fn copy_context_to_clipboard(
        &mut self,
        _: &CopyContext,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let context = self
            .selected_binding()
            .and_then(|binding| binding.context())
            .and_then(KeybindContextString::local_str)
            .map(|context| context.to_string());
        let Some(context) = context else {
            return;
        };

        telemetry::event!("Keybinding Context Copied");
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(context));
    }

    fn copy_action_to_clipboard(
        &mut self,
        _: &CopyAction,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let action = self
            .selected_binding()
            .map(|binding| binding.action().name.to_string());
        let Some(action) = action else {
            return;
        };

        telemetry::event!("Keybinding Action Copied");
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(action));
    }

    fn toggle_conflict_filter(
        &mut self,
        _: &ToggleConflictFilter,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_filter_state(self.filter_state.invert(), window, cx);
    }

    fn toggle_no_action_bindings(
        &mut self,
        _: &ToggleNoActionBindings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_no_action_bindings = !self.show_no_action_bindings;
        self.on_query_changed(window, cx);
    }

    fn toggle_user_bindings_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.source_filters.user = !self.source_filters.user;
        self.on_query_changed(window, cx);
    }

    fn toggle_defaults_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.source_filters.defaults = !self.source_filters.defaults;
        self.on_query_changed(window, cx);
    }

    fn toggle_vim_defaults_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.source_filters.vim_defaults = !self.source_filters.vim_defaults;
        self.on_query_changed(window, cx);
    }

    fn set_filter_state(
        &mut self,
        filter_state: FilterState,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.filter_state != filter_state {
            self.filter_state = filter_state;
            self.on_query_changed(window, cx);
        }
    }

    fn toggle_keystroke_search(
        &mut self,
        _: &ToggleKeystrokeSearch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.search_mode = self.search_mode.invert();
        self.on_query_changed(window, cx);

        match self.search_mode {
            SearchMode::KeyStroke { .. } => {
                self.keystroke_editor.update(cx, |editor, cx| {
                    editor.start_recording(&StartRecording, window, cx);
                });
            }
            SearchMode::Normal => {
                self.keystroke_editor.update(cx, |editor, cx| {
                    editor.stop_recording(&StopRecording, window, cx);
                    editor.clear_keystrokes(&ClearKeystrokes, window, cx);
                });
                window.focus(&self.filter_editor.focus_handle(cx), cx);
            }
        }
    }

    fn toggle_exact_keystroke_matching(
        &mut self,
        _: &ToggleExactKeystrokeMatching,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let SearchMode::KeyStroke { exact_match } = &mut self.search_mode else {
            return;
        };

        *exact_match = !(*exact_match);
        self.on_query_changed(window, cx);
    }

    fn show_matching_keystrokes(
        &mut self,
        _: &ShowMatchingKeybinds,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(selected_binding) = self.selected_binding() else {
            return;
        };

        let keystrokes = selected_binding
            .keystrokes()
            .map(Vec::from)
            .unwrap_or_default();

        self.filter_state = FilterState::All;
        self.search_mode = SearchMode::KeyStroke { exact_match: true };

        self.keystroke_editor.update(cx, |editor, cx| {
            editor.set_keystrokes(keystrokes, cx);
        });
    }

    fn render_filter_dropdown(
        &self,
        focus_handle: &FocusHandle,
        cx: &mut Context<KeymapEditor>,
    ) -> impl IntoElement {
        let focus_handle = focus_handle.clone();
        let keymap_editor = cx.entity();
        return PopoverMenu::new("keymap-editor-filter-menu")
            .menu(move |window, cx| {
                Some(ContextMenu::build_persistent(window, cx, {
                    let focus_handle = focus_handle.clone();
                    let keymap_editor = keymap_editor.clone();
                    move |mut menu, _window, cx| {
                        let (filter_state, source_filters, show_no_action_bindings) = keymap_editor
                            .read_with(cx, |editor, _| {
                                (
                                    editor.filter_state,
                                    editor.source_filters,
                                    editor.show_no_action_bindings,
                                )
                            });

                        menu = menu
                            .context(focus_handle.clone())
                            .header(ui::t("Filters"))
                            .map(add_filter(
                                ui::t("Conflicts"),
                                matches!(filter_state, FilterState::Conflicts),
                                Some(ToggleConflictFilter.boxed_clone()),
                                &focus_handle,
                                &keymap_editor,
                                None,
                            ))
                            .map(add_filter(
                                ui::t("No Action"),
                                show_no_action_bindings,
                                Some(ToggleNoActionBindings.boxed_clone()),
                                &focus_handle,
                                &keymap_editor,
                                None,
                            ))
                            .separator()
                            .header(ui::t("Categories"))
                            .map(add_filter(
                                ui::t("User"),
                                source_filters.user,
                                None,
                                &focus_handle,
                                &keymap_editor,
                                Some(|editor, window, cx| {
                                    editor.toggle_user_bindings_filter(window, cx);
                                }),
                            ))
                            .map(add_filter(
                                ui::t("Default"),
                                source_filters.defaults,
                                None,
                                &focus_handle,
                                &keymap_editor,
                                Some(|editor, window, cx| {
                                    editor.toggle_defaults_filter(window, cx);
                                }),
                            ))
                            .map(add_filter(
                                "Vim",
                                source_filters.vim_defaults,
                                None,
                                &focus_handle,
                                &keymap_editor,
                                Some(|editor, window, cx| {
                                    editor.toggle_vim_defaults_filter(window, cx);
                                }),
                            ));
                        menu
                    }
                }))
            })
            .anchor(gpui::Anchor::TopRight)
            .offset(gpui::Point {
                x: px(0.0),
                y: px(2.0),
            })
            .trigger_with_tooltip(
                IconButton::new("KeymapEditorFilterMenuButton", IconName::Filter)
                    .aria_label(ui::t("Filters"))
                    .icon_size(IconSize::Small)
                    .when(
                        self.keybinding_conflict_state.any_user_binding_conflicts(),
                        |this| this.indicator(Indicator::dot().color(Color::Warning)),
                    ),
                Tooltip::text(ui::t("Filters")),
            );

        fn add_filter(
            name: &'static str,
            toggled: bool,
            action: Option<Box<dyn Action>>,
            focus_handle: &FocusHandle,
            keymap_editor: &Entity<KeymapEditor>,
            cb: Option<fn(&mut KeymapEditor, &mut Window, &mut Context<KeymapEditor>)>,
        ) -> impl FnOnce(ContextMenu) -> ContextMenu {
            let focus_handle = focus_handle.clone();
            let keymap_editor = keymap_editor.clone();
            return move |menu: ContextMenu| {
                menu.toggleable_entry(
                    name,
                    toggled,
                    IconPosition::Start,
                    action.as_ref().map(|a| a.boxed_clone()),
                    move |window, cx| {
                        window.focus(&focus_handle, cx);
                        if let Some(action) = &action {
                            window.dispatch_action(action.boxed_clone(), cx);
                        } else if let Some(cb) = cb {
                            keymap_editor.update(cx, |editor, cx| cb(editor, window, cx));
                        }
                    },
                )
            };
        }
    }
}

struct HumanizedActionNameCache {
    cache: HashMap<&'static str, ActionName>,
}

struct ActionName {
    display: SharedString,
    searchable: SharedString,
}

impl ActionName {
    fn new(action: &str, chinese: bool) -> Self {
        let english: SharedString = command_palette::humanize_action_name(action).into();
        if chinese && let Some(display) = command_palette::translated_command_name(action) {
            Self {
                searchable: format!("{display}  {english}").into(),
                display,
            }
        } else {
            Self {
                display: english.clone(),
                searchable: english,
            }
        }
    }
}

impl HumanizedActionNameCache {
    fn new(cx: &App) -> Self {
        let chinese = ui::is_chinese();
        let cache = HashMap::from_iter(
            cx.all_action_names()
                .iter()
                .map(|&action| (action, ActionName::new(action, chinese))),
        );
        Self { cache }
    }

    fn display(&self, action: &str) -> SharedString {
        self.cache
            .get(action)
            .map(|name| name.display.clone())
            .unwrap_or_else(|| command_palette::humanize_action_name(action).into())
    }

    fn searchable<'a>(&'a self, action: &'a str) -> &'a str {
        self.cache
            .get(action)
            .map_or(action, |name| name.searchable.as_str())
    }
}

#[derive(Clone)]
struct KeyBinding {
    keystrokes: Rc<[KeybindingKeystroke]>,
    source: KeybindSource,
}

impl KeyBinding {
    fn new(binding: &gpui::KeyBinding, source: KeybindSource) -> Self {
        Self {
            keystrokes: Rc::from(binding.keystrokes()),
            source,
        }
    }
}

#[derive(Clone)]
struct KeybindInformation {
    keystroke_text: SharedString,
    binding: KeyBinding,
    context: KeybindContextString,
    source: KeybindSource,
    is_no_action: bool,
    is_unbound_by_unbind: bool,
}

impl KeybindInformation {
    fn get_action_mapping(&self) -> ActionMapping {
        ActionMapping {
            keystrokes: self.binding.keystrokes.clone(),
            context: self.context.local().cloned(),
        }
    }
}

#[derive(Clone)]
struct ActionInformation {
    name: &'static str,
    humanized_name: SharedString,
    arguments: Option<SyntaxHighlightedText>,
    documentation: Option<&'static str>,
    has_schema: bool,
}

impl ActionInformation {
    fn new(
        action_name: &'static str,
        action_arguments: Option<SyntaxHighlightedText>,
        actions_with_schemas: &HashSet<&'static str>,
        action_documentation: &HashMap<&'static str, &'static str>,
        action_name_cache: &HumanizedActionNameCache,
    ) -> Self {
        Self {
            humanized_name: action_name_cache.display(action_name),
            has_schema: actions_with_schemas.contains(action_name),
            arguments: action_arguments,
            documentation: action_documentation.get(action_name).copied(),
            name: action_name,
        }
    }
}

#[derive(Clone)]
enum ProcessedBinding {
    Mapped(KeybindInformation, ActionInformation),
    Unmapped(ActionInformation),
}

impl ProcessedBinding {
    fn new_mapped(
        keystroke_text: impl Into<SharedString>,
        binding: KeyBinding,
        context: KeybindContextString,
        source: KeybindSource,
        is_no_action: bool,
        is_unbound_by_unbind: bool,
        action_information: ActionInformation,
    ) -> Self {
        Self::Mapped(
            KeybindInformation {
                keystroke_text: keystroke_text.into(),
                binding,
                context,
                source,
                is_no_action,
                is_unbound_by_unbind,
            },
            action_information,
        )
    }

    fn compact_row(
        &self,
        icon: IconButton,
        action: AnyElement,
        keystrokes: AnyElement,
        index: usize,
    ) -> AnyElement {
        let context = match self.context() {
            Some(value) => value.local_str().unwrap_or_else(|| ui::t("Global")),
            None => ui::t("This action is unbound"),
        };
        let details: SharedString = match &self.action().arguments {
            Some(arguments) => format!("{context}  ·  {}", arguments.text).into(),
            None => context.to_owned().into(),
        };
        let source = self
            .keybind_source()
            .map(|source| ui::t(source.name()))
            .unwrap_or_default();
        let keys = self.keystroke_text().cloned().unwrap_or_default();
        h_flex()
            .id(("keymap-compact", index))
            .debug_selector(move || format!("keymap-compact-{index}"))
            .aria_label(format!(
                "{}  {keys}  {details}  {source}",
                self.action().humanized_name
            ))
            .w_full()
            .min_w_0()
            .gap_2()
            .py_0p5()
            .child(icon)
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(div().truncate().child(action))
                    .child(
                        div()
                            .id(("shortcut-details", index))
                            .min_w_0()
                            .w_full()
                            .tooltip(Tooltip::text(details.clone()))
                            .child(
                                Label::new(details)
                                    .size(LabelSize::Small)
                                    .color(Color::Muted)
                                    .truncate(),
                            ),
                    ),
            )
            .child(
                v_flex()
                    .items_end()
                    .max_w(relative(0.4))
                    .overflow_hidden()
                    .child(keystrokes)
                    .child(
                        Label::new(source)
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .truncate(),
                    ),
            )
            .into_any_element()
    }

    fn update_target(&self) -> settings::KeybindUpdateTarget<'_> {
        settings::KeybindUpdateTarget {
            context: self.context().and_then(KeybindContextString::local_str),
            keystrokes: self.keystrokes().unwrap_or_default(),
            action_name: self.action().name,
            action_arguments: self
                .action()
                .arguments
                .as_ref()
                .map(|args| args.text.as_ref()),
        }
    }

    fn matches_target(&self, target: &zed_actions::KeybindingTarget) -> bool {
        self.keystrokes() == Some(target.keystrokes.as_slice())
            && self.keybind_source()
                == Some(
                    target
                        .source
                        .map(KeybindSource::from_meta)
                        .unwrap_or(KeybindSource::Unknown),
                )
            && self.context().and_then(KeybindContextString::local_str) == target.context.as_deref()
            && self.action().arguments.as_ref().map(|args| &args.text) == target.arguments.as_ref()
    }

    fn same_binding(&self, other: &Self) -> bool {
        self.action().name == other.action().name
            && self.keybind_source() == other.keybind_source()
            && self.keystrokes() == other.keystrokes()
            && self.context().and_then(KeybindContextString::local_str)
                == other.context().and_then(KeybindContextString::local_str)
            && self.action().arguments.as_ref().map(|a| &a.text)
                == other.action().arguments.as_ref().map(|a| &a.text)
    }

    fn is_unbound(&self) -> bool {
        matches!(self, Self::Unmapped(_))
    }

    fn get_action_mapping(&self) -> Option<ActionMapping> {
        self.keybind_information()
            .map(|keybind| keybind.get_action_mapping())
    }

    fn keystrokes(&self) -> Option<&[KeybindingKeystroke]> {
        self.key_binding()
            .map(|binding| binding.keystrokes.as_ref())
    }

    fn keybind_information(&self) -> Option<&KeybindInformation> {
        match self {
            Self::Mapped(keybind_information, _) => Some(keybind_information),
            Self::Unmapped(_) => None,
        }
    }

    fn keybind_source(&self) -> Option<KeybindSource> {
        self.keybind_information().map(|keybind| keybind.source)
    }

    fn context(&self) -> Option<&KeybindContextString> {
        self.keybind_information().map(|keybind| &keybind.context)
    }

    fn key_binding(&self) -> Option<&KeyBinding> {
        self.keybind_information().map(|keybind| &keybind.binding)
    }

    fn is_no_action(&self) -> bool {
        self.keybind_information()
            .is_some_and(|keybind| keybind.is_no_action)
    }

    fn is_unbound_by_unbind(&self) -> bool {
        self.keybind_information()
            .is_some_and(|keybind| keybind.is_unbound_by_unbind)
    }

    fn keystroke_text(&self) -> Option<&SharedString> {
        self.keybind_information()
            .map(|binding| &binding.keystroke_text)
    }

    fn action(&self) -> &ActionInformation {
        match self {
            Self::Mapped(_, action) | Self::Unmapped(action) => action,
        }
    }

    fn cmp(&self, other: &Self) -> cmp::Ordering {
        match (self, other) {
            (Self::Mapped(keybind1, action1), Self::Mapped(keybind2, action2)) => {
                match keybind1.source.cmp(&keybind2.source) {
                    cmp::Ordering::Equal => action1.humanized_name.cmp(&action2.humanized_name),
                    ordering => ordering,
                }
            }
            (Self::Mapped(_, _), Self::Unmapped(_)) => cmp::Ordering::Less,
            (Self::Unmapped(_), Self::Mapped(_, _)) => cmp::Ordering::Greater,
            (Self::Unmapped(action1), Self::Unmapped(action2)) => {
                action1.humanized_name.cmp(&action2.humanized_name)
            }
        }
    }
}

#[derive(Clone, Debug, IntoElement, PartialEq, Eq, Hash)]
enum KeybindContextString {
    Global,
    Local(SharedString, Arc<Language>),
}

impl KeybindContextString {
    pub fn local(&self) -> Option<&SharedString> {
        match self {
            KeybindContextString::Global => None,
            KeybindContextString::Local(name, _) => Some(name),
        }
    }

    pub fn local_str(&self) -> Option<&str> {
        match self {
            KeybindContextString::Global => None,
            KeybindContextString::Local(name, _) => Some(name),
        }
    }
}

impl RenderOnce for KeybindContextString {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        match self {
            KeybindContextString::Global => {
                muted_styled_text(ui::t("Global").into(), cx).into_any_element()
            }
            KeybindContextString::Local(name, language) => {
                SyntaxHighlightedText::new(name, language).into_any_element()
            }
        }
    }
}

fn muted_styled_text(text: SharedString, cx: &App) -> StyledText {
    let len = text.len();
    StyledText::new(text).with_highlights([(
        0..len,
        gpui::HighlightStyle::color(cx.theme().colors().text_muted),
    )])
}

impl Item for KeymapEditor {
    type Event = ();

    fn tab_content_text(&self, _detail: usize, _cx: &App) -> ui::SharedString {
        ui::t("Keymap Editor").into()
    }
}

impl KeymapEditor {
    fn update_layout(
        &mut self,
        bounds: Vec<gpui::Bounds<Pixels>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Docking a tool window changes the pane width without resizing the window.
        if let Some(header) = bounds.first() {
            let compact = header.size.width < rems(46.).to_pixels(window.rem_size());
            if compact != self.compact {
                self.compact = compact;
                cx.defer_in(window, |_, _, cx| cx.notify());
            }
        }
    }

    fn render_tools(&self, cx: &mut Context<Self>) -> gpui::Div {
        let focus_handle = &self.focus_handle;
        let search_mode = self.search_mode;
        let compact = self.compact;
        h_flex()
            .gap_1()
            .flex_none()
            .when(!compact, |tools| tools.min_w_80())
            .child(
                IconButton::new("KeymapEditorKeystrokeSearchButton", IconName::Keyboard)
                    .aria_label(ui::t("Search by Keystrokes"))
                    .icon_size(IconSize::Small)
                    .toggle_state(matches!(search_mode, SearchMode::KeyStroke { .. }))
                    .tooltip({
                        let focus_handle = focus_handle.clone();
                        move |_window, cx| {
                            Tooltip::for_action_in(
                                ui::t("Search by Keystrokes"),
                                &ToggleKeystrokeSearch,
                                &focus_handle,
                                cx,
                            )
                        }
                    })
                    .on_click(cx.listener(|_, _, window, cx| {
                        window.dispatch_action(ToggleKeystrokeSearch.boxed_clone(), cx);
                    })),
            )
            .child(self.render_filter_dropdown(focus_handle, cx))
            .when(compact, |tools| {
                tools
                    .child(
                        IconButton::new("edit-in-json", IconName::Code)
                            .icon_size(IconSize::Small)
                            .aria_label(ui::t("Edit in JSON"))
                            .tooltip(Tooltip::for_action_title(
                                ui::t("Edit in JSON"),
                                &zed_actions::OpenKeymapFile,
                            ))
                            .on_click(|_, window, cx| {
                                window
                                    .dispatch_action(zed_actions::OpenKeymapFile.boxed_clone(), cx)
                            }),
                    )
                    .child(
                        IconButton::new("create", IconName::Plus)
                            .icon_size(IconSize::Small)
                            .aria_label(ui::t("Create Keybinding"))
                            .tooltip(Tooltip::for_action_title(
                                ui::t("Create Keybinding"),
                                &OpenCreateKeybindingModal,
                            ))
                            .on_click(|_, window, cx| {
                                window.dispatch_action(OpenCreateKeybindingModal.boxed_clone(), cx)
                            }),
                    )
            })
            .when(!compact, |tools| {
                tools
                    .child(
                        Button::new("edit-in-json", ui::t("Edit in JSON"))
                            .key_binding(
                                ui::KeyBinding::for_action_in(
                                    &zed_actions::OpenKeymapFile,
                                    focus_handle,
                                    cx,
                                )
                                .map(|kb| kb.size(rems_from_px(10_f32))),
                            )
                            .on_click(|_, window, cx| {
                                window
                                    .dispatch_action(zed_actions::OpenKeymapFile.boxed_clone(), cx);
                            }),
                    )
                    .child(
                        Button::new("create", ui::t("Create Keybinding"))
                            .style(ButtonStyle::Outlined)
                            .key_binding(
                                ui::KeyBinding::for_action_in(
                                    &OpenCreateKeybindingModal,
                                    focus_handle,
                                    cx,
                                )
                                .map(|kb| kb.size(rems_from_px(10_f32))),
                            )
                            .on_click(|_, window, cx| {
                                window.dispatch_action(OpenCreateKeybindingModal.boxed_clone(), cx);
                            }),
                    )
            })
    }

    fn render_cells(
        &self,
        index: usize,
        compact: bool,
        context_menu_deployed: bool,
        cx: &mut Context<Self>,
    ) -> Option<Vec<AnyElement>> {
        let candidate_id = self.matches.get(index)?.candidate_id;
        let binding = self.keybindings.get(candidate_id)?;
        let action_name = binding.action().name;
        let conflict = self.get_conflict(index);
        let is_unbound_by_unbind = binding.is_unbound_by_unbind();
        let is_overridden = conflict.is_some_and(|conflict| !conflict.is_user_keybind_conflict());
        let is_dimmed = is_overridden || is_unbound_by_unbind;

        let icon = self.create_row_button(index, conflict, is_unbound_by_unbind, cx);

        let action = div()
            .id(("keymap action", index))
            .min_w_0()
            .truncate()
            .child({
                if action_name != gpui::NoAction.name() {
                    binding.action().humanized_name.clone().into_any_element()
                } else {
                    const NULL: SharedString = SharedString::new_static("<null>");
                    muted_styled_text(NULL, cx).into_any_element()
                }
            })
            .when(
                !context_menu_deployed && self.show_hover_menus && !is_dimmed,
                |this| {
                    this.tooltip({
                        let action_name = binding.action().name;
                        let action_docs = binding.action().documentation;
                        move |_, cx| {
                            let action_tooltip = Tooltip::new(action_name);
                            let action_tooltip = match action_docs {
                                Some(docs) => action_tooltip.meta(ui::t(docs)),
                                None => action_tooltip,
                            };
                            cx.new(|_| action_tooltip).into()
                        }
                    })
                },
            )
            .into_any_element();

        let keystrokes = binding.key_binding().map_or_else(
            || {
                binding
                    .keystroke_text()
                    .cloned()
                    .unwrap_or_default()
                    .into_any_element()
            },
            |binding| {
                ui::KeyBinding::from_keystrokes(
                    binding.keystrokes.clone(),
                    binding.source == KeybindSource::Vim,
                )
                .into_any_element()
            },
        );
        if compact {
            return Some(vec![binding.compact_row(icon, action, keystrokes, index)]);
        }

        let action = h_flex()
            .w_full()
            .min_w_0()
            .gap_2()
            .child(div().flex_1().min_w_0().truncate().child(action))
            .when_some(binding.action().arguments.clone(), |row, arguments| {
                row.child(
                    div()
                        .id(("keymap arguments", index))
                        .min_w_0()
                        .max_w(relative(0.45))
                        .truncate()
                        .text_ui_sm(cx)
                        .when(
                            !context_menu_deployed && !is_dimmed && self.show_hover_menus,
                            |cell| cell.tooltip(Tooltip::text(arguments.text.clone())),
                        )
                        .child(arguments),
                )
            })
            .when(
                binding.action().arguments.is_none() && binding.action().has_schema,
                |row| {
                    row.child(
                        div().max_w(relative(0.45)).truncate().child(
                            Label::new(ui::t("<no arguments>"))
                                .size(LabelSize::Small)
                                .color(Color::Muted)
                                .truncate(),
                        ),
                    )
                },
            )
            .into_any_element();

        let context =
            binding
                .context()
                .cloned()
                .map_or(gpui::Empty.into_any_element(), |context| {
                    let is_local = context.local().is_some();

                    div()
                        .id(("keymap context", index))
                        .text_ui_sm(cx)
                        .text_color(cx.theme().colors().text_muted)
                        .truncate()
                        .child(context.clone())
                        .when(
                            is_local
                                && !context_menu_deployed
                                && !is_dimmed
                                && self.show_hover_menus,
                            |this| {
                                this.tooltip(Tooltip::element({
                                    move |_, _| context.clone().into_any_element()
                                }))
                            },
                        )
                        .into_any_element()
                });

        let source = binding.keybind_source();
        let source = Label::new(
            source
                .map(|source| ui::t(source.name()))
                .unwrap_or_default(),
        )
        .size(LabelSize::Small)
        .color(if source == Some(KeybindSource::User) {
            Color::Accent
        } else {
            Color::Muted
        })
        .truncate()
        .into_any_element();

        Some(vec![
            icon.into_any_element(),
            action,
            keystrokes,
            context,
            source,
        ])
    }
}

impl Render for KeymapEditor {
    fn render(&mut self, _window: &mut Window, cx: &mut ui::Context<Self>) -> impl ui::IntoElement {
        if let SearchMode::KeyStroke { exact_match } = self.search_mode {
            let button = IconButton::new("keystrokes-exact-match", IconName::CaseSensitive)
                .aria_label(ui::t("Toggle Exact Match Mode"))
                .tooltip(move |_window, cx| {
                    Tooltip::for_action(
                        ui::t("Toggle Exact Match Mode"),
                        &ToggleExactKeystrokeMatching,
                        cx,
                    )
                })
                .shape(IconButtonShape::Square)
                .toggle_state(exact_match)
                .on_click(cx.listener(|_, _, window, cx| {
                    window.dispatch_action(ToggleExactKeystrokeMatching.boxed_clone(), cx);
                }));

            self.keystroke_editor.update(cx, |editor, _| {
                editor.actions_slot = Some(button.into_any_element());
            });
        } else {
            self.keystroke_editor.update(cx, |editor, _| {
                editor.actions_slot = None;
            });
        }

        let compact = self.compact;
        let row_count = self.matches.len();
        let revision = self.results_revision;
        let focus_handle = &self.focus_handle;
        let theme = cx.theme();

        v_flex()
            .on_children_prepainted(cx.processor(Self::update_layout))
            .id("keymap-editor")
            .track_focus(focus_handle)
            .key_context(self.key_context(cx))
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_previous))
            .on_action(cx.listener(Self::select_first))
            .on_action(cx.listener(Self::select_last))
            .on_action(cx.listener(Self::focus_search))
            .on_action(cx.listener(Self::edit_binding))
            .on_action(cx.listener(Self::create_binding))
            .on_action(cx.listener(Self::open_create_keybinding_modal))
            .on_action(cx.listener(Self::delete_binding))
            .on_action(cx.listener(Self::copy_action_to_clipboard))
            .on_action(cx.listener(Self::copy_context_to_clipboard))
            .on_action(cx.listener(Self::toggle_conflict_filter))
            .on_action(cx.listener(Self::toggle_no_action_bindings))
            .on_action(cx.listener(Self::toggle_keystroke_search))
            .on_action(cx.listener(Self::toggle_exact_keystroke_matching))
            .on_action(cx.listener(Self::show_matching_keystrokes))
            .on_mouse_move(cx.listener(|this, _, _window, _cx| {
                this.show_hover_menus = true;
            }))
            .size_full()
            .p_2()
            .gap_1()
            .bg(theme.colors().editor_background)
            .child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_2()
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                h_flex()
                                    .debug_selector(|| "keymap-filter".into())
                                    .key_context({
                                        let mut context = KeyContext::new_with_defaults(cx.platform_info().os);
                                        context.add("BufferSearchBar");
                                        context
                                    })
                                    .flex_1()
                                    .min_w_0()
                                    .h_8()
                                    .px_2()
                                    .border_1()
                                    .border_color(theme.colors().border)
                                    .rounded_md()
                                    .child(self.filter_editor.clone()),
                            )
                            .child(self.render_tools(cx))
                    )
                    .when(
                        matches!(self.search_mode, SearchMode::KeyStroke { .. }),
                        |this| {
                            this.child(
                                h_flex()
                                    .gap_2()
                                    .child(self.keystroke_editor.clone())
                                    .when(!compact, |row| row.child(div().min_w_80())),
                            )
                        },
                    ),
            )
            .child(
                Table::new(if compact {1} else {COLS})
                    .interactable(&self.table_interaction_state)
                    .hide_row_borders()
                    .empty_table_callback({
                        let this = cx.entity();
                        move |window, cx| this.read(cx).render_no_matches_hint(window, cx)
                    })
                    .when(!compact, |table| table
                        .width_config(ColumnWidthConfig::redistributable(self.current_widths.clone()))
                        .header(vec!["", ui::t("Action"), ui::t("Keystrokes"), ui::t("Context"), ui::t("Source")])
                    )
                    .uniform_list(
                        if compact {"keymap-editor-list"} else {"keymap-editor-table"},
                        row_count,
                        cx.processor(move |this, range: Range<usize>, _window, cx| {
                            let context_menu_deployed = this.context_menu_deployed();
                            range
                                .filter_map(|index| this.render_cells(index,compact,context_menu_deployed,cx))
                                .collect()
                        }),
                    )
                    .map_row(cx.processor(
                        move |this, (row_index, row): (usize, Stateful<Div>), _window, cx| {
                            let conflict = this.get_conflict(row_index);
                            let candidate_id = this.matches.get(row_index).map(|candidate| candidate.candidate_id);
                            let is_unbound_by_unbind = candidate_id
                                .and_then(|candidate_id| this.keybindings.get(candidate_id))
                                .is_some_and(ProcessedBinding::is_unbound_by_unbind);
                            let is_selected = this.selected_index == Some(row_index);

                            let row_id = row_group_id(row_index);

                            div()
                                .id(("keymap-row-wrapper", row_index))
                                .child(
                                    row.id(row_id.clone())
                                        .when(!is_unbound_by_unbind, |row| {
                                            row.on_any_mouse_down(cx.listener(
                                                move |this,
                                                      mouse_down_event: &gpui::MouseDownEvent,
                                                      window,
                                                      cx| {
                                                    if this.results_revision == revision && mouse_down_event.button == MouseButton::Right {
                                                        this.select_index(
                                                            row_index, None, window, cx,
                                                        );
                                                        this.create_context_menu(
                                                            mouse_down_event.position,
                                                            window,
                                                            cx,
                                                        );
                                                    }
                                                },
                                            ))
                                        })
                                        .when(!is_unbound_by_unbind, |row| {
                                            row.on_click(cx.listener(
                                                move |this, event: &ClickEvent, window, cx| {
                                                    if this.results_revision != revision { return; }
                                                    this.select_index(row_index, None, window, cx);
                                                    if event.click_count() == 2 {
                                                        this.open_edit_keybinding_modal(
                                                            false, window, cx,
                                                        );
                                                    }
                                                },
                                            ))
                                        })
                                        .group(row_id)
                                        .when(
                                            is_unbound_by_unbind
                                                || conflict.is_some_and(|conflict| {
                                                    !conflict.is_user_keybind_conflict()
                                                }),
                                            |row| {
                                                const OVERRIDDEN_OPACITY: f32 = 0.5;
                                                row.opacity(OVERRIDDEN_OPACITY)
                                            },
                                        )
                                        .when_some(
                                            conflict.filter(|conflict| {
                                                !is_unbound_by_unbind
                                                    && !this.context_menu_deployed() &&
                                                !conflict.is_user_keybind_conflict()
                                            }),
                                            |row, conflict| {
                                                let overriding_binding = this.keybindings.get(conflict.index);
                                                let context = overriding_binding.and_then(|binding| {
                                                    match conflict.override_source {
                                                        KeybindSource::User => Some(ui::t("your keymap")),
                                                        KeybindSource::Vim => Some(ui::t("the vim keymap")),
                                                        _ => {
                                                            log::error!("Unexpected override from the {} keymap", conflict.override_source.name());
                                                            None
                                                        }
                                                    }.map(|source| if ui::is_chinese() { format!("此快捷键已被{source}中的“{}”覆盖。", binding.action().humanized_name) } else { format!("This keybinding is overridden by the '{}' binding from {}.", binding.action().humanized_name, source) })
                                                }).unwrap_or_else(|| ui::t("This binding is overridden.").to_string());

                                                row.tooltip(Tooltip::text(context))
                                            },
                                        )
                                        .when(is_unbound_by_unbind, |row| {
                                            row.tooltip(Tooltip::text(ui::t("This action is unbound")))
                                        }),
                                )
                                .border_1()
                                .rounded_sm()
                                .when(is_selected, |row| {
                                    row.bg(cx.theme().colors().element_selected)
                                        .border_color(cx.theme().colors().panel_focused_border)
                                })
                                .when(
                                    conflict.is_some_and(|conflict| {
                                        conflict.is_user_keybind_conflict()
                                    }),
                                    |row| row.bg(cx.theme().status().error_background),
                                )
                                .into_any_element()
                        }),
                    ),
            )
            .on_scroll(cx.listener(|this, event: &ScrollEvent, _, cx| {
                // This ensures that the menu is not dismissed in cases where scroll events
                // with a delta of zero are emitted
                if !event.delta.pixel_delta(px(1.)).y.is_zero() {
                    this.context_menu.take();
                    cx.notify();
                }
            }))
            .children(self.context_menu.as_ref().map(|(menu, position, _)| {
                deferred(
                    anchored()
                        .position(*position)
                        .anchor(gpui::Anchor::TopLeft)
                        .child(menu.clone()),
                )
                .with_priority(1)
            }))
    }
}

fn row_group_id(row_index: usize) -> SharedString {
    SharedString::new(format!("keymap-table-row-{}", row_index))
}

fn base_button_style(row_index: usize, icon: IconName) -> IconButton {
    IconButton::new(("keymap-icon", row_index), icon)
        .shape(IconButtonShape::Square)
        .size(ButtonSize::Compact)
}

#[derive(Debug, Clone, IntoElement)]
struct SyntaxHighlightedText {
    text: SharedString,
    language: Arc<Language>,
}

impl SyntaxHighlightedText {
    pub fn new(text: impl Into<SharedString>, language: Arc<Language>) -> Self {
        Self {
            text: text.into(),
            language,
        }
    }
}

impl RenderOnce for SyntaxHighlightedText {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let text_style = window.text_style();
        let syntax_theme = cx.theme().syntax();

        let text = self.text.clone();

        let mut runs = Vec::new();
        let mut offset = 0;

        for (highlight_range, highlight_id) in
            self.language.highlight_text(text.as_str(), 0..text.len())
        {
            // Add un-highlighted text before the current highlight
            if highlight_range.start > offset {
                runs.push(text_style.to_run(highlight_range.start - offset));
            }

            let mut run_style = text_style.clone();
            if let Some(highlight_style) = syntax_theme.get(highlight_id).cloned() {
                run_style = run_style.highlight(highlight_style);
            }

            // add the highlighted range
            runs.push(run_style.to_run(highlight_range.len()));
            offset = highlight_range.end;
        }

        // Add any remaining un-highlighted text
        if offset < text.len() {
            runs.push(text_style.to_run(text.len() - offset));
        }

        StyledText::new(text).with_runs(runs)
    }
}

#[derive(PartialEq)]
struct InputError {
    severity: Severity,
    content: SharedString,
}

impl InputError {
    fn warning(message: impl Into<SharedString>) -> Self {
        Self {
            severity: Severity::Warning,
            content: message.into(),
        }
    }

    fn error(message: anyhow::Error) -> Self {
        Self {
            severity: Severity::Error,
            content: message.to_string().into(),
        }
    }
}

struct KeybindingEditorModal {
    creating: bool,
    editing_keybind: ProcessedBinding,
    saving: bool,
    warned_mapping: Option<(ActionMapping, u64)>,
    keybind_editor: Entity<KeystrokeInput>,
    context_editor: Entity<InputField>,
    action_editor: Option<Entity<InputField>>,
    action_arguments_editor: Option<Entity<ActionArgumentsEditor>>,
    action_name_to_static: HashMap<String, &'static str>,
    selected_action_name: Option<&'static str>,
    fs: Arc<dyn Fs>,
    error: Option<InputError>,
    keymap_editor: Entity<KeymapEditor>,
    workspace: WeakEntity<Workspace>,
    focus_state: KeybindingEditorModalFocusState,
}

impl ModalView for KeybindingEditorModal {
    fn on_before_dismiss(
        &mut self,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> workspace::DismissDecision {
        workspace::DismissDecision::Dismiss(!self.saving)
    }
}

impl EventEmitter<DismissEvent> for KeybindingEditorModal {}

impl Focusable for KeybindingEditorModal {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        if let Some(action_editor) = &self.action_editor {
            return action_editor.focus_handle(cx);
        }
        self.keybind_editor.focus_handle(cx)
    }
}

impl KeybindingEditorModal {
    pub fn new(
        create: bool,
        editing_keybind: ProcessedBinding,
        keymap_editor: Entity<KeymapEditor>,
        action_args_temp_dir: Option<&std::path::Path>,
        workspace: WeakEntity<Workspace>,
        fs: Arc<dyn Fs>,
        window: &mut Window,
        cx: &mut App,
    ) -> Self {
        let keybind_editor = cx
            .new(|cx| KeystrokeInput::new(editing_keybind.keystrokes().map(Vec::from), window, cx));

        let context_editor: Entity<InputField> = cx.new(|cx| {
            let input = InputField::new(window, cx, ui::t("Keybinding Context"))
                .label(ui::t("Edit Context"))
                .label_size(LabelSize::Default);

            if let Some(context) = editing_keybind
                .context()
                .and_then(KeybindContextString::local)
            {
                input.set_text(&context, window, cx);
            }

            let editor_entity = input.editor();
            let editor_entity = editor_entity
                .as_any()
                .downcast_ref::<Entity<Editor>>()
                .unwrap()
                .clone();
            let workspace = workspace.clone();
            cx.spawn(async move |_input_handle, cx| {
                let contexts = cx
                    .background_spawn(async { collect_contexts_from_assets() })
                    .await;

                let language = load_keybind_context_language(workspace, cx).await;
                editor_entity.update(cx, |editor, cx| {
                    if let Some(buffer) = editor.buffer().read(cx).as_singleton() {
                        buffer.update(cx, |buffer, cx| {
                            buffer.set_language(Some(language), cx);
                        });
                    }
                    editor.set_completion_provider(Some(std::rc::Rc::new(
                        KeyContextCompletionProvider { contexts },
                    )));
                });
            })
            .detach();

            input
        });

        let has_action_editor = create && editing_keybind.action().name == gpui::NoAction.name();

        let (action_editor, action_name_to_static) = if has_action_editor {
            let actions: Vec<&'static str> = cx.all_action_names().to_vec();

            let action_name_to_static: HashMap<String, &'static str> = actions
                .iter()
                .map(|&name| (name.to_string(), name))
                .collect();

            let editor = cx.new(|cx| {
                let input = InputField::new(window, cx, ui::t("Type an action name"))
                    .label(ui::t("Action"))
                    .label_size(LabelSize::Default);

                let editor_entity = input.editor();
                let editor_entity = editor_entity
                    .as_any()
                    .downcast_ref::<Entity<Editor>>()
                    .unwrap();
                editor_entity.update(cx, |editor, _cx| {
                    editor.set_completion_provider(Some(std::rc::Rc::new(
                        ActionCompletionProvider::new(actions, ui::is_chinese()),
                    )));
                });

                input
            });

            (Some(editor), action_name_to_static)
        } else {
            (None, HashMap::default())
        };

        let action_has_schema = editing_keybind.action().has_schema;
        let action_name_for_args = editing_keybind.action().name;
        let action_args = editing_keybind
            .action()
            .arguments
            .as_ref()
            .map(|args| args.text.clone());

        let action_arguments_editor = (action_has_schema || action_args.is_some()).then(|| {
            cx.new(|cx| {
                ActionArgumentsEditor::new(
                    action_name_for_args,
                    action_args.clone(),
                    action_args_temp_dir,
                    workspace.clone(),
                    window,
                    cx,
                )
            })
        });

        let focus_state = KeybindingEditorModalFocusState::new(
            action_editor.as_ref().map(|e| e.focus_handle(cx)),
            keybind_editor.focus_handle(cx),
            action_arguments_editor
                .as_ref()
                .map(|args_editor| args_editor.focus_handle(cx)),
            context_editor.focus_handle(cx),
        );

        Self {
            creating: create,
            editing_keybind,
            saving: false,
            warned_mapping: None,
            fs,
            keybind_editor,
            context_editor,
            action_editor,
            action_arguments_editor,
            action_name_to_static,
            selected_action_name: None,
            error: None,
            keymap_editor,
            workspace,
            focus_state,
        }
    }

    fn add_action_arguments_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(action_editor) = &self.action_editor else {
            return;
        };

        let action_name_str = action_editor.read(cx).text(cx);
        let current_action = self.action_name_to_static.get(&action_name_str).copied();

        if current_action == self.selected_action_name {
            return;
        }

        self.selected_action_name = current_action;

        let Some(action_name) = current_action else {
            if self.action_arguments_editor.is_some() {
                self.action_arguments_editor = None;
                self.rebuild_focus_state(cx);
                cx.notify();
            }
            return;
        };

        let (action_has_schema, temp_dir) = {
            let keymap_editor = self.keymap_editor.read(cx);
            let has_schema = keymap_editor.actions_with_schemas.contains(action_name);
            let temp_dir = keymap_editor
                .action_args_temp_dir
                .as_ref()
                .map(|dir| dir.path().to_path_buf());
            (has_schema, temp_dir)
        };

        let currently_has_editor = self.action_arguments_editor.is_some();

        if action_has_schema && !currently_has_editor {
            let workspace = self.workspace.clone();

            let new_editor = cx.new(|cx| {
                ActionArgumentsEditor::new(
                    action_name,
                    None,
                    temp_dir.as_deref(),
                    workspace,
                    window,
                    cx,
                )
            });

            self.action_arguments_editor = Some(new_editor);
            self.rebuild_focus_state(cx);
            cx.notify();
        } else if !action_has_schema && currently_has_editor {
            self.action_arguments_editor = None;
            self.rebuild_focus_state(cx);
            cx.notify();
        }
    }

    fn rebuild_focus_state(&mut self, cx: &App) {
        self.focus_state = KeybindingEditorModalFocusState::new(
            self.action_editor.as_ref().map(|e| e.focus_handle(cx)),
            self.keybind_editor.focus_handle(cx),
            self.action_arguments_editor
                .as_ref()
                .map(|args_editor| args_editor.focus_handle(cx)),
            self.context_editor.focus_handle(cx),
        );
    }

    fn set_error(&mut self, error: InputError, cx: &mut Context<Self>) -> bool {
        if self
            .error
            .as_ref()
            .is_some_and(|old_error| old_error.severity == Severity::Warning && *old_error == error)
        {
            false
        } else {
            self.error = Some(error);
            cx.notify();
            true
        }
    }

    fn get_selected_action_name(&self, cx: &App) -> anyhow::Result<&'static str> {
        if let Some(selector) = self.action_editor.as_ref() {
            let action_name_str = selector.read(cx).text(cx);

            if action_name_str.is_empty() {
                anyhow::bail!("Action name is required");
            }

            self.action_name_to_static
                .get(&action_name_str)
                .copied()
                .ok_or_else(|| anyhow::anyhow!("Action '{}' not found", action_name_str))
        } else {
            Ok(self.editing_keybind.action().name)
        }
    }

    fn validate_action_arguments(&self, cx: &App) -> anyhow::Result<Option<String>> {
        let action_name = self.get_selected_action_name(cx)?;
        let action_arguments = self
            .action_arguments_editor
            .as_ref()
            .map(|arguments_editor| arguments_editor.read(cx).editor.read(cx).text(cx))
            .filter(|args| !args.is_empty());

        let value = action_arguments
            .as_ref()
            .map(|args| {
                serde_json::from_str(args).context("Failed to parse action arguments as JSON")
            })
            .transpose()?;

        cx.build_action(action_name, value)
            .context("Failed to validate action arguments")?;
        Ok(action_arguments)
    }

    fn validate_keystrokes(&self, cx: &App) -> anyhow::Result<Vec<KeybindingKeystroke>> {
        let new_keystrokes = self
            .keybind_editor
            .read_with(cx, |editor, _| editor.keystrokes().to_vec());
        anyhow::ensure!(
            !new_keystrokes.is_empty(),
            ui::t("Keystrokes cannot be empty")
        );
        Ok(new_keystrokes)
    }

    fn validate_context(&self, cx: &App) -> anyhow::Result<Option<String>> {
        let new_context = self
            .context_editor
            .read_with(cx, |input, cx| input.text(cx));
        let Some(context) = new_context.is_empty().not().then_some(new_context) else {
            return Ok(None);
        };
        gpui::KeyBindingContextPredicate::parse(&context).context("Failed to parse key context")?;

        Ok(Some(context))
    }

    fn save_or_display_error(&mut self, cx: &mut Context<Self>) {
        self.save(cx).map_err(|err| self.set_error(err, cx)).ok();
    }

    fn editing_index(&self, keymap: &KeymapEditor) -> Option<usize> {
        if self.creating || keymap.reload_task.is_some() {
            return None;
        }
        // The old row can now identify a different action. Never exclude it
        // from the conflict check on the strength of its former position.
        let mut matches = keymap
            .keybindings
            .iter()
            .enumerate()
            .filter(|(_, binding)| {
                !binding.is_unbound_by_unbind() && self.editing_keybind.same_binding(binding)
            });
        let (index, _) = matches.next()?;
        matches.next().is_none().then_some(index)
    }

    fn save(&mut self, cx: &mut Context<Self>) -> Result<(), InputError> {
        if self.saving {
            return Ok(());
        }
        let keymap = self.keymap_editor.read(cx);
        let editing_index = self.editing_index(keymap);
        if keymap.reload_task.is_some() || (!self.creating && editing_index.is_none()) {
            return Err(InputError::error(anyhow!(ui::t(
                "This shortcut has changed. Choose it again."
            ))));
        }
        let revision = keymap.results_revision;
        let existing_keybind = self.editing_keybind.clone();
        let fs = self.fs.clone();

        let mut new_keystrokes = self.validate_keystrokes(cx).map_err(InputError::error)?;
        new_keystrokes
            .iter_mut()
            .for_each(|ks| ks.remove_key_char());

        let new_context = self.validate_context(cx).map_err(InputError::error)?;
        let new_action_args = self
            .validate_action_arguments(cx)
            .map_err(InputError::error)?;

        let action_mapping = ActionMapping {
            keystrokes: Rc::from(new_keystrokes.as_slice()),
            context: new_context.map(SharedString::from),
        };

        let conflicting_indices = self
            .keymap_editor
            .read(cx)
            .keybinding_conflict_state
            .conflicting_indices_for_mapping(&action_mapping, editing_index);

        if let Some(conflict) = conflicting_indices {
            let warning_message = if let Some(binding) = self
                .keymap_editor
                .read(cx)
                .keybindings
                .get(conflict.first_conflict_index)
            {
                let name = &binding.action().humanized_name;
                if conflict.remaining_conflict_amount > 0 {
                    ui::t("This shortcut conflicts with {action} and {count} more bindings.")
                        .replace("{count}", &conflict.remaining_conflict_amount.to_string())
                        .replace("{action}", name)
                } else {
                    ui::t("This shortcut conflicts with {action}.").replace("{action}", name)
                }
            } else {
                ui::t("Your keybind would conflict with other actions").to_owned()
            };
            let warning = InputError::warning(warning_message);
            let confirmed = self
                .warned_mapping
                .as_ref()
                .is_some_and(|(mapping, version)| {
                    *mapping == action_mapping && *version == revision
                })
                && self.error.as_ref() == Some(&warning);
            if !confirmed {
                self.warned_mapping = Some((action_mapping, revision));
                return Err(warning);
            }
        }
        self.warned_mapping = None;

        let create = self.creating;
        let keyboard_mapper = cx.keyboard_mapper().clone();
        let deprecated_aliases = cx.deprecated_actions_to_preferred_actions().clone();
        let os = cx.platform_info().os;

        let action_name = self
            .get_selected_action_name(cx)
            .map_err(InputError::error)?;

        let action_information = ActionInformation::new(
            action_name,
            None,
            &HashSet::default(),
            cx.action_documentation(),
            &self.keymap_editor.read(cx).humanized_action_names,
        );
        let humanized_action_name = action_information.humanized_name.clone();

        let keybind_for_save = if create {
            ProcessedBinding::Unmapped(action_information)
        } else {
            existing_keybind
        };

        self.saving = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            match save_keybinding_update(
                create,
                keybind_for_save,
                &action_mapping,
                new_action_args.as_deref(),
                &fs,
                keyboard_mapper.as_ref(),
                &deprecated_aliases,
                os,
            )
            .await
            {
                Ok(_) => {
                    this.update(cx, |this, cx| {
                        this.saving = false;
                        this.keymap_editor.update(cx, |keymap, cx| {
                            keymap.previous_edit = Some(PreviousEdit::Keybinding {
                                action_mapping,
                                action_name,
                                arguments: new_action_args
                                    .as_deref()
                                    .and_then(|text| serde_json::from_str(text).ok()),
                                fallback: keymap.table_interaction_state.read(cx).scroll_offset(),
                            });
                            let status_toast = StatusToast::new(
                                if ui::is_chinese() {
                                    format!("已保存对“{humanized_action_name}”操作的更改。")
                                } else {
                                    format!("Saved edits to the {} action.", humanized_action_name)
                                },
                                cx,
                                move |this, _cx| {
                                    this.icon(
                                        Icon::new(IconName::Check)
                                            .size(IconSize::Small)
                                            .color(Color::Success),
                                    )
                                    .dismiss_button(true)
                                    // .action("Undo", f) todo: wire the undo functionality
                                },
                            );

                            this.workspace
                                .update(cx, |workspace, cx| {
                                    workspace.toggle_status_toast(status_toast, cx);
                                })
                                .log_err();
                        });
                        cx.emit(DismissEvent);
                    })
                    .ok();
                }
                Err(err) => {
                    this.update(cx, |this, cx| {
                        this.saving = false;
                        this.set_error(InputError::error(err), cx);
                        cx.notify();
                    })
                    .log_err();
                }
            }
        })
        .detach();

        Ok(())
    }

    fn is_any_editor_showing_completions(&self, window: &Window, cx: &App) -> bool {
        let is_editor_showing_completions =
            |focus_handle: &FocusHandle, editor_entity: &Entity<Editor>| -> bool {
                focus_handle.contains_focused(window, cx)
                    && editor_entity.read_with(cx, |editor, _cx| {
                        editor
                            .context_menu()
                            .borrow()
                            .as_ref()
                            .is_some_and(|menu| menu.visible())
                    })
            };

        self.action_editor.as_ref().is_some_and(|action_editor| {
            let focus_handle = action_editor.read(cx).focus_handle(cx);
            let editor_entity = action_editor.read(cx).editor();
            let editor_entity = editor_entity
                .as_any()
                .downcast_ref::<Entity<Editor>>()
                .unwrap();
            is_editor_showing_completions(&focus_handle, editor_entity)
        }) || {
            let focus_handle = self.context_editor.read(cx).focus_handle(cx);
            let editor_entity = self.context_editor.read(cx).editor();
            let editor_entity = editor_entity
                .as_any()
                .downcast_ref::<Entity<Editor>>()
                .unwrap();
            is_editor_showing_completions(&focus_handle, editor_entity)
        } || self
            .action_arguments_editor
            .as_ref()
            .is_some_and(|args_editor| {
                let focus_handle = args_editor.read(cx).focus_handle(cx);
                let editor_entity = &args_editor.read(cx).editor;
                is_editor_showing_completions(&focus_handle, editor_entity)
            })
    }

    fn key_context(&self, cx: &App) -> KeyContext {
        let mut key_context = KeyContext::new_with_defaults(cx.platform_info().os);
        key_context.add("KeybindEditorModal");
        key_context
    }

    fn key_context_internal(&self, window: &Window, cx: &App) -> KeyContext {
        let mut key_context = self.key_context(cx);

        if self.is_any_editor_showing_completions(window, cx) {
            key_context.add("showing_completions");
        }

        key_context
    }

    fn focus_next(&mut self, _: &menu::SelectNext, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_any_editor_showing_completions(window, cx) {
            return;
        }
        self.focus_state.focus_next(window, cx);
    }

    fn focus_prev(
        &mut self,
        _: &menu::SelectPrevious,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_any_editor_showing_completions(window, cx) {
            return;
        }
        self.focus_state.focus_previous(window, cx);
    }

    fn confirm(&mut self, _: &menu::Confirm, _window: &mut Window, cx: &mut Context<Self>) {
        self.save_or_display_error(cx);
    }

    fn cancel(&mut self, _: &menu::Cancel, _: &mut Window, cx: &mut Context<Self>) {
        if !self.saving {
            cx.emit(DismissEvent);
        }
    }

    fn get_matching_bindings_count(&self, cx: &Context<Self>) -> usize {
        let current_keystrokes = self.keybind_editor.read(cx).keystrokes();

        if current_keystrokes.is_empty() {
            return 0;
        }

        let keymap = self.keymap_editor.read(cx);
        let editing_index = self.editing_index(keymap);
        keymap
            .keybindings
            .iter()
            .enumerate()
            .filter(|(idx, binding)| {
                if Some(*idx) == editing_index {
                    return false;
                }

                binding.keystrokes().is_some_and(|keystrokes| {
                    keystrokes_match_exactly(keystrokes, current_keystrokes)
                })
            })
            .count()
    }

    fn show_matching_bindings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let keystrokes = self.keybind_editor.read(cx).keystrokes().to_vec();

        self.keymap_editor.update(cx, |keymap_editor, cx| {
            keymap_editor.clear_action_query(window, cx)
        });

        // Dismiss the modal
        cx.emit(DismissEvent);

        // Update the keymap editor to show matching keystrokes
        self.keymap_editor.update(cx, |editor, cx| {
            editor.filter_state = FilterState::All;
            editor.search_mode = SearchMode::KeyStroke { exact_match: true };
            editor.keystroke_editor.update(cx, |keystroke_editor, cx| {
                keystroke_editor.set_keystrokes(keystrokes, cx);
            });
        });
    }
}

impl Render for KeybindingEditorModal {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.add_action_arguments_input(window, cx);

        let theme = cx.theme().colors();
        let matching_bindings_count = self.get_matching_bindings_count(cx);
        let key_context = self.key_context_internal(window, cx);
        let showing_completions = key_context.contains("showing_completions");
        let focus = self.focus_handle(cx);
        let show_shortcuts = !self.saving
            && !showing_completions
            && !self.keybind_editor.read(cx).is_recording(window);
        let (title, description) = if self.action_editor.is_some() {
            (SharedString::from(ui::t("Create Keybinding")), None)
        } else {
            let action = self.editing_keybind.action();
            (action.humanized_name.clone(), action.documentation)
        };

        v_flex()
            .id("keybinding-editor-dialog")
            .role(gpui::Role::Dialog)
            .aria_label(title.clone())
            .w(rems(34.)
                .to_pixels(window.rem_size())
                .min(window.viewport_size().width * 0.94))
            .elevation_3(cx)
            .key_context(key_context)
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(Self::cancel))
            .when(!showing_completions, |this| {
                this.on_action(cx.listener(Self::focus_next))
                    .on_action(cx.listener(Self::focus_prev))
            })
            .child(
                Modal::new("keybinding_editor_modal", None)
                    .header(
                        ModalHeader::new()
                            .child(Label::new(title).weight(gpui::FontWeight::SEMIBOLD))
                            .when_some(description, |header, docs| header.description(ui::t(docs))),
                    )
                    .section(
                        Section::new().child(
                            v_flex()
                                .w_full()
                                .border_t_1()
                                .border_color(theme.border_variant)
                                .pt_2()
                                .gap_2p5()
                                .when_some(
                                    self.creating
                                        .then_some(())
                                        .and_then(|_| self.action_editor.as_ref()),
                                    |this, selector| this.child(selector.clone()),
                                )
                                .child(
                                    v_flex()
                                        .gap_1()
                                        .child(Label::new(ui::t("Edit Keystroke")))
                                        .child(self.keybind_editor.clone())
                                        .child(h_flex().gap_px().when(
                                            matching_bindings_count > 0,
                                            |this| {
                                                let label = if matching_bindings_count == 1 {
                                                    ui::t("One other binding uses this shortcut.")
                                                        .to_owned()
                                                } else {
                                                    ui::t(
                                                        "{count} other bindings use this shortcut.",
                                                    )
                                                    .replace(
                                                        "{count}",
                                                        &matching_bindings_count.to_string(),
                                                    )
                                                };

                                                this.child(
                                                    Label::new(label)
                                                        .size(LabelSize::Small)
                                                        .color(Color::Muted),
                                                )
                                                .child(
                                                    Button::new(
                                                        "show_matching",
                                                        ui::t("View bindings"),
                                                    )
                                                    .label_size(LabelSize::Small)
                                                    .end_icon(
                                                        Icon::new(IconName::ArrowUpRight)
                                                            .size(IconSize::Small)
                                                            .color(Color::Muted),
                                                    )
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.show_matching_bindings(window, cx);
                                                    })),
                                                )
                                            },
                                        )),
                                )
                                .when_some(self.action_arguments_editor.clone(), |this, editor| {
                                    this.child(
                                        v_flex()
                                            .gap_1()
                                            .child(Label::new(ui::t("Edit Arguments")))
                                            .child(editor),
                                    )
                                })
                                .child(self.context_editor.clone())
                                .when_some(self.error.as_ref(), |this, error| {
                                    this.child(
                                        Banner::new()
                                            .severity(error.severity)
                                            .child(Label::new(error.content.clone())),
                                    )
                                }),
                        ),
                    )
                    .footer(
                        ModalFooter::new().end_slot(
                            h_flex()
                                .gap_2()
                                .child(
                                    Button::new("cancel", ui::t("Cancel"))
                                        .disabled(self.saving)
                                        .key_binding(show_shortcuts.then(|| {
                                            ui::KeyBinding::for_action_in(&menu::Cancel, &focus, cx)
                                        }))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.cancel(&menu::Cancel, window, cx)
                                        })),
                                )
                                .child(
                                    Button::new(
                                        "save-btn",
                                        if self.saving {
                                            ui::t("Saving…")
                                        } else {
                                            ui::t("Save")
                                        },
                                    )
                                    .style(ButtonStyle::Tinted(ui::TintColor::Accent))
                                    .disabled(self.saving)
                                    .key_binding(show_shortcuts.then(|| {
                                        ui::KeyBinding::for_action_in(&menu::Confirm, &focus, cx)
                                    }))
                                    .on_click(cx.listener(
                                        |this, _event, _window, cx| {
                                            this.save_or_display_error(cx);
                                        },
                                    )),
                                ),
                        ),
                    ),
            )
    }
}

struct KeybindingEditorModalFocusState {
    handles: Vec<FocusHandle>,
}

impl KeybindingEditorModalFocusState {
    fn new(
        action_editor: Option<FocusHandle>,
        keystrokes: FocusHandle,
        action_arguments: Option<FocusHandle>,
        context: FocusHandle,
    ) -> Self {
        Self {
            handles: Vec::from_iter(
                [
                    action_editor,
                    Some(keystrokes),
                    action_arguments,
                    Some(context),
                ]
                .into_iter()
                .flatten(),
            ),
        }
    }

    fn focused_index(&self, window: &Window, cx: &App) -> Option<i32> {
        self.handles
            .iter()
            .position(|handle| handle.contains_focused(window, cx))
            .map(|i| i as i32)
    }

    fn focus_index(&self, mut index: i32, window: &mut Window, cx: &mut App) {
        if index < 0 {
            index = self.handles.len() as i32 - 1;
        }
        if index >= self.handles.len() as i32 {
            index = 0;
        }
        window.focus(&self.handles[index as usize], cx);
    }

    fn focus_next(&self, window: &mut Window, cx: &mut App) {
        let index_to_focus = if let Some(index) = self.focused_index(window, cx) {
            index + 1
        } else {
            0
        };
        self.focus_index(index_to_focus, window, cx);
    }

    fn focus_previous(&self, window: &mut Window, cx: &mut App) {
        let index_to_focus = if let Some(index) = self.focused_index(window, cx) {
            index - 1
        } else {
            self.handles.len() as i32 - 1
        };
        self.focus_index(index_to_focus, window, cx);
    }
}

struct ActionArgumentsEditor {
    editor: Entity<Editor>,
    focus_handle: FocusHandle,
    is_loading: bool,
    /// See documentation in `KeymapEditor` for why a temp dir is needed.
    /// This field exists because the keymap editor temp dir creation may fail,
    /// and rather than implement a complicated retry mechanism, we simply
    /// fallback to trying to create a temporary directory in this editor on
    /// demand. Of note is that the TempDir struct will remove the directory
    /// when dropped.
    backup_temp_dir: Option<tempfile::TempDir>,
}

impl Focusable for ActionArgumentsEditor {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ActionArgumentsEditor {
    fn new(
        action_name: &'static str,
        arguments: Option<SharedString>,
        temp_dir: Option<&std::path::Path>,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        cx.on_focus_in(&focus_handle, window, |this, window, cx| {
            this.editor.focus_handle(cx).focus(window, cx);
        })
        .detach();
        let editor = cx.new(|cx| {
            let mut editor = Editor::auto_height_unbounded(1, window, cx);
            Self::set_editor_text(&mut editor, arguments.clone(), window, cx);
            editor.set_read_only(true);
            editor
        });

        let temp_dir = temp_dir.map(|path| path.to_owned());
        cx.spawn_in(window, async move |this, cx| {
            let result = async {
                let (project, fs) = workspace.read_with(cx, |workspace, _cx| {
                    (
                        workspace.project().downgrade(),
                        workspace.app_state().fs.clone(),
                    )
                })?;

                let file_name = json_schema_store::normalized_action_file_name(action_name);

                let (buffer, backup_temp_dir) =
                    Self::create_temp_buffer(temp_dir, file_name.clone(), project.clone(), fs, cx)
                        .await
                        .context(concat!(
                            "Failed to create temporary buffer for action arguments. ",
                            "Auto-complete will not work"
                        ))?;

                let editor = cx.new_window_entity(|window, cx| {
                    let multi_buffer = cx.new(|cx| editor::MultiBuffer::singleton(buffer, cx));
                    let mut editor = Editor::new(
                        EditorMode::Full {
                            scale_ui_elements_with_buffer_font_size: true,
                            show_active_line_background: false,
                            sizing_behavior: SizingBehavior::SizeByContent,
                        },
                        multi_buffer,
                        project.upgrade(),
                        window,
                        cx,
                    );
                    editor.disable_mouse_wheel_zoom();
                    editor.set_searchable(false);
                    editor.disable_scrollbars_and_minimap(window, cx);
                    editor.set_show_edit_predictions(Some(false), window, cx);
                    editor.set_show_gutter(false, cx);
                    Self::set_editor_text(&mut editor, arguments, window, cx);
                    editor
                })?;

                this.update_in(cx, |this, window, cx| {
                    if this.editor.focus_handle(cx).is_focused(window) {
                        editor.focus_handle(cx).focus(window, cx);
                    }
                    this.editor = editor;
                    this.backup_temp_dir = backup_temp_dir;
                    this.is_loading = false;
                })?;

                anyhow::Ok(())
            }
            .await;
            if result.is_err() {
                let json_language = load_json_language(workspace.clone(), cx).await;
                this.update(cx, |this, cx| {
                    this.editor.update(cx, |editor, cx| {
                        if let Some(buffer) = editor.buffer().read(cx).as_singleton() {
                            buffer.update(cx, |buffer, cx| {
                                buffer.set_language(Some(json_language.clone()), cx)
                            });
                        }
                    })
                    // .context("Failed to load JSON language for editing keybinding action arguments input")
                })
                .ok();
                this.update(cx, |this, _cx| {
                    this.is_loading = false;
                })
                .ok();
            }
            result
        })
        .detach_and_log_err(cx);
        Self {
            editor,
            focus_handle,
            is_loading: true,
            backup_temp_dir: None,
        }
    }

    fn set_editor_text(
        editor: &mut Editor,
        arguments: Option<SharedString>,
        window: &mut Window,
        cx: &mut Context<Editor>,
    ) {
        if let Some(arguments) = arguments {
            editor.set_text(arguments, window, cx);
        } else {
            // TODO: default value from schema?
            editor.set_placeholder_text(ui::t("Action Arguments"), window, cx);
        }
    }

    async fn create_temp_buffer(
        temp_dir: Option<std::path::PathBuf>,
        file_name: String,
        project: WeakEntity<Project>,
        fs: Arc<dyn Fs>,
        cx: &mut AsyncApp,
    ) -> anyhow::Result<(Entity<language::Buffer>, Option<tempfile::TempDir>)> {
        let (temp_file_path, temp_dir) = {
            let file_name = file_name.clone();
            async move {
                let temp_dir_backup = match temp_dir.as_ref() {
                    Some(_) => None,
                    None => {
                        let temp_dir = paths::temp_dir();
                        let sub_temp_dir = tempfile::Builder::new()
                            .tempdir_in(temp_dir)
                            .context("Failed to create temporary directory")?;
                        Some(sub_temp_dir)
                    }
                };
                let dir_path = temp_dir.as_deref().unwrap_or_else(|| {
                    temp_dir_backup
                        .as_ref()
                        .expect("created backup tempdir")
                        .path()
                });
                let path = dir_path.join(file_name);
                fs.create_file(
                    &path,
                    fs::CreateOptions {
                        ignore_if_exists: true,
                        overwrite: true,
                    },
                )
                .await
                .context("Failed to create temporary file")?;
                anyhow::Ok((path, temp_dir_backup))
            }
        }
        .await
        .context("Failed to create backing file")?;

        project
            .update(cx, |project, cx| {
                project.open_local_buffer(temp_file_path, cx)
            })?
            .await
            .context("Failed to create buffer")
            .map(|buffer| (buffer, temp_dir))
    }
}

impl Render for ActionArgumentsEditor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let settings = theme_settings::ThemeSettings::get_global(cx);
        let colors = cx.theme().colors();

        let border_color = if self.is_loading {
            colors.border_disabled
        } else if self.focus_handle.contains_focused(window, cx) {
            colors.border_focused
        } else {
            colors.border_variant
        };

        let text_style = {
            TextStyleRefinement {
                font_size: Some(rems(0.875).into()),
                font_weight: Some(settings.buffer_font.weight),
                line_height: Some(relative(1.2)),
                color: self.is_loading.then_some(colors.text_disabled),
                ..Default::default()
            }
        };

        self.editor
            .update(cx, |editor, _| editor.set_text_style_refinement(text_style));

        h_flex()
            .min_h_8()
            .min_w_48()
            .px_2()
            .flex_grow_1()
            .rounded_md()
            .bg(cx.theme().colors().editor_background)
            .border_1()
            .border_color(border_color)
            .track_focus(&self.focus_handle)
            .child(self.editor.clone())
    }
}

struct KeyContextCompletionProvider {
    contexts: Vec<SharedString>,
}

impl CompletionProvider for KeyContextCompletionProvider {
    fn completions(
        &self,
        buffer: &Entity<language::Buffer>,
        buffer_position: language::Anchor,
        _trigger: editor::CompletionContext,
        _window: &mut Window,
        cx: &mut Context<Editor>,
    ) -> gpui::Task<anyhow::Result<Vec<project::CompletionResponse>>> {
        let buffer = buffer.read(cx);
        let mut count_back = 0;
        for char in buffer.reversed_chars_at(buffer_position) {
            if char.is_ascii_alphanumeric() || char == '_' {
                count_back += 1;
            } else {
                break;
            }
        }
        let start_anchor =
            buffer.anchor_before(buffer_position.to_offset(buffer).saturating_sub(count_back));
        let replace_range = start_anchor..buffer_position;
        gpui::Task::ready(Ok(vec![project::CompletionResponse {
            completions: self
                .contexts
                .iter()
                .map(|context| project::Completion {
                    replace_range: replace_range.clone(),
                    label: language::CodeLabel::plain(context.to_string(), None),
                    new_text: context.to_string(),
                    documentation: None,
                    source: project::CompletionSource::Custom,
                    icon_path: None,
                    icon_color: None,
                    match_start: None,
                    snippet_deduplication_key: None,
                    insert_text_mode: None,
                    confirm: None,
                    group: None,
                })
                .collect(),
            display_options: CompletionDisplayOptions::default(),
            is_incomplete: false,
        }]))
    }

    fn is_completion_trigger(
        &self,
        _buffer: &Entity<language::Buffer>,
        _position: language::Anchor,
        text: &str,
        _trigger_in_words: bool,
        _cx: &mut Context<Editor>,
    ) -> bool {
        text.chars()
            .last()
            .is_some_and(|last_char| last_char.is_ascii_alphanumeric() || last_char == '_')
    }
}

async fn load_json_language(workspace: WeakEntity<Workspace>, cx: &mut AsyncApp) -> Arc<Language> {
    let json_language_task = workspace
        .read_with(cx, |workspace, cx| {
            workspace
                .project()
                .read(cx)
                .languages()
                .language_for_name("JSON")
        })
        .context("Failed to load JSON language")
        .log_err();
    let json_language = match json_language_task {
        Some(task) => task.await.context("Failed to load JSON language").log_err(),
        None => None,
    };
    json_language.unwrap_or_else(|| {
        Arc::new(Language::new(
            LanguageConfig {
                name: "JSON".into(),
                ..Default::default()
            },
            Some(tree_sitter_json::LANGUAGE.into()),
        ))
    })
}

async fn load_keybind_context_language(
    workspace: WeakEntity<Workspace>,
    cx: &mut AsyncApp,
) -> Arc<Language> {
    let language_task = workspace
        .read_with(cx, |workspace, cx| {
            workspace
                .project()
                .read(cx)
                .languages()
                .language_for_name("Zed Keybind Context")
        })
        .context("Failed to load Zed Keybind Context language")
        .log_err();
    let language = match language_task {
        Some(task) => task
            .await
            .context("Failed to load Zed Keybind Context language")
            .log_err(),
        None => None,
    };
    language.unwrap_or_else(|| {
        Arc::new(Language::new(
            LanguageConfig {
                name: "Zed Keybind Context".into(),
                ..Default::default()
            },
            Some(tree_sitter_rust::LANGUAGE.into()),
        ))
    })
}

async fn save_keybinding_update(
    create: bool,
    existing: ProcessedBinding,
    action_mapping: &ActionMapping,
    new_args: Option<&str>,
    fs: &Arc<dyn Fs>,
    keyboard_mapper: &dyn PlatformKeyboardMapper,
    deprecated_aliases: &HashMap<&'static str, &'static str>,
    os: gpui::OperatingSystem,
) -> anyhow::Result<()> {
    let keymap_contents = settings::KeymapFile::load_keymap_file(fs)
        .await
        .context("Failed to load keymap file")?;

    let tab_size = infer_json_indent_size(&keymap_contents);

    let target = existing.update_target();

    let source = settings::KeybindUpdateTarget {
        context: action_mapping.context.as_deref(),
        keystrokes: &action_mapping.keystrokes,
        action_name: existing.action().name,
        action_arguments: new_args,
    };

    let operation = if !create {
        settings::KeybindUpdateOperation::Replace {
            target,
            target_keybind_source: existing.keybind_source().unwrap_or(KeybindSource::User),
            source,
        }
    } else {
        settings::KeybindUpdateOperation::Add {
            source,
            from: Some(target),
        }
    };

    let updated_keymap_contents = settings::KeymapFile::update_keybinding(
        operation,
        keymap_contents,
        tab_size,
        keyboard_mapper,
        deprecated_aliases,
        os,
    )
    .context(ui::t(
        "Could not save the shortcut. Check the keymap and reopen the binding.",
    ))?;
    fs.write(
        paths::keymap_file().as_path(),
        updated_keymap_contents.as_bytes(),
    )
    .await
    .context("Failed to write keymap file")?;

    telemetry::event!(
        "Keybinding Updated",
        create,
        source = existing.keybind_source().as_ref().map(KeybindSource::name)
    );
    Ok(())
}

async fn remove_keybinding(
    bindings: &[ProcessedBinding],
    selected: usize,
    fs: &Arc<dyn Fs>,
    keyboard_mapper: &dyn PlatformKeyboardMapper,
    deprecated_aliases: &HashMap<&'static str, &'static str>,
    os: gpui::OperatingSystem,
) -> anyhow::Result<()> {
    let existing = bindings.get(selected).context("No selected shortcut")?;
    if existing.keystrokes().is_none() {
        anyhow::bail!("Cannot remove a keybinding that does not exist");
    }
    let keymap_contents = settings::KeymapFile::load_keymap_file(fs)
        .await
        .context("Failed to load keymap file")?;
    let tab_size = infer_json_indent_size(&keymap_contents);

    let operation = match existing.keybind_source().unwrap_or(KeybindSource::User) {
        KeybindSource::User => settings::KeybindUpdateOperation::RemoveUser {
            bindings: bindings
                .iter()
                .map(ProcessedBinding::update_target)
                .collect(),
            selected,
        },
        source => settings::KeybindUpdateOperation::Remove {
            target: existing.update_target(),
            target_keybind_source: source,
        },
    };

    let updated_keymap_contents = settings::KeymapFile::update_keybinding(
        operation,
        keymap_contents,
        tab_size,
        keyboard_mapper,
        deprecated_aliases,
        os,
    )
    .context(ui::t(
        "Could not remove the shortcut. Check the keymap and reopen the binding.",
    ))?;
    fs.write(
        paths::keymap_file().as_path(),
        updated_keymap_contents.as_bytes(),
    )
    .await
    .context("Failed to write keymap file")?;

    telemetry::event!(
        "Keybinding Removed",
        source = existing.keybind_source().as_ref().map(KeybindSource::name)
    );
    Ok(())
}

fn collect_contexts_from_assets() -> Vec<SharedString> {
    let keymap_assets = [
        settings::default_keymap(),
        settings::vim_keymap(),
        util::asset_str::<SettingsAssets>(settings::SPECIFIC_OVERRIDES_KEYMAP_PATH),
    ];

    let mut contexts = HashSet::default();

    for keymap_asset in keymap_assets {
        let Ok(keymap) = KeymapFile::parse(&keymap_asset) else {
            continue;
        };

        for section in keymap.sections() {
            let context_expr = &section.context;
            let mut queue = Vec::new();
            let Ok(root_context) = gpui::KeyBindingContextPredicate::parse(context_expr) else {
                continue;
            };

            queue.push(root_context);
            while let Some(context) = queue.pop() {
                match context {
                    Identifier(ident) => {
                        contexts.insert(ident);
                    }
                    Equal(ident_a, ident_b) => {
                        contexts.insert(ident_a);
                        contexts.insert(ident_b);
                    }
                    NotEqual(ident_a, ident_b) => {
                        contexts.insert(ident_a);
                        contexts.insert(ident_b);
                    }
                    Descendant(ctx_a, ctx_b) => {
                        queue.push(*ctx_a);
                        queue.push(*ctx_b);
                    }
                    Not(ctx) => {
                        queue.push(*ctx);
                    }
                    And(ctx_a, ctx_b) => {
                        queue.push(*ctx_a);
                        queue.push(*ctx_b);
                    }
                    Or(ctx_a, ctx_b) => {
                        queue.push(*ctx_a);
                        queue.push(*ctx_b);
                    }
                }
            }
        }
    }

    let mut contexts = contexts.into_iter().collect::<Vec<_>>();
    contexts.sort();

    contexts
}

fn normalized_ctx_eq(
    a: &gpui::KeyBindingContextPredicate,
    b: &gpui::KeyBindingContextPredicate,
) -> bool {
    use gpui::KeyBindingContextPredicate::*;
    return match (a, b) {
        (Identifier(_), Identifier(_)) => a == b,
        (Equal(a_left, a_right), Equal(b_left, b_right)) => {
            (a_left == b_left && a_right == b_right) || (a_left == b_right && a_right == b_left)
        }
        (NotEqual(a_left, a_right), NotEqual(b_left, b_right)) => {
            (a_left == b_left && a_right == b_right) || (a_left == b_right && a_right == b_left)
        }
        (Descendant(a_parent, a_child), Descendant(b_parent, b_child)) => {
            normalized_ctx_eq(a_parent, b_parent) && normalized_ctx_eq(a_child, b_child)
        }
        (Not(a_expr), Not(b_expr)) => normalized_ctx_eq(a_expr, b_expr),
        // Handle double negation: !(!a) == a
        (Not(a_expr), b) if matches!(a_expr.as_ref(), Not(_)) => {
            let Not(a_inner) = a_expr.as_ref() else {
                unreachable!();
            };
            normalized_ctx_eq(b, a_inner)
        }
        (a, Not(b_expr)) if matches!(b_expr.as_ref(), Not(_)) => {
            let Not(b_inner) = b_expr.as_ref() else {
                unreachable!();
            };
            normalized_ctx_eq(a, b_inner)
        }
        (And(a_left, a_right), And(b_left, b_right))
            if matches!(a_left.as_ref(), And(_, _))
                || matches!(a_right.as_ref(), And(_, _))
                || matches!(b_left.as_ref(), And(_, _))
                || matches!(b_right.as_ref(), And(_, _)) =>
        {
            let mut a_operands = Vec::new();
            flatten_and(a, &mut a_operands);
            let mut b_operands = Vec::new();
            flatten_and(b, &mut b_operands);
            compare_operand_sets(&a_operands, &b_operands)
        }
        (And(a_left, a_right), And(b_left, b_right)) => {
            (normalized_ctx_eq(a_left, b_left) && normalized_ctx_eq(a_right, b_right))
                || (normalized_ctx_eq(a_left, b_right) && normalized_ctx_eq(a_right, b_left))
        }
        (Or(a_left, a_right), Or(b_left, b_right))
            if matches!(a_left.as_ref(), Or(_, _))
                || matches!(a_right.as_ref(), Or(_, _))
                || matches!(b_left.as_ref(), Or(_, _))
                || matches!(b_right.as_ref(), Or(_, _)) =>
        {
            let mut a_operands = Vec::new();
            flatten_or(a, &mut a_operands);
            let mut b_operands = Vec::new();
            flatten_or(b, &mut b_operands);
            compare_operand_sets(&a_operands, &b_operands)
        }
        (Or(a_left, a_right), Or(b_left, b_right)) => {
            (normalized_ctx_eq(a_left, b_left) && normalized_ctx_eq(a_right, b_right))
                || (normalized_ctx_eq(a_left, b_right) && normalized_ctx_eq(a_right, b_left))
        }
        _ => false,
    };

    fn flatten_and<'a>(
        pred: &'a gpui::KeyBindingContextPredicate,
        operands: &mut Vec<&'a gpui::KeyBindingContextPredicate>,
    ) {
        use gpui::KeyBindingContextPredicate::*;
        match pred {
            And(left, right) => {
                flatten_and(left, operands);
                flatten_and(right, operands);
            }
            _ => operands.push(pred),
        }
    }

    fn flatten_or<'a>(
        pred: &'a gpui::KeyBindingContextPredicate,
        operands: &mut Vec<&'a gpui::KeyBindingContextPredicate>,
    ) {
        use gpui::KeyBindingContextPredicate::*;
        match pred {
            Or(left, right) => {
                flatten_or(left, operands);
                flatten_or(right, operands);
            }
            _ => operands.push(pred),
        }
    }

    fn compare_operand_sets(
        a: &[&gpui::KeyBindingContextPredicate],
        b: &[&gpui::KeyBindingContextPredicate],
    ) -> bool {
        if a.len() != b.len() {
            return false;
        }

        // For each operand in a, find a matching operand in b
        let mut b_matched = vec![false; b.len()];
        for a_operand in a {
            let mut found = false;
            for (b_idx, b_operand) in b.iter().enumerate() {
                if !b_matched[b_idx] && normalized_ctx_eq(a_operand, b_operand) {
                    b_matched[b_idx] = true;
                    found = true;
                    break;
                }
            }
            if !found {
                return false;
            }
        }

        true
    }
}

impl SerializableItem for KeymapEditor {
    fn serialized_item_kind() -> &'static str {
        "KeymapEditor"
    }

    fn cleanup(
        workspace_id: workspace::WorkspaceId,
        alive_items: Vec<workspace::ItemId>,
        _window: &mut Window,
        cx: &mut App,
    ) -> gpui::Task<gpui::Result<()>> {
        let db = KeybindingEditorDb::global(cx);
        workspace::delete_unloaded_items(alive_items, workspace_id, "keybinding_editors", &db, cx)
    }

    fn deserialize(
        _project: Entity<project::Project>,
        workspace: WeakEntity<Workspace>,
        workspace_id: workspace::WorkspaceId,
        item_id: workspace::ItemId,
        window: &mut Window,
        cx: &mut App,
    ) -> gpui::Task<gpui::Result<Entity<Self>>> {
        let db = KeybindingEditorDb::global(cx);
        window.spawn(cx, async move |cx| {
            if db.get_keybinding_editor(item_id, workspace_id)?.is_some() {
                cx.update(|window, cx| cx.new(|cx| KeymapEditor::new(workspace, window, cx)))
            } else {
                Err(anyhow!("No keybinding editor to deserialize"))
            }
        })
    }

    fn serialize(
        &mut self,
        workspace: &mut Workspace,
        item_id: workspace::ItemId,
        _closing: bool,
        cx: &mut ui::Context<Self>,
    ) -> Option<gpui::Task<gpui::Result<()>>> {
        let workspace_id = workspace.database_id()?;
        let db = KeybindingEditorDb::global(cx);
        Some(cx.background_spawn(
            async move { db.save_keybinding_editor(item_id, workspace_id).await },
        ))
    }

    fn should_serialize(&self, _event: &Self::Event) -> bool {
        false
    }
}

mod persistence {
    use db::{query, sqlez::domain::Domain, sqlez_macros::sql};
    use workspace::WorkspaceDb;

    pub struct KeybindingEditorDb(db::sqlez::thread_safe_connection::ThreadSafeConnection);

    impl Domain for KeybindingEditorDb {
        const NAME: &str = stringify!(KeybindingEditorDb);

        const MIGRATIONS: &[&str] = &[sql!(
                CREATE TABLE keybinding_editors (
                    workspace_id INTEGER,
                    item_id INTEGER UNIQUE,

                    PRIMARY KEY(workspace_id, item_id),
                    FOREIGN KEY(workspace_id) REFERENCES workspaces(workspace_id)
                    ON DELETE CASCADE
                ) STRICT;
        )];
    }

    db::static_connection!(KeybindingEditorDb, [WorkspaceDb]);

    impl KeybindingEditorDb {
        query! {
            pub async fn save_keybinding_editor(
                item_id: workspace::ItemId,
                workspace_id: workspace::WorkspaceId
            ) -> Result<()> {
                INSERT OR REPLACE INTO keybinding_editors(item_id, workspace_id)
                VALUES (?, ?)
            }
        }

        query! {
            pub fn get_keybinding_editor(
                item_id: workspace::ItemId,
                workspace_id: workspace::WorkspaceId
            ) -> Result<Option<workspace::ItemId>> {
                SELECT item_id
                FROM keybinding_editors
                WHERE item_id = ? AND workspace_id = ?
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs::FakeFs;
    use gpui::{TestAppContext, VisualTestContext};
    use project::Project;
    use serde_json::json;
    use settings::KeymapFileLoadResult;
    use workspace::{AppState, MultiWorkspace};

    #[test]
    fn keymap_contexts_include_platform_controls_and_explicit_modes() {
        let contexts = collect_contexts_from_assets();
        for context in ["Editor", "with_preview", "VimControl", "helix_normal"] {
            assert!(contexts.iter().any(|value| value == context), "{context}");
        }
    }

    #[test]
    fn keymap_source_filters_keep_default_and_personal_bindings_separate() {
        let mut filters = SourceFilters::ALL;
        filters.user = false;
        filters.vim_defaults = false;
        assert!(filters.allows(Some(KeybindSource::Default)));
        assert!(filters.allows(Some(KeybindSource::Unknown)));
        assert!(filters.allows(None));
        assert!(!filters.allows(Some(KeybindSource::Vim)));
        assert!(!filters.allows(Some(KeybindSource::User)));

        let personal = SourceFilters {
            user: true,
            ..SourceFilters::default()
        };
        assert!(personal.allows(Some(KeybindSource::User)));
        assert!(!personal.allows(Some(KeybindSource::Default)));
        assert!(!personal.allows(Some(KeybindSource::Vim)));
    }

    async fn reload_keymap_from_file(fs: &Arc<FakeFs>, cx: &mut TestAppContext) {
        let content = fs.load(paths::keymap_file().as_path()).await.unwrap();
        cx.update(|cx| {
            let mut key_bindings = match KeymapFile::load(&content, cx) {
                KeymapFileLoadResult::Success { key_bindings } => key_bindings,
                KeymapFileLoadResult::SomeFailedToLoad { error_message, .. } => {
                    panic!("keymap failed to load: {error_message:?}")
                }
                KeymapFileLoadResult::JsonParseFailure { error } => {
                    panic!("keymap json parse failure: {error}")
                }
            };
            cx.clear_key_bindings();
            for key_binding in &mut key_bindings {
                key_binding.set_meta(KeybindSource::User.meta());
            }
            cx.bind_keys(key_bindings);
            KeymapEventChannel::trigger_keymap_changed(cx);
        });
    }

    async fn setup_keymap_editor(
        cx: &mut TestAppContext,
        keymap_content: &str,
    ) -> (Arc<FakeFs>, Entity<KeymapEditor>, VisualTestContext) {
        cx.update(|cx| {
            let _state = AppState::test(cx);
            editor::init(cx);
            cx.set_global(KeymapEventChannel::new());
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            paths::config_dir(),
            json!({ "keymap.json": keymap_content }),
        )
        .await;

        reload_keymap_from_file(&fs, cx).await;

        let project = Project::test(fs.clone(), [], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        let mut cx = VisualTestContext::from_window(window_handle.into(), cx);
        let keymap_editor = cx
            .update(|window, cx| cx.new(|cx| KeymapEditor::new(workspace.downgrade(), window, cx)));
        cx.run_until_parked();
        (fs, keymap_editor, cx)
    }

    fn visible_rows_for_action(editor: &KeymapEditor, action_name: &str) -> Vec<usize> {
        editor
            .matches
            .iter()
            .enumerate()
            .filter(|(_, string_match)| {
                let binding = &editor.keybindings[string_match.candidate_id];
                binding.action().name == action_name && binding.keystrokes().is_some()
            })
            .map(|(index, _)| index)
            .collect()
    }

    async fn mounted_keymap(
        cx: &mut TestAppContext,
        contents: &str,
    ) -> (
        Arc<FakeFs>,
        Entity<KeymapEditor>,
        Entity<Workspace>,
        VisualTestContext,
    ) {
        let (fs, editor, mut view) = setup_keymap_editor(cx, contents).await;
        let workspace = editor.read_with(&view, |editor, _| {
            editor.workspace.upgrade().expect("workspace")
        });
        workspace.update_in(&mut view, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(editor.clone()), None, true, window, cx);
            window.activate_window();
        });
        view.run_until_parked();
        (fs, editor, workspace, view)
    }

    fn shortcut_request(keys: &'static str, argument: &str) -> ChangeKeybinding {
        ChangeKeybinding {
            action: "zed::OpenBrowser".into(),
            binding: Some(zed_actions::KeybindingTarget {
                context: Some("Editor".into()),
                arguments: Some(json!({"url":argument}).to_string().into()),
                keystrokes: vec![KeybindingKeystroke::from_keystroke(
                    gpui::Keystroke::parse(keys).expect("valid key"),
                )],
                source: Some(KeybindSource::User.meta()),
            }),
        }
    }

    const MULTIPLE_ACTIONS: &str = r#"[
      {"context":"Workspace","bindings":{"ctrl-f10":["zed::OpenBrowser",{"url":"other"}]}},
      {"context":"Editor","bindings":{"ctrl-f9":["zed::OpenBrowser",{"url":"first"}],"ctrl-f10":["zed::OpenBrowser",{"url":"second"}]}}
    ]"#;

    #[gpui::test]
    async fn keybinding_resize_preserves_query_selection_and_shortcut(cx: &mut TestAppContext) {
        let (_, editor, _, mut view) = mounted_keymap(cx, MULTIPLE_ACTIONS).await;
        editor.update_in(&mut view, |editor, window, cx| {
            editor.filter_editor.update(cx, |input, cx| {
                input.set_text("open browser", window, cx);
            });
        });
        view.run_until_parked();
        let target = shortcut_request("ctrl-f10", "second")
            .binding
            .expect("shortcut");
        editor.update_in(&mut view, |editor, window, cx| {
            let row = editor
                .matches
                .iter()
                .position(|item| {
                    editor
                        .keybindings
                        .get(item.candidate_id)
                        .is_some_and(|binding| binding.matches_target(&target))
                })
                .expect("exact binding");
            editor.select_index(row, Some(ScrollStrategy::Center), window, cx);
        });
        for (width, compact) in [(1250., false), (460., true), (1250., false)] {
            view.simulate_resize(gpui::size(px(width), px(580.)));
            view.run_until_parked();
            editor.read_with(&view, |editor, cx| {
                assert_eq!(editor.compact, compact);
                assert_eq!(editor.current_action_query(cx), "open browser");
                assert!(
                    editor
                        .selected_binding()
                        .is_some_and(|binding| binding.matches_target(&target))
                );
            });
            #[cfg(debug_assertions)]
            if compact {
                let filter = view.debug_bounds("keymap-filter").expect("search input");
                let row = view.debug_bounds("keymap-compact-0").expect("two-line row");
                assert!(filter.size.width > px(180.), "{filter:?}");
                assert!(row.size.height >= px(30.), "{row:?}");
            }
        }
    }

    #[gpui::test]
    async fn keybinding_selects_only_the_current_context_and_arguments(cx: &mut TestAppContext) {
        let (fs, editor, workspace, mut view) = mounted_keymap(cx, MULTIPLE_ACTIONS).await;
        let path = paths::keymap_file().as_path();
        let writes = fs.write_count_for_path(path);
        let request = shortcut_request("ctrl-f10", "second");
        assert!(
            !serde_json::to_string(&request)
                .expect("serialized")
                .contains("second")
        );
        editor.update_in(&mut view, |editor, window, cx| {
            editor.filter_state = FilterState::Conflicts;
            editor.source_filters.user = false;
            editor.search_mode = SearchMode::KeyStroke { exact_match: true };
            editor.request_binding(shortcut_request("ctrl-f9", "first"), window, cx);
            editor.request_binding(request.clone(), window, cx);
        });
        view.run_until_parked();
        let modal = workspace
            .read_with(&view, |ws, cx| ws.active_modal::<KeybindingEditorModal>(cx))
            .expect("edit exact binding");
        modal.update_in(&mut view, |modal, window, cx| {
            assert!(!modal.creating);
            assert!(
                modal
                    .editing_keybind
                    .matches_target(request.binding.as_ref().expect("target"))
            );
            assert_eq!(modal.context_editor.read(cx).text(cx), "Editor");
            assert_eq!(
                modal
                    .validate_action_arguments(cx)
                    .expect("arguments")
                    .as_deref(),
                Some(r#"{"url":"second"}"#)
            );
            modal.cancel(&menu::Cancel, window, cx);
        });
        view.run_until_parked();
        assert_eq!(fs.write_count_for_path(path), writes);
        assert_eq!(fs.load(path).await.expect("original"), MULTIPLE_ACTIONS);
    }

    #[gpui::test]
    async fn keybinding_unbound_action_opens_creation_without_reusing_other_contexts(
        cx: &mut TestAppContext,
    ) {
        let (fs, editor, workspace, mut view) = mounted_keymap(
            cx,
            r#"[{"context":"Terminal","bindings":{"ctrl-k":"zed::OpenKeymap"}}]"#,
        )
        .await;
        let path = paths::keymap_file().as_path();
        let before = fs.write_count_for_path(path);
        editor.update_in(&mut view, |editor, window, cx| {
            editor.request_binding(
                ChangeKeybinding {
                    action: "zed::OpenKeymap".into(),
                    binding: None,
                },
                window,
                cx,
            )
        });
        view.run_until_parked();
        let modal = workspace
            .read_with(&view, |ws, cx| ws.active_modal::<KeybindingEditorModal>(cx))
            .expect("new binding");
        modal.read_with(&view, |modal, cx| {
            assert!(modal.creating);
            assert_eq!(
                modal.get_selected_action_name(cx).expect("exact action"),
                "zed::OpenKeymap"
            );
            assert!(modal.context_editor.read(cx).text(cx).is_empty());
            assert!(modal.keybind_editor.read(cx).keystrokes().is_empty());
        });
        assert_eq!(fs.write_count_for_path(path), before);
    }

    #[gpui::test(iterations = 5)]
    async fn keybinding_stale_query_or_reloaded_candidates_cannot_open_a_dialog(
        cx: &mut TestAppContext,
    ) {
        let (fs, editor, workspace, mut view) = mounted_keymap(cx, MULTIPLE_ACTIONS).await;
        let path = paths::keymap_file().as_path();
        let before = fs.write_count_for_path(path);
        for change in 0..5 {
            editor.update_in(&mut view, |editor, window, cx| {
                editor.request_binding(shortcut_request("ctrl-f10", "second"), window, cx);
                match change {
                    0 => editor.filter_editor.update(cx, |filter, cx| {
                        filter.set_text("no such action 012345", window, cx)
                    }),
                    1 => editor.toggle_user_bindings_filter(window, cx),
                    2 => editor.on_keymap_changed(window, cx),
                    3 => window.focus(&editor.focus_handle, cx),
                    _ => editor.request_binding(shortcut_request("ctrl-f9", "second"), window, cx),
                }
            });
            view.run_until_parked();
            assert!(
                workspace.read_with(&view, |ws, cx| ws
                    .active_modal::<KeybindingEditorModal>(cx)
                    .is_none()),
                "change {change}"
            );
            editor.read_with(&view, |editor, _| {
                assert!(editor.pending_change.is_none());
                assert!(
                    editor
                        .matches
                        .iter()
                        .all(|item| item.candidate_id < editor.keybindings.len())
                );
                if change == 0 {
                    assert!(editor.matches.is_empty());
                }
            });
        }
        assert_eq!(fs.write_count_for_path(path), before);
    }

    #[gpui::test]
    async fn keybinding_recomputes_the_excluded_row_after_a_reload(cx: &mut TestAppContext) {
        let (fs, editor, workspace, mut view) = mounted_keymap(cx, MULTIPLE_ACTIONS).await;
        let path = paths::keymap_file().as_path();
        let request = shortcut_request("ctrl-f10", "second");
        editor.update_in(&mut view, |editor, window, cx| {
            editor.request_binding(request, window, cx)
        });
        view.run_until_parked();
        let modal = workspace
            .read_with(&view, |ws, cx| ws.active_modal::<KeybindingEditorModal>(cx))
            .expect("initial binding");
        let reordered = r#"[{"context":"Editor","bindings":{"ctrl-f10":["zed::OpenBrowser",{"url":"second"}],"ctrl-f9":["zed::OpenBrowser",{"url":"first"}],"ctrl-f8":"zed::OpenKeymap"}}]"#;
        fs.write(path, reordered.as_bytes())
            .await
            .expect("external edit");
        reload_keymap_from_file(&fs, &mut view).await;
        view.run_until_parked();
        let writes = fs.write_count_for_path(path);
        modal.update(&mut view, |modal, cx| {
            let index = modal.editing_index(editor.read(cx)).expect("moved row");
            assert_eq!(index, 0);
            modal.keybind_editor.update(cx, |input, cx| {
                input.set_keystrokes(
                    vec![KeybindingKeystroke::from_keystroke(
                        gpui::Keystroke::parse("ctrl-f8").expect("conflicting key"),
                    )],
                    cx,
                )
            });
            assert_eq!(modal.get_matching_bindings_count(cx), 1);
            modal.save_or_display_error(cx);
            assert!(modal.error.is_some());
            assert!(!modal.saving);
        });
        view.run_until_parked();
        assert_eq!(fs.write_count_for_path(path), writes);
        let altered = reordered.replace("second", "different");
        fs.write(path, altered.as_bytes())
            .await
            .expect("replace target");
        reload_keymap_from_file(&fs, &mut view).await;
        view.run_until_parked();
        let writes = fs.write_count_for_path(path);
        modal.update(&mut view, |modal, cx| {
            assert!(modal.editing_index(editor.read(cx)).is_none());
            modal.save_or_display_error(cx);
            assert!(!modal.saving);
            assert!(modal.error.as_ref().is_some_and(
                |err| err.content == ui::t("This shortcut has changed. Choose it again.")
            ));
        });
        view.run_until_parked();
        assert_eq!(fs.write_count_for_path(path), writes);
        assert_eq!(fs.load(path).await.expect("preserved"), altered);
    }

    #[gpui::test]
    async fn keybinding_platform_save_records_then_saves_once(cx: &mut TestAppContext) {
        let personal =
            r#"[{"context":"KeymapEditor","bindings":{"ctrl-alt-f10":"zed::OpenKeymap"}}]"#;
        let (fs, editor, workspace, mut view) = mounted_keymap(cx, personal).await;
        view.update(|_, cx| {
            let user = cx
                .key_bindings()
                .borrow()
                .bindings()
                .cloned()
                .collect::<Vec<_>>();
            cx.clear_key_bindings();
            for path in [
                settings::DEFAULT_KEYMAP_PATH,
                settings::SPECIFIC_OVERRIDES_KEYMAP_PATH,
            ] {
                let defaults = KeymapFile::load_asset_allow_partial_failure(path, cx)
                    .expect("platform keymap");
                cx.bind_keys(
                    defaults
                        .into_iter()
                        .map(|binding| binding.with_meta(KeybindSource::Default.meta())),
                );
            }
            cx.bind_keys(user);
            KeymapEventChannel::trigger_keymap_changed(cx);
        });
        view.run_until_parked();
        editor.update_in(&mut view, |editor, window, cx| {
            editor.selected_index = visible_rows_for_action(editor, "zed::OpenKeymap")
                .first()
                .copied();
            editor.edit_binding(&EditBinding, window, cx);
        });
        view.run_until_parked();
        let modal = workspace
            .read_with(&view, |ws, cx| ws.active_modal::<KeybindingEditorModal>(cx))
            .expect("binding dialog");
        let input = modal.read_with(&view, |modal, _| modal.keybind_editor.clone());
        let save = if cfg!(target_os = "macos") {
            "cmd-enter"
        } else {
            "ctrl-enter"
        };
        let shortcut = gpui::Keystroke::parse(save).expect("save shortcut");
        let path = paths::keymap_file().as_path();
        let writes = fs.write_count_for_path(path);
        view.update(|window, cx| {
            window.draw(cx).clear(cx);
            assert!(input.focus_handle(cx).is_focused(window));
        });
        view.simulate_keystrokes("enter");
        view.update(|window, cx| window.draw(cx).clear(cx));
        view.simulate_keystrokes(save);
        input.update_in(&mut view, |input, window, _| {
            assert!(input.is_recording(window));
            assert!(matches!(input.keystrokes(), [key] if shortcut.should_match(key)));
        });
        assert_eq!(fs.write_count_for_path(path), writes);
        assert_eq!(fs.load(path).await.expect("unchanged binding"), personal);

        view.simulate_keystrokes("escape escape escape");
        let displayed = view.update(|window, cx| {
            window.draw(cx).clear(cx);
            let focus = input.focus_handle(cx);
            assert!(focus.is_focused(window));
            assert!(!input.read(cx).is_recording(window));
            window.highest_precedence_binding_for_action_in(&menu::Confirm, &focus)
        });
        assert_eq!(fs.write_count_for_path(path), writes);
        view.simulate_keystrokes(save);
        view.run_until_parked();
        assert_eq!(fs.write_count_for_path(path), writes + 1);
        assert!(workspace.read_with(&view, |ws, cx| {
            ws.active_modal::<KeybindingEditorModal>(cx).is_none()
        }));
        let content = fs.load(path).await.expect("saved binding");
        view.update(|_, cx| {
            let KeymapFileLoadResult::Success { key_bindings } = KeymapFile::load(&content, cx)
            else {
                panic!("the saved keymap must load");
            };
            let [binding] = key_bindings.as_slice() else {
                panic!("replace only the edited binding");
            };
            assert_eq!(binding.action().name(), "zed::OpenKeymap");
            assert!(matches!(binding.keystrokes(), [key] if shortcut.should_match(key)));
        });
        assert!(
            displayed.is_some_and(
                |binding| matches!(binding.keystrokes(), [key] if shortcut.should_match(key))
            ),
            "the focused recorder must advertise the same shortcut that saved the binding"
        );
    }

    #[gpui::test]
    async fn keybinding_confirm_while_a_save_is_pending_writes_once(cx: &mut TestAppContext) {
        let (fs, editor, mut view) =
            setup_keymap_editor(cx, r#"[{"bindings":{"ctrl-f11":"zed::OpenKeymap"}}]"#).await;
        let workspace = editor.update_in(&mut view, |editor, window, cx| {
            editor.selected_index = visible_rows_for_action(editor, "zed::OpenKeymap")
                .first()
                .copied();
            editor.edit_binding(&EditBinding, window, cx);
            editor.workspace.clone()
        });
        let modal = workspace
            .read_with(&view, |workspace, cx| {
                workspace.active_modal::<KeybindingEditorModal>(cx)
            })
            .expect("workspace")
            .expect("binding dialog");
        let path = paths::keymap_file().as_path();
        let writes = fs.write_count_for_path(path);
        modal.update_in(&mut view, |modal, window, cx| {
            modal.keybind_editor.update(cx, |input, cx| {
                let key = gpui::Keystroke::parse("ctrl-f10").expect("valid key");
                input.set_keystrokes(vec![KeybindingKeystroke::from_keystroke(key)], cx);
            });
            modal.confirm(&menu::Confirm, window, cx);
            modal.confirm(&menu::Confirm, window, cx);
        });
        view.run_until_parked();
        assert_eq!(fs.write_count_for_path(path), writes + 1);
        let content = fs.load(path).await.expect("saved binding");
        assert!(content.contains("ctrl-f10") && !content.contains("ctrl-f11"));
    }

    #[gpui::test]
    async fn keybinding_action_completion_replaces_the_whole_query(cx: &mut TestAppContext) {
        let (_, keymap, mut view) = setup_keymap_editor(cx, "[]").await;
        let field = keymap.read_with(&view, |keymap, _| keymap.filter_editor.clone());
        let name = "editor::ToggleBreakpoint";
        let provider = ActionCompletionProvider::new(vec![name, "editor::SelectAll"], true);
        for (query, prefix) in [
            ("切换断点", "切换断点"),
            ("toggle breakpoint", "toggle breakpoint"),
            ("editor::ToggleBreakpoint", "editor::ToggleBreakpoint"),
            ("切换断点xx", "切换断点"),
        ] {
            let buffer = view.update(|_, cx| cx.new(|cx| language::Buffer::local(query, cx)));
            let position = buffer.read_with(&view, |buffer, _| buffer.anchor_before(prefix.len()));
            let (trigger, responses) = field.update_in(&mut view, |_, window, cx| {
                let trigger = provider.is_completion_trigger(&buffer, position, prefix, true, cx);
                let responses = provider.completions(
                    &buffer,
                    position,
                    serde_json::from_value(json!({"triggerKind": 1})).expect("explicit completion"),
                    window,
                    cx,
                );
                (trigger, responses)
            });
            let responses = responses.await.expect("action completions");
            let [completion] = responses.first().expect("response").completions.as_slice() else {
                panic!("expected a single matching action for {query}");
            };
            assert_eq!(completion.new_text, name);
            buffer.read_with(&view, |buffer, _| {
                assert_eq!(
                    completion.replace_range.start.to_offset(buffer),
                    0,
                    "{query}"
                );
                assert_eq!(completion.replace_range.end.to_offset(buffer), query.len());
            });
            assert!(trigger, "{query}");
        }
    }

    #[test]
    fn action_search_keeps_english_without_repeating_it_in_the_keymap() {
        let action = "editor::ToggleBreakpoint";
        let translated = ActionName::new(action, true);
        let english = ActionName::new(action, false);
        assert_eq!(translated.display.as_str(), "编辑器：切换断点");
        assert_eq!(english.display, english.searchable);
        assert_eq!(
            translated.searchable,
            command_palette::bilingual_command_name(action, &english.display)
        );
        let unknown = ActionName::new("example::UntranslatedCommand", true);
        assert_eq!(unknown.display, unknown.searchable);
    }

    #[test]
    fn test_partial_keystroke_matching() {
        // A released modifier becomes a key, but must still act as a modifier in partial searches.
        for (query, binding, expected) in [
            ("ctrl", "ctrl-f1", true),
            ("alt", "alt-f1", true),
            ("shift", "shift-f1", true),
            ("cmd", "cmd-f1", true),
            ("fn", "fn-f1", true),
            ("ctrl", "ctrl", true),
            ("ctrl", "alt-f1", false),
            ("alt", "shift-f1", false),
            ("shift", "cmd-f1", false),
            ("cmd", "fn-f1", false),
            ("fn", "ctrl-f1", false),
            ("ctrl-shift", "ctrl-shift-f1", true),
            ("ctrl-shift", "shift-f1", false),
            ("f1", "ctrl-f1", true),
            ("ctrl-f1", "ctrl-shift-f1", true),
            ("ctrl-f1", "f1", false),
            ("f1", "f2", false),
            ("a->a", "ctrl-a", true),
            ("a->å", "ctrl-a", false),
        ] {
            let query = KeybindingKeystroke::from_keystroke(
                gpui::Keystroke::parse(query).expect("valid query"),
            );
            let binding = KeybindingKeystroke::from_keystroke(
                gpui::Keystroke::parse(binding).expect("valid binding"),
            );
            assert_eq!(
                keystroke_matches_partially(&query, &binding),
                expected,
                "query: {query:?}, binding: {binding:?}"
            );
        }
    }

    #[gpui::test]
    async fn test_modifier_search_keeps_matching_shortcuts_after_release(cx: &mut TestAppContext) {
        let keymap_content = r#"[{"bindings": {
            "ctrl-k": "zed::OpenKeymap",
            "ctrl": "zed::OpenKeymap"
        }}]"#;
        let (_fs, keymap_editor, mut cx) = setup_keymap_editor(cx, keymap_content).await;
        let workspace = keymap_editor.read_with(&cx, |editor, _| editor.workspace.clone());
        // Mount and activate the editor so keystroke search installs its interceptor.
        workspace
            .update_in(&mut cx, |workspace, window, cx| {
                workspace.add_item_to_active_pane(
                    Box::new(keymap_editor.clone()),
                    None,
                    true,
                    window,
                    cx,
                );
                window.activate_window();
            })
            .expect("workspace exists");
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
        keymap_editor.update_in(&mut cx, |editor, window, cx| {
            editor.toggle_keystroke_search(&ToggleKeystrokeSearch, window, cx);
            editor.toggle_exact_keystroke_matching(&ToggleExactKeystrokeMatching, window, cx);
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));

        // While held, Control is a modifier query that finds Ctrl-K.
        cx.simulate_modifiers_change(gpui::Modifiers::control());
        cx.run_until_parked();
        keymap_editor.read_with(&cx, |editor, cx| {
            assert_eq!(visible_rows_for_action(editor, "zed::OpenKeymap").len(), 1);
            let query = editor.current_keystroke_query(cx);
            assert_eq!(query.len(), 1);
            assert!(query[0].key().is_empty());
            assert!(query[0].modifiers().control);
        });

        // On release, Control becomes a key but partial search must match both forms.
        cx.simulate_modifiers_change(gpui::Modifiers::none());
        cx.run_until_parked();
        keymap_editor.read_with(&cx, |editor, cx| {
            let query = editor.current_keystroke_query(cx);
            assert_eq!(query.len(), 1);
            assert_eq!(query[0].key(), "control");
            assert!(!query[0].modifiers().modified());
            assert_eq!(
                visible_rows_for_action(editor, "zed::OpenKeymap").len(),
                2,
                "Control must find both the standalone binding and Ctrl-K; query: {:?}",
                query
            );
        });

        // Exact search narrows the same query to the standalone Control binding.
        keymap_editor.update_in(&mut cx, |editor, window, cx| {
            editor.toggle_exact_keystroke_matching(&ToggleExactKeystrokeMatching, window, cx);
        });
        cx.run_until_parked();
        keymap_editor.read_with(&cx, |editor, _| {
            let rows = visible_rows_for_action(editor, "zed::OpenKeymap");
            assert_eq!(rows.len(), 1);
            let binding = &editor.keybindings[editor.matches[rows[0]].candidate_id];
            let keystrokes = binding.keystrokes().expect("binding has keystrokes");
            assert_eq!(keystrokes.len(), 1);
            assert_eq!(keystrokes[0].key(), "control");
        });

        // Returning to partial search restores both matches.
        keymap_editor.update_in(&mut cx, |editor, window, cx| {
            editor.toggle_exact_keystroke_matching(&ToggleExactKeystrokeMatching, window, cx);
        });
        cx.run_until_parked();
        keymap_editor.read_with(&cx, |editor, _| {
            assert_eq!(visible_rows_for_action(editor, "zed::OpenKeymap").len(), 2);
        });
    }

    #[gpui::test]
    async fn keymap_editor_never_resurrects_a_stale_binding(cx: &mut TestAppContext) {
        let initial = r#"[{
            "context": "Editor",
            "bindings": {"ctrl-f11": ["zed::OpenBrowser", {"url":"synthetic-argument"}]}
        }]"#;
        let (fs, editor, mut view) = setup_keymap_editor(cx, initial).await;
        let path = paths::keymap_file().as_path();
        let original_writes = fs.write_count_for_path(path);
        let (binding, mapper, aliases, os, workspace) =
            editor.update_in(&mut view, |editor, window, cx| {
                editor.selected_index = visible_rows_for_action(editor, "zed::OpenBrowser")
                    .first()
                    .copied();
                let binding = editor
                    .selected_binding()
                    .expect("mapped browser action")
                    .clone();
                editor.edit_binding(&EditBinding, window, cx);
                (
                    binding,
                    cx.keyboard_mapper().clone(),
                    cx.deprecated_actions_to_preferred_actions().clone(),
                    cx.platform_info().os,
                    editor.workspace.clone(),
                )
            });
        view.run_until_parked();
        let modal = workspace
            .read_with(&view, |workspace, cx| {
                workspace.active_modal::<KeybindingEditorModal>(cx)
            })
            .expect("live workspace")
            .expect("edit dialog");
        modal.update_in(&mut view, |modal, window, cx| {
            modal.cancel(&menu::Cancel, window, cx)
        });
        view.run_until_parked();
        assert_eq!(fs.write_count_for_path(path), original_writes);
        assert_eq!(fs.load(path).await.expect("unchanged"), initial);

        let filesystem: Arc<dyn Fs> = fs.clone();
        let mapping = binding.get_action_mapping().expect("existing mapping");
        for current in [
            "[]".to_owned(),
            initial.replace("synthetic-argument", "other"),
            initial.replace("bindings", "unbind"),
            initial.replace("ctrl-f11", "ctrl-f9"),
        ] {
            fs.write(path, current.as_bytes())
                .await
                .expect("external edit");
            let writes = fs.write_count_for_path(path);
            let error = save_keybinding_update(
                false,
                binding.clone(),
                &mapping,
                Some(r#"{"url":"new-argument"}"#),
                &filesystem,
                mapper.as_ref(),
                &aliases,
                os,
            )
            .await
            .expect_err("stale replacement");
            assert!(!format!("{error:#}").contains("argument"));
            assert!(
                remove_keybinding(
                    std::slice::from_ref(&binding),
                    0,
                    &filesystem,
                    mapper.as_ref(),
                    &aliases,
                    os
                )
                .await
                .is_err()
            );
            assert_eq!(fs.write_count_for_path(path), writes);
            assert_eq!(fs.load(path).await.expect("preserved"), current);
        }
    }

    const OVERLAPPING_SHORTCUTS: &str = r#"[
        { "bindings": { "ctrl-a": "zed::OpenKeymap" } },
        { "bindings": { "ctrl-a": "editor::SelectAll" } },
        { "bindings": { "ctrl-a": "zed::OpenKeymap" } }
    ]"#;

    #[gpui::test]
    async fn keybinding_delete_removes_the_selected_occurrence_not_the_first(
        cx: &mut TestAppContext,
    ) {
        let (fs, editor, mut view) = setup_keymap_editor(cx, OVERLAPPING_SHORTCUTS).await;
        let path = paths::keymap_file().as_path();
        editor.update_in(&mut view, |editor, window, cx| {
            let rows = visible_rows_for_action(editor, "zed::OpenKeymap");
            assert_eq!(rows.len(), 2);
            editor.selected_index = rows.last().copied();
            editor.delete_binding(&DeleteBinding, window, cx);
        });
        view.run_until_parked();
        let text = fs.load(path).await.expect("saved keymap");
        let entries = KeymapFile::parse(&text).expect("keymap");
        let order = entries
            .sections()
            .flat_map(|s| s.bindings())
            .map(|(_, v)| v.to_string())
            .collect::<Vec<_>>();
        assert_eq!(order, ["zed::OpenKeymap", "editor::SelectAll"]);
    }

    #[gpui::test]
    async fn keybinding_changed_override_order_never_deletes_a_stale_row(cx: &mut TestAppContext) {
        let (fs, editor, mut view) = setup_keymap_editor(cx, OVERLAPPING_SHORTCUTS).await;
        let path = paths::keymap_file().as_path();
        let changed = OVERLAPPING_SHORTCUTS.replace("editor::SelectAll", "editor::Undo");
        fs.write(path, changed.as_bytes())
            .await
            .expect("external change before watcher");
        let writes = fs.write_count_for_path(path);
        editor.update_in(&mut view, |editor, window, cx| {
            editor.selected_index = visible_rows_for_action(editor, "zed::OpenKeymap")
                .last()
                .copied();
            editor.delete_binding(&DeleteBinding, window, cx);
        });
        view.run_until_parked();
        assert_eq!(fs.write_count_for_path(path), writes);
        assert_eq!(fs.load(path).await.expect("preserved"), changed);
    }

    #[gpui::test]
    async fn test_delete_one_of_two_identical_user_bindings(cx: &mut TestAppContext) {
        let keymap_content = r#"[
    {
        "bindings": {
            "alt-cmd-shift-c": "zed::OpenKeymap"
        }
    },
    {
        "bindings": {
            "alt-cmd-shift-c": "zed::OpenKeymap"
        }
    }
]"#;
        let (fs, keymap_editor, mut cx) = setup_keymap_editor(cx, keymap_content).await;
        let cx = &mut cx;

        let rows = keymap_editor.read_with(cx, |editor, _| {
            visible_rows_for_action(editor, "zed::OpenKeymap")
        });
        assert_eq!(
            rows.len(),
            2,
            "expected the two duplicate bindings to show as two rows"
        );

        keymap_editor.update_in(cx, |editor, window, cx| {
            editor.selected_index = Some(rows[1]);
            editor.delete_binding(&DeleteBinding, window, cx);
        });
        cx.run_until_parked();

        let content = fs.load(paths::keymap_file().as_path()).await.unwrap();
        assert_eq!(
            content.matches("alt-cmd-shift-c").count(),
            1,
            "expected exactly one binding remaining in the keymap file, got:\n{content}"
        );

        // Simulate the keymap file watcher reacting to the change.
        reload_keymap_from_file(&fs, cx).await;
        cx.run_until_parked();

        let rows = keymap_editor.read_with(cx, |editor, _| {
            visible_rows_for_action(editor, "zed::OpenKeymap")
        });
        assert_eq!(rows.len(), 1, "expected one row remaining after deletion");
    }

    // Regression test: one of the two entries in the keymap file uses a
    // deprecated alias of the action (`editor::CopyRelativePath` instead of
    // `workspace::CopyRelativePath`). Both rows display identically in the
    // keymap editor (aliases resolve to the canonical action on load), but
    // deletion targets the canonical action name, so `KeymapFile::update_keybinding`
    // used to never find the alias entry, making it impossible to delete.
    #[gpui::test]
    async fn test_delete_binding_with_deprecated_action_alias(cx: &mut TestAppContext) {
        let keymap_content = r#"[
    {
        "bindings": {
            "alt-cmd-shift-c": "editor::CopyRelativePath"
        }
    },
    {
        "bindings": {
            "alt-cmd-shift-c": "workspace::CopyRelativePath"
        }
    }
]"#;
        let (fs, keymap_editor, mut cx) = setup_keymap_editor(cx, keymap_content).await;
        let cx = &mut cx;

        let rows = keymap_editor.read_with(cx, |editor, _| {
            visible_rows_for_action(editor, "workspace::CopyRelativePath")
        });
        assert_eq!(
            rows.len(),
            2,
            "both the alias and the canonical entry should show as (identical) rows"
        );

        // Delete the first row. Both rows report the canonical action name, so
        // `find_binding` matches the canonical file entry and removes it.
        keymap_editor.update_in(cx, |editor, window, cx| {
            editor.selected_index = Some(rows[0]);
            editor.delete_binding(&DeleteBinding, window, cx);
        });
        cx.run_until_parked();

        let content = fs.load(paths::keymap_file().as_path()).await.unwrap();
        assert_eq!(
            content.matches("alt-cmd-shift-c").count(),
            1,
            "first deletion should remove one of the two entries, got:\n{content}"
        );

        // Simulate the keymap file watcher reacting to the change.
        reload_keymap_from_file(&fs, cx).await;
        cx.run_until_parked();

        let rows = keymap_editor.read_with(cx, |editor, _| {
            visible_rows_for_action(editor, "workspace::CopyRelativePath")
        });
        assert_eq!(
            rows.len(),
            1,
            "one row should remain after the first deletion"
        );

        // Delete the remaining row (the alias entry). `find_binding` must
        // resolve the deprecated alias in the file to the canonical action
        // name to find and remove it.
        keymap_editor.update_in(cx, |editor, window, cx| {
            editor.selected_index = Some(rows[0]);
            editor.delete_binding(&DeleteBinding, window, cx);
        });
        cx.run_until_parked();

        let content = fs.load(paths::keymap_file().as_path()).await.unwrap();
        assert_eq!(
            content.matches("alt-cmd-shift-c").count(),
            0,
            "second deletion should remove the remaining (alias) entry, got:\n{content}"
        );
    }

    #[test]
    fn normalized_ctx_cmp() {
        #[track_caller]
        fn cmp(a: &str, b: &str) -> bool {
            let a = gpui::KeyBindingContextPredicate::parse(a)
                .expect("Failed to parse keybinding context a");
            let b = gpui::KeyBindingContextPredicate::parse(b)
                .expect("Failed to parse keybinding context b");
            normalized_ctx_eq(&a, &b)
        }

        // Basic equality - identical expressions
        assert!(cmp("a && b", "a && b"));
        assert!(cmp("a || b", "a || b"));
        assert!(cmp("a == b", "a == b"));
        assert!(cmp("a != b", "a != b"));
        assert!(cmp("a > b", "a > b"));
        assert!(cmp("!a", "!a"));

        // AND operator - associative/commutative
        assert!(cmp("a && b", "b && a"));
        assert!(cmp("a && b && c", "c && b && a"));
        assert!(cmp("a && b && c", "b && a && c"));
        assert!(cmp("a && b && c && d", "d && c && b && a"));

        // OR operator - associative/commutative
        assert!(cmp("a || b", "b || a"));
        assert!(cmp("a || b || c", "c || b || a"));
        assert!(cmp("a || b || c", "b || a || c"));
        assert!(cmp("a || b || c || d", "d || c || b || a"));

        // Equality operator - associative/commutative
        assert!(cmp("a == b", "b == a"));
        assert!(cmp("x == y", "y == x"));

        // Inequality operator - associative/commutative
        assert!(cmp("a != b", "b != a"));
        assert!(cmp("x != y", "y != x"));

        // Complex nested expressions with associative operators
        assert!(cmp("(a && b) || c", "c || (a && b)"));
        assert!(cmp("(a && b) || c", "c || (b && a)"));
        assert!(cmp("(a || b) && c", "c && (a || b)"));
        assert!(cmp("(a || b) && c", "c && (b || a)"));
        assert!(cmp("(a && b) || (c && d)", "(c && d) || (a && b)"));
        assert!(cmp("(a && b) || (c && d)", "(d && c) || (b && a)"));

        // Multiple levels of nesting
        assert!(cmp("((a && b) || c) && d", "d && ((a && b) || c)"));
        assert!(cmp("((a && b) || c) && d", "d && (c || (b && a))"));
        assert!(cmp("a && (b || (c && d))", "(b || (c && d)) && a"));
        assert!(cmp("a && (b || (c && d))", "(b || (d && c)) && a"));

        // Negation with associative operators
        assert!(cmp("!a && b", "b && !a"));
        assert!(cmp("!a || b", "b || !a"));
        assert!(cmp("!(a && b) || c", "c || !(a && b)"));
        assert!(cmp("!(a && b) || c", "c || !(b && a)"));

        // Descendant operator (>) - NOT associative/commutative
        assert!(cmp("a > b", "a > b"));
        assert!(!cmp("a > b", "b > a"));
        assert!(!cmp("a > b > c", "c > b > a"));
        assert!(!cmp("a > b > c", "a > c > b"));

        // Mixed operators with descendant
        assert!(cmp("(a > b) && c", "c && (a > b)"));
        assert!(!cmp("(a > b) && c", "c && (b > a)"));
        assert!(cmp("(a > b) || (c > d)", "(c > d) || (a > b)"));
        assert!(!cmp("(a > b) || (c > d)", "(b > a) || (d > c)"));

        // Negative cases - different operators
        assert!(!cmp("a && b", "a || b"));
        assert!(!cmp("a == b", "a != b"));
        assert!(!cmp("a && b", "a > b"));
        assert!(!cmp("a || b", "a > b"));
        assert!(!cmp("a == b", "a && b"));
        assert!(!cmp("a != b", "a || b"));

        // Negative cases - different operands
        assert!(!cmp("a && b", "a && c"));
        assert!(!cmp("a && b", "c && d"));
        assert!(!cmp("a || b", "a || c"));
        assert!(!cmp("a || b", "c || d"));
        assert!(!cmp("a == b", "a == c"));
        assert!(!cmp("a != b", "a != c"));
        assert!(!cmp("a > b", "a > c"));
        assert!(!cmp("a > b", "c > b"));

        // Negative cases - with negation
        assert!(!cmp("!a", "a"));
        assert!(!cmp("!a && b", "a && b"));
        assert!(!cmp("!(a && b)", "a && b"));
        assert!(!cmp("!a || b", "a || b"));
        assert!(!cmp("!(a || b)", "a || b"));

        // Negative cases - complex expressions
        assert!(!cmp("(a && b) || c", "(a || b) && c"));
        assert!(!cmp("a && (b || c)", "a || (b && c)"));
        assert!(!cmp("(a && b) || (c && d)", "(a || b) && (c || d)"));
        assert!(!cmp("a > b && c", "a && b > c"));

        // Edge cases - multiple same operands
        assert!(cmp("a && a", "a && a"));
        assert!(cmp("a || a", "a || a"));
        assert!(cmp("a && a && b", "b && a && a"));
        assert!(cmp("a || a || b", "b || a || a"));

        // Edge cases - deeply nested
        assert!(cmp(
            "((a && b) || (c && d)) && ((e || f) && g)",
            "((e || f) && g) && ((c && d) || (a && b))"
        ));
        assert!(cmp(
            "((a && b) || (c && d)) && ((e || f) && g)",
            "(g && (f || e)) && ((d && c) || (b && a))"
        ));

        // Edge cases - repeated patterns
        assert!(cmp("(a && b) || (a && b)", "(b && a) || (b && a)"));
        assert!(cmp("(a || b) && (a || b)", "(b || a) && (b || a)"));

        // Negative cases - subtle differences
        assert!(!cmp("a && b && c", "a && b"));
        assert!(!cmp("a || b || c", "a || b"));
        assert!(!cmp("(a && b) || c", "a && (b || c)"));

        // a > b > c is not the same as a > c, should not be equal
        assert!(!cmp("a > b > c", "a > c"));

        // Double negation with complex expressions
        assert!(cmp("!(!(a && b))", "a && b"));
        assert!(cmp("!(!(a || b))", "a || b"));
        assert!(cmp("!(!(a > b))", "a > b"));
        assert!(cmp("!(!a) && b", "a && b"));
        assert!(cmp("!(!a) || b", "a || b"));
        assert!(cmp("!(!(a && b)) || c", "(a && b) || c"));
        assert!(cmp("!(!(a && b)) || c", "(b && a) || c"));
        assert!(cmp("!(!a)", "a"));
        assert!(cmp("a", "!(!a)"));
        assert!(cmp("!(!(!a))", "!a"));
        assert!(cmp("!(!(!(!a)))", "a"));
    }

    #[test]
    fn binding_is_unbound_by_unbind_respects_precedence() {
        let binding = gpui::KeyBinding::new("tab", zed_actions::OpenKeymap, None);
        let unbind =
            gpui::KeyBinding::new("tab", gpui::Unbind(binding.action().name().into()), None);

        let unbind_then_binding = vec![&unbind, &binding];
        assert!(!binding_is_unbound_by_unbind(
            &binding,
            1,
            &unbind_then_binding,
        ));

        let binding_then_unbind = vec![&binding, &unbind];
        assert!(binding_is_unbound_by_unbind(
            &binding,
            0,
            &binding_then_unbind,
        ));
    }
}
