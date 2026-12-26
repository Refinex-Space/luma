use super::{
    Connection, NativeProvider,
    codex::{self, Account, string},
    permissions::{NativePermissionMode, NativePermissions},
    runtime::Command,
    wire::{Rejection, Wire},
};
use acp_thread::{AcpThread, SubmissionId};
use agent_client_protocol::v2::schema as acp;
use anyhow::{Context as _, Result, anyhow, ensure};
use futures::channel::oneshot;
use gpui::{App, Entity, Task, WeakEntity};
use serde_json::{Value, json};
use std::path::Path;

const PAGE_SIZE: usize = 12;

pub struct Access {
    thread: WeakEntity<AcpThread>,
    submission: Option<SubmissionId>,
    pub identity_epoch: u64,
    pub idle: bool,
    pub history: bool,
    pub read_only: bool,
}

impl Access {
    pub fn for_thread(thread: &Entity<AcpThread>, cx: &App) -> Option<Self> {
        let identity_epoch = super::auth::identity_epoch();
        let permissions = NativePermissions::for_thread(thread, cx)?;
        let current = thread.read(cx);
        let connection = current.connection().clone().downcast::<Connection>()?;
        let sessions = connection.sessions.borrow();
        let session = sessions.get(current.session_id())?;
        if !identity_epoch.is_multiple_of(2)
            || !session.config.supports("session-operations")
            || session.commands.is_closed()
            || session.trust.revoked.is_closed()
            || current.is_observation_closed()
        {
            return None;
        }
        Some(Self {
            thread: thread.downgrade(),
            submission: current.latest_submission_id(),
            identity_epoch,
            idle: permissions.is_idle(),
            history: session.config.supports("account-history"),
            read_only: permissions.selected() == NativePermissionMode::ReadOnly
                && session
                    .facts
                    .as_ref()
                    .is_some_and(|reader| reader.with(|state| state.read_only_verified)),
        })
    }

    pub fn validate(&self, cx: &mut App) -> Result<()> {
        let message = ui::t("The session changed. Open session details again.");
        let thread = self.thread.upgrade().context(message)?;
        let access = Self::for_thread(&thread, cx).context(message)?;
        ensure!(
            self.idle
                && access.idle
                && self.identity_epoch == access.identity_epoch
                && self.submission == access.submission
                && self.read_only == access.read_only
                && self.history == access.history,
            message
        );
        let current = thread.read(cx);
        let connection = current
            .connection()
            .clone()
            .downcast::<Connection>()
            .context(message)?;
        let sessions = connection.sessions.borrow();
        let session = sessions.get(current.session_id()).context(message)?;
        session.check(cx)
    }

    pub fn request(&self, request: Request, cx: &mut App) -> Result<Task<Result<Outcome>>> {
        self.validate(cx)?;
        let thread = self.thread.upgrade().context("Closed session")?;
        let current = thread.read(cx);
        let connection = current
            .connection()
            .clone()
            .downcast::<Connection>()
            .context("Closed session")?;
        let sessions = connection.sessions.borrow();
        let session = sessions
            .get(current.session_id())
            .context("Closed session")?;
        if let Request::Rename { entry, .. } | Request::ToggleArchive(entry) = &request {
            let target = entry.session_id()?;
            ensure!(
                target == *current.session_id()
                    || (!sessions.contains_key(&target)
                        && !connection.opening.borrow().contains(&target)),
                "Close the other session before changing it"
            );
        }
        let (reply, response) = oneshot::channel();
        session
            .commands
            .try_send(Command::Operations { request, reply })
            .map_err(|_| anyhow!("Native runtime is busy or disconnected"))?;
        let trust = session.trust.clone();
        let thread = self.thread.clone();
        Ok(cx.spawn(async move |cx| {
            let result = response
                .await
                .context("Session closed before acknowledgement")??;
            cx.update(|cx| trust.check(cx))?;
            if let Outcome::Renamed(entry) = &result
                && entry.current
                && let Some(name) = &entry.name
            {
                thread.update(cx, |thread, cx| {
                    thread
                        .update_session_info(acp::SessionInfoUpdate::new().title(name.clone()), cx);
                })?;
            }
            Ok(result)
        }))
    }
}

#[derive(Clone)]
pub struct Entry {
    id: String,
    pub current: bool,
    pub archived: bool,
    pub idle: bool,
    pub name: Option<String>,
    pub preview: String,
}

impl Entry {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn session_id(&self) -> Result<acp::SessionId> {
        NativeProvider::Codex.session_key(&self.id)
    }

    pub fn title(&self) -> &str {
        self.name.as_deref().unwrap_or_else(|| {
            if self.preview.is_empty() {
                &self.id
            } else {
                &self.preview
            }
        })
    }
}

#[derive(Clone)]
pub struct Rollback {
    thread: String,
    turn: String,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Goal {
    pub objective: String,
    status: String,
    pub tokens_used: u64,
    pub token_budget: Option<u64>,
    updated_at: i64,
}

impl Goal {
    pub fn status_label(&self) -> &'static str {
        match self.status.as_str() {
            "active" => ui::t("Active"),
            "paused" => ui::t("Paused"),
            "blocked" => ui::t("Blocked"),
            "usageLimited" => ui::t("Usage limit reached"),
            "budgetLimited" => ui::t("Goal budget reached"),
            "complete" => ui::t("Completed"),
            _ => ui::t("Unknown status"),
        }
    }
}

pub struct Server {
    pub name: String,
    pub status: &'static str,
    pub auth: Option<&'static str>,
    pub tools: Vec<String>,
    pub discovery_failed: bool,
}

pub struct Plugin {
    pub name: String,
    pub version: Option<String>,
    pub enabled: bool,
}

#[derive(Clone)]
pub struct Cursor {
    value: String,
    page: usize,
}

#[derive(Clone)]
pub enum Request {
    History {
        archived: bool,
        cursor: Option<Cursor>,
    },
    Preview(Entry),
    Rename {
        entry: Entry,
        name: String,
    },
    ToggleArchive(Entry),
    RevertLast(Rollback),
    Goal,
    SavePausedGoal {
        previous: Option<Goal>,
        objective: String,
    },
    ClearGoal(Goal),
    Servers(Option<Cursor>),
    Plugins,
}

pub enum Outcome {
    History {
        archived: bool,
        entries: Vec<Entry>,
        next: Option<Cursor>,
    },
    Preview {
        entry: Entry,
        messages: Vec<(bool, String)>,
        rollback: Option<Rollback>,
    },
    Renamed(Entry),
    ArchiveChanged(Entry),
    Reverted,
    Unconfirmed,
    Goal(Option<Goal>),
    Servers {
        servers: Vec<Server>,
        next: Option<Cursor>,
    },
    Plugins {
        plugins: Vec<Plugin>,
        incomplete: bool,
    },
}

impl Outcome {
    pub(super) fn requires_reload(&self) -> bool {
        matches!(self, Self::Reverted | Self::Unconfirmed)
            || matches!(self, Self::ArchiveChanged(entry) if entry.current)
    }
}

fn excerpt(text: &str, limit: usize) -> String {
    let mut characters = text.chars().map(|character| {
        if character.is_control()
            || matches!(character, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        {
            ' '
        } else {
            character
        }
    });
    let mut result: String = characters.by_ref().take(limit).collect();
    if characters.next().is_some() {
        result.push('…');
    }
    result
}

fn entry(thread: &Value, cwd: &Path, session: &str, archived: bool) -> Result<Entry> {
    let id = codex::verify_thread(thread, None, cwd)?;
    NativeProvider::Codex.session_key(&id)?;
    let name = thread["name"]
        .as_str()
        .filter(|value| !value.is_empty())
        .map(|value| excerpt(value, 256));
    Ok(Entry {
        current: id == session,
        archived,
        idle: matches!(
            thread["status"]["type"].as_str(),
            Some("idle" | "notLoaded")
        ),
        id,
        name,
        preview: excerpt(thread["preview"].as_str().unwrap_or_default(), 512),
    })
}

fn page(data: &Value, previous: Option<&Cursor>) -> Result<Option<Cursor>> {
    let cursor = match data.get("nextCursor") {
        None | Some(Value::Null) => return Ok(None),
        Some(value) => value.as_str().context("Invalid page cursor")?,
    };
    let page = previous.map_or(1, |cursor| cursor.page + 1);
    ensure!(
        page <= 1024
            && !cursor.is_empty()
            && cursor.len() <= 8192
            && previous.is_none_or(|previous| previous.value != cursor),
        "Invalid page cursor"
    );
    Ok(Some(Cursor {
        value: cursor.to_owned(),
        page,
    }))
}

fn history_query(cwd: &Path, archived: bool) -> Value {
    json!({
        "currentAccountOnly":true,"cwd":cwd,"modelProviders":["openai"],
        "archived":archived,"limit":PAGE_SIZE,"sortKey":"updated_at","sortDirection":"desc"
    })
}

fn require_history(account: &Account) -> Result<()> {
    ensure!(
        account.is_chatgpt(),
        ui::t("Codex cannot verify ownership of API key history.")
    );
    Ok(())
}

async fn check_account(wire: &mut Wire, account: &Account) -> Result<()> {
    ensure!(
        codex::account(wire).await?.identity_matches(account),
        ui::t("The Codex account changed. Reopen the session.")
    );
    Ok(())
}

async fn lookup(
    wire: &mut Wire,
    id: &str,
    cwd: &Path,
    account: &Account,
    archived: bool,
) -> Result<Value> {
    require_history(account)?;
    NativeProvider::Codex.session_key(id)?;
    // thread/read and the mutation endpoints accept any ID visible in the
    // shared home. Only thread/list restricts the lookup to this account.
    let mut params = history_query(cwd, archived);
    params["includedThreadIds"] = json!([id]);
    let mut response = wire.call("thread/list", params).await?;
    let [thread] = response["data"]
        .as_array_mut()
        .context("Invalid thread list")?
        .as_mut_slice()
    else {
        anyhow::bail!("Codex could not verify this session for the current account and project")
    };
    codex::verify_thread(thread, Some(id), cwd)?;
    check_account(wire, account).await?;
    Ok(thread.take())
}

pub(super) async fn verify_owner(
    wire: &mut Wire,
    session: &str,
    cwd: &Path,
    account: &Account,
) -> Result<()> {
    lookup(wire, session, cwd, account, false).await?;
    Ok(())
}

async fn latest_turn(wire: &mut Wire, id: &str) -> Result<Option<Value>> {
    let mut response = wire.call(
        "thread/turns/list",
        json!({"threadId":id,"sortDirection":"desc","limit":1,"itemsView":"summary","deferImages":true})
    ).await?;
    let data = response["data"]
        .as_array_mut()
        .context("Invalid turn page")?;
    ensure!(data.len() <= 1, "Unexpected turn page size");
    Ok(data.pop())
}

fn visible_messages(turn: &Value) -> Vec<(bool, String)> {
    turn["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let (user, text) = match item["type"].as_str()? {
                "userMessage" => (
                    true,
                    item["content"]
                        .as_array()?
                        .iter()
                        .find(|part| part["type"] == "text")?["text"]
                        .as_str()?,
                ),
                "agentMessage" => (false, item["text"].as_str()?),
                _ => return None,
            };
            Some((user, excerpt(text, 512)))
        })
        .take(8)
        .collect()
}

fn terminal_turn(turn: &Value) -> Option<&str> {
    matches!(
        turn["status"].as_str(),
        Some("completed" | "interrupted" | "failed")
    )
    .then(|| {
        turn["id"]
            .as_str()
            .filter(|id| !id.is_empty() && id.len() <= 256)
    })?
}

async fn preview(
    wire: &mut Wire,
    session: &str,
    cwd: &Path,
    account: &Account,
    selected: &Entry,
) -> Result<Outcome> {
    let id = &selected.id;
    let stored = lookup(wire, id, cwd, account, selected.archived).await?;
    let metadata = wire
        .call("thread/read", json!({"threadId":id,"includeTurns":false}))
        .await;
    let thread = match metadata {
        Ok(mut response) => response["thread"].take(),
        Err(error) if error.is::<Rejection>() && selected.archived => stored,
        Err(error) => return Err(error),
    };
    codex::verify_thread(&thread, Some(id), cwd)?;
    let entry = entry(&thread, cwd, session, selected.archived)?;
    let mut messages = Vec::new();
    let mut rollback = None;
    if !entry.archived {
        match latest_turn(wire, id).await {
            Ok(Some(turn)) => {
                messages = visible_messages(&turn);
                if entry.current
                    && entry.idle
                    && thread["historyMode"] == "paginated"
                    && let Some(turn) = terminal_turn(&turn)
                {
                    rollback = Some(Rollback {
                        thread: id.clone(),
                        turn: turn.to_owned(),
                    });
                }
            }
            Ok(None) => {}
            Err(error) if error.is::<Rejection>() => {}
            Err(error) => return Err(error),
        }
    }
    Ok(Outcome::Preview {
        entry,
        messages,
        rollback,
    })
}

fn read_goal(response: &Value, session: &str) -> Result<Option<Goal>> {
    let goal = response.get("goal").context("Missing goal")?;
    if goal.is_null() {
        return Ok(None);
    }
    ensure!(goal["threadId"] == session, "Mismatched goal thread");
    let objective = string(goal, "objective")?;
    ensure!(objective.len() <= 16_384, "Goal exceeds the display limit");
    Ok(Some(Goal {
        objective,
        status: string(goal, "status")?,
        tokens_used: goal["tokensUsed"].as_u64().context("Missing goal usage")?,
        token_budget: goal["tokenBudget"].as_u64(),
        updated_at: goal["updatedAt"]
            .as_i64()
            .context("Missing goal revision")?,
    }))
}

async fn goal(wire: &mut Wire, session: &str) -> Result<Option<Goal>> {
    read_goal(
        &wire
            .call("thread/goal/get", json!({"threadId":session}))
            .await?,
        session,
    )
}

fn servers(response: &Value, previous: Option<&Cursor>) -> Result<Outcome> {
    let mut servers = Vec::new();
    for data in response["data"]
        .as_array()
        .context("Missing MCP inventory")?
    {
        ensure!(servers.len() < PAGE_SIZE, "Unexpected MCP page size");
        let tools = data["tools"].as_object().context("Missing MCP catalog")?;
        ensure!(tools.len() <= 4096, "MCP catalog exceeds the display limit");
        servers.push(Server {
            name: excerpt(&string(data, "name")?, 128),
            status: match data["runtimeStatus"].as_str() {
                Some("notStarted") => ui::t("Not connected"),
                Some("starting") => ui::t("Connecting…"),
                Some("connected") => ui::t("Connected"),
                Some("authenticationRequired") => ui::t("Sign-in required"),
                Some("failed") => ui::t("Failed"),
                Some("cancelled") => ui::t("Cancelled"),
                Some("disabled") => ui::t("Disabled"),
                _ => ui::t("Unknown status"),
            },
            auth: match data["authStatus"].as_str() {
                Some("oAuth") => Some("OAuth"),
                Some("bearerToken") => Some("Bearer"),
                Some("notLoggedIn") => Some(ui::t("Signed out")),
                _ => None,
            },
            tools: tools.keys().map(|name| excerpt(name, 160)).collect(),
            discovery_failed: !data["toolsError"].is_null(),
        });
    }
    Ok(Outcome::Servers {
        servers,
        next: page(response, previous)?,
    })
}

fn plugins(response: &Value) -> Result<Outcome> {
    let mut plugins = Vec::new();
    for market in response["marketplaces"]
        .as_array()
        .context("Missing marketplaces")?
    {
        for data in market["plugins"].as_array().context("Missing plugins")? {
            if data["installed"] != true {
                continue;
            }
            ensure!(plugins.len() < 512, "Plugin list exceeds the display limit");
            plugins.push(Plugin {
                name: excerpt(&string(data, "name")?, 128),
                version: data["localVersion"]
                    .as_str()
                    .map(|version| excerpt(version, 64)),
                enabled: data["enabled"].as_bool().context("Missing plugin state")?,
            });
        }
    }
    let incomplete = response["marketplaceLoadErrors"]
        .as_array()
        .is_some_and(|errors| !errors.is_empty());
    Ok(Outcome::Plugins {
        plugins,
        incomplete,
    })
}

async fn mutate(
    wire: &mut Wire,
    account: &Account,
    method: &'static str,
    params: Value,
    confirm: impl FnOnce(&Value) -> Result<Outcome>,
) -> Result<Outcome> {
    check_account(wire, account).await?;
    // A transport error or malformed receipt after a write is ambiguous.
    // Retire the driver instead of letting the UI retry against stale history.
    let response = match wire.call(method, params).await {
        Ok(response) => response,
        Err(error) if error.is::<Rejection>() => return Err(error),
        Err(_) => return Ok(Outcome::Unconfirmed),
    };
    if !response.is_object() || check_account(wire, account).await.is_err() {
        return Ok(Outcome::Unconfirmed);
    }
    Ok(confirm(&response).unwrap_or(Outcome::Unconfirmed))
}

pub(super) async fn execute(
    wire: &mut Wire,
    session: &str,
    cwd: &Path,
    request: Request,
    account: &Account,
) -> Result<Outcome> {
    let result = match request {
        Request::History { archived, cursor } => {
            require_history(account)?;
            let mut params = history_query(cwd, archived);
            params["cursor"] = json!(cursor.as_ref().map(|cursor| &cursor.value));
            let response = wire.call("thread/list", params).await?;
            let data = response["data"].as_array().context("Missing thread list")?;
            ensure!(data.len() <= PAGE_SIZE, "Unexpected thread page size");
            let entries = data
                .iter()
                .map(|thread| entry(thread, cwd, session, archived))
                .collect::<Result<_>>()?;
            Outcome::History {
                archived,
                entries,
                next: page(&response, cursor.as_ref())?,
            }
        }
        Request::Preview(selected) => preview(wire, session, cwd, account, &selected).await?,
        Request::Rename {
            entry: selected,
            name,
        } => {
            let name = name.trim();
            ensure!(
                !name.is_empty()
                    && name.chars().count() <= 256
                    && !name.chars().any(char::is_control),
                "Invalid session name"
            );
            ensure!(
                !selected.archived,
                "Restore this session before renaming it"
            );
            let thread = lookup(wire, &selected.id, cwd, account, false).await?;
            let mut updated = entry(&thread, cwd, session, false)?;
            ensure!(
                updated.idle && updated.name == selected.name,
                "The session changed before rename"
            );
            updated.name = Some(name.to_owned());
            return mutate(
                wire,
                account,
                "thread/name/set",
                json!({"threadId":updated.id, "name":name}),
                |_| Ok(Outcome::Renamed(updated)),
            )
            .await;
        }
        Request::ToggleArchive(selected) => {
            let thread = lookup(wire, &selected.id, cwd, account, selected.archived).await?;
            let mut updated = entry(&thread, cwd, session, selected.archived)?;
            ensure!(updated.idle, "The selected session is active");
            let method = if updated.archived {
                "thread/unarchive"
            } else {
                "thread/archive"
            };
            return mutate(
                wire,
                account,
                method,
                json!({"threadId":updated.id}),
                |response| {
                    if updated.archived {
                        codex::verify_thread(&response["thread"], Some(&updated.id), cwd)?;
                    }
                    updated.archived = !updated.archived;
                    Ok(Outcome::ArchiveChanged(updated))
                },
            )
            .await;
        }
        Request::RevertLast(target) => {
            ensure!(target.thread == session, "Mismatched rollback target");
            let thread = lookup(wire, session, cwd, account, false).await?;
            ensure!(
                thread["historyMode"] == "paginated" && entry(&thread, cwd, session, false)?.idle,
                "Reverting history requires an idle paginated session"
            );
            let latest = latest_turn(wire, session)
                .await?
                .context("Missing last turn")?;
            ensure!(
                terminal_turn(&latest) == Some(target.turn.as_str()),
                "The last turn changed before rollback"
            );
            return mutate(
                wire,
                account,
                "thread/revert",
                json!({"threadId":session,"beforeTurnId":target.turn}),
                |response| {
                    codex::verify_thread(&response["thread"], Some(session), cwd)?;
                    Ok(Outcome::Reverted)
                },
            )
            .await;
        }
        Request::Goal => Outcome::Goal(goal(wire, session).await?),
        Request::SavePausedGoal {
            previous,
            objective,
        } => {
            let objective = objective.trim();
            ensure!(
                !objective.is_empty() && objective.len() <= 16_384,
                "Invalid goal"
            );
            ensure!(
                goal(wire, session).await? == previous,
                "The session goal changed"
            );
            return mutate(
                wire,
                account,
                "thread/goal/set",
                json!({
                    "threadId":session, "origin":"user", "objective":objective, "status":"paused"
                }),
                |response| {
                    let stored = read_goal(response, session)?.context("Missing updated goal")?;
                    ensure!(
                        stored.status == "paused" && stored.objective == objective,
                        "Goal change was not confirmed"
                    );
                    Ok(Outcome::Goal(Some(stored)))
                },
            )
            .await;
        }
        Request::ClearGoal(previous) => {
            ensure!(
                goal(wire, session).await? == Some(previous),
                "The session goal changed"
            );
            return mutate(
                wire,
                account,
                "thread/goal/clear",
                json!({"threadId":session, "origin":"user"}),
                |response| {
                    ensure!(
                        response["cleared"] == true,
                        "Goal removal was not confirmed"
                    );
                    Ok(Outcome::Goal(None))
                },
            )
            .await;
        }
        Request::Servers(cursor) => {
            let response = wire
                .call(
                    "mcpServerStatus/list",
                    json!({
                        "threadId":session, "detail":"full", "limit":PAGE_SIZE,
                        "cursor":cursor.as_ref().map(|cursor| &cursor.value)
                    }),
                )
                .await?;
            servers(&response, cursor.as_ref())?
        }
        Request::Plugins => plugins(&wire.call("plugin/installed", json!({"cwds":[cwd]})).await?)?,
    };
    check_account(wire, account).await?;
    Ok(result)
}

#[cfg(test)]
mod tests;
