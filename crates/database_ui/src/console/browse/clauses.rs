use super::*;
use sqlparser::{
    dialect::{Dialect, MySqlDialect, PostgreSqlDialect, SQLiteDialect},
    tokenizer::{Token, Tokenizer, Whitespace},
};
use std::collections::VecDeque;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conditions_are_bound_values_and_never_a_sql_suffix() {
        let names = vec!["a.b".into(), "状态".into(), "total".into()];
        let view = parse(
            Engine::Sqlite,
            &names,
            r#""a.b" = 'O''Brien; --' AND total BETWEEN -11 AND 30 AND 状态 IS NOT NULL"#,
            "状态 DESC, total",
            25,
        )
        .expect("conditions");
        assert_eq!(view.filters[0].value, "O'Brien; --");
        assert_eq!(view.filters[1].value, "-11");
        assert_eq!(view.filters.len(), 4);
        assert_eq!(view.sort.len(), 2);
        for engine in [
            Engine::Sqlite,
            Engine::Postgres,
            Engine::Mysql,
            Engine::Mariadb,
        ] {
            let (filter, sort) = describe(engine, &view);
            assert_eq!(
                parse(engine, &names, &filter, &sort, 25),
                Some(view.clone())
            );
        }
        for invalid in [
            "total = 9; DELETE FROM orders",
            "total>1 OR 1=1",
            "unknown = 1",
            "total=1 --",
            "total = NULL",
            "total = sleep(1)",
            "total=1 AND",
        ] {
            assert!(
                parse(Engine::Sqlite, &names, invalid, "", 25).is_none(),
                "{invalid}"
            );
        }
        assert!(parse(Engine::Sqlite, &names, "", "total, total", 25).is_none());
    }
}

fn quote(engine: Engine, column: &str) -> String {
    let mark = if matches!(engine, Engine::Mysql | Engine::Mariadb) {
        '`'
    } else {
        '"'
    };
    format!(
        "{mark}{}{mark}",
        column.replace(mark, &format!("{mark}{mark}"))
    )
}

fn describe(engine: Engine, options: &TableView) -> (String, String) {
    let filters = options
        .filters
        .iter()
        .map(|filter| {
            let column = quote(engine, &filter.column);
            let operator = match filter.operator {
                FilterOperator::NotEqual => "<>",
                FilterOperator::LessEqual => "<=",
                FilterOperator::GreaterEqual => ">=",
                FilterOperator::Contains => "CONTAINS",
                FilterOperator::StartsWith => "STARTS WITH",
                op => label(op),
            };
            if takes_value(filter.operator) {
                let mut value = filter.value.replace('\'', "''");
                if matches!(engine, Engine::Mysql | Engine::Mariadb) {
                    value = value.replace('\\', "\\\\");
                }
                format!("{column} {operator} '{value}'")
            } else {
                format!("{column} {operator}")
            }
        })
        .collect::<Vec<_>>()
        .join(" AND ");
    let sort = options
        .sort
        .iter()
        .map(|sort| {
            format!(
                "{} {}",
                quote(engine, &sort.column),
                if sort.descending { "DESC" } else { "ASC" }
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    (filters, sort)
}

// The expression bar accepts only operations the typed table view can bind.
// Never forward a parsed fragment, even a syntactically valid one, to the driver.
struct Tokens(VecDeque<Token>);

impl Tokens {
    fn new(engine: Engine, input: &str) -> Option<Self> {
        if input.len() > MAX_CELL * 4 + 4096 {
            return None;
        }
        let dialect: &dyn Dialect = match engine {
            Engine::Sqlite => &SQLiteDialect {},
            Engine::Postgres => &PostgreSqlDialect {},
            Engine::Mysql | Engine::Mariadb => &MySqlDialect {},
            _ => return None,
        };
        let tokens = Tokenizer::new(dialect, input).tokenize().ok()?;
        Some(Self(
            tokens
                .into_iter()
                .filter(|token| {
                    !matches!(
                        token,
                        Token::Whitespace(
                            Whitespace::Space | Whitespace::Tab | Whitespace::Newline
                        )
                    )
                })
                .collect(),
        ))
    }

    fn word(&mut self, name: &str) -> bool {
        if matches!(self.0.front(),Some(Token::Word(word)) if word.quote_style.is_none() && word.value.eq_ignore_ascii_case(name))
        {
            self.0.pop_front();
            true
        } else {
            false
        }
    }

    fn column(&mut self, columns: &[String]) -> Option<String> {
        let Token::Word(word) = self.0.pop_front()? else {
            return None;
        };
        if columns.contains(&word.value) {
            return Some(word.value);
        }
        if word.quote_style.is_some() {
            return None;
        }
        let mut candidates = columns
            .iter()
            .filter(|column| column.eq_ignore_ascii_case(&word.value));
        let column = candidates.next()?;
        candidates.next().is_none().then(|| column.clone())
    }

    fn value(&mut self) -> Option<String> {
        match self.0.pop_front()? {
            Token::SingleQuotedString(text) | Token::Number(text, false) => Some(text),
            Token::Minus => match self.0.pop_front()? {
                Token::Number(number, false) => Some(format!("-{number}")),
                _ => None,
            },
            Token::Word(word)
                if word.quote_style.is_none()
                    && matches!(word.value.to_ascii_lowercase().as_str(), "true" | "false") =>
            {
                Some(word.value)
            }
            _ => None,
        }
    }
}

fn parse(
    engine: Engine,
    columns: &[String],
    filters: &str,
    order: &str,
    page_size: usize,
) -> Option<TableView> {
    use FilterOperator::*;
    let mut view = TableView {
        page_size,
        ..Default::default()
    };
    let mut tokens = Tokens::new(engine, filters)?;
    if !tokens.0.is_empty() {
        loop {
            let column = tokens.column(columns)?;
            let operator = if tokens.word("IS") {
                let negative = tokens.word("NOT");
                if !tokens.word("NULL") {
                    return None;
                }
                if negative { IsNotNull } else { IsNull }
            } else if tokens.word("BETWEEN") {
                view.filters.push(TableFilter {
                    column: column.clone(),
                    operator: GreaterEqual,
                    value: tokens.value()?,
                });
                if !tokens.word("AND") {
                    return None;
                }
                LessEqual
            } else if tokens.word("CONTAINS") {
                Contains
            } else if tokens.word("STARTS") && tokens.word("WITH") {
                StartsWith
            } else {
                match tokens.0.pop_front()? {
                    Token::Eq => Equal,
                    Token::Neq => NotEqual,
                    Token::Lt => Less,
                    Token::Gt => Greater,
                    Token::LtEq => LessEqual,
                    Token::GtEq => GreaterEqual,
                    _ => return None,
                }
            };
            let value = if takes_value(operator) {
                tokens.value()?
            } else {
                String::new()
            };
            if value.len() > MAX_CELL || view.filters.len() >= 4 {
                return None;
            }
            view.filters.push(TableFilter {
                column,
                operator,
                value,
            });
            if tokens.0.is_empty() {
                break;
            }
            if !tokens.word("AND") {
                return None;
            }
        }
    }
    let mut tokens = Tokens::new(engine, order)?;
    if !tokens.0.is_empty() {
        loop {
            let column = tokens.column(columns)?;
            if view.sort.len() >= 3 || view.sort.iter().any(|existing| existing.column == column) {
                return None;
            }
            let descending = if tokens.word("ASC") {
                false
            } else {
                tokens.word("DESC")
            };
            view.sort.push(TableSort { column, descending });
            if tokens.0.is_empty() {
                break;
            }
            if tokens.0.pop_front() != Some(Token::Comma) {
                return None;
            }
        }
    }
    Some(view)
}

pub(super) struct Clauses {
    filter: Entity<Editor>,
    order: Entity<Editor>,
    parsing: Option<Task<()>>,
}

impl Console {
    #[cfg(all(test, target_os = "macos"))]
    pub(in crate::console) fn visual_filter(&self) -> Option<Entity<Editor>> {
        Some(self.browse_state.clauses.as_ref()?.filter.clone())
    }

    pub(in crate::console) fn sync_clauses(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(options) = self.page.as_ref().and_then(|page| page.table_view.as_ref()) else {
            return;
        };
        if self.snapshot || !matches!(self.operation, Operation::Browse { .. }) {
            return;
        }
        let (filter, order) = describe(self.source.engine, options);
        let mut input = |text: String, hint: &'static str| {
            cx.new(|cx| {
                let mut editor = Editor::single_line(window, cx);
                editor.set_placeholder_text(hint, window, cx);
                editor.set_show_edit_predictions(Some(false), window, cx);
                editor.set_text(text, window, cx);
                editor
            })
        };
        self.browse_state.clauses = Some(Clauses {
            filter: input(filter, "WHERE"),
            order: input(order, "ORDER BY"),
            parsing: None,
        });
    }

    pub(in crate::console) fn focus_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.has_drafts() || self.running.is_some() {
            return;
        }
        if let Some(fields) = &self.browse_state.clauses
            && self.location().is_some()
        {
            fields.filter.focus_handle(cx).focus(window, cx);
        }
    }

    fn apply_clauses(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(page) = self.page.clone().filter(|page| self.current_page(page, cx)) else {
            return;
        };
        let Some(fields) = self.browse_state.clauses.as_mut() else {
            return;
        };
        let filter = fields.filter.read(cx).text(cx);
        let order = fields.order.read(cx).text(cx);
        let engine = self.source.engine;
        let columns = page.columns.clone();
        let page_size = page
            .table_view
            .as_ref()
            .map_or(MAX_ROWS, |options| options.page_size);
        fields.parsing=Some(cx.spawn_in(window,async move |this,cx|{
            let parsed=cx.background_spawn(async move{
                let result=parse(engine,&columns,&filter,&order,page_size);
                (result,filter,order)
            }).await;
            this.update_in(cx,|view,window,cx|{
                if !view.current_page(&page,cx){return;}
                let Some(fields)=view.browse_state.clauses.as_mut() else{return;};
                fields.parsing=None;
                if parsed.1!=fields.filter.read(cx).text(cx) || parsed.2!=fields.order.read(cx).text(cx){return;}
                if let Some(options)=parsed.0{
                    view.interaction.read(cx).focus_handle.clone().focus(window,cx);
                    view.apply_options(options,window,cx);
                }else{
                    view.error=Some(t("Check column names and values. Use AND for up to four conditions and up to three sort columns.").into());
                }
                cx.notify();
            }).log_err();
        }));
    }

    fn clause_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let shift = event.keystroke.modifiers.shift;
        if event.keystroke.modifiers.number_of_modifiers() != u8::from(shift) {
            return;
        }
        self.handle_clause_key(event.keystroke.key.as_str(), shift, window, cx);
    }

    fn handle_clause_key(
        &mut self,
        key: &str,
        shift: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(fields) = &self.browse_state.clauses else {
            return;
        };
        if sql::composing(&fields.filter, window, cx) || sql::composing(&fields.order, window, cx) {
            return;
        }
        match key {
            "enter" => self.apply_clauses(window, cx),
            "escape" => {
                self.sync_clauses(window, cx);
                self.browse_state.failed = None;
                self.error = None;
                self.interaction
                    .read(cx)
                    .focus_handle
                    .clone()
                    .focus(window, cx);
            }
            "tab" => {
                let (current, other) = if fields.filter.focus_handle(cx).is_focused(window) {
                    (&fields.filter, &fields.order)
                } else {
                    (&fields.order, &fields.filter)
                };
                let text = current.read(cx).text(cx);
                let prefix = text
                    .rsplit(|ch: char| !ch.is_alphanumeric() && ch != '_')
                    .next()
                    .unwrap_or_default();
                let mut candidates = self
                    .page
                    .iter()
                    .flat_map(|page| page.columns.iter())
                    .filter(|name| name.to_lowercase().starts_with(&prefix.to_lowercase()));
                if !shift
                    && !prefix.is_empty()
                    && let Some(name) = candidates.next()
                    && candidates.next().is_none()
                {
                    let completed = format!(
                        "{}{} ",
                        text.strip_suffix(prefix).unwrap_or_default(),
                        quote(self.source.engine, name)
                    );
                    current.update(cx, |input, cx| input.set_text(completed, window, cx));
                } else {
                    other.focus_handle(cx).focus(window, cx);
                }
            }
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    pub(super) fn clauses(&self, busy: bool, cx: &Context<Self>) -> Option<AnyElement> {
        let fields = self.browse_state.clauses.as_ref()?;
        let colors = cx.theme().colors();
        let input = |id: &'static str, editor: &Entity<Editor>, help: &'static str| {
            div()
                .id(id)
                .flex_1()
                .min_w_0()
                .px_1()
                .py_0p5()
                .border_b_1()
                .border_color(colors.border_variant)
                .in_focus(|style| style.border_color(colors.text_accent))
                .child(editor.clone())
                .tooltip(Tooltip::text(help))
        };
        Some(
            h_flex()
                .min_w(rems(15.))
                .flex_1()
                .gap_1()
                .key_context("DatabaseClauses")
                .on_action(cx.listener(|this, _: &menu::Cancel, window, cx| {
                    this.handle_clause_key("escape", false, window, cx)
                }))
                .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| {
                    this.handle_clause_key("enter", false, window, cx)
                }))
                .on_action(cx.listener(|this, _: &menu::SelectNext, window, cx| {
                    this.handle_clause_key("tab", false, window, cx)
                }))
                .on_action(cx.listener(|this, _: &menu::SelectPrevious, window, cx| {
                    this.handle_clause_key("tab", true, window, cx)
                }))
                .capture_key_down(cx.listener(Self::clause_key))
                .child(input(
                    "where-clause",
                    &fields.filter,
                    t("Server filter · Enter to apply, Tab to complete a column, Esc to reset"),
                ))
                .child(ui::Divider::vertical())
                .child(input(
                    "order-clause",
                    &fields.order,
                    t("Server sort · column ASC, column DESC"),
                ))
                .child(
                    tool(
                        "apply-clauses",
                        IconName::PlayFilled,
                        t("Apply filter and sort"),
                    )
                    .disabled(busy)
                    .on_click(cx.listener(|this, _, window, cx| this.apply_clauses(window, cx))),
                )
                .into_any_element(),
        )
    }
}
