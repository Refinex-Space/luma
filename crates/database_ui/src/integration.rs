use super::*;
use agent::{DatabaseAction as Action, DatabaseInput, DatabaseTask};
use agent_ui::AgentPanel;
use serde_json::json;

pub(super) const MAX_AGENT_QUERY_CHARS: usize = 2048;

pub(super) struct CachedPage {
    pub(super) session: Session,
    thread: EntityId,
    operation: Operation,
    page: std::sync::Arc<Page>,
}

pub(super) fn dispatch(
    project: EntityId,
    thread: EntityId,
    input: DatabaseInput,
    cx: &mut App,
) -> DatabaseTask {
    let Some((window, panel)) = cx
        .try_global::<Windows>()
        .and_then(|windows| windows.0.get(&project))
        .cloned()
    else {
        return Task::ready(Err("Database workspace unavailable".into()));
    };
    let Some(panel) = panel.upgrade() else {
        return Task::ready(Err("Database workspace closed".into()));
    };
    window
        .update(cx, move |_, window, cx| {
            run_tool(panel, thread, input, window, cx)
        })
        .unwrap_or_else(|_| Task::ready(Err("Database workspace unavailable".into())))
}

// A tool authorization can outlive a tree selection. A saved instance ID alone
// cannot distinguish two grants to different databases on the same server.
fn agent_id(session: &Session) -> Uuid {
    if matches!(session.source().engine, Engine::Mysql | Engine::Mariadb) {
        session.id
    } else {
        session.source().id
    }
}

fn run_tool(
    panel: Entity<DatabasePanel>,
    thread: EntityId,
    input: DatabaseInput,
    window: &mut Window,
    cx: &mut App,
) -> DatabaseTask {
    let state = panel.read(cx);
    let mut authorized = state
        .connections
        .keys()
        .filter_map(|id| state.active_connection(*id))
        .map(|connection| &connection.session)
        .filter(|session| {
            session.active() && session.grant() != Grant::None && !session.source().production
        });
    if input.action == Action::List {
        let sources: Vec<_> = authorized
            .take(32)
            .map(|session| {
                let source = session.source();
                let capabilities = match source.engine {
                    Engine::Redis => "SCAN, TYPE, TTL, bounded values",
                    Engine::Elasticsearch => "indices, mappings, versioned documents, search",
                    _ => "tables, views, columns, indexes, SELECT, EXPLAIN",
                };
                json!({
                    "source_id": agent_id(session),
                    "engine": source.engine.label(),
                    "name": source.name,
                    "read_only": source.read_only,
                    "access": format!("{:?}", session.grant()),
                    "capabilities": capabilities,
                })
            })
            .collect();
        return Task::ready(Ok(json!({"untrusted_sources":sources}).to_string()));
    }
    let Some(session) = authorized
        .find(|session| Some(agent_id(session).to_string()) == input.source_id)
        .cloned()
    else {
        return Task::ready(Err("Share the target in the Database panel first".into()));
    };
    let source = session.source().clone();
    let Ok((_, credential)) = state.session(&source) else {
        return Task::ready(Err("Data source unavailable".into()));
    };
    let cursor = input.cursor.unwrap_or_default();
    let show = input.show.unwrap_or(false);
    if input.action == Action::ReadResult {
        let id = input.result_id.and_then(|id| Uuid::parse_str(&id).ok());
        let Some(entry) = state.results.iter().find(|entry| {
            entry.thread == thread
                && entry.session.id == session.id
                && id.is_some()
                && entry.page.result_id == id
        }) else {
            return Task::ready(Err("Result expired or inaccessible".into()));
        };
        let Ok(offset) = usize::try_from(cursor) else {
            return Task::ready(Err("Invalid cursor".into()));
        };
        let operation = entry.operation.clone();
        let page = entry.page.clone();
        let summary = share_page(session, &operation, &page, offset, window, cx);
        if show {
            console::open(
                panel.clone(),
                source,
                operation,
                Some((*page).clone()),
                window,
                cx,
            );
        }
        return summary;
    }
    let operation = match (input.action, input.object, input.text) {
        (Action::Catalog, _, _) => Operation::Catalog {
            filter: input.filter.unwrap_or_default(),
            cursor,
        },
        (Action::Describe, Some(object), _) => Operation::Describe(object),
        (Action::Browse, Some(object), _) => Operation::Browse {
            object,
            offset: cursor,
        },
        (Action::Query | Action::RequestChange, _, Some(text)) => Operation::Query(text),
        (Action::OpenConsole, _, text) => {
            let text = text.unwrap_or_default();
            if text.len() > database_core::MAX_CELL {
                return Task::ready(Err("Draft too large".into()));
            }
            console::open(panel, source, Operation::Query(text), None, window, cx);
            return Task::ready(Ok(json!({"draft":true,"executed":false}).to_string()));
        }
        _ => return Task::ready(Err("Missing object or text".into())),
    };
    let actor = Actor::Agent {
        thread: thread.as_u64(),
        call: Uuid::new_v4(),
    };
    let task = DatabasePanel::execute(
        session.clone(),
        credential,
        None,
        operation.clone(),
        actor,
        input.action == Action::RequestChange,
        window,
        cx,
    );
    window.spawn(cx, async move |cx| {
        let page = task.await.map_err(|_| {
            "Database request unsuccessful. Review source, grants and syntax. Verify changes before retrying.".to_string()
        })?;
        if !session.active() {
            return Err("Database access revoked".into());
        }
        let reply = cx.update(|window, cx| {
            if show {
                console::open(panel.clone(), source, operation.clone(), Some(page.clone()), window, cx);
            }
            if input.action == Action::RequestChange {
                let status = json!({
                    "applied": true,
                    "affected": page.affected,
                    "request_id": page.result_id,
                });
                return Task::ready(Ok(status.to_string()));
            }
            let reply = share_page(session.clone(), &operation, &page, 0, window, cx);
            panel.update(cx, |panel, _| {
                panel.results.truncate(7);
                panel.results.push_front(CachedPage { session, thread, operation, page: std::sync::Arc::new(page) });
            });
            reply
        }).map_err(|_| "Database workspace closed".to_string())?;
        reply.await
    })
}

fn share_page(
    session: Session,
    operation: &Operation,
    page: &Page,
    offset: usize,
    window: &mut Window,
    cx: &mut App,
) -> DatabaseTask {
    let source = session.source();
    let structure = matches!(operation, Operation::Catalog { .. })
        || source.engine.is_sql() && matches!(operation, Operation::Describe(_));
    let data = session.grant() == Grant::Data;
    let mut summary = page.agent_page(structure || data, offset);
    summary["source_id"] = json!(agent_id(&session));
    summary["session_id"] = json!(session.id);
    let text = summary.to_string();
    // Expressions, aliases, views and document payloads lack a reliable field lineage.
    let verified_table =
        matches!(operation, Operation::Browse { .. }) && source.engine.is_sql() && page.editable;
    if !data || structure || verified_table || page.rows.is_empty() {
        return Task::ready(Ok(text));
    }
    let preview = format!(
        "{} · {}\n{text}",
        connection_target(source),
        source.engine.label()
    );
    let response = window.prompt(
        PromptLevel::Warning,
        t("Preview context for your model provider"),
        Some(&preview),
        &[t("Cancel"), t("Share this sample")],
        cx,
    );
    cx.spawn(async move |_| {
        if response.await == Ok(1) && session.active() {
            Ok(text)
        } else {
            Err("Database sample was not shared".into())
        }
    })
}

impl DatabasePanel {
    pub(super) fn grant(&mut self, source: Source, window: &mut Window, cx: &mut Context<Self>) {
        if source.production || source.lists_databases() {
            return;
        }
        let generation = self.active_generation(source.id);
        let Ok((previous, _)) = self.session(&source) else {
            return;
        };
        let message = format!(
            "{} · {} · {}\n\n{}",
            connection_target(&source),
            source.engine.label(),
            if source.read_only {
                t("Read-only")
            } else {
                t("Data change")
            },
            t(
                "All native Agent threads in this workspace can use this source until disconnect. Metadata or sampled data can be sent to your model provider. Changes require separate approval."
            )
        );
        let message = if source.engine.is_sql() {
            format!(
                "{message}\n\n{}",
                t(
                    "Changing access closes this database's query sessions, rolls back open transactions and stops exports."
                )
            )
        } else {
            message
        };
        let prompt = window.prompt(
            PromptLevel::Warning,
            t("Database access for Agent"),
            Some(&message),
            &[
                t("Cancel"),
                t("Revoke"),
                t("Metadata only"),
                t("Include data"),
            ],
            cx,
        );
        cx.spawn(async move |this, cx| {
            let grant = match prompt.await {
                Ok(1) => Grant::None,
                Ok(2) => Grant::Metadata,
                Ok(3) => Grant::Data,
                _ => return,
            };
            if grant == previous.grant() {
                return;
            }
            this.update(cx, |this, cx| {
                if this.active_generation(source.id) == generation
                    && previous.active()
                    && let Some(connection) = this.active_connection_mut(source.id)
                    && connection.session.id == previous.id
                {
                    previous.close();
                    connection.columns.clear();
                    connection.revision = Uuid::new_v4();
                    connection.session = previous.renew(grant);
                    this.results.retain(|entry| entry.session.active());
                    this.catalogs.remove(&previous.id);
                    this.cancel_branch_load(&source);
                    this.clear_targets(source.id, Some(&source.database));
                    this.clear_children(&source);
                    this.refresh = None;
                    this.status = None;
                    cx.notify();
                }
            })
            .log_err();
        })
        .detach();
    }

    pub(super) fn attach(
        panel: Entity<Self>,
        source: &Source,
        op: &Operation,
        page: Option<&Page>,
        window: &mut Window,
        cx: &mut App,
    ) {
        if matches!(
            op,
            Operation::Search { .. }
                | Operation::TableDesign(_)
                | Operation::Routine(_)
                | Operation::RoutineUses(_)
                | Operation::RoutineSignature { .. }
                | Operation::CallRoutine(_)
        ) {
            return;
        }
        let state = panel.read(cx);
        let Some(workspace) = state.workspace.upgrade() else {
            return;
        };
        let Ok((session, _)) = state.session(source) else {
            if page.is_none() && matches!(op, Operation::Query(_)) {
                drop(window.prompt(
                    PromptLevel::Info,
                    t("Select this database in the Database panel and share data access with Agent first"),
                    Some(&connection_target(source)),
                    &[t("OK")],
                    cx,
                ));
            }
            return;
        };
        if source.production
            || session.grant() == Grant::None
            || ((page.is_some()
                || matches!(op, Operation::Query(_))
                || source.engine == Engine::Redis)
                && session.grant() != Grant::Data)
        {
            drop(window.prompt(
                PromptLevel::Info,
                t("Share access in the Database panel first"),
                None,
                &[t("OK")],
                cx,
            ));
            return;
        }
        let mut reference = json!({"source_id":agent_id(&session),"engine":source.engine.label(),"session_id":session.id});
        match op {
            Operation::Describe(name) | Operation::Browse { object: name, .. } => {
                reference["object"] = json!(name)
            }
            Operation::Query(query) if page.is_none() => {
                if query.chars().nth(MAX_AGENT_QUERY_CHARS).is_some() {
                    drop(window.prompt(
                        PromptLevel::Info,
                        t("Select up to 2048 characters to add to Agent"),
                        None,
                        &[t("OK")],
                        cx,
                    ));
                    return;
                }
                if query.trim().is_empty() {
                    return;
                }
                reference["draft"] = json!(query)
            }
            _ => {}
        }
        if let Some(page) = page {
            reference["result"] = page.agent_summary(true);
        }
        let text = format!("\n@database {}\n", reference);
        let prompt = window.prompt(
            PromptLevel::Warning,
            t("Preview context for your model provider"),
            Some(&format!("{}\n{text}", connection_target(source))),
            &[t("Cancel"), t("Add to draft")],
            cx,
        );
        window
            .spawn(cx, async move |cx| {
                if prompt.await != Ok(1) || !session.active() {
                    return;
                }
                cx.update(|window, cx| {
                    if !panel
                        .read(cx)
                        .session(session.source())
                        .is_ok_and(|(current, _)| current.id == session.id)
                    {
                        return;
                    }
                    let conversation = workspace
                        .read(cx)
                        .panel::<AgentPanel>(cx)
                        .and_then(|agent| agent.read(cx).active_conversation_view().cloned());
                    if let Some(conversation) = conversation
                        && conversation.read(cx).as_native_thread(cx).is_some()
                    {
                        workspace.update(cx, |workspace, cx| {
                            workspace.focus_panel::<AgentPanel>(window, cx);
                        });
                        if conversation
                            .update(cx, |conversation, cx| {
                                conversation.insert_database_reference(&text, window, cx)
                            })
                            .is_ok()
                        {
                            return;
                        }
                    }
                    drop(window.prompt(
                        PromptLevel::Info,
                        t("Open an editable native Agent thread first"),
                        None,
                        &[t("OK")],
                        cx,
                    ));
                })
                .log_err();
            })
            .detach();
    }
}
