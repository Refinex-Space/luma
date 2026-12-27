use std::{
    io::Read as _,
    path::{Path, PathBuf},
    sync::LazyLock,
};

use agent_client_protocol::v2::schema as acp;
use anyhow::{Context as _, Result, ensure};
use chrono::{DateTime, Utc};
use futures::{FutureExt, future::Shared};
use gpui::{App, AppContext as _, Context, Entity, Global, SharedString, Task};
use project::AgentId;
use sqlez::{connection::Connection, statement::Statement};
use util::{
    ResultExt as _,
    path_list::{PathList, SerializedPathList},
};

mod decode;
pub use decode::{DbThread, HistoryAttachment, HistoryMessage, HistoryRole, draft_handoff_text};

#[cfg(test)]
mod tests;

// Only this historical storage key identifies the built-in agent. A matching
// display name on an external connection does not imply the same identity.
pub static LEGACY_AGENT_ID: LazyLock<AgentId> = LazyLock::new(|| AgentId::new("Zed Agent"));
pub const LEGACY_AGENT_NAME: &str = "Luma Agent";

const MAX_HISTORY_BYTES: usize = 64 * 1024 * 1024;

pub fn is_sensitive(text: &str) -> bool {
    static PRIVATE_VALUE: LazyLock<Result<regex::Regex, regex::Error>> = LazyLock::new(|| {
        regex::Regex::new(
            r#"(?ix)
                (?:[?&;]|\b)(?:sig(?:nature)?|auth|key|pwd|passphrase|credentials?|session[_-]?id|x-amz-(?:credential|signature))
                    ["']?\s*[:=：]\s*["']?[^\s"'{};,]+
                | [a-z][a-z0-9+.-]*://[^/\s@]+@
                | (?:password|passwd|token|secret|密码|令牌|密钥)\s+(?:is\s+)?[^\s,;]{6,}
            "#,
        )
    });
    let detected = |value: &str| {
        agent_servers::code::sensitive(value)
            || PRIVATE_VALUE
                .as_ref()
                .map_or(true, |pattern| pattern.is_match(value))
    };
    detected(text)
        || (text.contains('%')
            && url::form_urlencoded::parse(text.as_bytes())
                .any(|(name, value)| detected(&format!("{name}={value}"))))
}

// The old serializer flattened editor snapshots, skill envelopes and
// unrecognized attachment URIs to Text, losing their original ACP metadata.
pub fn is_context_text(text: &str) -> bool {
    static CONTEXT: LazyLock<Result<regex::Regex, regex::Error>> = LazyLock::new(|| {
        regex::Regex::new(
            r"(?ix) \[editor\s+(?:selection|cursor)\b | <\s*/?\s*(?:skill_content|context)\b
                | (?m:^\s*`{3,}[a-z][a-z0-9+.-]*:) | :// | \]\( | \[(?:audio|blob)\] | \b(?:file|data|attachment|resource|zed|luma):",
        )
    });
    CONTEXT
        .as_ref()
        .map_or(true, |pattern| pattern.is_match(text))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbThreadMetadata {
    pub id: acp::SessionId,
    pub parent_session_id: Option<acp::SessionId>,
    pub title: SharedString,
    pub updated_at: DateTime<Utc>,
    pub created_at: Option<DateTime<Utc>>,
    pub folder_paths: PathList,
}

fn open_history(path: &Path) -> Result<Connection> {
    Connection::open_read_only(path.to_str().context("Invalid history path")?)
}

fn decode_zstd(data: &[u8], limit: usize) -> Result<Vec<u8>> {
    let mut decoder = zstd::stream::read::Decoder::new(data)?;
    decoder.window_log_max(26)?;
    let mut bytes = Vec::new();
    decoder.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= limit, "History exceeds preview limit");
    Ok(bytes)
}

// Use only hard-coded identifiers. Older versions added these columns
// independently and may have stopped partway through an upgrade.
fn metadata_columns(connection: &Connection) -> Result<Option<String>> {
    let columns = connection.select::<String>("SELECT name FROM pragma_table_info('threads')")?()?;
    if columns.is_empty() {
        return Ok(None);
    }
    let optional = |name: &'static str| {
        if columns.iter().any(|column| column == name) {
            name
        } else {
            "NULL"
        }
    };
    Ok(Some(format!(
        "id, {}, {}, {}, summary, updated_at, {}",
        optional("parent_id"),
        optional("folder_paths"),
        optional("folder_paths_order"),
        optional("created_at")
    )))
}

fn metadata(statement: &mut Statement) -> Result<DbThreadMetadata> {
    let (id, parent_id, paths, order, summary, updated, created) = statement.column::<(
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        String,
        String,
        Option<String>,
    )>()?;
    ensure!(!id.is_empty(), "Missing history ID");
    Ok(DbThreadMetadata {
        id: acp::SessionId::new(id),
        parent_session_id: parent_id.map(acp::SessionId::new),
        title: summary.into(),
        updated_at: updated.parse()?,
        created_at: created.as_deref().map(str::parse).transpose()?,
        folder_paths: paths
            .map(|paths| {
                PathList::deserialize(&SerializedPathList {
                    paths,
                    order: order.unwrap_or_default(),
                })
            })
            .unwrap_or_default(),
    })
}

fn read_index(path: &Path) -> Result<Vec<DbThreadMetadata>> {
    if !path.try_exists()? {
        return Ok(Vec::new());
    }
    let connection = open_history(path)?;
    let Some(columns) = metadata_columns(&connection)? else {
        return Ok(Vec::new());
    };
    let mut query = Statement::prepare(
        &connection,
        format!("SELECT {columns} FROM threads ORDER BY updated_at DESC, 7 DESC"),
    )?;
    let rows = query.map(|statement| Ok(metadata(statement).ok()))?;
    let entries = rows.iter().flatten().count();
    if entries != rows.len() {
        log::warn!(
            "Could not read {} history index rows. Originals were kept.",
            rows.len() - entries
        );
    }
    Ok(rows.into_iter().flatten().collect())
}

fn read_thread(path: &Path, expected: &DbThreadMetadata) -> Result<Option<DbThread>> {
    let connection = open_history(path)?;
    let columns = metadata_columns(&connection)?.context("Missing history table")?;
    let mut query = Statement::prepare(
        &connection,
        format!("SELECT {columns}, data_type, length(data), data FROM threads WHERE id = ?1"),
    )?;
    query.bind(&expected.id.0, 1)?;
    query.maybe(|row| {
        // Another installation may have replaced this record since the index
        // was read. Check ownership in the same statement that reads the blob.
        ensure!(metadata(row)? == *expected, "History changed");
        ensure!(
            (0..=MAX_HISTORY_BYTES as i64).contains(&row.column_int64(8)?),
            "History exceeds preview limit"
        );
        let compressed = match row.column_text(7)? {
            "json" => false,
            "zstd" => true,
            _ => anyhow::bail!("Unsupported history encoding"),
        };
        let data = row.column_blob(9)?;
        if compressed {
            DbThread::from_json(&decode_zstd(data, MAX_HISTORY_BYTES)?)
        } else {
            DbThread::from_json(data)
        }
    })
}

struct GlobalThreadStore(Entity<ThreadStore>);
impl Global for GlobalThreadStore {}

#[cfg(any(test, feature = "test-support"))]
#[derive(Default)]
struct HistoryFixtures(Vec<(DbThreadMetadata, DbThread)>);
#[cfg(any(test, feature = "test-support"))]
impl Global for HistoryFixtures {}

pub struct ThreadStore {
    path: Option<PathBuf>,
    threads: Vec<DbThreadMetadata>,
    reload_task: Shared<Task<()>>,
    read_failed: bool,
}

impl ThreadStore {
    pub fn init_global(cx: &mut App) {
        let store = cx.new(Self::new);
        cx.set_global(GlobalThreadStore(store));
    }

    pub fn global(cx: &App) -> Entity<Self> {
        cx.global::<GlobalThreadStore>().0.clone()
    }

    pub fn try_global(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<GlobalThreadStore>()
            .map(|store| store.0.clone())
    }

    pub fn new(cx: &mut Context<Self>) -> Self {
        let path = (!cfg!(any(test, feature = "test-support")) && !*zed_env_vars::ZED_STATELESS)
            .then(|| paths::data_dir().join("threads").join("threads.db"));
        let mut store = Self {
            path,
            threads: Vec::new(),
            read_failed: false,
            reload_task: Task::ready(()).shared(),
        };
        store.reload(cx);
        store
    }

    pub fn reload_task(&self) -> Shared<Task<()>> {
        self.reload_task.clone()
    }

    pub fn read_failed(&self) -> bool {
        self.read_failed
    }

    pub fn reload(&mut self, cx: &mut Context<Self>) {
        let path = self.path.clone();
        #[cfg(any(test, feature = "test-support"))]
        let fixtures = cx.try_global::<HistoryFixtures>().map(|fixtures| {
            fixtures
                .0
                .iter()
                .map(|(entry, _)| entry.clone())
                .collect::<Vec<_>>()
        });
        self.reload_task = cx
            .spawn(async move |this, cx| {
                let result = cx
                    .background_spawn(async move {
                        #[cfg(any(test, feature = "test-support"))]
                        if let Some(fixtures) = fixtures {
                            return Ok(fixtures);
                        }
                        path.as_deref()
                            .map(read_index)
                            .transpose()
                            .map(Option::unwrap_or_default)
                    })
                    .await;
                this.update(cx, |store, cx| {
                    store.read_failed = result.is_err();
                    match result {
                        Ok(entries) => store.threads = entries,
                        Err(_) => log::warn!("Could not open legacy history. Originals were kept."),
                    }
                    cx.notify();
                })
                .log_err();
            })
            .shared();
    }

    pub fn thread_from_session_id(&self, id: &acp::SessionId) -> Option<&DbThreadMetadata> {
        self.threads.iter().find(|entry| &entry.id == id)
    }

    pub fn load_thread(
        &self,
        id: acp::SessionId,
        cx: &mut Context<Self>,
    ) -> Task<Result<Option<DbThread>>> {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(fixtures) = cx.try_global::<HistoryFixtures>() {
            return Task::ready(Ok(fixtures
                .0
                .iter()
                .find(|(entry, _)| entry.id == id)
                .map(|(_, thread)| thread.clone())));
        }
        let Some(path) = self.path.clone() else {
            return Task::ready(Ok(None));
        };
        let Some(entry) = self.thread_from_session_id(&id).cloned() else {
            return Task::ready(Ok(None));
        };
        cx.background_spawn(async move { read_thread(&path, &entry) })
    }

    pub fn is_empty(&self) -> bool {
        self.threads.is_empty()
    }

    pub fn entries(&self) -> impl Iterator<Item = DbThreadMetadata> + '_ {
        self.threads.iter().cloned()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn seed_for_test(
        &mut self,
        id: acp::SessionId,
        thread: DbThread,
        folder_paths: PathList,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        if !cx.has_global::<HistoryFixtures>() {
            cx.set_global(HistoryFixtures::default());
        }
        let fixtures = &mut cx.global_mut::<HistoryFixtures>().0;
        fixtures.retain(|(entry, _)| entry.id != id);
        fixtures.push((
            DbThreadMetadata {
                id,
                title: thread.title.clone(),
                updated_at: thread.updated_at,
                created_at: Some(thread.updated_at),
                parent_session_id: thread.parent_session_id.clone(),
                folder_paths,
            },
            thread,
        ));
        fixtures.sort_by_key(|(entry, _)| std::cmp::Reverse(entry.updated_at));
        self.reload(cx);
        let ready = self.reload_task();
        cx.spawn(async move |_, _| {
            ready.await;
            Ok(())
        })
    }
}
