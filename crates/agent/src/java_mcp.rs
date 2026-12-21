//! One local connection per user-initiated Java share. The stdio adapter
//! receives a public rendezvous ID, never the private pairing data in its argv.
use crate::{ToolPermissionDecision, java_context_permission};

use anyhow::{Context as _, Result, ensure};
use async_io::Async;
use futures::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, io::BufReader};
use gpui::{App, Entity};
use project::{
    Project, WorktreeId,
    java_context::{Page, Query, Session},
};
use serde::Deserialize;

use std::{
    fs::OpenOptions,
    io::Write as _,
    os::unix::{
        fs::{OpenOptionsExt as _, PermissionsExt as _},
        net::{UnixListener, UnixStream},
    },
    time::Duration,
};
use tempfile::TempDir;
use uuid::Uuid;

pub const LIFE: Duration = Duration::from_secs(600);
pub const PAIR_TIMEOUT: Duration = Duration::from_secs(90);
type Stream = BufReader<Async<UnixStream>>;

pub struct Listener {
    directory: TempDir,
    socket: Async<UnixListener>,
    secret: String,
    pub id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Hello {
    secret: String,
    client: String,
}

async fn frame<T: serde::de::DeserializeOwned>(stream: &mut Stream) -> Result<T> {
    let mut data = Vec::new();
    let count = (&mut *stream)
        .take(8193)
        .read_until(b'\n', &mut data)
        .await?;
    ensure!(
        count <= 8192 && data.last() == Some(&b'\n'),
        "Java MCP connection closed or frame too large"
    );
    serde_json::from_slice(&data)
        .ok()
        .context("Invalid Java MCP message")
}

impl Listener {
    pub fn bind() -> Result<Self> {
        // A short fixed parent avoids truncating Unix socket names under macOS TMPDIR.
        let directory = tempfile::Builder::new()
            .prefix("luma-java-")
            .rand_bytes(22)
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in("/tmp")?;
        let dir = directory.path();
        let id = dir
            .file_name()
            .and_then(|s| s.to_str())
            .context("Invalid share ID")?
            .to_owned();
        let secret = Uuid::new_v4().simple().to_string();
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dir.join("pair"))?;
        file.write_all(secret.as_bytes())?;
        let socket = Async::<UnixListener>::bind(dir.join("context"))?;
        Ok(Self {
            directory,
            socket,
            secret,
            id,
        })
    }

    pub async fn accept(self) -> Result<Client> {
        let (socket, _) = self.socket.accept().await?;
        let mut stream = BufReader::new(socket);
        let hello: Hello = frame(&mut stream).await?;
        ensure!(
            hello.secret == self.secret
                && (1..=64).contains(&hello.client.len())
                && hello
                    .client
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || " -_.@/".contains(c)),
            "Invalid Java MCP pairing"
        );
        drop(self.socket);
        self.directory.close()?;
        Ok(Client {
            stream,
            name: hello.client,
        })
    }
}

pub struct Client {
    stream: Stream,
    pub name: String,
}

impl Client {
    pub async fn receive(&mut self) -> Result<Query> {
        let query: Query = frame(&mut self.stream).await?;
        query.validate()?;
        Ok(query)
    }

    pub async fn reply(&mut self, result: Result<&Page, &str>) -> Result<()> {
        let mut message = match result {
            Ok(page) => serde_json::to_vec(page)?,
            Err(error) => serde_json::to_vec(&serde_json::json!({"error":error}))?,
        };
        ensure!(message.len() < 65536, "Java context too large");
        message.push(b'\n');
        self.stream.get_mut().write_all(&message).await?;
        self.stream.get_mut().flush().await?;
        Ok(())
    }
}

/// A client cannot change projects by choosing a different root in a tool call.
pub struct Grant {
    pub root: String,
    tree: WorktreeId,
    session: Session,
}

impl Grant {
    pub fn new(project: &Entity<Project>, root: String, cx: &mut App) -> Result<Self> {
        let session = Session::new(project);
        ensure!(!root.contains('/'), "Invalid root");
        let tree = session.authorized_tree(&root, cx)?;
        Ok(Self {
            root,
            tree,
            session,
        })
    }

    pub fn current(&self, cx: &mut App) -> bool {
        self.session
            .authorized_tree(&self.root, cx)
            .is_ok_and(|tree| tree == self.tree)
    }

    pub fn policy(&self, query: &Query, cx: &mut App) -> Result<ToolPermissionDecision> {
        ensure!(
            query.path.split('/').next() == Some(self.root.as_str()) && self.current(cx),
            "Unshared Java worktree"
        );
        Ok(java_context_permission(query, None, cx))
    }

    pub async fn lookup(
        &self,
        query: Query,
        confirmed: bool,
        cx: &mut gpui::AsyncApp,
    ) -> Result<Page> {
        let allowed = |cx: &mut App| match self.policy(&query, cx) {
            Ok(ToolPermissionDecision::Allow) => true,
            Ok(ToolPermissionDecision::Confirm) => confirmed,
            _ => false,
        };
        ensure!(cx.update(allowed), "java_context_permission_denied");
        let page = cx
            .update(|cx| self.session.query(query.clone(), cx))
            .await?;
        ensure!(
            cx.update(|cx| allowed(cx)
                && self.session.current(&page, cx)
                && match java_context_permission(&query, Some(&page), cx) {
                    ToolPermissionDecision::Allow => true,
                    ToolPermissionDecision::Confirm =>
                        confirmed && !crate::java_context_extra_confirmation(&query, &page, cx),
                    ToolPermissionDecision::Deny(_) => false,
                }),
            "java_context_permission_denied"
        );
        Ok(page)
    }
}
