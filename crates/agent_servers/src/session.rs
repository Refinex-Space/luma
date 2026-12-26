//! Protocol-neutral session facts. Only the owner of a runtime instance can
//! write them. Readers never hold a lock across an RPC or a GPUI update.
use collections::{HashMap, HashSet};
use std::{
    path::{Component, Path, PathBuf},
    sync::{Arc, RwLock},
};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Surface {
    Chat,
    Terminal,
    ReadOnlyHistory,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Scope {
    pub agent: String,
    pub profile: String,
    pub surface: Surface,
    pub project: PathBuf,
    pub host_entities: Option<HostEntities>,
    pub worktree: PathBuf,
    pub session: String,
    pub instance: Uuid,
    pub parent: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HostEntities {
    pub project: u64,
    pub worktree: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConnectionState {
    Connecting,
    AuthenticationRequired,
    Ready,
    Reconnecting,
    Disconnected,
    Closed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Execution {
    Submitting,
    Running,
    Stopping,
    Finalizing,
    Succeeded,
    Failed,
    Cancelled,
    Unconfirmed,
}

impl Execution {
    pub fn terminal(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Cancelled)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Delivery {
    Pending,
    Accepted,
    Delivered,
    Unconfirmed,
    Withdrawn,
    Rejected,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RequestKind {
    Approval,
    Question,
    IdeRead,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Pending {
    pub ticket: u64,
    pub turn: String,
    pub item: Option<String>,
    pub kind: RequestKind,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Origin {
    Live,
    History,
    Reconciliation,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Tokens {
    pub total: Option<u64>,
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub cached: Option<u64>,
    pub cache_write: Option<u64>,
    pub reasoning: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Usage {
    pub last: Tokens,
    pub overall: Tokens,
    pub context_window: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileChange {
    pub operation: String,
    pub path: String,
    pub destination: Option<String>,
    pub patch: String,
}

/// A runtime path can describe an operation outside the project. Only these
/// relative hints may be passed to the worktree for explicit UI navigation.
pub fn relative_tool_path<'a>(path: &'a Path, root: Option<&Path>) -> Option<&'a Path> {
    let relative = if path.is_absolute() {
        path.strip_prefix(root?).ok()?
    } else {
        path
    };
    let relative = relative.strip_prefix(".").unwrap_or(relative);
    let text = relative.to_str()?;
    (!text.is_empty()
        && !text.chars().any(char::is_control)
        && !text.starts_with(['/', '\\'])
        && !text.contains(':')
        && !text.split(['/', '\\']).any(|part| part == "..")
        && relative
            .components()
            .all(|part| matches!(part, Component::Normal(_))))
    .then_some(relative)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ToolKind {
    Command,
    Read,
    Search,
    FileChange,
    WebSearch,
    InspectImage,
    Mcp {
        server: String,
        tool: String,
    },
    Dynamic {
        namespace: Option<String>,
        tool: String,
    },
    Subagent {
        action: String,
        children: Vec<(String, String)>,
    },
    Review,
    Other(String),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ToolState {
    Running,
    Succeeded,
    Failed,
    Declined,
    Cancelled,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Tool {
    pub kind: ToolKind,
    pub title: String,
    pub arguments: Vec<String>,
    pub working_directory: Option<String>,
    pub read_only: Option<bool>,
    pub read_path: Option<String>,
    pub read_line: Option<u32>,
    pub result_count: Option<u64>,
    pub status: ToolState,
    pub reported_status: Option<String>,
    pub changes: Vec<FileChange>,
    pub patch_revision: Option<u64>,
    pub output: Option<String>,
    pub output_truncated: bool,
    pub exit_code: Option<i64>,
    pub duration_ms: Option<u64>,
    pub started_at: Option<std::time::Instant>,
    pub media_count: usize,
    pub(crate) details_hash: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MessageKind {
    User,
    Commentary,
    Answer,
    PublicSummary,
    Plan,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Content {
    Text { kind: MessageKind, text: String },
    Tool(Tool),
    Attachment { user: bool, count: usize },
    Compaction,
    Review { started: bool, description: String },
    Extension(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Item {
    pub id: String,
    pub origin: Origin,
    pub content: Content,
    pub complete: bool,
    pub cursor: Option<u64>,
}

/// A block is identified within a session / turn / item, even if its text
/// and position coincide with a different message. Bytes stay in the media cache.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Block {
    pub id: String,
    pub kind: BlockKind,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BlockKind {
    Text,
    PublicSummary,
    Image,
    Attachment,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Plan {
    pub explanation: Option<String>,
    pub steps: Vec<(String, String)>,
}

#[derive(Clone, Debug)]
pub struct Turn {
    pub id: String,
    pub submission: Option<u64>,
    pub parent: Option<String>,
    pub origin: Origin,
    pub state: Execution,
    pub items: HashMap<String, Item>,
    pub parents: HashMap<String, String>,
    pub order: Vec<String>,
    pub blocks: HashMap<String, Vec<Block>>,
    pub plan: Option<Plan>,
    pub diff: Option<String>,
    pub usage: Option<Usage>,
    pub hooks: HashMap<String, String>,
    pub reviews: HashMap<String, Review>,
    pub extensions: Vec<String>,
    pub route: Option<(String, String)>,
    pub error: Option<String>,
    pub final_message_seen: bool,
    pub(crate) final_message_id: Option<String>,
    pub terminal_origin: Option<Origin>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Review {
    pub target: Option<String>,
    pub status: String,
    pub risk: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    pub scope: Scope,
    pub connection: ConnectionState,
    pub revision: u64,
    pub turns: Vec<Turn>,
    pub pending: HashMap<u64, Pending>,
    pub submissions: HashMap<u64, Delivery>,
    pub steering: Option<Delivery>,
    pub capabilities: Vec<String>,
    pub runtime_version: String,
    pub goal: Option<String>,
    pub submitting: Option<u64>,
    pub read_only_verified: bool,
    view_items: HashMap<String, (usize, String)>,
}

impl Snapshot {
    pub fn execution(&self) -> Option<Execution> {
        if self.submitting.is_some() {
            Some(Execution::Submitting)
        } else {
            self.turns.last().map(|turn| turn.state)
        }
    }

    pub fn can_advance_queue(&self) -> bool {
        self.connection == ConnectionState::Ready
            && self.pending.is_empty()
            && self.submitting.is_none()
            && self.turns.last().is_none_or(|turn| turn.state.terminal())
            && !matches!(
                self.steering,
                Some(Delivery::Pending | Delivery::Unconfirmed)
            )
    }

    pub fn item_origin(&self, key: &str) -> Option<Origin> {
        let (turn, item) = self.view_items.get(key)?;
        Some(self.turns.get(*turn)?.items.get(item)?.origin)
    }

    pub fn message_kind(&self, key: &str) -> Option<MessageKind> {
        let (turn, item) = self.view_items.get(key)?;
        let Content::Text { kind, .. } = &self.turns.get(*turn)?.items.get(item)?.content else {
            return None;
        };
        Some(*kind)
    }

    pub fn is_final_answer(&self, key: &str) -> bool {
        let Some((index, id)) = self.view_items.get(key) else {
            return false;
        };
        let Some(turn) = self.turns.get(*index) else {
            return false;
        };
        turn.final_message_seen
            && turn.final_message_id.as_ref() == Some(id)
            && turn
                .order
                .iter()
                .rev()
                .filter_map(|id| turn.items.get(id))
                .find(|item| {
                    matches!(
                        item.content,
                        Content::Text {
                            kind: MessageKind::Answer,
                            ..
                        }
                    )
                })
                .is_some_and(|item| item.complete && &item.id == id)
    }

    pub fn tool(&self, key: &str) -> Option<&Tool> {
        let (turn, item) = self.view_items.get(key)?;
        let Content::Tool(tool) = &self.turns.get(*turn)?.items.get(item)?.content else {
            return None;
        };
        Some(tool)
    }
}

#[derive(Clone)]
pub struct Reader(Arc<RwLock<Snapshot>>);

impl Reader {
    pub fn with<R>(&self, read: impl FnOnce(&Snapshot) -> R) -> R {
        let snapshot = self.0.read().unwrap_or_else(|poison| poison.into_inner());
        read(&snapshot)
    }
}

pub(crate) struct Writer {
    reader: Reader,
    turns: HashSet<String>,
    // Progress can precede the tool header. Release it only after its own
    // header arrives, never as an anonymous assistant message.
    early_output: HashMap<String, String>,
}

pub(crate) enum Mutation {
    Append(MessageKind, String),
    Output(String),
    Replace(Content),
}

pub(crate) struct Input {
    pub item: String,
    pub cursor: Option<u64>,
    pub complete: bool,
    pub mutation: Mutation,
}

#[derive(Debug, PartialEq)]
pub(crate) enum Change {
    Append(MessageKind, String),
    Replace(Content),
    Output(String),
    None,
}

impl Writer {
    pub fn new(scope: Scope) -> Self {
        Self {
            reader: Reader(Arc::new(RwLock::new(Snapshot {
                scope,
                connection: ConnectionState::Connecting,
                revision: 0,
                turns: Vec::new(),
                pending: HashMap::default(),
                submissions: HashMap::default(),
                steering: None,
                capabilities: Vec::new(),
                runtime_version: String::new(),
                goal: None,
                submitting: None,
                read_only_verified: false,
                view_items: Default::default(),
            }))),
            turns: Default::default(),
            early_output: Default::default(),
        }
    }

    pub fn reader(&self) -> Reader {
        self.reader.clone()
    }

    pub fn update<R>(&mut self, write: impl FnOnce(&mut Snapshot) -> R) -> R {
        let mut state = self
            .reader
            .0
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        state.revision += 1;
        write(&mut state)
    }

    pub fn bind_view(&mut self, key: String, item: &str) {
        self.update(|state| {
            if let Some(index) = state.turns.len().checked_sub(1) {
                state.view_items.insert(key, (index, item.to_owned()));
            }
        });
    }

    pub fn begin(&mut self, id: &str, submission: Option<u64>, origin: Origin) -> bool {
        if id.is_empty()
            || self.reader.with(|state| {
                state.turns.last().is_some_and(|turn| {
                    !turn.state.terminal() && turn.state != Execution::Unconfirmed
                })
            })
            || !self.turns.insert(id.to_owned())
        {
            return false;
        }
        self.early_output.clear();
        self.update(|state| {
            state.pending.clear();
            state.steering = None;
            state.submitting = None;
            if let Some(submission) = submission {
                state.submissions.insert(submission, Delivery::Accepted);
            }
            state.turns.push(Turn {
                id: id.to_owned(),
                submission,
                origin,
                parent: None,
                state: Execution::Running,
                items: HashMap::default(),
                parents: HashMap::default(),
                order: Vec::new(),
                blocks: HashMap::default(),
                plan: None,
                diff: None,
                usage: None,
                hooks: Default::default(),
                reviews: Default::default(),
                extensions: Vec::new(),
                route: None,
                error: None,
                final_message_seen: false,
                final_message_id: None,
                terminal_origin: None,
            });
        });
        true
    }

    pub fn edit_turn(&mut self, change: impl FnOnce(&mut Turn)) {
        self.update(|state| {
            if let Some(turn) = state.turns.last_mut().filter(|turn| !turn.state.terminal()) {
                change(turn);
            }
        });
    }

    pub fn settle(&mut self, id: &str, result: Execution, source: Origin) -> bool {
        self.update(|state| {
            let Some(turn) = state
                .turns
                .last_mut()
                .filter(|turn| turn.id == id && !turn.state.terminal())
            else {
                return false;
            };
            turn.state = result;
            state.connection = ConnectionState::Ready;
            turn.terminal_origin = result.terminal().then_some(source);
            if let Some(submission) = turn.submission {
                state.submissions.insert(
                    submission,
                    if result == Execution::Unconfirmed {
                        Delivery::Unconfirmed
                    } else {
                        Delivery::Delivered
                    },
                );
            }
            if state.steering == Some(Delivery::Pending) {
                state.steering = Some(Delivery::Unconfirmed);
            }
            state.pending.clear();
            true
        })
    }

    pub fn disconnect(&mut self, connection: ConnectionState) {
        self.update(|state| {
            state.connection = connection;
            state.submitting = None;
            state.pending.clear();
            if state.steering == Some(Delivery::Pending) {
                state.steering = Some(Delivery::Unconfirmed);
            }
            for delivery in state.submissions.values_mut() {
                if matches!(delivery, Delivery::Pending | Delivery::Accepted) {
                    *delivery = Delivery::Unconfirmed;
                }
            }
            if let Some(turn) = state.turns.last_mut().filter(|turn| !turn.state.terminal()) {
                turn.state = Execution::Unconfirmed;
            }
        });
    }

    pub fn apply(&mut self, instance: Uuid, turn_id: &str, event: Input) -> Change {
        let mut state = self
            .reader
            .0
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        if state.scope.instance != instance
            || matches!(
                state.connection,
                ConnectionState::Closed
                    | ConnectionState::Disconnected
                    | ConnectionState::AuthenticationRequired
            )
        {
            return Change::None;
        }
        let Some(turn) = state
            .turns
            .last_mut()
            .filter(|turn| turn.id == turn_id && !turn.state.terminal())
        else {
            return Change::None;
        };
        let id = event.item;
        let previous = turn.items.get_mut(&id);
        if let Some(item) = &previous {
            if item.complete && !event.complete
                || event
                    .cursor
                    .zip(item.cursor)
                    .is_some_and(|(next, last)| next <= last)
            {
                return Change::None;
            }
        }
        let change = match event.mutation {
            Mutation::Append(kind, delta) => {
                if delta.is_empty() {
                    return Change::None;
                }
                if let Some(item) = previous {
                    let Content::Text { text, .. } = &mut item.content else {
                        return Change::None;
                    };
                    text.push_str(&delta);
                    item.cursor = event.cursor.or(item.cursor);
                } else {
                    turn.order.push(id.clone());
                    turn.items.insert(
                        id.clone(),
                        Item {
                            id,
                            origin: turn.origin,
                            content: Content::Text {
                                kind,
                                text: delta.clone(),
                            },
                            complete: false,
                            cursor: event.cursor,
                        },
                    );
                }
                Change::Append(kind, delta)
            }
            Mutation::Output(delta) => {
                if let Some(item) = previous {
                    let Content::Tool(tool) = &mut item.content else {
                        return Change::None;
                    };
                    tool.output.get_or_insert_default().push_str(&delta);
                    item.cursor = event.cursor.or(item.cursor);
                    Change::Output(delta)
                } else {
                    if self.early_output.len() < 64 || self.early_output.contains_key(&id) {
                        let output = self.early_output.entry(id).or_default();
                        if output.len() + delta.len() <= 1024 * 1024 {
                            output.push_str(&delta)
                        }
                    }
                    return Change::None;
                }
            }
            Mutation::Replace(mut content) => {
                if let Content::Tool(next) = &mut content {
                    let current = match previous.as_deref().map(|item| &item.content) {
                        Some(Content::Tool(current)) => Some(current),
                        _ => None,
                    };
                    if let Some(current) = current {
                        next.started_at = current.started_at;
                        if next.working_directory.is_none() {
                            next.working_directory
                                .clone_from(&current.working_directory);
                        }
                    }
                    let early = self.early_output.remove(&id);
                    if next.output.is_none() {
                        next.output =
                            early.or_else(|| current.and_then(|tool| tool.output.clone()));
                    }
                }
                let mut change = None;
                if let Some(item) = previous {
                    if item.content == content
                        && item.complete == event.complete
                        && event.cursor == item.cursor
                    {
                        return Change::None;
                    }
                    if let (Content::Text { text, .. }, Content::Text { kind, text: full }) =
                        (&item.content, &content)
                        && let Some(suffix) = full.strip_prefix(text.as_str())
                    {
                        change = Some(if suffix.is_empty() {
                            Change::None
                        } else {
                            Change::Append(*kind, suffix.to_owned())
                        });
                    }
                    item.content = content;
                    item.complete = event.complete;
                    item.cursor = event.cursor.or(item.cursor);
                    change.unwrap_or_else(|| Change::Replace(item.content.clone()))
                } else {
                    let output = Change::Replace(content.clone());
                    turn.order.push(id.clone());
                    turn.items.insert(
                        id.clone(),
                        Item {
                            id,
                            origin: turn.origin,
                            content,
                            complete: event.complete,
                            cursor: event.cursor,
                        },
                    );
                    output
                }
            }
        };
        state.revision += 1;
        change
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        // Revoking trust drops the driver future without a graceful shutdown.
        if self.reader.with(|state| {
            matches!(
                state.connection,
                ConnectionState::Ready | ConnectionState::Reconnecting
            )
        }) {
            self.disconnect(ConnectionState::Disconnected);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn writer() -> Writer {
        let mut writer = Writer::new(Scope {
            agent: "fixture".into(),
            profile: "local".into(),
            surface: Surface::Chat,
            project: "project".into(),
            host_entities: None,
            worktree: "root".into(),
            session: "session".into(),
            instance: Uuid::new_v4(),
            parent: None,
        });
        assert!(writer.begin("first", Some(1), Origin::Live));
        writer
    }

    #[test]
    fn snapshots_and_late_events_cannot_duplicate_text_or_regress_a_terminal_turn() {
        let mut writer = writer();
        let instance = writer.reader.with(|state| state.scope.instance);
        let delta = |cursor| Input {
            item: "item".into(),
            cursor,
            complete: false,
            mutation: Mutation::Append(MessageKind::Answer, "同".into()),
        };
        assert_eq!(
            writer.apply(Uuid::new_v4(), "first", delta(None)),
            Change::None
        );
        writer.apply(instance, "first", delta(None));
        writer.apply(instance, "first", delta(None));
        let snapshot = || Input {
            item: "item".into(),
            cursor: Some(8),
            complete: true,
            mutation: Mutation::Replace(Content::Text {
                kind: MessageKind::Answer,
                text: "同同".into(),
            }),
        };
        assert_eq!(writer.apply(instance, "first", snapshot()), Change::None);
        assert_eq!(writer.apply(instance, "first", snapshot()), Change::None);
        assert_eq!(
            writer.apply(instance, "first", delta(Some(7))),
            Change::None
        );
        assert!(writer.settle("first", Execution::Succeeded, Origin::Live));
        assert!(!writer.settle("first", Execution::Failed, Origin::Live));
        assert!(writer.begin("second", Some(2), Origin::Live));
        assert_eq!(writer.apply(instance, "first", delta(None)), Change::None);
        writer.reader.with(|state|{
            let first=state.turns.first().expect("first");
            assert!(matches!(&first.items.get("item").expect("original").content,Content::Text{text,..} if text=="同同"));
            assert_eq!(first.state,Execution::Succeeded);
            assert!(state.turns.last().expect("second").items.is_empty());
        });
    }
}
