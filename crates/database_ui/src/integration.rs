use super::*;
use agent_ui::resources::{self, Call, Group, Target};
use gpui::{AnyWindowHandle, EntityId};
use serde_json::{Value, json};
use std::sync::Arc;

pub(super) const MAX_AGENT_QUERY_CHARS: usize = 2048;

pub(super) struct CachedPage {
    reference: Uuid,
    thread: EntityId,
    session: Uuid,
    operation: Operation,
    page: Arc<Page>,
}

pub(super) struct Share {
    grant: resources::Grant,
    pub(super) session: Session,
    pub(super) target: Target,
    #[cfg(feature = "test-support")]
    audit: Option<std::path::PathBuf>,
}

impl Share {
    pub(super) fn reference(&self) -> Uuid {
        self.grant.reference()
    }

    pub(super) fn current(&self) -> bool {
        self.grant.active() && self.session.target_is_current()
    }
}

impl Drop for Share {
    fn drop(&mut self) {
        self.session.close();
    }
}

// Existing deny rules match the former operation name and the exact local
// database identifier. Neither the panel ID nor the branch ID leaves the IDE.
pub(super) fn policy_input(source: &Source, parent: Uuid, operation: &str) -> String {
    let id = if matches!(source.engine, Engine::Mysql | Engine::Mariadb) {
        parent
    } else {
        source.id
    };
    format!("{operation} {id}")
}

#[derive(Clone)]
pub(super) struct Approval {
    policy: String,
    pub(super) call: Call,
    pub(super) recipient: String,
    #[cfg(feature = "test-support")]
    pub(super) audit: Option<std::path::PathBuf>,
}

impl Approval {
    pub(super) fn validate(&self, session: &Session, cx: &App) -> Result<()> {
        self.call
            .check_policy(std::slice::from_ref(&self.policy), cx)?;
        ensure!(session.target_is_current(), "revoked");
        Ok(())
    }
}

impl DatabasePanel {
    pub(super) fn prune_revoked_access(&mut self) {
        let previous = self.shares.len();
        self.shares
            .retain(|share| share.grant.active() && share.session.active());
        if self.shares.len() != previous {
            self.prune_pages();
        }
    }

    pub(super) fn revoke_source(&mut self, id: Uuid) {
        self.shares.retain(|share| share.session.source().id != id);
        self.prune_pages();
    }

    fn prune_pages(&mut self) {
        self.results.retain(|entry| {
            self.shares.iter().any(|share| {
                share.grant.active()
                    && share.reference() == entry.reference
                    && share.session.id == entry.session
            })
        });
    }

    pub(super) fn share_for(&self, source: &Source, thread: EntityId) -> Option<&Share> {
        self.shares.iter().find(|share| {
            share.grant.thread_id() == thread && share.session.source() == source && share.current()
        })
    }

    pub(super) fn shared_access(&self, source: &Source, cx: &App) -> Grant {
        if self.shares.is_empty() {
            return Grant::None;
        }
        self.workspace
            .upgrade()
            .and_then(|workspace| agent_ui::resource_target(&workspace, cx).ok())
            .and_then(|target| self.share_for(source, target.thread_id()))
            .map_or(Grant::None, |share| share.session.grant())
    }

    pub(super) fn grant(&mut self, source: Source, window: &mut Window, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        match agent_ui::resource_target(&workspace, cx) {
            Ok(target) => self.review_access(source, target, window, cx),
            Err(error) => {
                self.error(&error.to_string());
                cx.notify();
            }
        }
    }

    pub(super) fn review_access(
        &mut self,
        source: Source,
        target: Target,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if source.production || source.lists_databases() {
            return;
        }
        let generation = self.active_generation(source.id);
        let Ok((parent, _)) = self.session(&source) else {
            return;
        };
        if !parent.target_is_current() || !target.is_current(cx) {
            self.error(t("Data source changed or disconnected"));
            cx.notify();
            return;
        }
        let previous = self
            .share_for(&source, target.thread_id())
            .map(Share::reference);
        let message = format!(
            "{} → {}\n{} · {}\n\n{}",
            connection_target(&source),
            target.recipient(),
            source.engine.label(),
            if source.read_only {
                t("Read-only")
            } else {
                t("Data change")
            },
            t(
                "Only this conversation can use this share. Metadata or samples may be sent to the model provider. Changes require separate approval."
            )
        );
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
        let window = window.window_handle();
        cx.spawn(async move |this, cx| {
            let access = match prompt.await {
                Ok(1) => Grant::None,
                Ok(2) => Grant::Metadata,
                Ok(3) => Grant::Data,
                _ => return,
            };
            this.update(cx, |this, cx| {
                let current = this
                    .share_for(&source, target.thread_id())
                    .map(Share::reference);
                if generation != this.active_generation(source.id)
                    || !parent.target_is_current()
                    || !this
                        .session(&source)
                        .is_ok_and(|(active, _)| active.id == parent.id)
                    || previous != current
                    || !target.is_current(cx)
                    || this
                        .set_access(&target, &parent, access, window, cx)
                        .is_err()
                {
                    this.error(t(
                        "The database or conversation changed. Review access again.",
                    ));
                } else {
                    this.status = None;
                }
                cx.notify();
            })
            .log_err();
        })
        .detach();
    }

    fn set_access(
        &mut self,
        target: &Target,
        parent: &Session,
        access: Grant,
        window: AnyWindowHandle,
        cx: &mut Context<Self>,
    ) -> Result<Option<Uuid>> {
        let source = parent.source();
        let generation = self.active_generation(source.id);
        let workspace = self.workspace.upgrade().context("revoked")?;
        ensure!(
            target.is_current(cx)
                && workspace.entity_id() == target.workspace_id()
                && workspace.read(cx).project().entity_id() == target.project_id()
                && self.session(source)?.0.id == parent.id,
            "revoked"
        );

        // Dropping just this child's grant leaves the IDE console, transactions and
        // other explicitly shared conversations independent.
        self.shares.retain(|share| {
            share.grant.active()
                && share.session.active()
                && (share.grant.thread_id() != target.thread_id()
                    || share.session.source().id != source.id)
        });
        self.prune_pages();
        if access == Grant::None {
            return Ok(None);
        }
        let session = parent.share(access)?;
        let panel = cx.weak_entity();
        let valid = {
            let panel = panel.clone();
            let session = session.clone();
            let parent_id = parent.id;
            move |cx: &App| {
                let Some(panel) = panel.upgrade() else {
                    return false;
                };
                let panel = panel.read(cx);
                session.target_is_current()
                    && panel.active_generation(session.source().id) == generation
                    && panel
                        .session(session.source())
                        .is_ok_and(|(current, _)| current.id == parent_id)
            }
        };
        let mut description = format!(
            "{} · {}",
            source.engine.label(),
            if access == Grant::Data {
                t("Agent access · Includes data")
            } else {
                t("Metadata only")
            },
        );
        if source.read_only {
            description.push_str(" · ");
            description.push_str(t("Read-only"));
        }
        let label = if resources::safe(&source.name) {
            source.name.clone()
        } else {
            source.engine.label().to_owned()
        };
        let grant = target.share(
            Group::Database,
            label,
            description,
            valid,
            move |call, cx| {
                let panel = panel.clone();
                cx.spawn(async move |cx| {
                    let panel = panel.upgrade().context("revoked")?;
                    let task = window.update(cx, |_, window, cx| {
                        run_tool(panel, call.clone(), window, cx)
                    })??;
                    let result = futures::select_biased! {
                        _ = call.cancelled().fuse() => Err(anyhow!("revoked")),
                        result = task.fuse() => result,
                    };
                    result.map_err(|error| match error.to_string().as_str() {
                        "Database session closed" => anyhow!("revoked"),
                        "Database access not granted" | "This data source is read-only" => {
                            anyhow!("restricted")
                        }
                        "Use the correct database operation" => anyhow!("invalid_arguments"),
                        "Too many active database requests" => anyhow!("busy"),
                        "Database timed out. Server work may continue" => anyhow!("timeout"),
                        _ => error,
                    })
                })
            },
            cx,
        )?;
        grant.before_approval({
            let session = session.clone();
            move |call, _| {
                if session.grant() != Grant::Metadata {
                    return Ok(());
                }
                let operation = match call.action.as_str() {
                    "browse" | "request_change" => return Err(anyhow!("restricted")),
                    "catalog" | "describe" if session.source().engine == Engine::Redis => {
                        return Err(anyhow!("restricted"));
                    }
                    "query" => Operation::Query(
                        call.arguments["text"]
                            .as_str()
                            .context("invalid_arguments")?
                            .to_owned(),
                    ),
                    _ => return Ok(()),
                };
                ensure!(
                    matches!(
                        session.source().risk(&operation),
                        Ok(database_core::Risk::Metadata)
                    ),
                    "restricted"
                );
                Ok(())
            }
        })?;
        let reference = grant.reference();
        self.shares.push(Share {
            grant,
            session,
            target: target.clone(),
            #[cfg(feature = "test-support")]
            audit: None,
        });
        Ok(Some(reference))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    object: Option<String>,
    text: Option<String>,
    filter: Option<String>,
    #[serde(default)]
    cursor: u64,
    #[serde(default)]
    show: bool,
    result_id: Option<String>,
}

fn run_tool(
    panel: Entity<DatabasePanel>,
    call: Call,
    window: &mut Window,
    cx: &mut App,
) -> Result<Task<Result<Value>>> {
    call.validate(cx)?;
    let state = panel.read(cx);
    let share = state
        .shares
        .iter()
        .find(|share| {
            share.grant.thread_id() == call.thread
                && share.reference() == call.reference
                && share.current()
        })
        .context("revoked")?;
    let session = share.session.for_call(call.is_live())?;
    let source = session.source().clone();
    let (parent, credential) = state.session(&source)?;
    let operation_name = match call.action.as_str() {
        "catalog" => "Catalog",
        "describe" => "Describe",
        "browse" => "Browse",
        "query" => "Query",
        "open_console" => "OpenConsole",
        "read_result" => "ReadResult",
        "request_change" => "RequestChange",
        _ => return Err(anyhow!("unsupported")),
    };
    let approval = Approval {
        call: call.clone(),
        policy: policy_input(&source, parent.id, operation_name),
        recipient: share.target.recipient(),
        #[cfg(feature = "test-support")]
        audit: share.audit.clone(),
    };
    approval.validate(&session, cx)?;
    let args: Arguments =
        serde_json::from_value(call.arguments.clone()).map_err(|_| anyhow!("invalid_arguments"))?;
    let change = call.action == "request_change";
    let operation = match call.action.as_str() {
        "catalog" => Operation::Catalog {
            filter: args.filter.unwrap_or_default(),
            cursor: args.cursor,
        },
        "describe" => Operation::Describe(args.object.context("invalid_arguments")?),
        "browse" => Operation::Browse {
            object: args.object.context("invalid_arguments")?,
            offset: args.cursor,
        },
        "query" | "request_change" => Operation::Query(args.text.context("invalid_arguments")?),
        "open_console" => {
            let text = args.text.unwrap_or_default();
            ensure!(
                text.len() <= database_core::MAX_CELL && !text.contains('\0'),
                "invalid_arguments"
            );
            call.mark_dispatched();
            console::open(panel, source, Operation::Query(text), None, window, cx);
            return Ok(Task::ready(Ok(json!({"draft": true, "executed": false}))));
        }
        "read_result" => {
            let result = Uuid::parse_str(&args.result_id.context("invalid_arguments")?)
                .map_err(|_| anyhow!("invalid_arguments"))?;
            let entry = state
                .results
                .iter()
                .find(|entry| {
                    entry.thread == call.thread
                        && entry.session == session.id
                        && entry.reference == call.reference
                        && entry.page.result_id == Some(result)
                })
                .context("stale")?;
            let offset = usize::try_from(args.cursor).map_err(|_| anyhow!("invalid_arguments"))?;
            ensure!(
                offset == 0 || offset < entry.page.rows.len(),
                "invalid_arguments"
            );
            let operation = entry.operation.clone();
            let page = entry.page.clone();
            return Ok(deliver(
                panel, session, approval, operation, page, offset, args.show, window, cx,
            ));
        }
        _ => return Err(anyhow!("unsupported")),
    };
    let actor = Actor::Agent {
        thread: call.thread.as_u64(),
        call: call.id,
    };
    let task = DatabasePanel::dispatch_request(
        session.clone(),
        credential,
        None,
        operation.clone(),
        actor,
        change,
        None,
        Some(Review::Resource(approval.clone())),
        window,
        cx,
    );
    Ok(window.spawn(cx, async move |cx| {
        let page = task.await?;
        let reply = cx.update(|window, cx| {
            approval.validate(&session, cx)?;
            if change {
                if matches!(source.risk(&operation), Ok(database_core::Risk::Schema)) {
                    panel.update(cx, |state, cx| {
                        state.invalidate_metadata(&source);
                        state.clear_children(&source);
                        cx.notify();
                    });
                }
                let status = json!({"applied": true, "affected": page.affected, "request_id": page.result_id});
                if args.show {
                    console::open_shared_result(panel, source, operation, page,approval.call.reference, window, cx);
                }
                return Ok(Task::ready(Ok(status)));
            }
            anyhow::Ok(deliver(panel, session, approval, operation, Arc::new(page), 0, args.show, window, cx))
        })??;
        reply.await
    }))
}

fn deliver(
    panel: Entity<DatabasePanel>,
    session: Session,
    approval: Approval,
    operation: Operation,
    page: Arc<Page>,
    offset: usize,
    show: bool,
    window: &mut Window,
    cx: &mut App,
) -> Task<Result<Value>> {
    let source = session.source();
    let structure = matches!(operation, Operation::Catalog { .. })
        || source.engine.is_sql() && matches!(operation, Operation::Describe(_));
    let data = session.grant() == Grant::Data;
    let summary = page.agent_page(structure || data, offset);
    // Expressions, aliases, views and document payloads lack a reliable field lineage.
    let verified_table =
        matches!(operation, Operation::Browse { .. }) && source.engine.is_sql() && page.editable;
    let prompt = (data && !structure && !verified_table && !page.rows.is_empty()).then(|| {
        let preview = format!(
            "{} · {} → {}\n{summary}",
            connection_target(source),
            source.engine.label(),
            approval.recipient
        );
        window.prompt(
            PromptLevel::Warning,
            t("Preview context for your model provider"),
            Some(&preview),
            &[t("Cancel"), t("Share this sample")],
            cx,
        )
    });
    window.spawn(cx, async move |cx| {
        if let Some(prompt) = prompt {
            ensure!(prompt.await == Ok(1), "denied");
        }
        cx.update(|window, cx| {
            approval.validate(&session, cx)?;
            if show {
                console::open_shared_result(
                    panel.clone(),
                    session.source().clone(),
                    operation.clone(),
                    (*page).clone(),
                    approval.call.reference,
                    window,
                    cx,
                );
            }
            let call = &approval.call;
            call.set_location({
                let panel = panel.downgrade();
                let stored = Arc::downgrade(&page);
                let reference = call.reference;
                let thread = call.thread;
                move |window, cx| {
                    let panel = panel.upgrade().context("stale")?;
                    let page = stored.upgrade().context("stale")?;
                    let state = panel.read(cx);
                    let share = state
                        .shares
                        .iter()
                        .find(|item| {
                            item.current()
                                && item.reference() == reference
                                && item.grant.thread_id() == thread
                        })
                        .context("revoked")?;
                    let entry = state
                        .results
                        .iter()
                        .find(|item| {
                            item.reference == reference
                                && item.thread == thread
                                && item.session == share.session.id
                                && Arc::ptr_eq(&item.page, &page)
                        })
                        .context("stale")?;
                    let source = share.session.source().clone();
                    let operation = entry.operation.clone();
                    console::open_shared_result(
                        panel,
                        source,
                        operation,
                        (*page).clone(),
                        reference,
                        window,
                        cx,
                    );
                    Ok(())
                }
            });
            if call.action != "read_result" {
                panel.update(cx, |panel, _| {
                    panel.results.truncate(7);
                    panel.results.push_front(CachedPage {
                        reference: call.reference,
                        session: session.id,
                        thread: call.thread,
                        operation,
                        page,
                    });
                });
            }
            anyhow::Ok(summary)
        })?
    })
}

#[cfg(feature = "test-support")]
pub fn share_sqlite_fixture(
    workspace: &Entity<Workspace>,
    target: &Target,
    file: &std::path::Path,
    window: &mut Window,
    cx: &mut App,
) -> Result<(Entity<DatabasePanel>, Uuid)> {
    let source = Source {
        id: Uuid::new_v4(),
        name: "SQLite fixture".into(),
        engine: Engine::Sqlite,
        route: Default::default(),
        database: file.to_str().context("Invalid fixture path")?.into(),
        host: String::new(),
        port: 0,
        user: String::new(),
        tls: false.into(),
        ca_cert: String::new(),
        read_only: true,
        production: false,
    };
    let parent = Session::new(source.clone(), Grant::None);
    let fs = workspace.read(cx).project().read(cx).fs().clone();
    let panel = cx.new(|cx| {
        DatabasePanel::new(
            workspace.downgrade(),
            WeakEntity::new_invalid(),
            String::new(),
            fs,
            cx,
        )
    });
    let reference = panel.update(cx, |state, cx| {
        state.sources.push(Saved {
            source: source.clone(),
            credential: false,
            group: String::new(),
        });
        state.connections.insert(
            source.id,
            Connection {
                session: parent.clone(),
                columns: Default::default(),
                revision: Uuid::new_v4(),
                page: Page::default(),
                filter: String::new(),
            },
        );
        let reference = state
            .set_access(target, &parent, Grant::Metadata, window.window_handle(), cx)?
            .context("Missing fixture grant")?;
        let share = state.shares.last_mut().context("Missing fixture")?;
        share.audit = Some(file.with_extension("audit.log"));
        anyhow::Ok(reference)
    })?;
    Ok((panel, reference))
}
