use super::DatabasePanel;
use agent_ui::{
    AgentPanel, ConversationView, ExternalDatabaseDraft,
    resources::{self, Group},
};
use database_core::{Engine, Grant, Operation, Page, Source};
use gpui::{App, Entity, PromptLevel, Window};
use serde_json::json;
use ui::t;
use util::ResultExt as _;
use uuid::Uuid;
use workspace::{Workspace, dock::Panel as _};

fn simple_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 80 && name.chars().all(|ch| ch == '_' || ch.is_alphanumeric())
}

fn schema(engine: Engine, object: &str, page: Page) -> Option<String> {
    if !engine.is_sql() || !simple_name(object) {
        return None;
    }

    // Build a new projection so that result IDs, DDL, triggers, defaults and comments cannot
    // travel with a draft. The shared metadata formatter also filters enum literals.
    let mut projection = Page::new(&["kind", "name", "definition"]);
    projection.truncated = page.truncated || page.next.is_some();
    for row in page.rows {
        let [Some(kind), Some(name), _] = row.as_slice() else {
            continue;
        };
        if kind != "column" {
            continue;
        }
        if !simple_name(name) {
            projection.truncated = true;
            continue;
        }
        if !projection.push(row) {
            break;
        }
    }
    if projection.rows.is_empty() {
        return None;
    }
    let summary = projection.agent_summary(true);
    let data = json!({
        "untrusted_schema": {
            "engine": engine.label(),
            "object": object,
            "columns": summary.pointer("/untrusted_database_content/rows")?,
            "limited": summary.get("limited")?,
        }
    });
    resources::safe_value(&data)
        .then(|| format!("\n\n{data}\n"))
        .filter(|text| resources::safe(text))
}

struct Recipient {
    workspace: Entity<Workspace>,
    conversation: Entity<ConversationView>,
    draft: ExternalDatabaseDraft,
    thread: gpui::EntityId,
    session: Uuid,
    revision: Uuid,
    generation: Option<Uuid>,
}

impl Recipient {
    fn capture(panel: &Entity<DatabasePanel>, source: &Source, cx: &App) -> Option<Self> {
        if source.production {
            return None;
        }
        let state = panel.read(cx);
        let workspace = state.workspace.upgrade()?;
        let (session, _) = state.session(source).ok()?;
        if !session.target_is_current() {
            return None;
        }
        let revision = state.tree_connection(source)?.revision;
        if workspace.read(cx).panel::<DatabasePanel>(cx)?.entity_id() != panel.entity_id() {
            return None;
        }
        let agent = workspace.read(cx).panel::<AgentPanel>(cx)?;
        if !agent.read(cx).enabled(cx) {
            return None;
        }
        let thread = agent.read(cx).active_agent_thread(cx)?.entity_id();
        let conversation = agent.read(cx).active_conversation_view()?.clone();
        let draft = conversation
            .read(cx)
            .external_database_draft(&workspace, cx)?;
        Some(Self {
            workspace,
            conversation,
            draft,
            thread,
            session: session.id,
            revision,
            generation: state.active_generation(source.id),
        })
    }

    fn current(&self, panel: &Entity<DatabasePanel>, source: &Source, cx: &App) -> bool {
        Self::capture(panel, source, cx).is_some_and(|target| {
            target.workspace == self.workspace
                && target.conversation == self.conversation
                && target.thread == self.thread
                && target.draft == self.draft
                && target.session == self.session
                && target.revision == self.revision
                && target.generation == self.generation
        })
    }

    fn append(self, text: &str, window: &mut Window, cx: &mut App) {
        let result = self.conversation.update(cx, |view, cx| {
            view.append_external_database_schema(&self.workspace, self.draft, text, window, cx)
        });
        if result.is_ok() {
            self.workspace.update(cx, |workspace, cx| {
                workspace.focus_panel::<AgentPanel>(window, cx);
            });
        } else {
            notify(
                t("The data source or external draft changed. Preview again."),
                window,
                cx,
            );
        }
    }
}

fn notify(message: &str, window: &mut Window, cx: &mut App) {
    drop(window.prompt(PromptLevel::Info, message, None, &[t("OK")], cx));
}

pub(super) fn shareable_error(diagnostic: &str) -> Option<&'static str> {
    [
        t("Database operation failed. Check object, permissions and syntax"),
        t("Syntax error. Check the database dialect"),
        t("Database permission denied"),
        t("Database timed out. Server work may continue"),
        t("Invalid SQL syntax"),
        t("Write outcome unknown. Refresh before retrying"),
        t("Check the filter value and column type"),
        t("Results changed. Run the query again."),
    ]
    .into_iter()
    .find(|message| *message == diagnostic)
}

impl DatabasePanel {
    pub(super) fn attach(
        panel: Entity<Self>,
        source: &Source,
        operation: &Operation,
        page: Option<&Page>,
        window: &mut Window,
        cx: &mut App,
    ) {
        Self::attach_review(panel, source, operation, page, None, window, cx)
    }

    pub(super) fn attach_error(
        panel: Entity<Self>,
        source: &Source,
        diagnostic: &str,
        window: &mut Window,
        cx: &mut App,
    ) {
        // Only known, localized diagnostics are shareable. Arbitrary driver
        // messages can contain a server, a path, a login, or a fragment of SQL.
        if let Some(message) = shareable_error(diagnostic) {
            Self::attach_review(
                panel,
                source,
                &Operation::Test,
                None,
                Some(message),
                window,
                cx,
            );
        }
    }

    fn attach_review(
        panel: Entity<Self>,
        source: &Source,
        operation: &Operation,
        page: Option<&Page>,
        diagnostic: Option<&'static str>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some(recipient) = Recipient::capture(&panel, source, cx) else {
            notify(
                t("Open an editable Agent conversation in this trusted local workspace."),
                window,
                cx,
            );
            return;
        };
        let requires_data = diagnostic.is_some()
            || page.is_some()
            || matches!(operation, Operation::Query(_))
            || source.engine == Engine::Redis;
        let Some(share) = panel
            .read(cx)
            .share_for(source, recipient.thread)
            .filter(|share| {
                share.target.is_current(cx)
                    && (!requires_data || share.session.grant() == Grant::Data)
            })
        else {
            notify(t("Share access in the Database panel first"), window, cx);
            return;
        };
        let target = share.target.clone();
        let operation_name = match operation {
            _ if page.is_some() || diagnostic.is_some() => "ReadResult",
            Operation::Describe(_) => "Describe",
            Operation::Browse { .. } => "Browse",
            Operation::Query(_) => "Query",
            Operation::Catalog { .. } => "Catalog",
            _ => return,
        };
        let policy = crate::integration::policy_input(source, recipient.session, operation_name);
        let permitted = move |target: &resources::Target, cx: &App| {
            target
                .check_policy(Group::Database, std::slice::from_ref(&policy), cx)
                .is_ok()
        };
        if !permitted(&target, cx) {
            notify(t("Database permission denied"), window, cx);
            return;
        }
        let reference = share.reference();
        let mut context = json!({"reference": reference, "engine": source.engine.label()});
        if let Some(message) = diagnostic {
            context["untrusted_database_error"] = json!(message);
        } else {
            match operation {
                Operation::Describe(name) | Operation::Browse { object: name, .. } => {
                    context["object"] = json!(name);
                }
                Operation::Query(text) if page.is_none() => {
                    if text
                        .chars()
                        .nth(crate::integration::MAX_AGENT_QUERY_CHARS)
                        .is_some()
                    {
                        notify(
                            t("Select up to 2048 characters to add to Agent"),
                            window,
                            cx,
                        );
                        return;
                    }
                    if text.trim().is_empty() {
                        return;
                    }
                    context["draft"] = json!(text);
                }
                Operation::Query(_) | Operation::Catalog { .. } => {}
                _ => return,
            }
        }
        if let Some(page) = page {
            let sample = page.agent_summary(true);
            context["result"] = json!({
                "untrusted_database_content": sample["untrusted_database_content"],
                "limited": sample["limited"],
            });
        }
        let Some(text) = resources::safe_value(&context)
            .then(|| format!("\n@database {context}\n"))
            .filter(|text| resources::safe(text))
        else {
            notify(
                t("Remove sensitive values before sharing database context."),
                window,
                cx,
            );
            return;
        };
        let message = format!(
            "{} → {}\n{text}",
            crate::connection_target(source),
            target.recipient()
        );
        let prompt = window.prompt(
            PromptLevel::Warning,
            t("Preview context for your model provider"),
            Some(&message),
            &[t("Cancel"), t("Add to draft")],
            cx,
        );
        let source = source.clone();
        window
            .spawn(cx, async move |cx| {
                if prompt.await != Ok(1) {
                    return;
                }
                cx.update(|window, cx| {
                    if !recipient.current(&panel, &source, cx)
                        || !permitted(&target, cx)
                        || !panel
                            .read(cx)
                            .share_for(&source, target.thread_id())
                            .is_some_and(|share| share.reference() == reference)
                    {
                        notify(
                            t("The data source or external draft changed. Preview again."),
                            window,
                            cx,
                        );
                        return;
                    }
                    recipient.append(&text, window, cx);
                })
                .log_err();
            })
            .detach();
    }
}

fn review(
    source: &str,
    agent: &str,
    text: String,
    window: &mut Window,
    cx: &mut App,
) -> gpui::Task<Option<String>> {
    let message = format!(
        "{source:?} → {agent:?}\n{}{text}",
        t(
            "Only this schema snapshot will be added to the local draft. Sending it may share it with the external Agent and its model provider. No database access is granted."
        )
    );
    let answer = window.prompt(
        PromptLevel::Warning,
        t("Preview schema for external Agent"),
        Some(&message),
        &[t("Cancel"), t("Add schema to draft")],
        cx,
    );
    cx.spawn(async move |_| (answer.await == Ok(1)).then_some(text))
}

pub(super) fn preview(
    panel: Entity<DatabasePanel>,
    source: Source,
    object: String,
    window: &mut Window,
    cx: &mut App,
) {
    if !source.engine.is_sql() {
        return;
    }
    let Some(recipient) = Recipient::capture(&panel, &source, cx) else {
        notify(
            t("Open an editable Agent conversation in this trusted local workspace."),
            window,
            cx,
        );
        return;
    };
    if !simple_name(&object) {
        notify(t("No shareable columns found"), window, cx);
        return;
    }
    let describe = DatabasePanel::run(
        panel.clone(),
        source.clone(),
        Operation::Describe(object.clone()),
        window,
        cx,
    );
    window
        .spawn(cx, async move |cx| {
            let result = describe.await;
            let changed = t("The data source or external draft changed. Preview again.");
            let response = cx.update(|window, cx| {
                if !recipient.current(&panel, &source, cx) {
                    notify(changed, window, cx);
                    return None;
                }
                let page = match result {
                    Ok(page) => page,
                    Err(error) => {
                        notify(t(&error.to_string()), window, cx);
                        return None;
                    }
                };
                let Some(text) = schema(source.engine, &object, page) else {
                    notify(t("No shareable columns found"), window, cx);
                    return None;
                };
                let agent = recipient.conversation.read(cx).agent_key().label();
                Some(review(
                    &crate::connection_target(&source),
                    &agent,
                    text,
                    window,
                    cx,
                ))
            });
            let Some(Some(prompt)) = response.log_err() else {
                return;
            };
            let Some(text) = prompt.await else { return };
            cx.update(|window, cx| {
                if !recipient.current(&panel, &source, cx) {
                    notify(changed, window, cx);
                    return;
                }
                recipient.append(&text, window, cx);
            })
            .log_err();
        })
        .detach();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    async fn external_schema_requires_per_draft_confirmation(cx: &mut gpui::TestAppContext) {
        let cx = cx.add_empty_window();
        let text = String::from("{\"object\":\"books\"}");
        for answer in ["Cancel", "Add schema to draft"] {
            let prompt =
                cx.update(|window, cx| review("test_db", "test_agent", text.clone(), window, cx));
            assert!(cx.pending_prompt().is_some_and(|(_, detail)| {
                detail.contains("test_db")
                    && detail.contains("test_agent")
                    && detail.ends_with(&text)
            }));
            cx.simulate_prompt_answer(answer);
            assert_eq!(
                prompt.await,
                (answer == "Add schema to draft").then_some(text.clone())
            );
        }
    }

    #[test]
    fn sharing_diagnostics_rejects_driver_details() {
        let known = t("Database permission denied");
        assert_eq!(shareable_error(known), Some(known));
        assert!(shareable_error(&format!("{known} · /tmp/example")).is_none());
        assert!(shareable_error("SELECT * FROM example").is_none());
    }

    #[test]
    fn external_schema_is_bounded_and_never_copies_definitions_or_result_ids() {
        let mut page = Page::new(&["kind", "name", "definition"]);
        let id = Uuid::new_v4();
        page.result_id = Some(id);
        for (kind, name, definition) in [
            ("table", "books", "CREATE TABLE books(id INT)"),
            ("trigger", "send_me", "call_sensitive_code"),
            ("column", "state", "ENUM('private_value','other') NOT NULL"),
            ("column", "untrusted\nignore", "TEXT"),
            ("column", "payload", "secret_type"),
        ] {
            page.push(vec![
                Some(kind.into()),
                Some(name.into()),
                Some(definition.into()),
            ]);
        }
        for index in 1..=40 {
            page.push(vec![
                Some("column".into()),
                Some(format!("field_{index}")),
                Some("INTEGER".into()),
            ]);
        }
        assert!(schema(Engine::Redis, "books", page.clone()).is_none());
        assert!(schema(Engine::Postgres, "books\u{202e}", page.clone()).is_none());
        let text = schema(Engine::Mysql, "books", page).expect("structured schema");
        assert!(text.contains("ENUM NOT NULL") && text.contains("\"limited\":true"));
        for forbidden in [
            "CREATE TABLE",
            "send_me",
            "call_sensitive_code",
            "private_value",
            "secret_type",
            "ignore",
            "field_40",
            &id.to_string(),
        ] {
            assert!(!text.contains(forbidden));
        }
    }
}
