use super::*;
use gpui::{KeyDownEvent, ScrollStrategy, UniformListScrollHandle};
use ui::ScrollableHandle as _;

#[derive(Clone, PartialEq)]
pub(super) struct Node {
    pub(super) source: Source,
    kind: String,
    object: String,
    column: Option<String>,
}

impl Node {
    pub(super) fn new(source: &Source, kind: &str, object: &str, column: Option<String>) -> Self {
        Self {
            source: source.clone(),
            kind: kind.to_ascii_uppercase(),
            object: object.to_owned(),
            column,
        }
    }

    fn name(&self) -> &str {
        self.column.as_deref().unwrap_or(&self.object)
    }

    fn routine(&self) -> bool {
        self.source.engine.is_sql() && matches!(self.kind.as_str(), "FUNCTION" | "PROCEDURE")
    }

    fn open(&self, panel: Entity<DatabasePanel>, window: &mut Window, cx: &mut App) {
        let source = self.source.clone();
        let object = self.object.clone();
        if source.lists_databases() || self.kind == "DATABASE" && source.engine.is_sql() {
            panel.update(cx, |panel, cx| panel.toggle_database(source, window, cx));
        } else if let Some(column) = self.column.clone() {
            console::open_column(panel, source, object, column, window, cx);
        } else if self.routine() {
            console::open_routine(panel, source, object, self.kind.clone(), window, cx);
        } else if source.engine == Engine::Elasticsearch {
            elastic_view::open(panel, source, object, window, cx);
        } else {
            console::open(
                panel,
                source,
                Operation::Browse { object, offset: 0 },
                None,
                window,
                cx,
            );
        }
    }
}

pub(crate) struct Quick {
    input: Entity<Editor>,
    needle: String,
    original: Option<Node>,
    position: gpui::Point<Pixels>,
    ordinal: usize,
    count: usize,
}

#[derive(Default)]
pub(crate) struct Navigation {
    cursor: Option<Node>,
    pub(crate) quick: Option<Quick>,
    pub(super) scroll: UniformListScrollHandle,
    reveal: Option<Node>,
    requested_filter: bool,
    restore: std::collections::VecDeque<Node>,
}

fn highlights(label: &str, needle: &str) -> Vec<usize> {
    if needle.is_empty() {
        return Vec::new();
    }
    // Lowercase expansion may change the byte length, as with Latin capital I with dot.
    let lower = label.to_lowercase();
    let Some(offset) = lower.find(needle) else {
        return Vec::new();
    };
    let mut start = 0;
    label
        .char_indices()
        .filter_map(|(index, character)| {
            let end = start + character.to_lowercase().map(char::len_utf8).sum::<usize>();
            let overlaps = start < offset + needle.len() && end > offset;
            start = end;
            overlaps.then_some(index)
        })
        .collect()
}

impl Navigation {
    pub(crate) fn selected_source(&self, id: Uuid) -> bool {
        self.cursor
            .as_ref()
            .is_some_and(|node| node.kind == "SOURCE" && node.source.id == id)
    }

    pub(super) fn selected(&self, node: &Node) -> bool {
        self.cursor.as_ref() == Some(node)
    }

    pub(super) fn label(&self, name: &str) -> ui::HighlightedLabel {
        let indices = self
            .quick
            .as_ref()
            .map(|quick| highlights(name, &quick.needle))
            .unwrap_or_default();
        ui::HighlightedLabel::new(name.to_owned(), indices)
    }

    pub(crate) fn reset(&mut self) {
        self.cursor = None;
        self.restore.clear();
        self.quick = None;
        self.reveal = None;
        self.scroll = UniformListScrollHandle::new();
    }
}

impl DatabasePanel {
    #[cfg(any(test, feature = "test-support"))]
    pub fn selected_mapping(&self) -> Option<(&str, Option<&str>)> {
        let node = self.navigation.cursor.as_ref()?;
        matches!(node.kind.as_str(), "TABLE" | "BASE TABLE" | "COLUMN")
            .then_some((node.object.as_str(), node.column.as_deref()))
    }

    pub(crate) fn mapping_visible(&self, source: &Source, table: &str, cx: &App) -> bool {
        if self.form.is_some()
            || self.navigation.quick.is_some()
            || self.navigation.reveal.is_some()
            || self
                .search
                .as_ref()
                .is_some_and(|search| search.read(cx).filtering())
            || self
                .source_filter
                .as_ref()
                .is_some_and(|filter| !filter.read(cx).is_empty(cx))
        {
            return false;
        }
        self.loaded_nodes().iter().any(|(_, node)| {
            node.source == *source
                && node.object == table
                && matches!(node.kind.as_str(), "TABLE" | "BASE TABLE")
        })
    }

    pub(crate) fn select_mapping(
        &mut self,
        table: &str,
        column: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(connection) = self.selected.and_then(|id| self.active_connection(id)) else {
            return false;
        };
        let source = connection.session.source().clone();
        if !connection.session.target_is_current() || !self.mapping_visible(&source, table, cx) {
            return false;
        }
        // The ordinary reveal path can reconnect or describe a table. A
        // mapping may unfold only the exact columns already in memory.
        let key = (source.id, source.database.clone(), table.to_owned());
        if let Some(column) = column
            && !self.expanded.contains_key(&key)
        {
            let Some(Ok(fields)) = connection.columns.get(table).and_then(|task| task.peek())
            else {
                return false;
            };
            if !fields.iter().any(|(name, _)| name == column) {
                return false;
            }
            self.expanded.insert(key, Columns::Ready(fields.clone()));
        }
        let Some((index, node)) = self.loaded_nodes().into_iter().find(|(_, node)| {
            node.source == source
                && node.object == table
                && node.column.as_deref() == column
                && matches!(node.kind.as_str(), "TABLE" | "BASE TABLE" | "COLUMN")
        }) else {
            return false;
        };
        self.choose_node(node, window, cx);
        self.tree_scroll()
            .scroll_to_item(index, ScrollStrategy::Center);
        true
    }

    pub(super) fn row_node(&self, connection: &Connection, row: TreeRow) -> Option<Node> {
        let source = connection.session.source();
        let index = match row {
            TreeRow::Object(index) | TreeRow::Field(index, _) => index,
        };
        let values = connection.page.rows.get(index)?;
        let object = values.first()?.as_ref()?;
        let kind = values.get(1).and_then(Option::as_deref).unwrap_or_default();
        match row {
            TreeRow::Object(_) => Some(Node::new(source, kind, object, None)),
            TreeRow::Field(_, field) => {
                let Columns::Ready(fields) =
                    self.expanded
                        .get(&(source.id, source.database.clone(), object.clone()))?
                else {
                    return None;
                };
                Some(Node::new(
                    source,
                    "COLUMN",
                    object,
                    Some(fields.get(field)?.0.clone()),
                ))
            }
        }
    }

    pub(super) fn routine_node(&self, source: &Source, routine: usize) -> Option<Node> {
        let Routines::Ready(page) = self.routines.get(&(source.id, source.database.clone()))?
        else {
            return None;
        };
        let values = page.rows.get(routine)?;
        Some(Node::new(
            source,
            values.get(1)?.as_ref()?,
            values.first()?.as_ref()?,
            None,
        ))
    }

    fn loaded_nodes(&self) -> Vec<(usize, Node)> {
        let Some(root) = self.selected.and_then(|id| self.connections.get(&id)) else {
            return self
                .sources
                .iter()
                .enumerate()
                .map(|(index, saved)| {
                    (
                        index,
                        Node::new(&saved.source, "SOURCE", &saved.source.name, None),
                    )
                })
                .collect();
        };
        let source = root.session.source();
        if source.lists_databases() {
            return self.database_nodes(root);
        }
        let rows = self.object_rows(root);
        let mut nodes = rows
            .iter()
            .enumerate()
            .filter_map(|(index, row)| Some((index, self.row_node(root, *row)?)))
            .collect::<Vec<_>>();
        if let Some(Routines::Ready(page)) =
            self.routines.get(&(source.id, source.database.clone()))
        {
            nodes.extend(
                (0..page.rows.len()).filter_map(|index| {
                    Some((rows.len() + index, self.routine_node(source, index)?))
                }),
            );
        }
        nodes
    }

    fn tree_scroll(&self) -> &UniformListScrollHandle {
        self.selected
            .and_then(|id| self.databases.get(&id))
            .map(|tree| &tree.scroll)
            .unwrap_or(&self.navigation.scroll)
    }

    pub(super) fn choose_node(&mut self, node: Node, window: &mut Window, cx: &mut Context<Self>) {
        if self.database_branch(&node.source).is_some() {
            self.select_branch(node.source.id, Some(node.source.database.clone()));
        }
        self.navigation.cursor = Some(node);
        self.navigation.quick = None;
        self.navigation.reveal = None;
        self.focus.focus(window, cx);
        cx.notify();
    }

    pub(crate) fn preserve_expanded(&mut self, source: &Source) {
        self.navigation
            .restore
            .retain(|node| node.source != *source);
        for ((id, database, table), state) in &self.expanded {
            if *id == source.id
                && database == &source.database
                && matches!(state, Columns::Ready(_))
            {
                self.navigation
                    .restore
                    .push_back(Node::new(source, "TABLE", table, None));
            }
        }
        if matches!(
            self.routines.get(&(source.id, source.database.clone())),
            Some(Routines::Ready(_))
        ) {
            self.navigation
                .restore
                .push_back(Node::new(source, "ROUTINES", "", None));
        }
    }

    pub(crate) fn restore_expanded(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // A refresh invalidates the old descriptors. Reopen surviving nodes serially,
        // without sending one request per expanded table in the same frame.
        if self.navigation.restore.is_empty()
            || self.refresh.is_some()
            || self
                .expanded
                .values()
                .any(|columns| matches!(columns, Columns::Loading(_)))
        {
            return;
        }
        while let Some(node) = self.navigation.restore.front() {
            if self
                .database_branch(&node.source)
                .is_some_and(|branch| branch.loading())
            {
                return;
            }
            let Some(node) = self.navigation.restore.pop_front() else {
                return;
            };
            let source = &node.source;
            let Some(connection) = self.tree_connection(source) else {
                continue;
            };
            if node.kind == "ROUTINES" {
                if !self
                    .routines
                    .contains_key(&(source.id, source.database.clone()))
                {
                    self.toggle_routines(source, window, cx);
                    return;
                }
            } else if !self.expanded.contains_key(&(
                source.id,
                source.database.clone(),
                node.object.clone(),
            )) && connection
                .page
                .rows
                .iter()
                .any(|row| row.first().and_then(Option::as_ref) == Some(&node.object))
            {
                self.expand(source, node.object, window, cx);
                return;
            }
        }
    }

    pub(crate) fn start_quick(
        &mut self,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(search) = &self.search
            && search.read(cx).filtering()
        {
            search.update(cx, |search, cx| search.return_to_tree(window, cx));
        }
        if let Some(quick) = &self.navigation.quick {
            quick.input.focus_handle(cx).focus(window, cx);
            return;
        }
        let input = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text(t("Find loaded objects"), window, cx);
            editor.set_show_edit_predictions(Some(false), window, cx);
            editor
        });
        cx.subscribe(&input, |panel, editor, event, cx| {
            if matches!(event, EditorEvent::BufferEdited) {
                let Some(quick) = &mut panel.navigation.quick else {
                    return;
                };
                if quick.input != editor {
                    return;
                }
                quick.needle = editor.read(cx).text(cx).to_lowercase();
                panel.navigate(0, cx);
            }
        })
        .detach();
        self.navigation.quick = Some(Quick {
            input: input.clone(),
            needle: String::new(),
            original: self.navigation.cursor.clone(),
            position: self.tree_scroll().offset(),
            ordinal: 0,
            count: 0,
        });
        input.focus_handle(cx).focus(window, cx);
        if !text.is_empty() {
            input.update(cx, |input, cx| input.insert(&text, window, cx));
        } else {
            self.navigate(0, cx);
        }
        cx.notify();
    }

    fn navigate(&mut self, step: isize, cx: &mut Context<Self>) {
        let mut nodes = self.loaded_nodes();
        if let Some(quick) = &self.navigation.quick {
            nodes.retain(|(_, node)| node.name().to_lowercase().contains(&quick.needle));
        }
        let current = nodes
            .iter()
            .position(|(_, node)| self.navigation.selected(node));
        let count = nodes.len();
        let ordinal = match (current, step, count) {
            (_, _, 0) | (_, 0, _) => 0,
            (Some(index), step, _) => (index as isize + step).rem_euclid(count as isize) as usize,
            (None, -1, _) => count - 1,
            _ => 0,
        };
        if let Some(quick) = &mut self.navigation.quick {
            quick.ordinal = if count > 0 { ordinal + 1 } else { 0 };
            quick.count = count;
        }
        if let Some((index, node)) = nodes.get(ordinal) {
            self.navigation.cursor = Some(node.clone());
            self.tree_scroll()
                .scroll_to_item(*index, ScrollStrategy::Nearest);
        } else {
            self.navigation.cursor = None;
        }
        cx.notify();
    }

    fn leave_quick(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(quick) = self.navigation.quick.take() {
            self.navigation.cursor = quick.original;
            self.tree_scroll().set_offset(quick.position);
        }
        self.focus.focus(window, cx);
        cx.notify();
    }

    pub(crate) fn tree_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = &event.keystroke;
        if key.modifiers.number_of_modifiers() > u8::from(key.modifiers.shift) {
            return;
        }
        self.tree_command(&key.key, key.key_char.as_deref(), window, cx);
    }

    fn tree_command(
        &mut self,
        key: &str,
        text: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let quick = self
            .navigation
            .quick
            .as_ref()
            .is_some_and(|quick| quick.input.focus_handle(cx).is_focused(window));
        if quick
            && self
                .navigation
                .quick
                .as_ref()
                .is_some_and(|quick| composing(&quick.input, cx))
        {
            return;
        }
        if !quick && !self.focus.is_focused(window) {
            return;
        }
        let cursor = self.navigation.cursor.clone();
        match key {
            "escape" if quick => self.leave_quick(window, cx),
            "up" | "down" => self.navigate(if key == "down" { 1 } else { -1 }, cx),
            "right" | "enter" if cursor.as_ref().is_some_and(|node| node.kind == "SOURCE") => {
                if let Some(node) = cursor {
                    self.navigation.reset();
                    self.focus.focus(window, cx);
                    if self.connections.contains_key(&node.source.id) {
                        self.selected = Some(node.source.id);
                        self.navigate(0, cx);
                    } else {
                        self.connect(node.source, String::new(), 0, window, cx);
                    }
                }
            }
            "space"
                if !quick
                    && cursor.as_ref().is_some_and(|node| {
                        node.source.engine.is_sql()
                            && node.column.is_none()
                            && matches!(node.kind.as_str(), "TABLE" | "VIEW" | "BASE TABLE")
                    }) =>
            {
                if let Some(node) = cursor {
                    console::preview_table(cx.entity(), node.source, node.object, window, cx);
                }
            }
            "enter" if cursor.is_some() => {
                if let Some(node) = cursor {
                    self.choose_node(node.clone(), window, cx);
                    let panel = cx.entity();
                    window.defer(cx, move |window, cx| node.open(panel, window, cx));
                }
            }
            "enter" | "right" if !quick && cursor.is_none() => {
                if let Some(source) = self
                    .selected
                    .and_then(|id| self.sources.iter().find(|saved| saved.source.id == id))
                    .or_else(|| self.sources.first())
                    .map(|saved| saved.source.clone())
                {
                    if self.connections.contains_key(&source.id) {
                        self.selected = Some(source.id);
                        self.navigate(0, cx);
                    } else {
                        self.connect(source, String::new(), 0, window, cx);
                    }
                }
            }
            "left" if !quick && cursor.is_none() => {
                if let Some(id) = self.selected.take()
                    && let Some(saved) = self.sources.iter().find(|saved| saved.source.id == id)
                {
                    self.refresh = None;
                    self.navigation.cursor =
                        Some(Node::new(&saved.source, "SOURCE", &saved.source.name, None));
                    cx.notify();
                }
            }
            "left" | "right" if !quick => {
                let Some(node) = cursor else { return };
                let expand = key == "right";
                if !expand
                    && node.kind == "DATABASE"
                    && self.database_branch(&node.source).is_none()
                {
                    self.navigation.cursor = None;
                    cx.notify();
                } else if node.kind == "DATABASE" {
                    if self.database_branch(&node.source).is_some() != expand {
                        self.toggle_database(node.source, window, cx);
                    } else if expand {
                        self.navigate(1, cx);
                    }
                } else if node.column.is_some() && !expand {
                    if let Some((index, parent)) =
                        self.loaded_nodes().into_iter().find(|(_, parent)| {
                            parent.source == node.source
                                && parent.object == node.object
                                && parent.column.is_none()
                        })
                    {
                        self.navigation.cursor = Some(parent);
                        self.tree_scroll()
                            .scroll_to_item(index, ScrollStrategy::Nearest);
                        cx.notify();
                    }
                } else if node.source.engine.is_sql() && node.column.is_none() && !node.routine() {
                    let key = (
                        node.source.id,
                        node.source.database.clone(),
                        node.object.clone(),
                    );
                    if self.expanded.contains_key(&key) != expand {
                        self.expand(&node.source, node.object, window, cx);
                    } else if expand {
                        self.navigate(1, cx);
                    } else if self.database_branch(&node.source).is_some() {
                        self.navigation.cursor = Some(Node::new(
                            &node.source,
                            "DATABASE",
                            &node.source.database,
                            None,
                        ));
                        cx.notify();
                    } else {
                        self.navigation.cursor = None;
                        cx.notify();
                    }
                } else if !expand {
                    self.navigation.cursor = None;
                    cx.notify();
                }
            }
            _ if !quick => {
                let text = text.unwrap_or(key);
                if text.chars().count() != 1 || text.contains(char::is_control) {
                    return;
                }
                self.start_quick(text.to_owned(), window, cx);
            }
            _ => return,
        }
        cx.stop_propagation();
    }

    pub(crate) fn quick_bar(&self, cx: &Context<Self>) -> Option<impl IntoElement> {
        let quick = self.navigation.quick.as_ref()?;
        Some(
            h_flex()
                .key_context("DatabaseTreeFilter")
                .capture_action(
                    cx.listener(|panel, _: &editor::actions::Cancel, window, cx| {
                        panel.tree_command("escape", None, window, cx)
                    }),
                )
                .capture_action(
                    cx.listener(|panel, _: &editor::actions::Newline, window, cx| {
                        panel.tree_command("enter", None, window, cx)
                    }),
                )
                .capture_action(cx.listener(|panel, _: &menu::Cancel, window, cx| {
                    panel.tree_command("escape", None, window, cx)
                }))
                .capture_action(cx.listener(|panel, _: &menu::Confirm, window, cx| {
                    panel.tree_command("enter", None, window, cx)
                }))
                .capture_action(cx.listener(|panel, _: &menu::SelectPrevious, window, cx| {
                    panel.tree_command("up", None, window, cx)
                }))
                .capture_action(cx.listener(|panel, _: &menu::SelectNext, window, cx| {
                    panel.tree_command("down", None, window, cx)
                }))
                .w_full()
                .gap_1()
                .px_1()
                .flex_none()
                .child(connection::input(&quick.input, cx))
                .child(
                    Label::new(format!(
                        "{} · {}/{}",
                        t("Local"),
                        quick.ordinal,
                        quick.count
                    ))
                    .size(LabelSize::XSmall)
                    .color(Color::Muted),
                )
                .child(
                    IconButton::new("close-tree-find", IconName::Close)
                        .aria_label(t("Close"))
                        .tooltip(Tooltip::text(t("Close")))
                        .on_click(
                            cx.listener(|panel, _, window, cx| panel.leave_quick(window, cx)),
                        ),
                ),
        )
    }

    pub(crate) fn reveal_object(
        &mut self,
        source: Source,
        kind: &str,
        parent: Option<String>,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let node = if let Some(parent) = parent {
            Node::new(&source, kind, &parent, Some(name))
        } else {
            Node::new(&source, kind, &name, None)
        };
        self.navigation.quick = None;
        self.navigation.requested_filter = false;
        self.navigation.reveal = Some(node);
        if matches!(source.engine, Engine::Mysql | Engine::Mariadb) {
            self.reveal_database(source, window, cx);
        }
        self.focus.focus(window, cx);
        cx.notify();
    }

    pub(crate) fn finish_reveal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(node) = self.navigation.reveal.take() else {
            return;
        };
        let source = &node.source;
        if self.selected != Some(source.id) {
            return;
        }
        if self.refresh.is_some()
            || self
                .database_branch(source)
                .is_some_and(|branch| branch.loading())
        {
            self.navigation.reveal = Some(node);
            return;
        }
        self.unfold_tables(source);
        let Some(connection) = self.tree_connection(source) else {
            return;
        };
        let key = (source.id, source.database.clone(), node.object.clone());
        if node.kind != "DATABASE"
            && !node.routine()
            && connection.filter != node.object
            && source.engine.is_sql()
            && !connection
                .page
                .rows
                .iter()
                .any(|row| row.first().and_then(Option::as_ref) == Some(&node.object))
        {
            if self.navigation.requested_filter {
                return;
            }
            self.navigation.requested_filter = true;
            if self.database_branch(source).is_some() {
                self.load_database(source, node.object.clone(), 0, window, cx);
            } else {
                self.connect(source.clone(), node.object.clone(), 0, window, cx);
            }
            self.navigation.reveal = Some(node);
            return;
        }
        if node.column.is_some() && !self.expanded.contains_key(&key) {
            self.expand(source, node.object.clone(), window, cx);
        }
        let routines = (source.id, source.database.clone());
        if node.routine() && !self.routines.contains_key(&routines) {
            self.toggle_routines(source, window, cx);
        }
        if matches!(self.expanded.get(&key), Some(Columns::Loading(_)))
            || matches!(self.routines.get(&routines), Some(Routines::Loading(_))) && node.routine()
        {
            self.navigation.reveal = Some(node);
            return;
        }
        if let Some((index, target)) = self.loaded_nodes().into_iter().find(|(_, target)| {
            target.source == node.source
                && target.object == node.object
                && target.column == node.column
                && target.routine() == node.routine()
                && (!node.routine() || node.kind == target.kind)
        }) {
            self.navigation.cursor = Some(target);
            self.tree_scroll()
                .scroll_to_item(index, ScrollStrategy::Center);
        } else {
            self.error(t("Object is outside the loaded tree"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_highlights_use_original_utf8_boundaries() {
        assert_eq!(highlights("ID_中文", "中文"), vec![3, 6]);
        assert_eq!(highlights("İ_中文", "中文"), vec![3, 6]);
        assert_eq!(highlights("orders", "der"), vec![2, 3, 4]);
        assert!(highlights("abc", "xyz").is_empty());
    }
}
