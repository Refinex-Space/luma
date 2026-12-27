use super::*;
use database_core::{SqlObject, SqlOccurrence, SqlProblem, SqlSymbols};
use gpui::WeakEntity;
use language::{Diagnostic, DiagnosticEntry, DiagnosticMessage, DiagnosticSet};

use std::hash::{BuildHasher, RandomState};
use uuid::Uuid;

const REFERENCE_LIMIT: usize = 128;

#[derive(Clone, Copy, PartialEq)]
pub(super) struct Search {
    id: Uuid,
    source: (Uuid, Uuid),
    input_version: usize,
}

pub(super) enum DefinitionAt {
    SharedResult(Uuid),
    DraftName(String),
    RoutineKind(String),
    SearchHit {
        origin: database_core::Session,
        kind: Option<String>,
    },
    Column(String),
    Call {
        origin: WeakEntity<Console>,
        search: Search,
        range: Range<usize>,
    },
}

#[derive(Clone)]
struct RoutineMatch {
    name: String,
    kind: String,
    fingerprint: u64,
    callee: String,
}

enum Destination {
    Open {
        item: WeakEntity<Console>,
        revision: usize,
    },
    Routine(RoutineMatch),
}

pub(super) struct Location {
    destination: Destination,
    range: Range<usize>,
    label: String,
}

#[derive(Default)]
pub(super) struct Navigation {
    pub symbols: SqlSymbols,
    pub(super) issues: Vec<SqlProblem>,
    pub(super) references: Vec<Location>,
    pub(super) show_issues: bool,
    pub(super) fix_input: Option<Arc<FixInput>>,
    search: Option<Search>,
    pub(super) pending: Option<Task<()>>,
    pub(super) partial: bool,
    fingerprint: RandomState,
}

impl Navigation {
    pub(super) fn clear_references(&mut self) {
        self.references.clear();
        self.search = None;
        self.pending = None;
        self.partial = false;
    }
}

pub(super) struct FixInput {
    editor: gpui::EntityId,
    revision: usize,
    source: (uuid::Uuid, uuid::Uuid),
    text: String,
}

fn replacement(engine: Engine, problem: &SqlProblem, text: &str) -> Option<String> {
    let token = text.get(problem.range.clone())?;
    let suggested = problem.suggestion.as_deref()?;
    let delimiter = if matches!(engine, Engine::Mysql | Engine::Mariadb) {
        '`'
    } else {
        '"'
    };
    let raw = token
        .strip_prefix(delimiter)
        .and_then(|body| body.strip_suffix(delimiter))
        .unwrap_or(token);
    if raw.is_empty() || !raw.eq_ignore_ascii_case(&problem.name) {
        return None;
    }
    // Suggestions contain untrusted metadata. Only insert a single identifier, or a
    // qualifier and an identifier for an ambiguous reference.
    let identifier = |name: &str, quoted: bool| {
        if !name
            .chars()
            .next()
            .is_some_and(|ch| ch == '_' || ch.is_alphabetic())
            || !name.chars().all(|ch| ch == '_' || ch.is_alphanumeric())
        {
            return None;
        }
        if quoted
            || engine == Engine::Postgres && name.chars().any(char::is_uppercase)
            || sqlparser::keywords::ALL_KEYWORDS.contains(&name.to_ascii_uppercase().as_str())
        {
            Some(format!("{delimiter}{name}{delimiter}"))
        } else {
            Some(name.to_owned())
        }
    };
    let value = if problem.message == "Ambiguous column" {
        let (alias, column) = suggested.split_once('.')?;
        if column != problem.name {
            return None;
        }
        format!(
            "{}.{}",
            identifier(alias, false)?,
            identifier(column, raw != token)?
        )
    } else {
        identifier(suggested, raw != token)?
    };
    (value != token && text.len() - token.len() + value.len() <= MAX_CELL).then_some(value)
}

fn issue_text(problem: &SqlProblem) -> String {
    let mut message = ui::t(problem.message).to_owned();
    if !problem.name.is_empty() {
        message.push_str(&format!(" · {}", problem.name));
    }
    if let Some(suggestion) = &problem.suggestion {
        message.push_str(&format!(" · {} {suggestion}?", ui::t("Did you mean")));
    }
    message
}

fn position(text: &str, offset: usize) -> String {
    let before = text.get(..offset).unwrap_or_default();
    let line = before.bytes().filter(|byte| *byte == b'\n').count() + 1;
    let column = before
        .rsplit('\n')
        .next()
        .map_or(1, |last| last.chars().count() + 1);
    format!("{line}:{column}")
}

fn object_at(symbols: &SqlSymbols, offset: usize) -> Option<SqlObject> {
    symbols
        .occurrences
        .iter()
        .find(|entry| entry.range.contains(&offset))
        .or_else(|| {
            symbols
                .occurrences
                .iter()
                .find(|entry| entry.range.end == offset)
        })
        .map(|entry| entry.object.clone())
}

impl Console {
    pub(super) fn issues(&mut self, issues: Vec<SqlProblem>, syntax: bool, cx: &mut Context<Self>) {
        if let Some(buffer) = self.editor.read(cx).buffer().read(cx).as_singleton() {
            buffer.update(cx, |buffer, cx| {
                // The console uses a local, projectless buffer. Reserve one producer for its SQL diagnostics.
                let server = lsp::LanguageServerId(0);
                if issues.is_empty() {
                    buffer.clear_local_diagnostics(server, cx);
                    return;
                }
                let snapshot = buffer.snapshot();
                let diagnostics = issues.iter().enumerate().filter_map(|(group_id, issue)| {
                    if issue.range.end > snapshot.len() {
                        return None;
                    }
                    let range = snapshot.anchor_before(issue.range.start)
                        ..snapshot.anchor_after(issue.range.end);
                    Some(DiagnosticEntry::new(
                        range,
                        Diagnostic {
                            source: Some("Luma Database".into()),
                            message: DiagnosticMessage::plain(issue_text(issue)),
                            is_primary: true,
                            group_id,
                            severity: if syntax {
                                lsp::DiagnosticSeverity::ERROR
                            } else {
                                lsp::DiagnosticSeverity::WARNING
                            },
                            underline: true,
                            ..Default::default()
                        },
                    ))
                });
                buffer.update_diagnostics(
                    server,
                    DiagnosticSet::from_sorted_entries(diagnostics, &snapshot),
                    cx,
                );
            });
        }
        self.navigation.fix_input =
            if !syntax && issues.iter().any(|issue| issue.suggestion.is_some()) && self.can_fix(cx)
            {
                let editor = self.editor.read(cx);
                let buffer = editor.buffer().read(cx).read(cx);
                super::completion::SqlProvider::new(self)
                    .revision(cx)
                    .map(|source| {
                        Arc::new(FixInput {
                            editor: self.editor.entity_id(),
                            revision: buffer.edit_count(),
                            source,
                            text: buffer.text(),
                        })
                    })
            } else {
                None
            };
        self.navigation.issues = issues;
        cx.notify();
    }

    pub(super) fn can_fix(&self, cx: &App) -> bool {
        !self.is_definition()
            && !matches!(self.operation, Operation::Describe(_))
            && self.running.is_none()
            && !self.has_drafts()
            && !self.editor.read(cx).read_only(cx)
    }

    fn quick_fix_button(
        &self,
        issue: &SqlProblem,
        index: usize,
        cx: &Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        if !self.can_fix(cx) {
            return None;
        }
        let input = self.navigation.fix_input.as_ref()?.clone();
        let value = replacement(self.source.engine, issue, &input.text)?;
        let label = format!("{}  →  {value}", ui::t("Apply Quick Fix"));
        Some(
            div()
                .debug_selector(|| format!("sql-quick-fix-{index}"))
                .child(
                    Button::new(("apply-sql-fix", index), ui::t("Apply Quick Fix"))
                        .size(ButtonSize::Compact)
                        .label_size(LabelSize::Small)
                        .color(Color::Accent)
                        .aria_label(label.clone())
                        .tooltip(Tooltip::text(label))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.apply_fix(&input, index, window, cx);
                        })),
                ),
        )
    }

    pub(super) fn apply_fix(
        &mut self,
        input: &Arc<FixInput>,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_fix(cx)
            || !self
                .navigation
                .fix_input
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, input))
            || self.editor.entity_id() != input.editor
            || super::completion::SqlProvider::new(self).revision(cx) != Some(input.source)
        {
            return;
        }
        let Some(issue) = self.navigation.issues.get(index) else {
            return;
        };
        let Some(value) = replacement(self.source.engine, issue, &input.text) else {
            return;
        };
        let range = MultiBufferOffset(issue.range.start)..MultiBufferOffset(issue.range.end);
        let end = range.start + value.len();
        self.editor.update(cx, |editor, cx| {
            let current = editor.buffer().read(cx).read(cx);
            if current.edit_count() != input.revision
                || current.len().0 != input.text.len()
                || current.text() != input.text
            {
                return;
            }
            drop(current);
            editor.finalize_last_transaction(cx);
            editor.transact(window, cx, |editor, window, cx| {
                editor.edit([(range, value)], cx);
                editor.change_selections(Default::default(), window, cx, |selections| {
                    selections.select_ranges([end..end])
                });
            });
            editor.finalize_last_transaction(cx);
            editor.focus_handle(cx).focus(window, cx);
        });
    }

    fn cursor_object(&self, cx: &mut Context<Self>) -> Option<SqlObject> {
        let offset = self.editor.update(cx, |editor, cx| {
            editor
                .selections
                .newest::<MultiBufferOffset>(&editor.display_snapshot(cx))
                .head()
                .0
        });
        object_at(&self.navigation.symbols, offset)
    }

    pub(super) fn reveal(&self, range: Range<usize>, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.update(cx, |editor, cx| {
            let length = editor.buffer().read(cx).len(cx);
            if range.end <= length.0
                && length.0 <= MAX_CELL
                && editor.text(cx).get(range.clone()).is_some()
            {
                editor.change_selections(Default::default(), window, cx, |selections| {
                    selections.select_ranges([
                        MultiBufferOffset(range.start)..MultiBufferOffset(range.end)
                    ]);
                });
            }
        });
        self.editor.focus_handle(cx).focus(window, cx);
    }

    pub(super) fn go_to_definition(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.check_target(cx) {
            return;
        }
        let (operation, field) = match self.cursor_object(cx) {
            Some(SqlObject::Table(table)) => (Operation::Describe(table), None),
            Some(SqlObject::Column { table, name }) => {
                (Operation::Describe(table), Some(DefinitionAt::Column(name)))
            }
            Some(SqlObject::Routine(name)) if self.source.engine != Engine::Sqlite => {
                (Operation::Routine(name), None)
            }
            Some(SqlObject::Local { definition, .. }) => {
                self.reveal(definition, window, cx);
                return;
            }
            _ => {
                self.error = Some(ui::t("Definition unavailable").into());
                cx.notify();
                return;
            }
        };
        open_at(
            self.panel.clone(),
            self.source.clone(),
            operation,
            None,
            field,
            window,
            cx,
        );
    }

    pub(super) fn current_search(&self, search: Search, cx: &App) -> bool {
        self.navigation.search == Some(search)
            && super::completion::SqlProvider::new(self).revision(cx) == Some(search.source)
            && self.editor.read(cx).buffer().read(cx).read(cx).edit_count() == search.input_version
    }

    pub(super) fn find_references(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.navigation.clear_references();
        let Some(source) = super::completion::SqlProvider::new(self).revision(cx) else {
            self.error = Some(ui::t("Data source changed or disconnected").into());
            cx.notify();
            return;
        };
        let Some(target) = self.cursor_object(cx).or_else(|| {
            // MySQL supplies the body without the CREATE declaration.
            if let Operation::Routine(name) = &self.operation {
                Some(SqlObject::Routine(name.clone()))
            } else {
                None
            }
        }) else {
            self.error = Some(ui::t("Select a database identifier").into());
            cx.notify();
            return;
        };
        let Some(workspace) = self.panel.read(cx).workspace.upgrade() else {
            return;
        };
        let search = Search {
            id: Uuid::new_v4(),
            source,
            input_version: self.editor.read(cx).buffer().read(cx).read(cx).edit_count(),
        };
        self.navigation.search = Some(search);
        let mut locations = Vec::new();
        let current = cx.entity();
        for item in workspace.read(cx).items_of_type::<Self>(cx) {
            let console = if item == current {
                &*self
            } else if matches!(target, SqlObject::Local { .. }) {
                continue;
            } else {
                item.read(cx)
            };
            if console.source != self.source
                || (console.is_definition() && matches!(target, SqlObject::Routine(_)))
            {
                continue;
            }
            let buffer = console.editor.read(cx).buffer().read(cx).read(cx);
            if buffer.len().0 > MAX_CELL {
                continue;
            }
            let text = buffer.text();
            for SqlOccurrence { object, range } in &console.navigation.symbols.occurrences {
                let matches = match (object, &target) {
                    (SqlObject::Routine(name), SqlObject::Routine(target))
                        if self.source.engine != Engine::Postgres =>
                    {
                        name.eq_ignore_ascii_case(target)
                    }
                    (SqlObject::Table(name), SqlObject::Table(target))
                        if self.source.engine == Engine::Sqlite =>
                    {
                        name.eq_ignore_ascii_case(target)
                    }
                    _ => object == &target,
                };
                if !matches || text.get(range.clone()).is_none() {
                    continue;
                }
                let line = text
                    .get(..range.start)
                    .and_then(|before| before.rfind('\n'))
                    .map_or(0, |offset| offset + 1);
                let excerpt = text
                    .get(line..)
                    .and_then(|rest| rest.lines().next())
                    .unwrap_or_default()
                    .trim()
                    .chars()
                    .take(96)
                    .collect::<String>();
                locations.push(Location {
                    destination: Destination::Open {
                        item: item.downgrade(),
                        revision: buffer.edit_count(),
                    },
                    range: range.clone(),
                    label: format!(
                        "{}  ·  {}   {excerpt}",
                        console.tab_content_text(0, cx),
                        position(&text, range.start)
                    ),
                });
                if locations.len() >= REFERENCE_LIMIT {
                    break;
                }
            }
            if locations.len() >= REFERENCE_LIMIT {
                break;
            }
        }
        self.navigation.show_issues = false;
        self.navigation.partial = locations.len() >= REFERENCE_LIMIT;
        self.navigation.references = locations;
        if let SqlObject::Routine(callee) = target
            && matches!(
                self.source.engine,
                Engine::Mysql | Engine::Mariadb | Engine::Postgres
            )
            && !self.navigation.partial
        {
            let engine = self.source.engine;
            let fingerprint = self.navigation.fingerprint.clone();
            let capacity = REFERENCE_LIMIT - self.navigation.references.len();
            let request = DatabasePanel::run(
                self.panel.clone(),
                self.source.clone(),
                Operation::RoutineUses(callee.clone()),
                window,
                cx,
            );
            self.navigation.pending = Some(cx.spawn(async move |this, cx| {
                let (matches, partial) = match request.await {
                    Ok(page) => {
                        cx.background_spawn(async move {
                            search_routines(engine, page, &callee, &fingerprint, capacity)
                        })
                        .await
                    }
                    Err(_) => (Vec::new(), true),
                };
                this.update(cx, |this, cx| {
                    if this.current_search(search, cx) {
                        this.navigation.pending = None;
                        this.navigation.partial = partial;
                        this.navigation.references.extend(matches);
                        cx.notify();
                    }
                })
                .log_err();
            }));
        }
        cx.notify();
    }

    fn activate_reference(
        &mut self,
        search: Search,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.current_search(search, cx) {
            return;
        }
        let Some(location) = self.navigation.references.get(index) else {
            return;
        };
        let workspace = self.panel.read(cx).workspace.clone();
        let range = location.range.clone();
        let origin = cx.weak_entity();
        match &location.destination {
            Destination::Open { item, revision } => {
                let Some(item) = item.upgrade() else {
                    return;
                };
                let revision = *revision;
                window.defer(cx, move |window, cx| {
                    let (Some(workspace), Some(origin)) = (workspace.upgrade(), origin.upgrade())
                    else {
                        return;
                    };
                    if !origin.read(cx).current_search(search, cx)
                        || item.read(cx).source != origin.read(cx).source
                        || item
                            .read(cx)
                            .editor
                            .read(cx)
                            .buffer()
                            .read(cx)
                            .read(cx)
                            .edit_count()
                            != revision
                    {
                        return;
                    }
                    if workspace.update(cx, |workspace, cx| {
                        workspace.activate_item(&item, true, true, window, cx)
                    }) {
                        item.update(cx, |console, cx| console.reveal(range, window, cx));
                    }
                });
            }
            Destination::Routine(hit) => {
                if self.navigation.pending.is_some() {
                    return;
                }
                let hit = hit.clone();
                let engine = self.source.engine;
                let fingerprint = self.navigation.fingerprint.clone();
                let operation = Operation::Routine(hit.name.clone());
                let request = DatabasePanel::run(
                    self.panel.clone(),
                    self.source.clone(),
                    operation.clone(),
                    window,
                    cx,
                );
                self.navigation.pending = Some(cx.spawn_in(window, async move |this, cx| {
                    let result = match request.await {
                        Ok(page) => {
                            cx.background_spawn(async move {
                                let page =
                                    resolve_routine(engine, page, &hit, &range, &fingerprint)?;
                                Some((page, range))
                            })
                            .await
                        }
                        Err(_) => None,
                    };
                    this.update_in(cx, |this, window, cx| {
                        if !this.current_search(search, cx) {
                            return;
                        }
                        this.navigation.pending = None;
                        if let Some((page, range)) = result {
                            open_at(
                                this.panel.clone(),
                                this.source.clone(),
                                operation,
                                Some(page),
                                Some(DefinitionAt::Call {
                                    origin,
                                    search,
                                    range,
                                }),
                                window,
                                cx,
                            );
                        } else {
                            this.navigation.partial = true;
                            this.error =
                                Some(ui::t("Definition changed. Find references again.").into());
                        }
                        cx.notify();
                    })
                    .log_err();
                }));
                cx.notify();
            }
        }
    }

    pub(super) fn navigation_tools(&self, cx: &Context<Self>) -> impl IntoElement {
        h_flex()
            .gap_0p5()
            .child(
                tool(
                    "sql-definition",
                    IconName::LocationEdit,
                    ui::t("Go to Definition"),
                )
                .tooltip(Tooltip::for_action_title(
                    ui::t("Go to Definition"),
                    &GoToDefinition,
                ))
                .on_click(cx.listener(|this, _, window, cx| this.go_to_definition(window, cx))),
            )
            .child(
                tool(
                    "sql-references",
                    IconName::MagnifyingGlass,
                    ui::t("Find references"),
                )
                .tooltip(Tooltip::for_action_title(
                    ui::t("Find references"),
                    &FindReferences,
                ))
                .on_click(cx.listener(|this, _, window, cx| this.find_references(window, cx))),
            )
            .when_some(self.navigation.issues.first(), |bar, issue| {
                bar.child(
                    Button::new("sql-problems", self.navigation.issues.len().to_string())
                        .start_icon(
                            Icon::new(IconName::CircleHelp)
                                .color(Color::Warning)
                                .size(IconSize::Small),
                        )
                        .color(Color::Warning)
                        .aria_label(ui::t("Problems"))
                        .tooltip(Tooltip::text(issue_text(issue)))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.navigation.clear_references();
                            this.navigation.show_issues = !this.navigation.show_issues;
                            if this.navigation.show_issues
                                && let Some(problem) = this.navigation.issues.first()
                            {
                                this.reveal(problem.range.clone(), window, cx);
                            }
                            cx.notify();
                        })),
                )
            })
    }

    pub(super) fn navigation_panel(&self, cx: &Context<Self>) -> impl IntoElement {
        let issues = self.navigation.show_issues && !self.navigation.issues.is_empty();
        let references = &self.navigation.references;
        let search = self.navigation.search;
        let pending = self.navigation.pending.is_some();
        v_flex()
            .w_full()
            .flex_none()
            .when(issues || search.is_some(), |panel| {
                let mut list = v_flex()
                    .id("sql-locations")
                    .overflow_y_scroll()
                    .max_h(rems(7.))
                    .min_h_0()
                    .w_full();
                if issues {
                    let editor = self.editor.read(cx);
                    let text = if editor.buffer().read(cx).len(cx).0 <= MAX_CELL {
                        editor.text(cx)
                    } else {
                        String::new()
                    };
                    for (index, problem) in self.navigation.issues.iter().enumerate() {
                        let range = problem.range.clone();
                        let label = format!(
                            "{}  ·  {}",
                            position(&text, range.start),
                            issue_text(problem)
                        );
                        list = list.child(
                            ui::ListItem::new(("problem", index))
                                .child(Label::new(label.clone()).size(LabelSize::Small).truncate())
                                .tooltip(Tooltip::text(label))
                                .when_some(
                                    self.quick_fix_button(problem, index, cx),
                                    |row, button| row.end_slot(button),
                                )
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.reveal(range.clone(), window, cx)
                                })),
                        );
                    }
                } else if let Some(search) = search {
                    if !pending && references.is_empty() && !self.navigation.partial {
                        list = list.child(
                            div().px_2().child(
                                Label::new(ui::t("No matching references"))
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            ),
                        );
                    }
                    for (index, reference) in references.iter().enumerate() {
                        list = list.child(
                            ui::ListItem::new(("reference", index))
                                .when(
                                    matches!(reference.destination, Destination::Routine(_)),
                                    |row| {
                                        row.start_slot(
                                            Icon::new(IconName::Code)
                                                .size(IconSize::Small)
                                                .color(Color::Accent),
                                        )
                                    },
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .overflow_hidden()
                                        .when(
                                            matches!(
                                                reference.destination,
                                                Destination::Routine(_)
                                            ),
                                            |row| {
                                                row.debug_selector(|| {
                                                    "routine-reference".to_owned()
                                                })
                                            },
                                        )
                                        .child(
                                            Label::new(reference.label.clone())
                                                .size(LabelSize::Small)
                                                .truncate(),
                                        ),
                                )
                                .tooltip(Tooltip::text(reference.label.clone()))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.activate_reference(search, index, window, cx)
                                })),
                        );
                    }
                }
                panel
                    .border_t_1()
                    .border_color(cx.theme().colors().border)
                    .child(
                        h_flex()
                            .px_2()
                            .justify_between()
                            .bg(cx.theme().colors().panel_background)
                            .child(
                                Label::new(if issues {
                                    ui::t("Problems")
                                } else {
                                    ui::t("References")
                                })
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                            )
                            .when(pending, |row| {
                                row.child(
                                    h_flex().gap_1().child(SpinnerLabel::new()).child(
                                        Label::new(ui::t("Searching routines…"))
                                            .color(Color::Muted)
                                            .size(LabelSize::Small),
                                    ),
                                )
                            })
                            .when(self.navigation.partial, |row| {
                                row.child(
                                    Label::new(ui::t("Partial results"))
                                        .color(Color::Warning)
                                        .size(LabelSize::Small),
                                )
                            })
                            .child(
                                tool("hide-locations", IconName::Close, ui::t("Close")).on_click(
                                    cx.listener(|this, _, _, cx| {
                                        this.navigation.show_issues = false;
                                        this.navigation.clear_references();
                                        cx.notify();
                                    }),
                                ),
                            ),
                    )
                    .child(list)
            })
    }
}

fn call_ranges(engine: Engine, text: &str, callee: &str) -> Option<Vec<Range<usize>>> {
    use sqlparser::{
        dialect::{Dialect, MySqlDialect, PostgreSqlDialect},
        keywords::Keyword,
        tokenizer::{Token, Tokenizer},
    };
    let dialect: &dyn Dialect = match engine {
        Engine::Postgres => &PostgreSqlDialect {},
        Engine::Mysql | Engine::Mariadb => &MySqlDialect {},
        _ => return None,
    };
    if text.len() > MAX_CELL {
        return None;
    }
    let tokenize = |input: &str| -> Option<Vec<_>> {
        let tokens = Tokenizer::new(dialect, input)
            .tokenize_with_location()
            .ok()?;
        if tokens.len() > 1024 {
            return None;
        }
        Some(
            tokens
                .into_iter()
                .filter(|item| !matches!(item.token, Token::Whitespace(_)))
                .collect(),
        )
    };
    let tokens = tokenize(text)?;
    // pg_get_functiondef includes the declaration. Only descend into the AS body,
    // never a dollar-quoted value passed to EXECUTE or used in another expression.
    let (body, base) = if engine == Engine::Postgres
        && tokens.first().is_some_and(
            |first| matches!(&first.token,Token::Word(word) if word.keyword==Keyword::CREATE),
        ) {
        let literal = tokens.windows(2).find_map(|pair| {
            let [first, second] = pair else {
                return None;
            };
            if matches!(&first.token,Token::Word(word) if word.keyword==Keyword::AS)
                && let Token::DollarQuotedString(body) = &second.token
            {
                Some((body.value.as_str(), second.span.start))
            } else {
                None
            }
        });
        if let Some((value,start))=literal{
            let offset=byte_at(text,start)?;
            let relative=text.get(offset..)?.find(value)?;
            (value,offset+relative)
        }else if let Some(start)=tokens.iter().find(|entry|matches!(&entry.token,Token::Word(word) if matches!(word.keyword,Keyword::BEGIN|Keyword::RETURN))) {
            let offset=byte_at(text,start.span.start)?;
            (text.get(offset..)?,offset)
        }else{
            return None;
        }
    } else {
        (text, 0)
    };
    let symbols = database_core::sql_symbols(engine, body);
    let code = tokenize(body)?;
    let mut ranges = Vec::new();
    for (index, entry) in code.iter().enumerate() {
        let Token::Word(word) = &entry.token else {
            continue;
        };
        let name_matches = if engine == Engine::Postgres {
            if word.quote_style.is_some() {
                word.value == callee
            } else {
                word.value.to_ascii_lowercase() == callee
            }
        } else {
            word.value.eq_ignore_ascii_case(callee)
        };
        if !name_matches {
            continue;
        }
        let previous = index.checked_sub(1).and_then(|index| code.get(index));
        let call = previous.is_some_and(
            |previous| matches!(&previous.token,Token::Word(word) if word.keyword==Keyword::CALL),
        );
        if !call
            && !code
                .get(index + 1)
                .is_some_and(|entry| entry.token == Token::LParen)
        {
            continue;
        }
        let range = byte_at(body, entry.span.start)?..byte_at(body, entry.span.end)?;
        if symbols.occurrences.iter().any(|entry|entry.range==range && matches!(&entry.object,SqlObject::Routine(name) if name.eq_ignore_ascii_case(callee))){
            ranges.push(base+range.start..base+range.end);
        }
    }
    Some(ranges)
}

pub(super) fn byte_at(text: &str, location: sqlparser::tokenizer::Location) -> Option<usize> {
    let mut line = 1;
    let mut column = 1;
    for (offset, ch) in text
        .char_indices()
        .chain(std::iter::once((text.len(), '\0')))
    {
        if line == location.line && column == location.column {
            return Some(offset);
        }
        if ch == '\n' {
            line += 1;
            column = 1;
        } else {
            column += 1;
        }
    }
    None
}

fn search_routines(
    engine: Engine,
    page: Page,
    callee: &str,
    fingerprint: &RandomState,
    capacity: usize,
) -> (Vec<Location>, bool) {
    let mut partial = page.truncated || page.next.is_some();
    let mut matches = Vec::new();
    for row in page.rows {
        let [Some(name), Some(kind), Some(definition)] = row.as_slice() else {
            partial = true;
            continue;
        };
        if definition.is_empty()
            || name.is_empty()
            || name.len() > 512
            || name.chars().any(char::is_control)
            || !matches!(kind.as_str(), "PROCEDURE" | "FUNCTION")
            || (page.truncated && definition.ends_with('…'))
        {
            partial = true;
            continue;
        }
        let text = definition.replace("\r\n", "\n").replace('\r', "\n");
        let Some(ranges) = call_ranges(engine, &text, callee) else {
            partial = true;
            continue;
        };
        let signature = fingerprint.hash_one(definition);
        for range in ranges {
            if matches.len() >= capacity {
                return (matches, true);
            }
            let label = format!("{name}  ·  {kind}  ·  {}", position(&text, range.start));
            matches.push(Location {
                label,
                range,
                destination: Destination::Routine(RoutineMatch {
                    name: name.clone(),
                    kind: kind.clone(),
                    fingerprint: signature,
                    callee: callee.to_owned(),
                }),
            });
        }
    }
    (matches, partial)
}

fn resolve_routine(
    engine: Engine,
    page: Page,
    hit: &RoutineMatch,
    range: &Range<usize>,
    fingerprint: &RandomState,
) -> Option<Page> {
    if page.truncated || page.next.is_some() {
        return None;
    }
    let row=page.rows.into_iter().find(|row|{
        matches!(row.as_slice(),[Some(name),Some(kind),Some(body)] if name==&hit.name && kind==&hit.kind && fingerprint.hash_one(body)==hit.fingerprint)
    })?;
    let text = row
        .get(2)?
        .as_ref()?
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    if !call_ranges(engine, &text, &hit.callee)?.contains(range) {
        return None;
    }
    let mut result = Page::new(&["name", "kind", "definition"]);
    result.push(vec![
        Some(hit.name.clone()),
        Some(hit.kind.clone()),
        Some(text),
    ]);
    Some(result)
}

#[cfg(test)]
mod routine_search_tests {
    use super::*;
    fn page(body: &str) -> Page {
        let mut page = Page::new(&["name", "kind", "definition"]);
        page.push(vec![
            Some("refresh_daily".into()),
            Some("PROCEDURE".into()),
            Some(body.into()),
        ]);
        page
    }

    #[test]
    fn verifies_calls_and_does_not_keep_the_body_in_labels() {
        let hash = RandomState::new();
        let source = "BEGIN\r\n  SELECT 'private CALL rebuild();'; /* CALL rebuild(); */\r\n  CALL rebuild(1);\r\nEND";
        let (hits, partial) = search_routines(Engine::Mysql, page(source), "rebuild", &hash, 128);
        assert!(!partial);
        assert_eq!(hits.len(), 1);
        let hit = hits.first().expect("verified call");
        assert!(hit.label.contains("3:8") && !hit.label.contains("private"));
        let Destination::Routine(details) = &hit.destination else {
            panic!("not a routine reference");
        };
        let fresh = resolve_routine(Engine::Mysql, page(source), details, &hit.range, &hash)
            .expect("stable target");
        let definition = fresh
            .rows
            .first()
            .and_then(|row| row.get(2))
            .and_then(Option::as_deref)
            .expect("definition");
        assert_eq!(definition.get(hit.range.clone()), Some("rebuild"));
        assert!(
            resolve_routine(
                Engine::Mysql,
                page(&source.replace("rebuild(1)", "rebuild(2)")),
                details,
                &hit.range,
                &hash
            )
            .is_none()
        );
    }

    #[test]
    fn skips_declarations_comments_quotes_dynamic_sql_and_partial_rows() {
        let source = "CREATE OR REPLACE PROCEDURE public.rebuild() LANGUAGE plpgsql AS $p$ BEGIN EXECUTE $$CALL rebuild()$$; -- CALL rebuild()\nRAISE NOTICE 'rebuild()'; CALL rebuild(1); END $p$;";
        let hits = call_ranges(Engine::Postgres, source, "rebuild").expect("dollar quoted body");
        assert_eq!(hits.len(), 1);
        assert_eq!(
            hits.first().map(|range| range.start),
            source.rfind("rebuild")
        );
        let hash = RandomState::new();
        let mut page = page("BEGIN CALL rebuild(1); CALL rebuild(2); END");
        page.push(vec![
            Some("restricted".into()),
            Some("PROCEDURE".into()),
            None,
        ]);
        let (hits, partial) = search_routines(Engine::Mariadb, page, "rebuild", &hash, 1);
        assert!(partial);
        assert_eq!(hits.len(), 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn applies_only_the_matching_identifier_and_never_inserts_raw_metadata() {
        let mut issue = SqlProblem {
            range: 7..12,
            name: "titel".to_string(),
            message: "Unknown column",
            suggestion: Some("title".to_string()),
        };
        assert_eq!(
            replacement(Engine::Sqlite, &issue, "SELECT titel").as_deref(),
            Some("title")
        );
        assert_eq!(replacement(Engine::Sqlite, &issue, "SELECT tille"), None);
        issue.suggestion = Some("title; DROP TABLE secrets".into());
        assert_eq!(replacement(Engine::Sqlite, &issue, "SELECT titel"), None);
        issue.suggestion = Some("title".into());
        issue.range = 7..14;
        assert_eq!(
            replacement(Engine::Mysql, &issue, "SELECT `titel`").as_deref(),
            Some("`title`")
        );
        issue.message = "Ambiguous column";
        issue.suggestion = Some("b.titel".into());
        assert_eq!(
            replacement(Engine::Mysql, &issue, "SELECT `titel`").as_deref(),
            Some("b.`titel`")
        );
    }
}
