use super::DatabasePanel;
use agent_ui::{AgentPanel, ConversationView, ExternalDatabaseDraft};
use database_core::{Engine, Operation, Page, Source};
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
    Some(format!("\n\n{data}\n"))
}

struct Recipient {
    workspace: Entity<Workspace>,
    conversation: Entity<ConversationView>,
    draft: ExternalDatabaseDraft,
    session: Uuid,
    revision: Uuid,
}

impl Recipient {
    fn capture(panel: &Entity<DatabasePanel>, source: &Source, cx: &App) -> Option<Self> {
        if source.production || !source.engine.is_sql() {
            return None;
        }
        let state = panel.read(cx);
        let workspace = state.workspace.upgrade()?;
        let (session, _) = state.session(source).ok()?;
        let revision = state.connections.get(&source.id)?.revision;
        if workspace.read(cx).panel::<DatabasePanel>(cx)?.entity_id() != panel.entity_id() {
            return None;
        }
        let agent = workspace.read(cx).panel::<AgentPanel>(cx)?;
        if !agent.read(cx).enabled(cx) {
            return None;
        }
        let conversation = agent.read(cx).active_conversation_view()?.clone();
        let draft = conversation
            .read(cx)
            .external_database_draft(&workspace, cx)?;
        Some(Self {
            workspace,
            conversation,
            draft,
            session: session.id,
            revision,
        })
    }

    fn current(&self, panel: &Entity<DatabasePanel>, source: &Source, cx: &App) -> bool {
        Self::capture(panel, source, cx).is_some_and(|target| {
            target.workspace == self.workspace
                && target.conversation == self.conversation
                && target.draft == self.draft
                && target.session == self.session
                && target.revision == self.revision
        })
    }
}

fn notify(message: &str, window: &mut Window, cx: &mut App) {
    drop(window.prompt(PromptLevel::Info, message, None, &[t("OK")], cx));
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
    let Some(recipient) = Recipient::capture(&panel, &source, cx) else {
        notify(
            t("Open an idle, editable external ACP conversation in this trusted workspace first"),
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
                let result = recipient.conversation.update(cx, |view, cx| {
                    view.append_external_database_schema(
                        &recipient.workspace,
                        recipient.draft,
                        &text,
                        window,
                        cx,
                    )
                });
                if result.is_ok() {
                    recipient.workspace.update(cx, |workspace, cx| {
                        workspace.focus_panel::<AgentPanel>(window, cx);
                    });
                } else {
                    notify(changed, window, cx);
                }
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
