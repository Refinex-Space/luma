mod command_palette_settings;
mod persistence;

use std::{
    cmp::{self, Reverse},
    collections::{HashMap, VecDeque},
    sync::{Arc, LazyLock},
    time::Duration,
};

use anyhow::Context as _;
use client::parse_zed_link;
use command_palette_hooks::{
    CommandInterceptItem, CommandInterceptResult, CommandPaletteFilter,
    GlobalCommandPaletteInterceptor,
};
use command_palette_settings::CommandPaletteSettings;

use fuzzy_nucleo::{StringMatch, StringMatchCandidate};
use gpui::{
    Action, App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, MouseButton,
    ParentElement, Render, Styled, Task, TaskExt, WeakEntity, Window, actions,
};
use persistence::CommandPaletteDB;
use picker::Direction;
use picker::{Picker, PickerDelegate};
use postage::{sink::Sink, stream::Stream};
use settings::Settings;
use ui::{
    ButtonLike, HighlightedLabel, KeyBinding, ListItem, ListItemSpacing, Tooltip, prelude::*,
};
use util::ResultExt;
use workspace::{ActionContext, ModalView, Workspace, WorkspaceSettings};
use zed_actions::{ChangeKeybinding, OpenZedUrl, command_palette::Toggle};

actions!(command_palette, [RemoveSelected]);

pub fn init(cx: &mut App) {
    CommandPaletteSettings::register(cx);
    command_palette_hooks::init(cx);
    cx.observe_new(CommandPalette::register).detach();
}

impl ModalView for CommandPalette {}

pub struct CommandPalette {
    picker: Entity<Picker<CommandPaletteDelegate>>,
}

/// Removes subsequent whitespace characters and double colons from the query, and converts
/// underscores to spaces.
///
/// This improves the likelihood of a match by either humanized name or keymap-style name.
/// Underscores are converted to spaces because `humanize_action_name` converts them to spaces
/// when building the search candidates (e.g. `terminal_panel::Toggle` -> `terminal panel: toggle`).
pub fn normalize_action_query(input: &str) -> String {
    let mut result = String::with_capacity(input.len());
    let mut last_char = None;

    for char in input.trim().chars() {
        let normalized_char = if char == '_' { ' ' } else { char };
        match (last_char, normalized_char) {
            (Some(':'), ':') => continue,
            (Some(last_char), c) if last_char.is_whitespace() && c.is_whitespace() => {
                continue;
            }
            _ => {
                last_char = Some(normalized_char);
            }
        }
        result.push(normalized_char);
    }

    result
}

impl CommandPalette {
    fn register(
        workspace: &mut Workspace,
        _window: Option<&mut Window>,
        _: &mut Context<Workspace>,
    ) {
        workspace.register_action(|workspace, _: &Toggle, window, cx| {
            Self::toggle(workspace, "", window, cx)
        });
    }

    pub fn toggle(
        workspace: &mut Workspace,
        query: &str,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        if workspace.active_modal::<CommandPalette>(cx).is_some() {
            workspace.hide_modal(window, cx);
            return;
        }

        if workspace.has_active_modal(window, cx) && !workspace.hide_modal(window, cx) {
            return;
        }

        let Some(focus) = window.focused(cx) else {
            return;
        };

        let action_context = workspace.capture_action_context(&focus, window, cx);
        let entity = cx.weak_entity();
        workspace.toggle_modal(window, cx, move |window, cx| {
            CommandPalette::new(action_context, query, entity, window, cx)
        });
    }

    fn new(
        action_context: ActionContext,
        query: &str,
        entity: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let collaboration = client::CollaborationSettings::get_global(cx).enabled;
        // Commands are captured once when the picker opens.
        cx.observe_global::<settings::SettingsStore>(move |_, cx| {
            if collaboration != client::CollaborationSettings::get_global(cx).enabled {
                cx.emit(DismissEvent);
            }
        })
        .detach();
        let commands = window
            .available_actions(cx)
            .into_iter()
            .filter_map(|action| {
                if !action_visible(&*action, false, cx) {
                    return None;
                }

                let name = SharedString::from(humanize_action_name(action.name()));
                Some(Command {
                    display_name: if ui::is_chinese() {
                        bilingual_command_name(action.name(), &name)
                    } else {
                        name.clone()
                    },
                    name,
                    action,
                    allow_hidden: false,
                    usage: None,
                })
            })
            .collect();

        let delegate =
            CommandPaletteDelegate::new(cx.entity().downgrade(), entity, commands, action_context);

        let picker = cx.new(|cx| {
            // One-shot action; there's nothing to reopen.
            let mut picker = Picker::uniform_list(delegate, window, cx)
                .initial_width(rems(38.0))
                .reopenable(false, cx)
                .show_scrollbar(true);
            // The delegate runs while the picker is borrowed, so it cannot read its focus then.
            picker.delegate.picker_focus = Some(picker.focus_handle(cx));
            picker.set_query(query, window, cx);
            picker
        });
        Self { picker }
    }

    pub fn set_query(&mut self, query: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.picker
            .update(cx, |picker, cx| picker.set_query(query, window, cx))
    }

    fn remove_selected(&mut self, _: &RemoveSelected, window: &mut Window, cx: &mut Context<Self>) {
        self.picker.update(cx, |picker, cx| {
            let delegate = &mut picker.delegate;
            let Some(command_name) = delegate
                .selected_command()
                .filter(|command| command.usage.is_some())
                .map(|command| command.name.clone())
            else {
                return;
            };
            delegate
                .remove_command_history(command_name, window, cx)
                .detach();
        });
    }
}

impl EventEmitter<DismissEvent> for CommandPalette {}

impl Focusable for CommandPalette {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl Render for CommandPalette {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .key_context("CommandPalette")
            .on_action(cx.listener(Self::remove_selected))
            .child(self.picker.clone())
    }
}

pub struct CommandPaletteDelegate {
    latest_query: String,
    command_palette: WeakEntity<CommandPalette>,
    workspace: WeakEntity<Workspace>,
    all_commands: Vec<Command>,
    commands: Vec<Command>,
    matches: Vec<StringMatch>,
    selected_ix: usize,
    action_context: ActionContext,
    picker_focus: Option<FocusHandle>,
    match_generation: usize,
    pending_confirmation: Option<usize>,
    show_keybinding_error: bool,
    updating_matches: Option<(
        Task<()>,
        postage::dispatch::Receiver<(Vec<Command>, Vec<StringMatch>, CommandInterceptResult)>,
    )>,
    query_history: QueryHistory,
}

fn action_visible(action: &dyn Action, allow_hidden: bool, cx: &App) -> bool {
    (client::CollaborationSettings::get_global(cx).enabled
        || !workspace::is_collaboration_action(action))
        && (allow_hidden
            || !CommandPaletteFilter::try_global(cx).is_some_and(|filter| filter.is_hidden(action)))
}

pub fn searchable_command_name(action: &dyn Action, cx: &App) -> Option<SharedString> {
    if !action_visible(action, false, cx) {
        return None;
    }
    let name = SharedString::from(humanize_action_name(action.name()));
    Some(bilingual_command_name(action.name(), &name))
}

fn command_translation(action: &str) -> Option<(&str, &'static str)> {
    static NAMES: LazyLock<HashMap<&'static str, &'static str>> = LazyLock::new(|| {
        include_str!("commands.zh-CN.tsv")
            .lines()
            .filter_map(|line| line.split_once('\t'))
            .collect()
    });
    let (namespace, verb) = action.split_once("::")?;
    let translation = NAMES.get(verb).copied()?;
    let category = NAMES.get(namespace).copied().unwrap_or(namespace);
    Some((category, translation))
}

pub fn translated_command_name(action: &str) -> Option<SharedString> {
    command_translation(action)
        .map(|(category, translation)| format!("{category}：{translation}").into())
}

pub fn bilingual_command_name(action: &str, english: &SharedString) -> SharedString {
    command_translation(action)
        .map(|(category, translation)| format!("{category}：{translation}  {english}").into())
        .unwrap_or_else(|| english.clone())
}

struct Command {
    // Usage and history are keyed by the original English name.
    display_name: SharedString,
    name: SharedString,
    action: Box<dyn Action>,
    allow_hidden: bool,
    usage: Option<CommandUsage>,
}

impl Command {
    fn is_current(&self, context: &ActionContext, window: &Window, cx: &App) -> bool {
        action_visible(&*self.action, self.allow_hidden, cx)
            && context.is_current(&*self.action, window, cx)
    }

    fn unavailable_reason(
        &self,
        context: &ActionContext,
        window: &Window,
        cx: &App,
    ) -> Option<&'static str> {
        if !action_visible(&*self.action, self.allow_hidden, cx) {
            return Some(ui::t("This action is no longer available"));
        }
        context.unavailable_reason(&*self.action, window, cx)
    }

    fn keybinding_request(
        &self,
        context: &ActionContext,
        window: &Window,
        cx: &App,
    ) -> Option<ChangeKeybinding> {
        // A read-only editor can still identify a shortcut even if it cannot run the action.
        if !self.is_current(context, window, cx) {
            return None;
        }
        ChangeKeybinding::for_action(
            &*self.action,
            &context.focus,
            &context.key_contexts,
            window,
            cx,
        )
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct CommandUsage {
    last_invoked: i64,
    invocations: u16,
}

#[derive(Default)]
struct QueryHistory {
    history: Option<VecDeque<String>>,
    cursor: Option<usize>,
    prefix: Option<String>,
}

impl QueryHistory {
    fn history(&mut self, cx: &App) -> &mut VecDeque<String> {
        self.history.get_or_insert_with(|| {
            CommandPaletteDB::global(cx)
                .list_recent_queries()
                .unwrap_or_default()
                .into_iter()
                .collect()
        })
    }

    fn validate_cursor(&mut self, current_query: &str, cx: &App) -> Option<usize> {
        if let Some(pos) = self.cursor {
            if self.history(cx).get(pos).map(|s| s.as_str()) != Some(current_query) {
                self.cursor = None;
                self.prefix = None;
            }
        }
        self.cursor
    }

    fn previous(&mut self, current_query: &str, cx: &App) -> Option<&str> {
        if self.validate_cursor(current_query, cx).is_none() {
            self.prefix = Some(current_query.to_string());
        }

        let prefix = self.prefix.clone().unwrap_or_default();
        let start_index = self.cursor.unwrap_or(self.history(cx).len());

        for i in (0..start_index).rev() {
            if self
                .history(cx)
                .get(i)
                .is_some_and(|e| e.starts_with(&prefix))
            {
                self.cursor = Some(i);
                return self.history(cx).get(i).map(|s| s.as_str());
            }
        }
        None
    }

    fn next(&mut self, current_query: &str, cx: &App) -> Option<&str> {
        let selected = self.validate_cursor(current_query, cx)?;
        let prefix = self.prefix.clone().unwrap_or_default();

        for i in (selected + 1)..self.history(cx).len() {
            if self
                .history(cx)
                .get(i)
                .is_some_and(|e| e.starts_with(&prefix))
            {
                self.cursor = Some(i);
                return self.history(cx).get(i).map(|s| s.as_str());
            }
        }
        None
    }

    fn reset_cursor(&mut self) {
        self.cursor = None;
        self.prefix = None;
    }

    fn is_navigating(&self) -> bool {
        self.cursor.is_some()
    }
}

impl Clone for Command {
    fn clone(&self) -> Self {
        Self {
            display_name: self.display_name.clone(),
            name: self.name.clone(),
            action: self.action.boxed_clone(),
            allow_hidden: self.allow_hidden,
            usage: self.usage,
        }
    }
}

impl CommandPaletteDelegate {
    fn new(
        command_palette: WeakEntity<CommandPalette>,
        workspace: WeakEntity<Workspace>,
        commands: Vec<Command>,
        action_context: ActionContext,
    ) -> Self {
        Self {
            command_palette,
            workspace,
            all_commands: commands.clone(),
            matches: Vec::new(),
            commands,
            selected_ix: 0,
            action_context,
            picker_focus: None,
            match_generation: 0,
            pending_confirmation: None,
            show_keybinding_error: false,
            latest_query: String::new(),
            updating_matches: None,
            query_history: QueryHistory::default(),
        }
    }

    fn matches_updated(
        &mut self,
        query: String,
        mut commands: Vec<Command>,
        mut matches: Vec<StringMatch>,
        intercept_result: CommandInterceptResult,
        cx: &mut Context<Picker<Self>>,
    ) {
        self.updating_matches.take();
        self.latest_query = query;

        let mut new_matches = Vec::new();

        for CommandInterceptItem {
            action,
            string,
            positions,
        } in intercept_result.results
        {
            if !action_visible(&*action, true, cx) {
                continue;
            }
            if let Some(idx) = matches
                .iter()
                .position(|m| commands[m.candidate_id].action.partial_eq(&*action))
            {
                matches.remove(idx);
            }
            let string = SharedString::from(string);
            // Interceptors may intentionally expose hidden commands, but a command hidden
            // after matching must still be rejected at dispatch.
            let allow_hidden = CommandPaletteFilter::try_global(cx)
                .is_some_and(|filter| filter.is_hidden(&*action));
            commands.push(Command {
                display_name: string.clone(),
                name: string.clone(),
                action,
                allow_hidden,
                usage: None,
            });
            new_matches.push(StringMatch {
                candidate_id: commands.len() - 1,
                string,
                positions,
                score: 0.0,
            })
        }
        if !intercept_result.exclusive {
            new_matches.append(&mut matches);
        }
        self.commands = commands;
        self.matches = new_matches;
        if self.matches.is_empty() {
            self.selected_ix = 0;
        } else {
            self.selected_ix = cmp::min(self.selected_ix, self.matches.len() - 1);
        }
    }

    /// Hit count for each command in the palette.
    /// We only account for commands triggered directly via command palette and not by e.g. keystrokes because
    /// if a user already knows a keystroke for a command, they are unlikely to use a command palette to look for it.
    fn command_usage(&self, cx: &App) -> HashMap<SharedString, CommandUsage> {
        if !CommandPaletteSettings::get_global(cx).use_command_history {
            return HashMap::new();
        }

        if let Ok(commands) = CommandPaletteDB::global(cx).list_commands_used() {
            commands
                .into_iter()
                .map(|command| {
                    (
                        SharedString::from(command.command_name),
                        CommandUsage {
                            last_invoked: command.last_invoked.unix_timestamp(),
                            invocations: command.invocations,
                        },
                    )
                })
                .collect()
        } else {
            HashMap::new()
        }
    }

    fn remove_command_history(
        &mut self,
        command_name: SharedString,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        let db = CommandPaletteDB::global(cx);
        cx.spawn_in(window, async move |picker, cx| {
            if db
                .delete_command_history(command_name.to_string())
                .await
                .context("removing an entry from command history")
                .log_err()
                .is_none()
            {
                return;
            }
            picker
                .update_in(cx, |picker, window, cx| {
                    picker.delegate.query_history = QueryHistory::default();
                    picker.refresh(window, cx);
                })
                .ok();
        })
    }

    fn render_history_button(
        ix: usize,
        command_name: SharedString,
        cx: &mut Context<Picker<Self>>,
    ) -> impl IntoElement {
        h_flex()
            .id(("command-history", ix))
            .debug_selector(move || format!("command-history-{ix}"))
            .group("command-history-button")
            .on_mouse_down(MouseButton::Left, |_, window, cx| {
                cx.stop_propagation();
                window.prevent_default();
            })
            .on_mouse_up(MouseButton::Right, |_, window, cx| {
                cx.stop_propagation();
                window.prevent_default();
            })
            .child(
                ButtonLike::new(("remove-command-history", ix))
                    .aria_label(ui::t("Remove from Command History"))
                    .tooltip(Tooltip::for_action_title(
                        ui::t("Remove from Command History"),
                        &RemoveSelected,
                    ))
                    .child(
                        h_flex()
                            .relative()
                            .child(
                                h_flex()
                                    .group_hover("command-history-button", |this| this.invisible())
                                    .child(
                                        Icon::new(IconName::HistoryRerun)
                                            .color(Color::Muted)
                                            .size(IconSize::Small),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .absolute()
                                    .inset_0()
                                    .visible_on_hover("command-history-button")
                                    .child(Icon::new(IconName::Close).size(IconSize::Small)),
                            ),
                    )
                    .on_click(cx.listener(move |picker, _, window, cx| {
                        window.prevent_default();
                        picker
                            .delegate
                            .remove_command_history(command_name.clone(), window, cx)
                            .detach();
                    })),
            )
    }

    fn selected_command(&self) -> Option<&Command> {
        if self.updating_matches.is_some() {
            return None;
        }
        self.commands
            .get(self.matches.get(self.selected_ix)?.candidate_id)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn seed_history(&mut self, queries: &[&str]) {
        self.query_history.history = Some(queries.iter().map(|s| s.to_string()).collect());
    }
}

impl PickerDelegate for CommandPaletteDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "command palette"
    }

    fn placeholder_text(&self, _window: &mut Window, _cx: &mut App) -> Arc<str> {
        ui::t("Execute a command...").into()
    }

    fn select_history(
        &mut self,
        direction: Direction,
        query: &str,
        _window: &mut Window,
        cx: &mut App,
    ) -> Option<String> {
        match direction {
            Direction::Up => {
                let should_use_history =
                    self.selected_ix == 0 || self.query_history.is_navigating();
                if should_use_history {
                    if let Some(query) = self
                        .query_history
                        .previous(query, cx)
                        .map(|s| s.to_string())
                    {
                        return Some(query);
                    }
                }
            }
            Direction::Down => {
                if self.query_history.is_navigating() {
                    if let Some(query) = self.query_history.next(query, cx).map(|s| s.to_string()) {
                        return Some(query);
                    } else {
                        let prefix = self.query_history.prefix.take().unwrap_or_default();
                        self.query_history.reset_cursor();
                        return Some(prefix);
                    }
                }
            }
        }
        None
    }

    fn match_count(&self) -> usize {
        self.matches.len()
    }

    fn selected_index(&self) -> usize {
        self.selected_ix
    }

    fn set_selected_index(
        &mut self,
        ix: usize,
        _window: &mut Window,
        _: &mut Context<Picker<Self>>,
    ) {
        if self.selected_ix != ix {
            self.show_keybinding_error = false;
        }
        self.selected_ix = ix;
    }

    fn update_matches(
        &mut self,
        mut query: String,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> gpui::Task<()> {
        self.show_keybinding_error = false;
        self.match_generation += 1;
        let generation = self.match_generation;
        let settings = WorkspaceSettings::get_global(cx);
        if let Some(alias) = settings.command_aliases.get(&query) {
            query = alias.as_ref().to_owned();
        }

        let workspace = self.workspace.clone();

        let intercept_task = GlobalCommandPaletteInterceptor::intercept(&query, workspace, cx);

        let (mut tx, mut rx) = postage::dispatch::channel(1);

        let query_str = query.as_str();
        let is_zed_link = client::CollaborationSettings::get_global(cx).enabled
            && parse_zed_link(query_str, cx).is_some();

        let task = cx.background_spawn({
            let mut commands = self.all_commands.clone();
            let command_usage = self.command_usage(cx);
            let executor = cx.background_executor().clone();
            let query = normalize_action_query(query_str);
            let query_for_link = query_str.to_string();
            async move {
                for command in &mut commands {
                    command.usage = command_usage.get(&command.name).copied();
                }
                commands.sort_by_key(|command| (Reverse(command.usage), command.name.clone()));

                let candidates = commands
                    .iter()
                    .enumerate()
                    .map(|(ix, command)| StringMatchCandidate::new(ix, &command.display_name))
                    .collect::<Vec<_>>();

                let mut matches = fuzzy_nucleo::match_strings_async(
                    &candidates,
                    &query,
                    fuzzy_nucleo::StringMatchOptions {
                        max_results: fuzzy_nucleo::MaxResults::limit::<10_000>(),
                        ..Default::default()
                    },
                    executor,
                )
                .await;

                let used_commands = commands
                    .iter()
                    .take_while(|command| command.usage.is_some())
                    .count();
                matches.sort_by_key(|string_match| {
                    if string_match.candidate_id < used_commands {
                        string_match.candidate_id
                    } else {
                        usize::MAX
                    }
                });

                let intercept_result = if is_zed_link {
                    CommandInterceptResult {
                        results: vec![CommandInterceptItem {
                            action: OpenZedUrl {
                                url: query_for_link.clone().into(),
                            }
                            .boxed_clone(),
                            string: query_for_link,
                            positions: vec![],
                        }],
                        exclusive: false,
                    }
                } else if let Some(task) = intercept_task {
                    task.await
                } else {
                    CommandInterceptResult::default()
                };

                tx.send((commands, matches, intercept_result))
                    .await
                    .log_err();
            }
        });

        self.updating_matches = Some((task, rx.clone()));

        cx.spawn_in(window, async move |picker, cx| {
            let Some((commands, matches, intercept_result)) = rx.recv().await else {
                return;
            };

            picker
                .update(cx, |picker, cx| {
                    if picker.delegate.match_generation != generation {
                        return;
                    }
                    picker
                        .delegate
                        .matches_updated(query, commands, matches, intercept_result, cx)
                })
                .ok();
        })
    }

    fn finalize_update_matches(
        &mut self,
        query: String,
        duration: Duration,
        _: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> bool {
        self.pending_confirmation = None;
        let Some((task, rx)) = self.updating_matches.take() else {
            return true;
        };

        match cx
            .foreground_executor()
            .block_with_timeout(duration, rx.clone().recv())
        {
            Ok(Some((commands, matches, interceptor_result))) => {
                self.matches_updated(query, commands, matches, interceptor_result, cx);
                true
            }
            _ => {
                self.updating_matches = Some((task, rx));
                // Picker also polls once during construction, before any user confirmation.
                if self.picker_focus.is_some() {
                    self.pending_confirmation = Some(self.match_generation);
                }
                false
            }
        }
    }

    fn dismissed(&mut self, _window: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.command_palette
            .update(cx, |_, cx| cx.emit(DismissEvent))
            .ok();
    }

    fn confirm(&mut self, secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        // Picker carries a pending Enter across refreshes. A new query must not inherit it.
        if self.updating_matches.is_some()
            || self
                .pending_confirmation
                .take()
                .is_some_and(|generation| generation != self.match_generation)
            || self
                .picker_focus
                .as_ref()
                .is_none_or(|focus| !focus.is_focused(window))
        {
            return;
        }
        let Some(command) = self.selected_command() else {
            if !secondary && self.matches.is_empty() {
                self.dismissed(window, cx);
            }
            return;
        };
        let context = &self.action_context;
        let request = if secondary {
            let Some(request) = command.keybinding_request(context, window, cx) else {
                self.show_keybinding_error = true;
                cx.notify();
                return;
            };
            Some(request)
        } else {
            if command.unavailable_reason(context, window, cx).is_some() {
                cx.notify();
                return;
            }
            None
        };
        let context = context.clone();
        let command = command.clone();
        self.matches.clear();
        self.commands.clear();
        let latest_query = std::mem::take(&mut self.latest_query);

        context.focus.focus(window, cx);
        self.dismissed(window, cx);
        // Wait for dismissal before opening another modal. Dispatching on the handle avoids
        // falling back to the window root if the original editor has since disappeared.
        window.defer(cx, move |window, cx| {
            if !context.focus.is_focused(window) {
                return;
            }
            if let Some(request) = request {
                if command.is_current(&context, window, cx) {
                    request.dispatch_if_current(&*command.action, &context.focus, window, cx);
                }
                return;
            }
            if command.unavailable_reason(&context, window, cx).is_some() {
                return;
            }
            telemetry::event!(
                "Action Invoked",
                source = "command palette",
                action = command.action.name()
            );
            let db = CommandPaletteDB::global(cx);
            cx.background_spawn(async move {
                db.write_command_invocation(command.name, latest_query)
                    .await
            })
            .detach_and_log_err(cx);
            context.focus.dispatch_action(&*command.action, window, cx);
        });
    }

    fn render_match(
        &self,
        ix: usize,
        selected: bool,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let matching_command = self.matches.get(ix)?;
        let command = self.commands.get(matching_command.candidate_id)?;
        // UniformList renders rows in prepaint, when GPUI may have moved the
        // cached editor's listeners out of the previous dispatch tree.
        let reason = if action_visible(&*command.action, command.allow_hidden, cx) {
            self.action_context
                .presentation_reason(&*command.action, window, cx)
        } else {
            Some(ui::t("This action is no longer available"))
        };
        let binding = ChangeKeybinding::effective_binding(
            &*command.action,
            &self.action_context.key_contexts,
            cx,
        )
        .map(|binding| {
            KeyBinding::from_keystrokes(binding.keystrokes().into(), KeyBinding::is_vim_mode(cx))
                .disabled(reason.is_some())
        });
        let shortcut = binding
            .as_ref()
            .and_then(|binding| binding.keyboard_shortcut_text(window, cx));

        Some(
            ListItem::new(ix)
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .when_some(reason, |item, reason| item.tooltip(Tooltip::text(reason)))
                .child(
                    h_flex()
                        .id(("command-palette-row", ix))
                        .role(gpui::Role::ListBoxOption)
                        .aria_label(matching_command.string.clone())
                        .aria_selected(selected)
                        .when(selected, |row| row.aria_active_descendant())
                        .when_some(reason, |row, reason| row.aria_description(reason))
                        .when_some(shortcut, |row, shortcut| row.aria_keyshortcuts(shortcut))
                        .w_full()
                        .py_px()
                        .justify_between()
                        .gap_2()
                        .child(
                            HighlightedLabel::new(
                                matching_command.string.clone(),
                                matching_command.positions.clone(),
                            )
                            .when(reason.is_some(), |label| label.color(Color::Disabled))
                            .flex_1()
                            .truncate(),
                        )
                        .when_some(reason, |row, reason| {
                            row.child(
                                div()
                                    .debug_selector(move || {
                                        format!("command-palette-unavailable-{ix}")
                                    })
                                    .min_w_0()
                                    .max_w(relative(0.45))
                                    .child(
                                        Label::new(reason)
                                            .color(Color::Muted)
                                            .size(LabelSize::Small)
                                            .truncate(),
                                    ),
                            )
                        })
                        .child(h_flex().flex_shrink_0().gap_2().children(binding).when(
                            command.usage.is_some(),
                            |this| {
                                this.child(Self::render_history_button(
                                    ix,
                                    command.name.clone(),
                                    cx,
                                ))
                            },
                        )),
                ),
        )
    }

    fn render_footer(
        &self,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<AnyElement> {
        let command = self.selected_command()?;
        let picker_focus = self.picker_focus.as_ref()?;
        let reason = command.unavailable_reason(&self.action_context, window, cx);
        let request = command.keybinding_request(&self.action_context, window, cx);
        let message = reason.or_else(|| {
            (self.show_keybinding_error && request.is_none())
                .then(|| ui::t("This action cannot be assigned a shortcut."))
        });
        let shortcut = |action: &dyn Action| {
            KeyBinding::for_action_in(action, picker_focus, cx).size(rems_from_px(12_f32))
        };
        Some(
            h_flex()
                .w_full()
                .p_1p5()
                .gap_1()
                .justify_end()
                .border_t_1()
                .border_color(cx.theme().colors().border_variant)
                .when_some(message, |footer, message| {
                    footer.child(
                        div()
                            .id("command-palette-reason")
                            .debug_selector(|| "command-palette-reason".to_owned())
                            .min_w_0()
                            .flex_1()
                            .tooltip(Tooltip::text(message))
                            .child(
                                Label::new(message)
                                    .color(Color::Muted)
                                    .size(LabelSize::Small)
                                    .truncate(),
                            ),
                    )
                })
                .when_some(request, |footer, request| {
                    let (id, label) = if request.binding.is_some() {
                        ("change", ui::t("Change Keybinding…"))
                    } else {
                        ("add", ui::t("Add Keybinding…"))
                    };
                    footer.child(
                        Button::new(id, label)
                            .start_icon(Icon::new(IconName::Keyboard).size(IconSize::Small))
                            .key_binding(shortcut(&menu::SecondaryConfirm))
                            .on_click(cx.listener(|picker, _, window, cx| {
                                picker.delegate.confirm(true, window, cx);
                            })),
                    )
                })
                .child(
                    Button::new("run-action", ui::t("Run"))
                        .start_icon(Icon::new(IconName::PlayFilled).size(IconSize::Small))
                        .key_binding(shortcut(&menu::Confirm).disabled(reason.is_some()))
                        .disabled(reason.is_some())
                        .when_some(reason, |button, reason| button.aria_description(reason))
                        .on_click(cx.listener(|picker, _, window, cx| {
                            picker.delegate.confirm(false, window, cx);
                        })),
                )
                .into_any(),
        )
    }
}

pub fn humanize_action_name(name: &str) -> String {
    // Keep the registered names stable for keymaps and automation.
    let name = match name {
        "auto_update::ViewReleaseNotesLocally" => "auto_update::LumaReleases",
        "feedback::EmailZed" => "feedback::ProjectFeedback",
        "zed::OpenZedRepo" => "zed::OpenLumaRepository",
        "zed::OpenZedUrl" => "zed::OpenLumaUrl",
        "install_cli::RegisterZedScheme" => "install_cli::RegisterLumaScheme",
        _ => name,
    };
    let chars = name.chars().collect::<Vec<_>>();
    let capacity = name.len() + chars.iter().filter(|c| c.is_uppercase()).count();
    let mut result = String::with_capacity(capacity);
    let mut index = 0;

    while index < chars.len() {
        let char = chars[index];
        if char == ':' {
            if result.ends_with(':') {
                result.push(' ');
            } else {
                result.push(':');
            }
            index += 1;
        } else if char == '_' {
            result.push(' ');
            index += 1;
        } else if char.is_uppercase() {
            let start = index;
            index += 1;
            while chars
                .get(index)
                .is_some_and(|next_char| next_char.is_uppercase())
            {
                index += 1;
            }

            let uppercase_run = &chars[start..index];
            if uppercase_run.len() > 1 {
                let split_before_last = chars
                    .get(index)
                    .is_some_and(|next_char| next_char.is_lowercase());
                let acronym_end = if split_before_last {
                    uppercase_run.len() - 1
                } else {
                    uppercase_run.len()
                };

                if acronym_end > 0 {
                    if !result.ends_with(' ') {
                        result.push(' ');
                    }
                    result.extend(&uppercase_run[..acronym_end]);
                }

                if split_before_last {
                    if !result.ends_with(' ') {
                        result.push(' ');
                    }
                    result.extend(uppercase_run[acronym_end].to_lowercase());
                }
            } else {
                if !result.ends_with(' ') {
                    result.push(' ');
                }
                result.extend(char.to_lowercase());
            }
        } else {
            result.push(char);
            index += 1;
        }
    }

    if let Some(command) = result.strip_prefix("zed: ") {
        return format!("luma: {command}");
    }
    result
}

impl std::fmt::Debug for Command {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Command")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use editor::Editor;
    use go_to_line::GoToLine;
    use gpui::{TestAppContext, VisualTestContext};
    use language::Point;
    use project::Project;
    use settings::KeymapFile;
    use workspace::{AppState, MultiWorkspace, Workspace};

    #[test]
    fn bilingual_actions_retain_the_english_search_term() {
        let english = SharedString::from(humanize_action_name("zed::OpenSettings"));
        assert_eq!(english.as_ref(), "luma: open settings");
        assert_eq!(
            translated_command_name("zed::OpenSettings").as_deref(),
            Some("Luma：打开设置")
        );
        assert!(translated_command_name("other::UnknownCommand").is_none());
        let bilingual = bilingual_command_name("zed::OpenSettings", &english);
        assert!(bilingual.contains("打开设置"));
        assert!(bilingual.ends_with(english.as_ref()));
        assert_eq!(
            bilingual_command_name("other::UnknownCommand", &english),
            english
        );
        let lines = include_str!("commands.zh-CN.tsv").lines();
        let entries = lines
            .clone()
            .map(|line| {
                let (key, value) = line.split_once('\t').expect("missing translation");
                assert!(!key.is_empty() && !value.trim().is_empty() && !value.contains('\t'));
                key
            })
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(entries.len(), lines.count());
    }

    #[test]
    fn test_humanize_action_name() {
        assert_eq!(
            humanize_action_name("editor::GoToDefinition"),
            "editor: go to definition"
        );
        assert_eq!(
            humanize_action_name("editor::Backspace"),
            "editor: backspace"
        );
        assert_eq!(
            humanize_action_name("go_to_line::Deploy"),
            "go to line: deploy"
        );
        assert_eq!(
            humanize_action_name("agent::OpenGlobalAGENTS.mdRules"),
            "agent: open global AGENTS.md rules"
        );
        assert_eq!(
            humanize_action_name("agent::OpenProjectAGENTS.mdRules"),
            "agent: open project AGENTS.md rules"
        );
        assert_eq!(humanize_action_name("editor::OpenURL"), "editor: open URL");
        assert_eq!(
            humanize_action_name("editor::OpenURLParser"),
            "editor: open URL parser"
        );
    }

    #[test]
    fn test_normalize_query() {
        assert_eq!(
            normalize_action_query("editor: backspace"),
            "editor: backspace"
        );
        assert_eq!(
            normalize_action_query("editor:  backspace"),
            "editor: backspace"
        );
        assert_eq!(
            normalize_action_query("editor:    backspace"),
            "editor: backspace"
        );
        assert_eq!(
            normalize_action_query("editor::GoToDefinition"),
            "editor:GoToDefinition"
        );
        assert_eq!(
            normalize_action_query("editor::::GoToDefinition"),
            "editor:GoToDefinition"
        );
        assert_eq!(
            normalize_action_query("editor: :GoToDefinition"),
            "editor: :GoToDefinition"
        );
        assert_eq!(
            normalize_action_query("terminal_panel::Toggle"),
            "terminal panel:Toggle"
        );
        assert_eq!(
            normalize_action_query("project_panel::ToggleFocus"),
            "project panel:ToggleFocus"
        );
    }

    #[gpui::test]
    async fn test_command_palette(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        let db = cx.update(|cx| persistence::CommandPaletteDB::global(cx));
        db.clear_all().await.unwrap();
        let project = Project::test(app_state.fs.clone(), [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let editor = cx.new_window_entity(|window, cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_text("abc", window, cx);
            editor
        });

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(editor.clone()), None, true, window, cx);
            editor.update(cx, |editor, cx| window.focus(&editor.focus_handle(cx), cx))
        });

        cx.dispatch_action(Toggle);

        let palette = workspace.update(cx, |workspace, cx| {
            workspace
                .active_modal::<CommandPalette>(cx)
                .unwrap()
                .read(cx)
                .picker
                .clone()
        });

        palette.read_with(cx, |palette, _| {
            assert!(palette.delegate.commands.len() > 5);
            let is_sorted =
                |actions: &[Command]| actions.windows(2).all(|pair| pair[0].name <= pair[1].name);
            assert!(is_sorted(&palette.delegate.commands));
        });

        cx.simulate_input("bcksp");

        palette.read_with(cx, |palette, _| {
            assert_eq!(palette.delegate.matches[0].string, "editor: backspace");
        });

        cx.dispatch_action(menu::Confirm);

        workspace.update(cx, |workspace, cx| {
            assert!(workspace.active_modal::<CommandPalette>(cx).is_none());
            assert_eq!(editor.read(cx).text(cx), "ab")
        });

        cx.dispatch_action(Toggle);
        let history_button = cx.debug_bounds("command-history-0").unwrap();
        cx.simulate_mouse_move(history_button.center(), None, gpui::Modifiers::default());
        cx.simulate_mouse_down(
            history_button.center(),
            MouseButton::Right,
            gpui::Modifiers::default(),
        );
        cx.simulate_mouse_up(
            history_button.center(),
            MouseButton::Right,
            gpui::Modifiers::default(),
        );
        cx.simulate_mouse_down(
            history_button.center(),
            MouseButton::Left,
            gpui::Modifiers::default(),
        );
        let label_position = history_button.center() - gpui::point(px(100.0), px(0.0));
        cx.simulate_mouse_move(
            label_position,
            MouseButton::Left,
            gpui::Modifiers::default(),
        );
        cx.simulate_mouse_up(
            label_position,
            MouseButton::Left,
            gpui::Modifiers::default(),
        );
        workspace.read_with(cx, |workspace, cx| {
            assert!(workspace.active_modal::<CommandPalette>(cx).is_some());
            assert_eq!(editor.read(cx).text(cx), "ab");
        });
        assert_eq!(
            db.get_command_usage("editor: backspace")
                .unwrap()
                .unwrap()
                .invocations,
            1
        );

        cx.simulate_mouse_move(history_button.center(), None, gpui::Modifiers::default());
        cx.simulate_click(history_button.center(), gpui::Modifiers::default());
        cx.run_until_parked();

        assert_eq!(db.get_command_usage("editor: backspace").unwrap(), None);
        workspace.update_in(cx, |workspace, window, cx| {
            assert_eq!(editor.read(cx).text(cx), "ab");
            let palette = workspace.active_modal::<CommandPalette>(cx).unwrap();
            let picker = palette.read(cx).picker.read(cx);
            assert_eq!(
                picker
                    .delegate
                    .matches
                    .iter()
                    .filter(|matching_command| matching_command.string == "editor: backspace")
                    .count(),
                1,
            );
            workspace.hide_modal(window, cx);
        });

        // Add namespace filter, and redeploy the palette
        cx.update(|_window, cx| {
            CommandPaletteFilter::update_global(cx, |filter, _| {
                filter.hide_namespace("editor");
            });
        });

        cx.dispatch_action(Toggle);
        cx.simulate_input("bcksp");

        let palette = workspace.update(cx, |workspace, cx| {
            workspace
                .active_modal::<CommandPalette>(cx)
                .unwrap()
                .read(cx)
                .picker
                .clone()
        });
        palette.read_with(cx, |palette, _| {
            assert!(palette.delegate.matches.is_empty())
        });
    }

    #[gpui::test]
    async fn test_commands_sorted_by_recency(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        let db = cx.update(|cx| persistence::CommandPaletteDB::global(cx));

        db.write_command_invocation("editor: backspace", "")
            .await
            .unwrap();
        db.write_command_invocation("editor: backspace", "")
            .await
            .unwrap();
        db.write_command_invocation("go to line: toggle", "")
            .await
            .unwrap();
        db.set_last_invoked(100, "editor: backspace".to_string())
            .await
            .unwrap();
        db.set_last_invoked(200, "go to line: toggle".to_string())
            .await
            .unwrap();

        let project = Project::test(app_state.fs.clone(), [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        cx.simulate_keystrokes("cmd-n");
        cx.simulate_keystrokes("cmd-shift-p");

        let palette = workspace.update(cx, |workspace, cx| {
            workspace
                .active_modal::<CommandPalette>(cx)
                .unwrap()
                .read(cx)
                .picker
                .clone()
        });

        palette.read_with(cx, |palette, _| {
            let names = palette
                .delegate
                .commands
                .iter()
                .map(|command| command.name.as_str())
                .collect::<Vec<_>>();
            assert_eq!(names[0], "go to line: toggle");
            assert_eq!(names[1], "editor: backspace");
            assert!(
                names[2..].windows(2).all(|pair| pair[0] <= pair[1]),
                "unused commands should stay alphabetical"
            );
        });
    }

    #[gpui::test]
    async fn test_used_commands_rank_above_unused_when_filtering(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        let db = cx.update(|cx| persistence::CommandPaletteDB::global(cx));

        let project = Project::test(app_state.fs.clone(), [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        cx.dispatch_action(workspace::NewFile);
        cx.dispatch_action(Toggle);

        let palette = workspace.update(cx, |workspace, cx| {
            workspace.active_modal::<CommandPalette>(cx).unwrap()
        });
        let picker = palette.read_with(cx, |palette, _| palette.picker.clone());

        palette.update_in(cx, |palette, window, cx| {
            palette.set_query("toggle", window, cx)
        });
        cx.run_until_parked();

        let unranked_names = picker.read_with(cx, |picker, _| {
            picker
                .delegate
                .matches
                .iter()
                .map(|matching_command| matching_command.string.to_string())
                .collect::<Vec<_>>()
        });
        let (worst_match, second_worst_match, match_count) = picker.read_with(cx, |picker, _| {
            let matches = &picker.delegate.matches;
            (
                matches[matches.len() - 1].string.to_string(),
                matches[matches.len() - 2].string.to_string(),
                matches.len(),
            )
        });
        assert!(match_count > 2);

        db.write_command_invocation(second_worst_match.clone(), "")
            .await
            .unwrap();
        db.write_command_invocation(worst_match.clone(), "")
            .await
            .unwrap();
        db.set_last_invoked(100, second_worst_match.clone())
            .await
            .unwrap();
        db.set_last_invoked(200, worst_match.clone()).await.unwrap();

        palette.update_in(cx, |palette, window, cx| palette.set_query("", window, cx));
        cx.run_until_parked();
        palette.update_in(cx, |palette, window, cx| {
            palette.set_query("toggle", window, cx)
        });
        cx.run_until_parked();

        picker.read_with(cx, |picker, _| {
            let names = picker
                .delegate
                .matches
                .iter()
                .map(|string_match| string_match.string.to_string())
                .collect::<Vec<_>>();
            assert_eq!(names[0], worst_match);
            assert_eq!(names[1], second_worst_match);
            assert_eq!(names.len(), match_count);
        });

        picker.update_in(cx, |picker, window, cx| {
            CommandPaletteSettings::override_global(
                CommandPaletteSettings {
                    use_command_history: false,
                },
                cx,
            );
            picker.refresh(window, cx);
        });
        cx.run_until_parked();
        cx.dispatch_action(RemoveSelected);
        picker.read_with(cx, |picker, _| {
            assert_eq!(
                picker
                    .delegate
                    .matches
                    .iter()
                    .map(|matching_command| matching_command.string.to_string())
                    .collect::<Vec<_>>(),
                unranked_names
            );
            assert!(
                picker
                    .delegate
                    .commands
                    .iter()
                    .all(|command| command.usage.is_none())
            );
        });
        assert_eq!(db.list_commands_used().unwrap().len(), 2);

        picker.update_in(cx, |picker, window, cx| {
            CommandPaletteSettings::override_global(
                CommandPaletteSettings {
                    use_command_history: true,
                },
                cx,
            );
            picker.refresh(window, cx);
        });
        cx.run_until_parked();
        cx.dispatch_action(RemoveSelected);
        cx.run_until_parked();
        picker.read_with(cx, |picker, _| {
            let expected = std::iter::once(second_worst_match.clone())
                .chain(
                    unranked_names
                        .iter()
                        .filter(|name| *name != &second_worst_match)
                        .cloned(),
                )
                .collect::<Vec<_>>();
            assert_eq!(
                picker
                    .delegate
                    .matches
                    .iter()
                    .map(|matching_command| matching_command.string.to_string())
                    .collect::<Vec<_>>(),
                expected
            );
        });

        let remaining_usage = db.list_commands_used().unwrap();
        picker.update_in(cx, |picker, window, cx| {
            picker.delegate.set_selected_index(1, window, cx);
        });
        cx.dispatch_action(RemoveSelected);
        assert_eq!(db.list_commands_used().unwrap(), remaining_usage);
    }

    #[gpui::test]
    async fn test_intercepted_commands_are_not_history(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        let project = Project::test(app_state.fs.clone(), [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |workspace, _| workspace.workspace().clone());
        let picker = open_palette_with_history(&workspace, &[], cx);

        for (exclusive, expected) in [
            (
                false,
                vec![("intercepted", false), ("older", true), ("unused", false)],
            ),
            (true, vec![("intercepted", false)]),
        ] {
            picker.update(cx, |picker, cx| {
                let commands = [
                    ("recent", Toggle.boxed_clone()),
                    ("older", menu::Confirm.boxed_clone()),
                    ("unused", menu::Cancel.boxed_clone()),
                ]
                .into_iter()
                .enumerate()
                .map(|(index, (name, action))| Command {
                    display_name: SharedString::from(name),
                    name: SharedString::from(name),
                    action,
                    allow_hidden: false,
                    usage: (index < 2).then_some(CommandUsage {
                        last_invoked: 0,
                        invocations: 1,
                    }),
                })
                .collect::<Vec<_>>();
                let matches = commands
                    .iter()
                    .enumerate()
                    .map(|(candidate_id, command)| StringMatch {
                        candidate_id,
                        string: command.name.clone(),
                        positions: Vec::new(),
                        score: 0.0,
                    })
                    .collect::<Vec<_>>();
                let intercept_result = CommandInterceptResult {
                    results: vec![CommandInterceptItem {
                        action: Toggle.boxed_clone(),
                        string: "intercepted".to_string(),
                        positions: Vec::new(),
                    }],
                    exclusive,
                };
                picker.delegate.matches_updated(
                    String::new(),
                    commands,
                    matches,
                    intercept_result,
                    cx,
                );
                assert_eq!(
                    picker
                        .delegate
                        .matches
                        .iter()
                        .map(|matching_command| {
                            let command = &picker.delegate.commands[matching_command.candidate_id];
                            (command.name.as_str(), command.usage.is_some())
                        })
                        .collect::<Vec<_>>(),
                    expected,
                );
            });
        }
    }

    fn capture_keybindings(
        workspace: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) -> Entity<Vec<ChangeKeybinding>> {
        let focus = cx.update(|window, cx| window.focused(cx).expect("original focus"));
        let requests = cx.new(|_| Vec::new());
        workspace.update(cx, |workspace, cx| {
            let requests = requests.clone();
            workspace.register_action(move |workspace, request: &ChangeKeybinding, window, cx| {
                assert!(workspace.active_modal::<CommandPalette>(cx).is_none());
                assert!(focus.is_focused(window));
                requests.update(cx, |requests, _| requests.push(request.clone()));
            });
            cx.notify();
        });
        cx.run_until_parked();
        requests
    }

    #[gpui::test]
    async fn test_command_palette_rejects_unbound_intercept_with_arguments(
        cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let project = Project::test(app_state.fs.clone(), [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = multi_workspace.read_with(cx, |workspace, _| workspace.workspace().clone());
        let opened = cx.new(|_| Vec::new());
        workspace.update(cx, |workspace, cx| {
            let opened = opened.clone();
            workspace.register_action(move |_, action: &OpenZedUrl, _, cx| {
                opened.update(cx, |opened, _| opened.push(action.url.clone()));
            });
            cx.notify();
        });
        let requests = capture_keybindings(&workspace, cx);
        let url = Arc::<str>::from("zed://test/command-palette");
        cx.update(|_, cx| {
            let url = url.clone();
            GlobalCommandPaletteInterceptor::set(cx, move |_, _, _| {
                Task::ready(CommandInterceptResult {
                    results: vec![CommandInterceptItem {
                        action: OpenZedUrl { url: url.clone() }.boxed_clone(),
                        string: "test action".to_string(),
                        positions: Vec::new(),
                    }],
                    exclusive: true,
                })
            });
        });
        cx.dispatch_action(Toggle);
        cx.dispatch_action(menu::SecondaryConfirm);
        requests.read_with(cx, |requests, _| {
            assert!(requests.is_empty(), "a name alone would lose the URL");
        });
        opened.read_with(cx, |opened, _| assert!(opened.is_empty()));
        workspace.read_with(cx, |workspace, cx| {
            assert!(workspace.active_modal::<CommandPalette>(cx).is_some());
        });

        cx.dispatch_action(menu::Confirm);
        opened.read_with(cx, |opened, _| {
            assert_eq!(opened.as_slice(), std::slice::from_ref(&url))
        });
        requests.read_with(cx, |requests, _| assert!(requests.is_empty()));

        cx.update(|_, cx| {
            cx.bind_keys(KeymapFile::load_panic_on_failure(
                r#"[{"bindings": {
                    "f11": ["zed::OpenZedUrl", {"url":"zed://test/command-palette"}],
                    "f12": ["zed::OpenZedUrl", {"url":"zed://test/other"}]
                }}]"#,
                cx,
            ));
        });
        cx.dispatch_action(Toggle);
        cx.dispatch_action(menu::SecondaryConfirm);
        requests.read_with(cx, |requests, _| {
            assert_eq!(requests.len(), 1);
            let request = requests.first().expect("bound intercept");
            assert_eq!(request.action, "zed::OpenZedUrl");
            let binding = request.binding.as_ref().expect("exact arguments");
            assert!(
                binding
                    .arguments
                    .as_ref()
                    .is_some_and(|input| input.contains(url.as_ref()))
            );
        });
        opened.read_with(cx, |opened, _| assert_eq!(opened.len(), 1));
    }

    #[gpui::test]
    async fn test_command_palette_footer_and_keyboard_use_current_bindings(
        cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let project = Project::test(app_state.fs.clone(), [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = multi_workspace.read_with(cx, |workspace, _| workspace.workspace().clone());
        let requests = capture_keybindings(&workspace, cx);
        let executions = cx.new(|_| 0);
        workspace.update(cx, |workspace, cx| {
            let executions = executions.clone();
            workspace.register_action(move |workspace, _: &zed_actions::OpenSettings, _, cx| {
                assert!(workspace.active_modal::<CommandPalette>(cx).is_none());
                executions.update(cx, |count, _| *count += 1);
            });
            cx.clear_key_bindings();
            let context = Some("CommandPalette > Picker > Editor");
            cx.bind_keys([
                gpui::KeyBinding::new("f7", menu::SecondaryConfirm, None),
                gpui::KeyBinding::new("f8", menu::Confirm, context),
                gpui::KeyBinding::new("f9", menu::SecondaryConfirm, context),
                gpui::KeyBinding::new("f10", zed_actions::OpenSettings, context),
            ]);
            cx.notify();
        });
        cx.run_until_parked();
        let db = cx.update(|_, cx| CommandPaletteDB::global(cx));

        cx.dispatch_action(Toggle);
        cx.simulate_input("luma: open settings");
        assert!(cx.debug_bounds("KEY_BINDING-f10").is_none());
        assert!(cx.debug_bounds("KEY_BINDING-f7").is_none());
        let button = cx.debug_bounds("KEY_BINDING-f9").expect("add shortcut");
        cx.simulate_click(button.center(), gpui::Modifiers::none());
        requests.read_with(cx, |requests, _| {
            assert_eq!(requests.len(), 1);
            let request = requests.first().expect("add");
            assert_eq!(request.action, "zed::OpenSettings");
            assert!(request.binding.is_none());
        });

        cx.dispatch_action(Toggle);
        cx.simulate_input("luma: open settings");
        let binding = gpui::KeyBinding::new("f11", zed_actions::OpenSettings, None);
        cx.update(|_, cx| cx.bind_keys([binding.clone()]));
        cx.run_until_parked();
        assert!(cx.debug_bounds("KEY_BINDING-f11").is_some());
        cx.simulate_keystrokes("f9");
        requests.read_with(cx, |requests, _| {
            assert_eq!(requests.len(), 2);
            let request = requests.last().expect("change");
            assert_eq!(request.action, "zed::OpenSettings");
            let target = request.binding.as_ref().expect("current binding");
            assert_eq!(target.keystrokes, binding.keystrokes());
        });
        executions.read_with(cx, |executions, _| assert_eq!(*executions, 0));
        assert!(
            db.list_commands_used()
                .expect("list command history")
                .is_empty()
        );

        cx.dispatch_action(Toggle);
        cx.simulate_input("luma: open settings");
        let button = cx.debug_bounds("KEY_BINDING-f8").expect("run");
        cx.simulate_click(button.center(), gpui::Modifiers::none());
        executions.read_with(cx, |executions, _| assert_eq!(*executions, 1));
        requests.read_with(cx, |requests, _| assert_eq!(requests.len(), 2));
        assert_eq!(
            db.list_recent_queries().expect("persistent history"),
            ["luma: open settings"]
        );
        // The old Run button now sits over a result in the taller unfiltered list.
        // Moving off the list keeps Up at its history boundary.
        cx.simulate_mouse_move(gpui::point(px(0.), px(0.)), None, gpui::Modifiers::none());
        cx.dispatch_action(Toggle);
        let reopened = workspace.read_with(cx, |workspace, cx| {
            let palette = workspace
                .active_modal::<CommandPalette>(cx)
                .expect("reopened palette");
            palette.read(cx).picker.clone()
        });
        reopened.read_with(cx, |picker, cx| {
            assert_eq!(picker.delegate.selected_index(), 0);
            assert!(picker.query(cx).is_empty());
        });
        cx.dispatch_action(menu::SelectPrevious);
        reopened.read_with(cx, |picker, cx| {
            assert_eq!(picker.query(cx), "luma: open settings");
        });
        cx.dispatch_action(menu::Cancel);

        for secondary in [false, true] {
            let picker = open_palette_with_history(&workspace, &[], cx);
            cx.simulate_input("luma: open settings");
            picker.update_in(cx, |picker, window, cx| {
                picker.delegate.confirm(secondary, window, cx);
                CommandPaletteFilter::global_mut(cx).hide_namespace("zed");
            });
            cx.run_until_parked();
            workspace.read_with(cx, |workspace, cx| {
                assert!(workspace.active_modal::<CommandPalette>(cx).is_none());
                assert_eq!(*executions.read(cx), 1);
                assert_eq!(requests.read(cx).len(), 2);
            });
            cx.update(|_, cx| CommandPaletteFilter::global_mut(cx).show_namespace("zed"));
        }
    }

    async fn setup_command_editor(
        cx: &mut TestAppContext,
    ) -> (Entity<Workspace>, Entity<Editor>, &mut VisualTestContext) {
        let app_state = init_test(cx);
        cx.update(|cx| {
            cx.set_global(db::AppDatabase::test_new());
            cx.bind_keys([gpui::KeyBinding::new(
                "f9",
                menu::SecondaryConfirm,
                Some("CommandPalette > Picker > Editor"),
            )]);
        });
        let project = Project::test(app_state.fs.clone(), [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = multi_workspace.read_with(cx, |workspace, _| workspace.workspace().clone());
        cx.simulate_keystrokes("cmd-n");
        cx.simulate_input("before");
        let editor = workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_item_as::<Editor>(cx)
                .expect("original editor")
        });
        (workspace, editor, cx)
    }

    #[gpui::test]
    async fn test_command_palette_rejects_replaced_text_under_the_same_focus(
        cx: &mut TestAppContext,
    ) {
        let (workspace, editor, cx) = setup_command_editor(cx).await;
        let requests = capture_keybindings(&workspace, cx);
        let focus = cx.update(|window, cx| window.focused(cx).expect("original focus"));
        cx.simulate_keystrokes("cmd-shift-p");
        cx.simulate_input("editor: select all");
        let picker = workspace.read_with(cx, |workspace, cx| {
            let palette = workspace
                .active_modal::<CommandPalette>(cx)
                .expect("palette");
            palette.read(cx).picker.clone()
        });
        picker.read_with(cx, |picker, _| {
            let command = picker.delegate.selected_command().expect("select all");
            assert_eq!(command.action.name(), "editor::SelectAll");
        });
        assert!(cx.debug_bounds("command-palette-unavailable-0").is_none());
        assert!(cx.debug_bounds("command-palette-reason").is_none());
        assert!(cx.debug_bounds("KEY_BINDING-f9").is_some());
        editor.update_in(cx, |editor, window, cx| {
            editor.set_text("replacement", window, cx);
        });
        cx.run_until_parked();
        let selection = editor.update_in(cx, |editor, window, cx| {
            assert_eq!(editor.focus_handle(cx), focus);
            assert!(window.is_action_available_in(&editor::actions::SelectAll, &focus, cx));
            editor
                .selections
                .last::<Point>(&editor.display_snapshot(cx))
                .range()
        });
        assert!(selection.is_empty());
        assert!(cx.debug_bounds("command-palette-unavailable-0").is_some());
        assert!(cx.debug_bounds("command-palette-reason").is_some());
        assert!(cx.debug_bounds("KEY_BINDING-f9").is_none());
        cx.simulate_keystrokes("enter");
        editor.update(cx, |editor, cx| {
            assert_eq!(
                editor
                    .selections
                    .last::<Point>(&editor.display_snapshot(cx))
                    .range(),
                selection,
                "an old command must not select the replacement text"
            );
        });
        cx.simulate_keystrokes("f9");
        workspace.read_with(cx, |workspace, cx| {
            assert!(workspace.active_modal::<CommandPalette>(cx).is_some());
            assert!(requests.read(cx).is_empty());
            assert!(
                CommandPaletteDB::global(cx)
                    .list_commands_used()
                    .expect("history")
                    .is_empty()
            );
        });
    }

    #[gpui::test]
    async fn test_command_palette_rechecks_editor_before_deferred_dispatch(
        cx: &mut TestAppContext,
    ) {
        let (workspace, editor, cx) = setup_command_editor(cx).await;
        let requests = capture_keybindings(&workspace, cx);
        for (secondary, text) in [(false, "changed"), (true, "changed again")] {
            let picker = open_palette_with_history(&workspace, &[], cx);
            cx.simulate_input("editor: select all");
            picker.update_in(cx, |picker, window, cx| {
                picker.delegate.confirm(secondary, window, cx);
                assert!(editor.focus_handle(cx).is_focused(window));
                editor.update(cx, |editor, cx| editor.set_text(text, window, cx));
            });
            cx.run_until_parked();
            editor.update(cx, |editor, cx| {
                assert!(
                    editor
                        .selections
                        .last::<Point>(&editor.display_snapshot(cx))
                        .range()
                        .is_empty()
                );
            });
            workspace.read_with(cx, |workspace, cx| {
                assert!(workspace.active_modal::<CommandPalette>(cx).is_none());
                assert!(requests.read(cx).is_empty());
                assert!(
                    picker
                        .read(cx)
                        .delegate
                        .query_history
                        .history
                        .as_ref()
                        .is_some_and(VecDeque::is_empty)
                );
                assert!(
                    CommandPaletteDB::global(cx)
                        .list_commands_used()
                        .expect("history")
                        .is_empty()
                );
            });
        }
    }

    #[gpui::test]
    async fn test_command_palette_read_only_action_keeps_its_shortcut(cx: &mut TestAppContext) {
        let (workspace, editor, cx) = setup_command_editor(cx).await;
        let requests = capture_keybindings(&workspace, cx);
        editor.update(cx, |editor, cx| {
            editor.set_read_only(true);
            cx.bind_keys([gpui::KeyBinding::new(
                "f11",
                editor::actions::ToggleCodeActions::default(),
                Some("Editor"),
            )]);
            cx.notify();
        });
        cx.simulate_accessibility_activation();
        cx.run_until_parked();
        cx.simulate_keystrokes("cmd-shift-p");
        cx.simulate_input("editor: toggle code actions");
        let row = cx
            .debug_bounds("command-palette-unavailable-0")
            .expect("disabled action");
        assert!(cx.debug_bounds("command-palette-reason").is_some());
        assert!(cx.debug_bounds("KEY_BINDING-f11").is_some());
        assert!(cx.debug_bounds("KEY_BINDING-f9").is_some());
        cx.update(|window, cx| {
            #[derive(serde::Deserialize)]
            struct Tree {
                nodes: HashMap<String, Node>,
            }
            #[derive(serde::Deserialize)]
            struct Node {
                aria: Attributes,
            }
            #[derive(serde::Deserialize)]
            struct Attributes {
                role: String,
                label: Option<String>,
                description: Option<String>,
            }
            let reason = ui::t("This tab is read-only");
            let palette = workspace
                .read(cx)
                .active_modal::<CommandPalette>(cx)
                .expect("palette");
            let delegate = &palette.read(cx).picker.read(cx).delegate;
            let command = delegate.selected_command().expect("code actions");
            assert_eq!(command.action.name(), "editor::ToggleCodeActions");
            assert_eq!(
                command.unavailable_reason(&delegate.action_context, window, cx),
                Some(reason)
            );
            let tree = window.debug_a11y_tree_json().expect("accessibility tree");
            let tree: Tree = settings::parse_json_with_comments(&tree).expect("valid tree");
            for (role, label) in [
                ("ListBoxOption", command.display_name.as_ref()),
                ("Button", ui::t("Run")),
            ] {
                let node = tree
                    .nodes
                    .values()
                    .find(|node| {
                        node.aria.role == role && node.aria.label.as_deref() == Some(label)
                    })
                    .expect("action row and Run button");
                assert_eq!(node.aria.description.as_deref(), Some(reason), "{role}");
            }
        });
        cx.simulate_click(row.center(), gpui::Modifiers::none());
        cx.simulate_keystrokes("enter");
        workspace.read_with(cx, |workspace, cx| {
            assert!(workspace.active_modal::<CommandPalette>(cx).is_some());
            assert!(requests.read(cx).is_empty());
        });
        cx.simulate_keystrokes("f9");
        requests.read_with(cx, |requests, cx| {
            assert_eq!(requests.len(), 1);
            let request = requests.first().expect("rebind disabled action");
            assert_eq!(request.action, "editor::ToggleCodeActions");
            let binding = request.binding.as_ref().expect("original editor shortcut");
            assert_eq!(binding.context.as_deref(), Some("Editor"));
            assert!(
                CommandPaletteDB::global(cx)
                    .list_commands_used()
                    .expect("history")
                    .is_empty()
            );
        });
    }

    #[gpui::test]
    async fn test_command_palette_rejects_stale_query_selection_and_focus(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        let project = Project::test(app_state.fs.clone(), [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = multi_workspace.read_with(cx, |workspace, _| workspace.workspace().clone());
        cx.simulate_keystrokes("cmd-n");
        cx.simulate_input("abc");
        let editor = workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_item_as::<Editor>(cx)
                .expect("original editor")
        });
        let requests = capture_keybindings(&workspace, cx);
        cx.update(|_, cx| {
            GlobalCommandPaletteInterceptor::set(cx, |query, _, cx| {
                if query != "waiting" {
                    return Task::ready(CommandInterceptResult::default());
                }
                cx.background_spawn(std::future::pending())
            });
        });
        let picker = open_palette_with_history(&workspace, &[], cx);
        // Force the picker's synchronous wait to time out before changing the query.
        cx.executor().set_block_on_ticks(0..=0);
        for secondary in [true, false] {
            picker.update_in(cx, |picker, window, cx| {
                picker.set_query("waiting", window, cx)
            });
            cx.run_until_parked();
            if secondary {
                cx.dispatch_action(menu::SecondaryConfirm);
            } else {
                cx.dispatch_action(menu::Confirm);
            }
            picker.update_in(cx, |picker, window, cx| {
                assert!(picker.delegate.pending_confirmation.is_some());
                picker.set_query("editor: backspace", window, cx);
            });
            cx.run_until_parked();
            picker.read_with(cx, |picker, _| {
                let command = picker.delegate.selected_command().expect("new result");
                assert_eq!(command.action.name(), "editor::Backspace");
            });
        }
        picker.update_in(cx, |picker, window, cx| {
            let delegate = &mut picker.delegate;
            delegate.selected_ix = delegate.matches.len();
            assert!(delegate.selected_command().is_none());
            delegate.confirm(true, window, cx);
            delegate.confirm(false, window, cx);
            delegate.selected_ix = 0;
            delegate.action_context.focus = cx.focus_handle();
            delegate.confirm(true, window, cx);
            delegate.confirm(false, window, cx);
        });
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            assert!(workspace.active_modal::<CommandPalette>(cx).is_some());
            assert_eq!(editor.read(cx).text(cx), "abc");
            assert!(requests.read(cx).is_empty());
        });
    }

    #[gpui::test]
    async fn test_selected_command_none_when_no_matches(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        let project = Project::test(app_state.fs.clone(), [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        cx.simulate_keystrokes("cmd-shift-p");
        let picker = workspace.update(cx, |workspace, cx| {
            workspace
                .active_modal::<CommandPalette>(cx)
                .unwrap()
                .read(cx)
                .picker
                .clone()
        });

        cx.simulate_input("definitely-no-command-should-match-this");
        cx.background_executor.run_until_parked();
        cx.dispatch_action(RemoveSelected);
        cx.dispatch_action(menu::SecondaryConfirm);
        workspace.read_with(cx, |workspace, cx| {
            assert!(workspace.active_modal::<CommandPalette>(cx).is_some());
        });

        picker.read_with(cx, |picker, _cx| {
            assert!(picker.delegate.matches.is_empty());
            assert!(picker.delegate.selected_command().is_none());
        });
    }
    #[gpui::test]
    async fn test_normalized_matches(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        let project = Project::test(app_state.fs.clone(), [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let editor = cx.new_window_entity(|window, cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_text("abc", window, cx);
            editor
        });

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(editor.clone()), None, true, window, cx);
            editor.update(cx, |editor, cx| window.focus(&editor.focus_handle(cx), cx))
        });

        // Test normalize (trimming whitespace and double colons)
        cx.simulate_keystrokes("cmd-shift-p");

        let palette = workspace.update(cx, |workspace, cx| {
            workspace
                .active_modal::<CommandPalette>(cx)
                .unwrap()
                .read(cx)
                .picker
                .clone()
        });

        cx.simulate_input("Editor::    Backspace");
        palette.read_with(cx, |palette, _| {
            assert_eq!(palette.delegate.matches[0].string, "editor: backspace");
        });
    }

    #[gpui::test]
    async fn test_go_to_line(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        let project = Project::test(app_state.fs.clone(), [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        cx.simulate_keystrokes("cmd-n");

        let editor = workspace.update(cx, |workspace, cx| {
            workspace.active_item_as::<Editor>(cx).unwrap()
        });
        editor.update_in(cx, |editor, window, cx| {
            editor.set_text("1\n2\n3\n4\n5\n6\n", window, cx)
        });

        cx.simulate_keystrokes("cmd-shift-p");
        cx.simulate_input("go to line: Toggle");
        cx.simulate_keystrokes("enter");

        workspace.update(cx, |workspace, cx| {
            assert!(workspace.active_modal::<GoToLine>(cx).is_some())
        });

        cx.simulate_keystrokes("3 enter");

        editor.update_in(cx, |editor, window, cx| {
            assert!(editor.focus_handle(cx).is_focused(window));
            assert_eq!(
                editor
                    .selections
                    .last::<Point>(&editor.display_snapshot(cx))
                    .range()
                    .start,
                Point::new(2, 0)
            );
        });
    }

    #[gpui::test]
    async fn test_reopen_command_palette_over_another_modal(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        let project = Project::test(app_state.fs.clone(), [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());

        cx.simulate_keystrokes("cmd-n");

        for _ in 0..2 {
            cx.simulate_keystrokes("cmd-shift-p");
            cx.simulate_input("go to line: Toggle");
            cx.simulate_keystrokes("enter");

            workspace.update(cx, |workspace, cx| {
                assert!(workspace.active_modal::<GoToLine>(cx).is_some());
            });
        }
    }

    fn init_test(cx: &mut TestAppContext) -> Arc<AppState> {
        cx.update(|cx| {
            // Concurrent test windows must not share invocation order or deletion state.
            cx.set_global(db::AppDatabase::test_new());
            let app_state = AppState::test(cx);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            menu::init();
            go_to_line::init(cx);
            workspace::init(app_state.clone(), cx);
            init(cx);
            cx.bind_keys(KeymapFile::load_panic_on_failure(
                r#"[
                    {
                        "bindings": {
                            "cmd-n": "workspace::NewFile",
                            "enter": "menu::Confirm",
                            "cmd-shift-p": "command_palette::Toggle",
                            "up": "menu::SelectPrevious",
                            "down": "menu::SelectNext"
                        }
                    }
                ]"#,
                cx,
            ));
            app_state
        })
    }

    fn open_palette_with_history(
        workspace: &Entity<Workspace>,
        history: &[&str],
        cx: &mut VisualTestContext,
    ) -> Entity<Picker<CommandPaletteDelegate>> {
        cx.dispatch_action(Toggle);
        cx.run_until_parked();

        let palette = workspace.update(cx, |workspace, cx| {
            workspace
                .active_modal::<CommandPalette>(cx)
                .unwrap()
                .read(cx)
                .picker
                .clone()
        });

        palette.update(cx, |palette, _cx| {
            palette.delegate.seed_history(history);
        });

        palette
    }

    #[gpui::test]
    async fn test_history_navigation_basic(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        let project = Project::test(app_state.fs.clone(), [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let palette = open_palette_with_history(&workspace, &["backspace", "select all"], cx);

        // Query should be empty initially
        palette.read_with(cx, |palette, cx| {
            assert_eq!(palette.query(cx), "");
        });

        // Press up - should load most recent query "select all"
        cx.simulate_keystrokes("up");
        cx.background_executor.run_until_parked();
        palette.read_with(cx, |palette, cx| {
            assert_eq!(palette.query(cx), "select all");
        });

        // Press up again - should load "backspace"
        cx.simulate_keystrokes("up");
        cx.background_executor.run_until_parked();
        palette.read_with(cx, |palette, cx| {
            assert_eq!(palette.query(cx), "backspace");
        });

        // Press down - should go back to "select all"
        cx.simulate_keystrokes("down");
        cx.background_executor.run_until_parked();
        palette.read_with(cx, |palette, cx| {
            assert_eq!(palette.query(cx), "select all");
        });

        // Press down again - should clear query (exit history mode)
        cx.simulate_keystrokes("down");
        cx.background_executor.run_until_parked();
        palette.read_with(cx, |palette, cx| {
            assert_eq!(palette.query(cx), "");
        });
    }

    #[gpui::test]
    async fn test_history_mode_exit_on_typing(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        let project = Project::test(app_state.fs.clone(), [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let palette = open_palette_with_history(&workspace, &["backspace"], cx);

        // Press up to enter history mode
        cx.simulate_keystrokes("up");
        cx.background_executor.run_until_parked();
        palette.read_with(cx, |palette, cx| {
            assert_eq!(palette.query(cx), "backspace");
        });

        // Type something - should append to the history query
        cx.simulate_input("x");
        cx.background_executor.run_until_parked();
        palette.read_with(cx, |palette, cx| {
            assert_eq!(palette.query(cx), "backspacex");
        });
    }

    #[gpui::test]
    async fn test_history_navigation_with_suggestions(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        let project = Project::test(app_state.fs.clone(), [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let palette = open_palette_with_history(&workspace, &["editor: close", "editor: open"], cx);

        // Open palette with a query that has multiple matches
        cx.simulate_input("editor");
        cx.background_executor.run_until_parked();

        // Should have multiple matches, selected_ix should be 0
        palette.read_with(cx, |palette, _| {
            assert!(palette.delegate.matches.len() > 1);
            assert_eq!(palette.delegate.selected_ix, 0);
        });

        // Press down - should navigate to next suggestion (not history)
        cx.simulate_keystrokes("down");
        cx.background_executor.run_until_parked();
        palette.read_with(cx, |palette, _| {
            assert_eq!(palette.delegate.selected_ix, 1);
        });

        // Press up - should go back to first suggestion
        cx.simulate_keystrokes("up");
        cx.background_executor.run_until_parked();
        palette.read_with(cx, |palette, _| {
            assert_eq!(palette.delegate.selected_ix, 0);
        });

        // Press up again at top - should enter history mode and show previous query
        // that matches the "editor" prefix
        cx.simulate_keystrokes("up");
        cx.background_executor.run_until_parked();
        palette.read_with(cx, |palette, cx| {
            assert_eq!(palette.query(cx), "editor: open");
        });
    }

    #[gpui::test]
    async fn test_history_prefix_search(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        let project = Project::test(app_state.fs.clone(), [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let palette = open_palette_with_history(
            &workspace,
            &["open file", "select all", "select line", "backspace"],
            cx,
        );

        // Type "sel" as a prefix
        cx.simulate_input("sel");
        cx.background_executor.run_until_parked();

        // Press up - should get "select line" (most recent matching "sel")
        cx.simulate_keystrokes("up");
        cx.background_executor.run_until_parked();
        palette.read_with(cx, |palette, cx| {
            assert_eq!(palette.query(cx), "select line");
        });

        // Press up again - should get "select all" (next matching "sel")
        cx.simulate_keystrokes("up");
        cx.background_executor.run_until_parked();
        palette.read_with(cx, |palette, cx| {
            assert_eq!(palette.query(cx), "select all");
        });

        // Press up again - should stay at "select all" (no more matches for "sel")
        cx.simulate_keystrokes("up");
        cx.background_executor.run_until_parked();
        palette.read_with(cx, |palette, cx| {
            assert_eq!(palette.query(cx), "select all");
        });

        // Press down - should go back to "select line"
        cx.simulate_keystrokes("down");
        cx.background_executor.run_until_parked();
        palette.read_with(cx, |palette, cx| {
            assert_eq!(palette.query(cx), "select line");
        });

        // Press down again - should return to original prefix "sel"
        cx.simulate_keystrokes("down");
        cx.background_executor.run_until_parked();
        palette.read_with(cx, |palette, cx| {
            assert_eq!(palette.query(cx), "sel");
        });
    }

    #[gpui::test]
    async fn test_history_prefix_search_no_matches(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        let project = Project::test(app_state.fs.clone(), [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let palette =
            open_palette_with_history(&workspace, &["open file", "backspace", "select all"], cx);

        // Type "xyz" as a prefix that doesn't match anything
        cx.simulate_input("xyz");
        cx.background_executor.run_until_parked();

        // Press up - should stay at "xyz" (no matches)
        cx.simulate_keystrokes("up");
        cx.background_executor.run_until_parked();
        palette.read_with(cx, |palette, cx| {
            assert_eq!(palette.query(cx), "xyz");
        });
    }

    #[gpui::test]
    async fn test_history_empty_prefix_searches_all(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        let project = Project::test(app_state.fs.clone(), [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let palette = open_palette_with_history(&workspace, &["alpha", "beta", "gamma"], cx);

        // With empty query, press up - should get "gamma" (most recent)
        cx.simulate_keystrokes("up");
        cx.background_executor.run_until_parked();
        palette.read_with(cx, |palette, cx| {
            assert_eq!(palette.query(cx), "gamma");
        });

        // Press up - should get "beta"
        cx.simulate_keystrokes("up");
        cx.background_executor.run_until_parked();
        palette.read_with(cx, |palette, cx| {
            assert_eq!(palette.query(cx), "beta");
        });

        // Press up - should get "alpha"
        cx.simulate_keystrokes("up");
        cx.background_executor.run_until_parked();
        palette.read_with(cx, |palette, cx| {
            assert_eq!(palette.query(cx), "alpha");
        });

        // Press down - should get "beta"
        cx.simulate_keystrokes("down");
        cx.background_executor.run_until_parked();
        palette.read_with(cx, |palette, cx| {
            assert_eq!(palette.query(cx), "beta");
        });

        // Press down - should get "gamma"
        cx.simulate_keystrokes("down");
        cx.background_executor.run_until_parked();
        palette.read_with(cx, |palette, cx| {
            assert_eq!(palette.query(cx), "gamma");
        });

        // Press down - should return to empty string (exit history mode)
        cx.simulate_keystrokes("down");
        cx.background_executor.run_until_parked();
        palette.read_with(cx, |palette, cx| {
            assert_eq!(palette.query(cx), "");
        });
    }
}
