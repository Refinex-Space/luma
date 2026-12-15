use super::{ConstraintKind, Rejected, TableChange, definition::entries};
use crate::{Engine, Page, Session};
use anyhow::{Context, Result, bail, ensure};
use sqlparser::{
    ast::{
        ColumnOption, ColumnOptionDef, CreateTable, Ident, ObjectName, SqliteTableOption,
        Statement, TableConstraint,
    },
    dialect::SQLiteDialect,
    parser::Parser,
    tokenizer::{Token, Tokenizer, Whitespace},
};
use sqlx::{SqliteConnection, error::ErrorKind};

const UNSAFE: &str = "SQLite cannot safely rebuild this table";
const LOSS: &str = "SQLite would change existing values, storage types or row IDs";
const FOREIGN_KEYS: &str = "SQLite foreign key validation failed";
const CONSTRAINT: &str = "Existing rows violate the new SQLite constraints";
const STAGING: &str = "__luma_rebuild";

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Rebuild(Vec<Step>);

#[derive(Clone, Debug, PartialEq)]
enum Step {
    Apply(String),
    RequireEmpty(String, &'static str),
}

fn parser(sql: &str) -> Result<Parser<'static>> {
    Parser::new(&SQLiteDialect {})
        .with_recursion_limit(32)
        .try_with_sql(sql)
        .context(UNSAFE)
}

fn statement(sql: &str) -> Result<Statement> {
    let mut statements = parser(sql)?.parse_statements().context(UNSAFE)?;
    ensure!(statements.len() == 1, UNSAFE);
    statements.pop().context(UNSAFE)
}

fn identifier(name: &ObjectName) -> Result<&str> {
    let [part] = name.0.as_slice() else {
        bail!(UNSAFE)
    };
    Ok(&part.as_ident().context(UNSAFE)?.value)
}

fn tokens(sql: &str) -> Result<Vec<Token>> {
    let mut tokens = Tokenizer::new(&SQLiteDialect {}, sql)
        .tokenize()
        .context(UNSAFE)?;
    tokens.retain_mut(|token| {
        match token {
            Token::Whitespace(Whitespace::Space | Whitespace::Tab | Whitespace::Newline) => {
                return false;
            }
            Token::Word(word) if word.quote_style.is_none() => word.value.make_ascii_uppercase(),
            _ => {}
        }
        true
    });
    Ok(tokens)
}

fn definition(page: &Page) -> Result<CreateTable> {
    let (name, sql) = entries(page, "table").next().context(UNSAFE)?;
    let Statement::CreateTable(table) = statement(sql)? else {
        bail!(UNSAFE)
    };
    // The parser can normalize or omit dialect-specific clauses when rendering.
    // Only edit definitions whose tokens survive a round trip, including literals.
    ensure!(
        identifier(&table.name)? == name
            && page.describes_base_table(Engine::Sqlite, name)
            && !table
                .sqlite_table_options
                .options
                .contains(&SqliteTableOption::WithoutRowid)
            && tokens(sql)? == tokens(&table.to_string())?,
        UNSAFE
    );
    Ok(table)
}

fn column_constraint(column: &Ident, option: &ColumnOptionDef) -> Option<(ConstraintKind, String)> {
    let kind = match option.option {
        ColumnOption::PrimaryKey(_) => ConstraintKind::Primary,
        ColumnOption::Unique(_) => ConstraintKind::Unique,
        ColumnOption::Check(_) => ConstraintKind::Check,
        ColumnOption::ForeignKey(_) => ConstraintKind::Foreign,
        _ => return None,
    };
    Some((
        kind,
        option
            .name
            .as_ref()
            .map(|name| name.value.clone())
            .unwrap_or_else(|| format!("{column} {option}")),
    ))
}

fn table_constraint(constraint: &TableConstraint) -> Option<(ConstraintKind, String)> {
    let (kind, name) = match constraint {
        TableConstraint::PrimaryKey(key) => (ConstraintKind::Primary, &key.name),
        TableConstraint::Unique(key) => (ConstraintKind::Unique, &key.name),
        TableConstraint::Check(check) => (ConstraintKind::Check, &check.name),
        TableConstraint::ForeignKey(key) => (ConstraintKind::Foreign, &key.name),
        _ => return None,
    };
    Some((
        kind,
        name.as_ref()
            .map(|name| name.value.clone())
            .unwrap_or_else(|| constraint.to_string()),
    ))
}

fn keys(table: &CreateTable) -> impl Iterator<Item = (ConstraintKind, String)> + '_ {
    table
        .constraints
        .iter()
        .filter_map(table_constraint)
        .chain(table.columns.iter().flat_map(|column| {
            column
                .options
                .iter()
                .filter_map(|option| column_constraint(&column.name, option))
        }))
}

pub(super) fn constraints(page: &Page) -> Vec<(ConstraintKind, String)> {
    let Ok(table) = definition(page) else {
        return Vec::new();
    };
    let keys = keys(&table).collect::<Vec<_>>();
    keys.iter()
        .filter(|key| keys.iter().filter(|other| other == key).count() == 1)
        .cloned()
        .collect()
}

fn change_definition(table: &mut CreateTable, change: &TableChange) -> Result<()> {
    match change {
        TableChange::AddConstraint {
            name,
            kind,
            definition,
        } => {
            ensure!(
                !keys(table).any(|(_, key)| key.eq_ignore_ascii_case(name)),
                UNSAFE
            );
            let mut parser = parser(definition)?;
            let constraint = parser
                .parse_optional_table_constraint()
                .context(UNSAFE)?
                .context(UNSAFE)?;
            ensure!(
                parser.peek_token_ref().token == Token::EOF
                    && table_constraint(&constraint) == Some((*kind, name.clone())),
                UNSAFE
            );
            table.constraints.push(constraint);
        }
        TableChange::DropConstraint { name, kind } => {
            let target = (*kind, name.clone());
            ensure!(
                keys(table).filter(|key| key == &target).count() == 1,
                UNSAFE
            );
            table
                .constraints
                .retain(|constraint| table_constraint(constraint).as_ref() != Some(&target));
            for column in &mut table.columns {
                if let Some(position) = column.options.iter().position(|option| {
                    column_constraint(&column.name, option).as_ref() == Some(&target)
                }) {
                    remove_option(&mut column.options, position)?;
                }
            }
        }
        TableChange::Type { column, data_type } => {
            let column = table
                .columns
                .iter_mut()
                .find(|item| item.name.value == *column)
                .context(UNSAFE)?;
            let mut parser = parser(data_type)?;
            column.data_type = parser.parse_data_type().context(UNSAFE)?;
            ensure!(
                parser.peek_token_ref().token == Token::EOF
                    && tokens(data_type)? == tokens(&column.data_type.to_string())?,
                UNSAFE
            );
        }
        TableChange::Nullable { column, .. } | TableChange::SetDefault { column, .. } => {
            let column = table
                .columns
                .iter_mut()
                .find(|item| item.name.value == *column)
                .context(UNSAFE)?;
            let (matches_option, replacement): (fn(&ColumnOption) -> bool, _) = match change {
                TableChange::Nullable { nullable, .. } => (
                    |option| matches!(option, ColumnOption::Null | ColumnOption::NotNull),
                    (!nullable).then_some(ColumnOption::NotNull),
                ),
                TableChange::SetDefault { literal, .. } => (
                    |option| matches!(option, ColumnOption::Default(_)),
                    literal
                        .as_deref()
                        .map(|value| -> Result<_> {
                            let mut parser = parser(value)?;
                            let expression = parser.parse_expr().context(UNSAFE)?;
                            ensure!(
                                parser.peek_token_ref().token == Token::EOF
                                    && tokens(value)? == tokens(&expression.to_string())?,
                                UNSAFE
                            );
                            Ok(ColumnOption::Default(expression))
                        })
                        .transpose()?,
                ),
                _ => bail!(UNSAFE),
            };
            let mut positions = column
                .options
                .iter()
                .enumerate()
                .filter_map(|(index, option)| matches_option(&option.option).then_some(index));
            let position = positions.next();
            ensure!(positions.next().is_none(), UNSAFE);
            match (position, replacement) {
                (Some(position), None) => remove_option(&mut column.options, position)?,
                (Some(position), Some(option)) => {
                    column.options.get_mut(position).context(UNSAFE)?.option = option
                }
                (None, Some(option)) => column.options.push(ColumnOptionDef { name: None, option }),
                (None, None) => bail!(UNSAFE),
            }
        }
    }
    Ok(())
}

fn remove_option(options: &mut Vec<ColumnOptionDef>, position: usize) -> Result<()> {
    // A separate conflict policy or key modifier could attach to another clause.
    ensure!(
        !options.get(position + 1).is_some_and(|option| matches!(
            option.option,
            ColumnOption::OnConflict(_) | ColumnOption::DialectSpecific(_)
        )),
        UNSAFE
    );
    options.remove(position);
    Ok(())
}

fn quoted(name: &str) -> Result<String> {
    super::super::quote(Engine::Sqlite, name)
}

fn literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

fn preflight(name: &str, sequence: bool, change: &TableChange) -> Vec<Step> {
    use Step::RequireEmpty;
    let mut steps = vec![RequireEmpty(format!("SELECT 1 WHERE (SELECT foreign_keys FROM pragma_foreign_keys) <> 0
 OR (SELECT ignore_check_constraints FROM pragma_ignore_check_constraints) <> 0
 OR NOT EXISTS (SELECT 1 FROM pragma_table_list({name}) WHERE [schema]='main' AND type='table' AND wr=0)
 OR EXISTS (SELECT 1 FROM pragma_table_xinfo({name}) WHERE hidden<>0)
 OR EXISTS (SELECT 1 FROM main.sqlite_schema WHERE name='{STAGING}' COLLATE NOCASE)"), UNSAFE)];
    if sequence {
        steps.push(RequireEmpty(
            format!(
                "SELECT 1 WHERE (SELECT count(*) FROM main.sqlite_sequence WHERE name={name}) > 1
 OR EXISTS (SELECT 1 FROM main.sqlite_sequence WHERE name='{STAGING}' OR (name={name} AND typeof(seq)<>'integer'))"
            ),
            UNSAFE,
        ));
    }
    if matches!(
        change,
        TableChange::DropConstraint {
            kind: ConstraintKind::Primary | ConstraintKind::Unique,
            ..
        }
    ) {
        // Removing a key can renumber other implicit indexes used by INDEXED BY.
        steps.push(RequireEmpty(
            format!(
                "SELECT 1 FROM main.sqlite_schema AS obj, main.sqlite_schema AS idx
 WHERE idx.type='index' AND idx.sql IS NULL AND idx.tbl_name={name}
 AND obj.type IN ('view','trigger') AND instr(lower(obj.sql),'sqlite_autoindex_')>0
 AND (instr(lower(obj.sql),lower(idx.name))>0
 OR instr(lower(obj.sql),lower(replace(idx.name,char(34),char(34,34))))>0
 OR instr(lower(obj.sql),lower(replace(idx.name,char(39),char(39,39))))>0
 OR instr(lower(obj.sql),lower(replace(idx.name,char(96),char(96,96))))>0)"
            ),
            UNSAFE,
        ));
    }
    steps
}

pub(super) fn plan(table: &str, page: &Page, change: &TableChange) -> Result<Rebuild> {
    use Step::{Apply, RequireEmpty};
    let mut create = definition(page)?;
    ensure!(
        identifier(&create.name)? == table
            && !table.to_ascii_lowercase().starts_with("sqlite_")
            && !create.columns.is_empty()
            && create
                .columns
                .iter()
                .map(|column| column.name.value.as_str())
                .eq(entries(page, "column").map(|(name, _)| name)),
        UNSAFE
    );
    let row_id = ["_rowid_", "rowid", "oid"]
        .into_iter()
        .find(|alias| {
            !create
                .columns
                .iter()
                .any(|column| column.name.value.eq_ignore_ascii_case(alias))
        })
        .context(UNSAFE)?;
    let columns = create
        .columns
        .iter()
        .map(|column| quoted(&column.name.value))
        .collect::<Result<Vec<_>>>()?;
    let mut sequence = false;
    for option in create.columns.iter().flat_map(|column| &column.options) {
        ensure!(
            !matches!(option.option, ColumnOption::Generated { .. }),
            UNSAFE
        );
        sequence |= matches!(&option.option, ColumnOption::DialectSpecific(tokens)
            if tokens.as_slice() == [Token::make_keyword("AUTOINCREMENT")]);
    }
    change_definition(&mut create, change)?;
    create.name = Ident::with_quote('"', STAGING).into();
    let original = quoted(table)?;
    let target = quoted(STAGING)?;
    let name = literal(table);
    let mut steps = preflight(&name, sequence, change);
    steps.push(Apply(create.to_string()));
    if matches!(change, TableChange::Type { .. }) {
        // Only INTEGER PRIMARY KEY aliases rowid, not INT or BIGINT PRIMARY KEY.
        let alias = |name: &str| {
            format!(
                "(SELECT name FROM pragma_table_info({name}) WHERE pk=1
 AND NOT EXISTS (SELECT 1 FROM pragma_index_list({name}) WHERE origin='pk'))"
            )
        };
        steps.push(RequireEmpty(
            format!(
                "SELECT 1 WHERE {} IS NOT {}",
                alias(&name),
                alias(&literal(STAGING))
            ),
            UNSAFE,
        ));
    }
    let projection = format!("{row_id}, {}", columns.join(", "));
    steps.push(Apply(format!(
        "INSERT OR ABORT INTO main.{target} ({projection}) SELECT {projection} FROM main.{original}"
    )));
    // Unary + removes column affinity. BINARY overrides collations such as NOCASE.
    let mismatch = columns.iter().map(|column| format!(
        "typeof(src.{column}) <> typeof(dst.{column}) OR +src.{column} COLLATE BINARY IS NOT +dst.{column}"
    )).collect::<Vec<_>>().join("\n OR ");
    steps.push(RequireEmpty(format!(
        "SELECT 1 WHERE (SELECT count(*) FROM main.{original}) <> (SELECT count(*) FROM main.{target})
 OR EXISTS (SELECT 1 FROM main.{original} AS src LEFT JOIN main.{target} AS dst
 ON src.{row_id}=dst.{row_id} WHERE dst.{row_id} IS NULL OR {mismatch})"
    ), LOSS));
    if sequence {
        // The last allocated ID can exceed MAX(id), including after all rows were deleted.
        steps.push(Apply(format!(
            "DELETE FROM main.sqlite_sequence WHERE name='{STAGING}'"
        )));
        steps.push(Apply(format!(
            "INSERT INTO main.sqlite_sequence(name,seq) SELECT '{STAGING}',seq FROM main.sqlite_sequence WHERE name={name}"
        )));
    }
    steps.push(Apply(format!("DROP TABLE main.{original}")));
    // Keep external views, triggers and references bound to the original name
    // while it is temporarily absent. This connection is dedicated to this plan.
    steps.push(Apply("PRAGMA legacy_alter_table=ON".into()));
    steps.push(Apply(format!(
        "ALTER TABLE main.{target} RENAME TO {original}"
    )));
    steps.push(Apply("PRAGMA legacy_alter_table=OFF".into()));
    for row in &page.rows {
        let [Some(kind), Some(name), Some(sql)] = row.as_slice() else {
            continue;
        };
        let (object, owner) = match kind.as_str() {
            "index" if sql == "UNIQUE" => continue,
            "index" => {
                let Statement::CreateIndex(index) = statement(sql)? else {
                    bail!(UNSAFE)
                };
                (index.name.context(UNSAFE)?, index.table_name)
            }
            "trigger" => {
                let Statement::CreateTrigger(trigger) = statement(sql)? else {
                    bail!(UNSAFE)
                };
                (trigger.name, trigger.table_name)
            }
            _ => continue,
        };
        ensure!(
            identifier(&object)? == name && identifier(&owner)?.eq_ignore_ascii_case(table),
            UNSAFE
        );
        steps.push(Apply(sql.clone()));
    }
    steps.push(RequireEmpty(
        "PRAGMA main.foreign_key_check".into(),
        FOREIGN_KEYS,
    ));
    Ok(Rebuild(steps))
}

impl Rebuild {
    pub(super) fn preview(&self) -> String {
        let mut preview = String::from("PRAGMA foreign_keys=OFF;\nBEGIN IMMEDIATE;\n");
        for step in &self.0 {
            let (Step::Apply(sql) | Step::RequireEmpty(sql, _)) = step;
            preview.push_str(sql);
            preview.push_str(";\n");
        }
        preview.push_str("COMMIT;");
        preview
    }

    pub(super) async fn execute(
        &self,
        transaction: &mut SqliteConnection,
        session: &Session,
    ) -> Result<()> {
        for step in &self.0 {
            ensure!(session.active(), Rejected("Database session closed"));
            match step {
                Step::Apply(sql) => {
                    sqlx::query(sql).execute(&mut *transaction).await.map_err(
                        |error| match error.as_database_error().map(|error| error.kind()) {
                            Some(
                                ErrorKind::UniqueViolation
                                | ErrorKind::NotNullViolation
                                | ErrorKind::CheckViolation,
                            ) => Rejected(CONSTRAINT),
                            _ => Rejected(UNSAFE),
                        },
                    )?;
                }
                Step::RequireEmpty(sql, error) => {
                    let violation = sqlx::query(sql)
                        .fetch_optional(&mut *transaction)
                        .await
                        .map_err(|_| Rejected(error))?;
                    ensure!(violation.is_none(), Rejected(error));
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Engine, Grant, Operation, Source, sql::sqlite_description};
    use sqlx::{Connection, Executor};
    use uuid::Uuid;

    fn session() -> Session {
        Session::new(
            Source {
                id: Uuid::new_v4(),
                name: "SQLite design".into(),
                database: ":memory:".into(),
                route: Default::default(),
                engine: Engine::Sqlite,
                host: String::new(),
                user: String::new(),
                port: 0,
                tls: false.into(),
                ca_cert: String::new(),
                read_only: false,
                production: false,
            },
            Grant::Data,
        )
    }

    async fn apply(database: &mut SqliteConnection, change: TableChange) -> Result<()> {
        let page =
            sqlite_description(database, &Operation::Describe("books".into()), "books").await?;
        let rebuild = plan("books", &page, &change)?;
        assert!(rebuild.preview().contains("CREATE TABLE"));
        database.execute("PRAGMA foreign_keys=OFF").await?;
        let mut transaction = database.begin_with("BEGIN IMMEDIATE").await?;
        let result = rebuild.execute(&mut transaction, &session()).await;
        if result.is_ok() {
            transaction.commit().await?;
        } else {
            transaction.rollback().await?;
        }
        database.execute("PRAGMA foreign_keys=ON").await?;
        result
    }

    #[tokio::test]
    async fn changes_type_preserving_rows_objects_and_sequence() -> Result<()> {
        let mut database = SqliteConnection::connect("sqlite::memory:").await?;
        database
            .execute(
                "CREATE TABLE books(id INTEGER PRIMARY KEY AUTOINCREMENT,
                           title TEXT NOT NULL COLLATE NOCASE DEFAULT 'unknown',
                           CONSTRAINT positive CHECK(id>0));
                        CREATE TABLE reviews(book INTEGER REFERENCES books(id) ON DELETE CASCADE);
                        CREATE INDEX by_title ON books(title) WHERE id > 0;
                        CREATE TABLE changes(id INTEGER);
                        CREATE TRIGGER changed AFTER UPDATE ON books BEGIN
                           INSERT INTO changes VALUES(NEW.id); END;
                        CREATE VIEW titles AS SELECT title FROM books;
                        INSERT INTO books VALUES(12, 'Old'), (50, 'Removed');
                        DELETE FROM books WHERE id=50;
                        INSERT INTO reviews VALUES(12);
                        CREATE TABLE reviewed(title TEXT);
                        CREATE TRIGGER review AFTER INSERT ON reviews BEGIN
                          INSERT INTO reviewed SELECT title FROM books WHERE id=NEW.book; END",
            )
            .await?;
        apply(
            &mut database,
            TableChange::Type {
                column: "title".into(),
                data_type: "VARCHAR(120)".into(),
            },
        )
        .await?;
        let column: String =
            sqlx::query_scalar("SELECT type FROM pragma_table_info('books') WHERE name='title'")
                .fetch_one(&mut database)
                .await?;
        assert_eq!(column, "VARCHAR(120)");
        let title: String = sqlx::query_scalar("SELECT title FROM titles")
            .fetch_one(&mut database)
            .await?;
        assert_eq!(title, "Old");
        let book: i64 = sqlx::query_scalar("SELECT book FROM reviews")
            .fetch_one(&mut database)
            .await?;
        assert_eq!(book, 12);
        database
            .execute(
                "UPDATE books SET title='New' WHERE title='old';
                          INSERT INTO books DEFAULT VALUES;
                          INSERT INTO reviews VALUES(12)",
            )
            .await?;
        let changed: i64 = sqlx::query_scalar("SELECT id FROM changes")
            .fetch_one(&mut database)
            .await?;
        assert_eq!(changed, 12);
        let reviewed: String = sqlx::query_scalar("SELECT title FROM reviewed")
            .fetch_one(&mut database)
            .await?;
        assert_eq!(reviewed, "New");
        let next: i64 = sqlx::query_scalar(
            "SELECT id FROM books INDEXED BY by_title WHERE id>0 AND title='unknown'",
        )
        .fetch_one(&mut database)
        .await?;
        assert_eq!(next, 51);
        assert!(
            database
                .execute("INSERT INTO books(id) VALUES(-1)")
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn named_constraints_enforce_order_actions_and_removal() -> Result<()> {
        for (kind, clause, invalid) in [
            (
                ConstraintKind::Primary,
                "PRIMARY KEY (edition,series)",
                "INSERT INTO books VALUES(1,2)",
            ),
            (
                ConstraintKind::Unique,
                "UNIQUE (edition,series)",
                "INSERT INTO books VALUES(1,2)",
            ),
            (
                ConstraintKind::Check,
                "CHECK (series>0)",
                "INSERT INTO books VALUES(0,2)",
            ),
            (
                ConstraintKind::Foreign,
                "FOREIGN KEY (edition,series) REFERENCES editions(number,group_id) ON DELETE RESTRICT ON UPDATE CASCADE",
                "INSERT INTO books VALUES(2,1)",
            ),
        ] {
            let mut database = SqliteConnection::connect("sqlite::memory:").await?;
            database.execute("CREATE TABLE books(series INTEGER, edition INTEGER);
                              CREATE TABLE editions(number INTEGER, group_id INTEGER, PRIMARY KEY(number,group_id));
                              INSERT INTO editions VALUES(2,1);
                              INSERT INTO books(rowid,series,edition) VALUES(73,1,2)").await?;
            let name = String::from("ordered");
            apply(
                &mut database,
                TableChange::AddConstraint {
                    kind,
                    name: name.clone(),
                    definition: format!("CONSTRAINT \"ordered\" {clause}"),
                },
            )
            .await?;
            let page =
                sqlite_description(&mut database, &Operation::Describe("books".into()), "books")
                    .await?;
            assert_eq!(constraints(&page), vec![(kind, name.clone())]);
            assert!(database.execute(invalid).await.is_err());
            match kind {
                ConstraintKind::Foreign => {
                    assert!(database.execute("DELETE FROM editions").await.is_err());
                    database.execute("UPDATE editions SET number=5").await?;
                    let edition: i64 =
                        sqlx::query_scalar("SELECT edition FROM books WHERE rowid=73")
                            .fetch_one(&mut database)
                            .await?;
                    assert_eq!(edition, 5);
                }
                ConstraintKind::Primary | ConstraintKind::Unique => {
                    let columns: Vec<String> = sqlx::query_scalar(
                        "SELECT c.name FROM pragma_index_list('books') i,
                        pragma_index_info(i.name) c ORDER BY c.seqno",
                    )
                    .fetch_all(&mut database)
                    .await?;
                    assert_eq!(columns, ["edition", "series"]);
                }
                ConstraintKind::Check => {}
            }
            apply(&mut database, TableChange::DropConstraint { kind, name }).await?;
            database.execute(invalid).await?;
            let row_id: i64 = sqlx::query_scalar("SELECT min(rowid) FROM books")
                .fetch_one(&mut database)
                .await?;
            assert_eq!(row_id, 73);
        }
        Ok(())
    }

    #[tokio::test]
    async fn changes_nullability_default_and_precision_preserving_other_attributes() -> Result<()> {
        let mut database = SqliteConnection::connect("sqlite::memory:").await?;
        database.execute("CREATE TABLE books(_rowid_ BLOB, price DECIMAL(7,2), title TEXT DEFAULT 'original' UNIQUE);
            INSERT INTO books(rowid,_rowid_,price,title) VALUES(75,X'00FF',12.25,'before')").await?;
        let default = |literal: Option<&str>| TableChange::SetDefault {
            column: "title".into(),
            literal: literal.map(str::to_string),
        };
        let nullable = |nullable| TableChange::Nullable {
            column: "title".into(),
            nullable,
        };
        apply(
            &mut database,
            TableChange::Type {
                column: "price".into(),
                data_type: "DECIMAL(12,4)".into(),
            },
        )
        .await?;
        apply(&mut database, default(Some("'O''Reilly'"))).await?;
        apply(&mut database, nullable(false)).await?;
        assert!(
            database
                .execute("INSERT INTO books(title) VALUES(NULL)")
                .await
                .is_err()
        );
        database.execute("INSERT INTO books DEFAULT VALUES").await?;
        assert!(
            database
                .execute("INSERT INTO books DEFAULT VALUES")
                .await
                .is_err()
        );
        let title: String = sqlx::query_scalar("SELECT title FROM books WHERE rowid=76")
            .fetch_one(&mut database)
            .await?;
        assert_eq!(title, "O'Reilly");
        apply(&mut database, default(Some("''"))).await?;
        database.execute("INSERT INTO books DEFAULT VALUES").await?;
        apply(&mut database, default(None)).await?;
        apply(&mut database, nullable(true)).await?;
        database.execute("INSERT INTO books DEFAULT VALUES").await?;
        let titles: Vec<Option<String>> =
            sqlx::query_scalar("SELECT title FROM books ORDER BY rowid")
                .fetch_all(&mut database)
                .await?;
        assert_eq!(
            titles,
            vec![
                Some("before".into()),
                Some("O'Reilly".into()),
                Some(String::new()),
                None
            ]
        );
        let blob: Vec<u8> =
            sqlx::query_scalar("SELECT _rowid_ FROM books WHERE rowid=75 AND price=12.25")
                .fetch_one(&mut database)
                .await?;
        assert_eq!(blob, [0, 255]);
        let page = sqlite_description(&mut database, &Operation::Describe("books".into()), "books")
            .await?;
        let [(kind, name)] = &constraints(&page)[..] else {
            bail!("Missing inline UNIQUE")
        };
        apply(
            &mut database,
            TableChange::DropConstraint {
                kind: *kind,
                name: name.clone(),
            },
        )
        .await?;
        database
            .execute("INSERT INTO books(title) VALUES('before')")
            .await?;
        Ok(())
    }

    #[tokio::test]
    async fn failures_rollback_data_and_dependencies_even_after_rename() -> Result<()> {
        let mut database = SqliteConnection::connect("sqlite::memory:").await?;
        database.execute("CREATE TABLE books(id INTEGER PRIMARY KEY AUTOINCREMENT,
                          title TEXT CONSTRAINT title_unique UNIQUE, original TEXT);
                          INSERT INTO books VALUES(7,'01',NULL);
                          CREATE TABLE reviews(title TEXT REFERENCES books(title) ON DELETE CASCADE);
                          INSERT INTO reviews VALUES('01');
                          CREATE INDEX book_original ON books(original);
                          CREATE VIEW titles AS SELECT title FROM books").await?;
        let describe = Operation::Describe("books".into());
        let before = sqlite_description(&mut database, &describe, "books").await?;
        for (change, error) in [
            (
                TableChange::Type {
                    column: "title".into(),
                    data_type: "INTEGER".into(),
                },
                LOSS,
            ),
            (
                TableChange::Nullable {
                    column: "original".into(),
                    nullable: false,
                },
                CONSTRAINT,
            ),
            (
                TableChange::DropConstraint {
                    kind: ConstraintKind::Unique,
                    name: "title_unique".into(),
                },
                FOREIGN_KEYS,
            ),
        ] {
            let result = apply(&mut database, change).await;
            assert!(
                result
                    .is_err_and(|failure| failure.is::<Rejected>() && failure.to_string() == error)
            );
            assert_eq!(
                before.rows,
                sqlite_description(&mut database, &describe, "books")
                    .await?
                    .rows
            );
            let title: String =
                sqlx::query_scalar("SELECT title FROM titles JOIN reviews USING(title)")
                    .fetch_one(&mut database)
                    .await?;
            assert_eq!(title, "01");
            let sequence: i64 =
                sqlx::query_scalar("SELECT seq FROM sqlite_sequence WHERE name='books'")
                    .fetch_one(&mut database)
                    .await?;
            assert_eq!(sequence, 7);
        }
        Ok(())
    }

    #[tokio::test]
    async fn preflight_protects_autoindex_references_and_unowned_sequences() -> Result<()> {
        let mut database = SqliteConnection::connect("sqlite::memory:").await?;
        database.execute(
            "PRAGMA foreign_keys=OFF;
             CREATE TABLE books(id INTEGER PRIMARY KEY AUTOINCREMENT, title TEXT CONSTRAINT by_title UNIQUE);
             CREATE VIEW titles AS SELECT title FROM books INDEXED BY sqlite_autoindex_books_1"
        ).await?;
        let page = sqlite_description(&mut database, &Operation::Describe("books".into()), "books")
            .await?;
        let drop_key = TableChange::DropConstraint {
            kind: ConstraintKind::Unique,
            name: "by_title".into(),
        };
        let widen = TableChange::Type {
            column: "title".into(),
            data_type: "VARCHAR(120)".into(),
        };
        for (change, blocked, orphan) in [
            (&drop_key, true, false),
            (&widen, false, false),
            (&widen, true, true),
        ] {
            if orphan {
                sqlx::query("INSERT INTO sqlite_sequence(name,seq) VALUES(?1,101)")
                    .bind(STAGING)
                    .execute(&mut database)
                    .await?;
            }
            let rebuild = plan("books", &page, change)?;
            let mut rejected = false;
            for step in rebuild.0 {
                let Step::RequireEmpty(sql, _) = step else {
                    break;
                };
                rejected |= sqlx::query(&sql)
                    .fetch_optional(&mut database)
                    .await?
                    .is_some();
            }
            assert_eq!(rejected, blocked);
        }
        Ok(())
    }

    #[tokio::test]
    async fn refuses_ambiguous_or_unsupported_tables_and_cancelled_sessions() -> Result<()> {
        let change = TableChange::Type {
            column: "title".into(),
            data_type: "VARCHAR(80)".into(),
        };
        for sql in [
            "CREATE TABLE books(title TEXT PRIMARY KEY) WITHOUT ROWID",
            "CREATE TABLE books(title TEXT, other TEXT GENERATED ALWAYS AS (lower(title)))",
            "CREATE TABLE books(title TEXT, rowid TEXT, _rowid_ TEXT, oid TEXT)",
            "CREATE TABLE books(title TEXT); CREATE TABLE __luma_rebuild(id INTEGER)",
        ] {
            let mut database = SqliteConnection::connect("sqlite::memory:").await?;
            database.execute(sql).await?;
            assert!(apply(&mut database, change.clone()).await.is_err(), "{sql}");
        }
        let mut database = SqliteConnection::connect("sqlite::memory:").await?;
        database
            .execute("CREATE TABLE books(title TEXT); PRAGMA foreign_keys=OFF")
            .await?;
        let mut page =
            sqlite_description(&mut database, &Operation::Describe("books".into()), "books")
                .await?;
        let rebuild = plan("books", &page, &change)?;
        let session = session();
        session.close();
        let mut transaction = database.begin_with("BEGIN IMMEDIATE").await?;
        let result = rebuild.execute(&mut transaction, &session).await;
        assert!(result.is_err_and(|error| error.to_string() == "Database session closed"));
        transaction.rollback().await?;
        page.rows.push(vec![
            Some("trigger".into()),
            Some("attack".into()),
            Some(
                "CREATE TRIGGER attack AFTER INSERT ON books BEGIN SELECT 1; END; DROP TABLE books"
                    .into(),
            ),
        ]);
        assert!(plan("books", &page, &change).is_err());
        Ok(())
    }
}
