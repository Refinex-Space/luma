//! Per-session access to the selected document, owned by the IDE.
mod semantic;

use crate::native::{ide, launch::Trust};
use acp_thread::AcpThread;
use anyhow::{Context as _, Result, bail, ensure};
use gpui::{App, Entity, EntityId, Subscription, Task, TaskExt as _, WeakEntity};
use language::Buffer;
use project::{DisableAiSettings, Project, ProjectPath, WorktreeSettings};
use regex::Regex;
use serde::Deserialize;
use serde_json::{Value, json};
use settings::Settings as _;
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeSet, HashMap, VecDeque},
    ops::Range,
    rc::Rc,
    sync::LazyLock,
};
use uuid::Uuid;

pub fn sensitive(text: &str) -> bool {
    static CREDENTIAL: LazyLock<Result<Regex, regex::Error>> = LazyLock::new(|| {
        Regex::new(
            r#"(?ix)
            -----BEGIN\s+(?:[A-Z]+\s+)*PRIVATE\s+KEY-----
            | (?-u:\b)(?:sk-|gh[pousr]_|github_pat_|xox[baprs]-|glpat-|AKIA|ASIA|AIza)[a-z0-9_-]{12,}
            | eyJ[a-z0-9_-]{8,}\.[a-z0-9_-]+\.[a-z0-9_-]+
            | [a-z][a-z0-9+.-]*://[^/\s:@]+:[^/\s@]+@
            | bearer\s+[a-z0-9+/._=-]{8,} | basic\s+[a-z0-9+/=]{16,}
            | (?:api[_\x20-]?key|authorization|cookie|token|password|passwd|secret|密码|令牌|密钥)
                ["']?\s*[:=：]\s*["']?[^\s"'{};,]+
        "#,
        )
    });
    CREDENTIAL
        .as_ref()
        .map_or(true, |pattern| pattern.is_match(text))
}

use util::rel_path::RelPath;
pub fn shareable_path(path: &RelPath) -> bool {
    let path = path.as_unix_str().to_ascii_lowercase();
    !path.is_empty()
        && !sensitive(&path)
        && !path.split('/').any(|part| {
            matches!(
                part,
                "" | "."
                    | ".."
                    | ".git"
                    | ".ssh"
                    | ".aws"
                    | ".npmrc"
                    | ".netrc"
                    | ".pypirc"
                    | ".docker"
                    | ".kube"
                    | ".gnupg"
                    | "id_rsa"
                    | "id_ed25519"
                    | "id_ecdsa"
            ) || part.starts_with(".env")
                || ["secret", "credential", "password", "api_key", "token."]
                    .iter()
                    .any(|value| part.contains(value))
                || [
                    ".key",
                    ".pfx",
                    ".pem",
                    ".p12",
                    ".jks",
                    ".keystore",
                    ".env",
                    ".sqlite",
                    ".db",
                ]
                .iter()
                .any(|ext| part.ends_with(ext))
        })
}

mod binding;
mod verification;

pub(crate) use binding::can_edit;
pub(crate) use binding::invoke;
#[cfg(feature = "test-support")]
pub use binding::register_test_task_owner;
pub use binding::{
    Location, Report, allow_tasks, evidence, is_approval, report, share, shared, supports_tasks,
    undo_editor_change, undo_preview, unshare,
};

pub(crate) const NAME: &str = "luma_code_v1";
const ACTIONS: &[&str] = &[
    "selection",
    "definition",
    "references",
    "implementations",
    "signature",
    "callers",
    "callees",
    "java",
    "spring",
    "diagnostics",
    "quality",
    "actions",
    "apply_action",
    "rename",
    "format",
    "replace",
    "patch",
    "undo",
    "git",
    "diff",
    "test",
    "build",
    "debug",
];
const MAX_SHARE: usize = 8192;
const MAX_OUTPUT: usize = 32 * 1024;

pub(crate) fn definition() -> Value {
    json!({
        "type":"function","name":NAME,
        "description":"Luma IDE. Use selection first to read the user-shared editor selection. Use its latest reference for every further action. No paths or shell commands. Operations need separate user approval. For replace, value is the exact replacement of this selection, for patch a unified diff of the selection, for rename a new identifier, for apply_action an id from actions. A test takes a Maven test class, build uses the current project. Java value can be modules, sdk, maven_model or symbols. Spring value can be beans or endpoints. Buffer edits do not save. Use the newest reference after a change.",
        "inputSchema":{"type":"object","required":["action"],"additionalProperties":false,"properties":{
            "action":{"type":"string","enum":ACTIONS},
            "reference":{"type":"string","maxLength":64},
            "value":{"type":"string","maxLength":MAX_SHARE}
        }},
        "outputSchema":{"type":"object","required":["version","action","reference","data","locations"],
            "properties":{"version":{"type":"integer","const":1},"action":{"type":"string"},"reference":{"type":"string"},"data":{"type":"object"},"locations":{"type":"array","items":{"type":"object"}}}},
        "deferLoading":false
    })
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    pub action: String,
    pub reference: Option<String>,
    pub value: Option<String>,
}

impl Request {
    pub(crate) fn parse(value: &Value) -> Result<Self> {
        ensure!(
            value
                .as_object()
                .is_some_and(|args| args.values().all(Value::is_string)),
            "invalid_arguments"
        );
        let request: Self = serde_json::from_value(value.clone())
            .map_err(|_| anyhow::anyhow!("invalid_arguments"))?;
        request.validate()?;
        Ok(request)
    }

    fn validate(&self) -> Result<()> {
        let action = self.action.as_str();
        ensure!(ACTIONS.contains(&action), "unsupported");
        if action == "selection" {
            ensure!(self.reference.is_none(), "invalid_arguments");
        } else {
            ensure!(
                self.reference
                    .as_deref()
                    .is_some_and(|id| Uuid::try_parse(id).is_ok()),
                "invalid_reference"
            );
        }
        match action {
            "replace" | "patch" | "rename" | "apply_action" | "test" => {
                ensure!(self.value.is_some(), "missing_value")
            }
            "java" | "spring" => {}
            _ => ensure!(self.value.is_none(), "invalid_arguments"),
        }
        if let Some(value) = &self.value {
            ensure!(value.len() <= MAX_SHARE && !blocked(value), "restricted");
        }
        Ok(())
    }

    pub(crate) fn writes(&self) -> bool {
        if self.action.contains('.') {
            return crate::resources::mutating(&self.action);
        }
        matches!(
            self.action.as_str(),
            "replace" | "patch" | "rename" | "format" | "apply_action" | "undo" | "build" | "test"
        )
    }
    pub(crate) fn runs(&self) -> bool {
        matches!(self.action.as_str(), "test" | "build")
    }
}

fn blocked(value: &str) -> bool {
    sensitive(value)
        || value.chars().any(|c| {
            (c.is_control() && !matches!(c, '\t' | '\n' | '\r'))
                || matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}')
        })
}

// Manual attachments keep their native file identity, including line breaks.
// Tool approvals render paths as individual lines in a plain text preview.
fn tool_path(path: &RelPath) -> bool {
    let name = path.as_unix_str();
    name.len() <= 512
        && !name.chars().any(char::is_control)
        && !blocked(name)
        && shareable_path(path)
}

fn check_directory(absolute: &std::path::Path) -> Result<()> {
    ensure!(!absolute.starts_with(paths::config_dir()), "restricted");
    ensure!(
        !absolute.components().any(|component| {
            let name = component.as_os_str().to_string_lossy().to_ascii_lowercase();
            matches!(
                name.as_str(),
                ".agents"
                    | ".zed"
                    | ".luma"
                    | ".ssh"
                    | ".gnupg"
                    | ".secrets"
                    | ".idea"
                    | ".vscode"
                    | ".claude"
                    | ".codex"
                    | ".aws"
                    | ".kube"
            )
        }),
        "restricted"
    );
    Ok(())
}

fn path_may_be_shared(path: &ProjectPath, cx: &App) -> bool {
    !DisableAiSettings::get_global(cx).disable_ai
        && !DisableAiSettings::get(Some(path.into()), cx).disable_ai
        && [
            WorktreeSettings::get_global(cx),
            WorktreeSettings::get(Some(path.into()), cx),
        ]
        .iter()
        .all(|settings| {
            !settings.is_path_private(&path.path)
                && !settings.is_path_excluded(&path.path)
                && !settings.is_path_hidden(&path.path)
        })
}

fn check_path(project: &Project, path: &ProjectPath, write: bool, cx: &App) -> Result<()> {
    ensure!(
        project.is_local() && !project.is_shared() && project.visible_worktrees(cx).count() == 1,
        "restricted"
    );
    let tree = project
        .worktree_for_id(path.worktree_id, cx)
        .context("stale")?;
    ensure!(
        project.visible_worktrees(cx).next().as_ref() == Some(&tree),
        "different_project"
    );
    let tree = tree.read(cx);
    ensure!(
        tree.is_local()
            && tool_path(&path.path)
            && path_may_be_shared(path, cx)
            && path
                .path
                .ancestors()
                .all(|part| tree
                    .entry_for_path(part)
                    .is_some_and(|entry| !entry.is_private
                        && !entry.is_ignored
                        && !entry.is_external
                        && !entry.is_fifo
                        && !entry.is_hidden
                        && entry.canonical_path.is_none()))
            && tree
                .entry_for_path(&path.path)
                .is_some_and(|entry| entry.is_file()),
        "restricted"
    );
    for settings in [
        WorktreeSettings::get_global(cx),
        WorktreeSettings::get(Some(path.into()), cx),
    ] {
        ensure!(
            !write || !settings.is_path_read_only(&path.path),
            "restricted"
        );
    }
    let absolute = project.absolute_path(path, cx).context("stale")?;
    check_directory(&absolute)?;
    if write {
        ensure!(
            !project.is_read_only(cx) && !project.is_generated_java(&absolute),
            "read_only"
        );
    }
    if !project.fs().is_fake() {
        let root = tree.abs_path();
        let relative = absolute
            .strip_prefix(&root)
            .map_err(|_| anyhow::anyhow!("restricted"))?;
        let canonical = absolute.canonicalize().context("restricted")?;
        check_directory(&canonical)?;
        ensure!(
            canonical == root.canonicalize().context("restricted")?.join(relative),
            "restricted"
        );
    }
    Ok(())
}

#[derive(Clone)]
struct Document {
    buffer: Entity<Buffer>,
    path: ProjectPath,
    entry: worktree::ProjectEntryId,
    range: Range<usize>,
    version: clock::Global,
    disk: language::DiskState,
    metadata: Option<(u64, std::time::SystemTime)>,
}

// A pending transport reply must not keep a closed document alive.
#[derive(Clone, PartialEq)]
struct TargetVersion {
    buffer: WeakEntity<Buffer>,
    entry: worktree::ProjectEntryId,
    clock: clock::Global,
    disk: language::DiskState,
    metadata: Option<(u64, std::time::SystemTime)>,
}

impl Document {
    fn capture(
        project: &Project,
        buffer: &Entity<Buffer>,
        range: Range<usize>,
        write: bool,
        cx: &App,
    ) -> Result<Self> {
        let current = buffer.read(cx);
        let file = current.file().context("document_unavailable")?;
        let path = ProjectPath::from_file(file.as_ref(), cx);
        check_path(project, &path, write, cx)?;
        ensure!(
            project.get_open_buffer(&path, cx).as_ref() == Some(buffer),
            "different_project"
        );
        ensure!(
            !current.has_conflict()
                && !file.is_private()
                && file.disk_state().exists()
                && (!write || current.capability().editable()),
            "stale"
        );
        ensure!(
            range.start <= range.end
                && range.end <= current.len()
                && current.clip_offset(range.start, text::Bias::Left) == range.start
                && current.clip_offset(range.end, text::Bias::Left) == range.end,
            "invalid_range"
        );
        let entry = project
            .worktree_for_id(path.worktree_id, cx)
            .context("stale")?
            .read(cx)
            .entry_for_path(&path.path)
            .context("stale")?
            .id;
        // Watchers can lag an external write until after the user clicks Allow.
        let metadata = if project.fs().is_fake() {
            None
        } else {
            let absolute = project.absolute_path(&path, cx).context("stale")?;
            let metadata = std::fs::symlink_metadata(absolute).context("stale")?;
            ensure!(metadata.is_file(), "stale");
            Some((metadata.len(), metadata.modified().context("stale")?))
        };
        Ok(Self {
            buffer: buffer.clone(),
            path,
            entry,
            range,
            version: current.version(),
            disk: file.disk_state(),
            metadata,
        })
    }

    fn validate(&self, project: &Project, write: bool, disk: bool, cx: &App) -> Result<()> {
        let now = Self::capture(project, &self.buffer, self.range.clone(), write, cx)?;
        ensure!(
            self.version == now.version
                && self.entry == now.entry
                && self.path == now.path
                && (!disk || (self.disk == now.disk && self.metadata == now.metadata)),
            "stale"
        );
        Ok(())
    }

    fn target_version(&self) -> TargetVersion {
        TargetVersion {
            buffer: self.buffer.downgrade(),
            entry: self.entry,
            clock: self.version.clone(),
            disk: self.disk,
            metadata: self.metadata,
        }
    }

    fn location(&self, cx: &App) -> Location {
        let current = self.buffer.read(cx);
        let point = current.offset_to_point(self.range.start);
        Location {
            buffer: self.buffer.clone(),
            evidence: None,
            path: self.path.clone(),
            version: self.target_version(),
            range: self.range.clone(),
            line: point.row + 1,
            column: point.column + 1,
        }
    }

    fn excerpt(&self, cx: &App) -> Result<String> {
        let buffer = self.buffer.read(cx);
        ensure!(self.range.len() <= MAX_SHARE, "too_large");
        let low = buffer.clip_offset(self.range.start.saturating_sub(256), text::Bias::Left);
        let high = buffer.clip_offset((self.range.end + 256).min(buffer.len()), text::Bias::Right);
        ensure!(
            !blocked(&buffer.text_for_range(low..high).collect::<String>()),
            "restricted"
        );
        Ok(buffer.text_for_range(self.range.clone()).collect())
    }
}

#[derive(Clone)]
pub(crate) struct Session(Rc<Scope>);
struct Scope {
    project: WeakEntity<Project>,
    trust: Trust,
    selection: RefCell<Document>,
    reference: RefCell<String>,
    edits: bool,
    tasks: Cell<bool>,
    task_generation: Cell<u64>,
    revoked: std::sync::Arc<std::sync::atomic::AtomicBool>,
    history: RefCell<Vec<Change>>,
    baseline: bool,
    initial_version: clock::Global,
    diagnostics: RefCell<HashMap<String, BTreeSet<String>>>,
    actions: RefCell<BTreeSet<String>>,
    report: RefCell<Report>,
    busy: Cell<bool>,
}

struct Change {
    previous: Document,
    files: Vec<(Document, text::TransactionId)>,
    preview: String,
}

// A report or a copied link can outlive its sharing grant. A new grant for
// the same source must not revive the previous result.
struct Evidence {
    task_generation: u64,
    scope: std::rc::Weak<Scope>,
    proof: Option<semantic::Proof>,
}

impl Evidence {
    fn verify(&self, cx: &mut App) -> Result<Entity<Project>> {
        let session = Session(self.scope.upgrade().context("revoked")?);
        let project = session.project(cx)?;
        if let Some(proof) = &self.proof {
            if matches!(proof, semantic::Proof::Test(_)) {
                ensure!(
                    session.0.tasks.get()
                        && session.0.task_generation.get() == self.task_generation,
                    "revoked"
                );
            }
            proof.verify(&project, &session.0.selection.borrow().buffer, cx)?;
        }
        Ok(project)
    }
}

struct Edit {
    target: Document,
    result_range: Range<usize>,
    edits: Vec<(Range<usize>, String)>,
}
enum Operation {
    Read(Value),
    Edit(Vec<Edit>),
    Undo,
    Task(verification::Job),
}
pub(crate) struct Plan {
    pub detail: String,
    session: Session,
    request: Request,
    source: Document,
    operation: Operation,
    locations: Vec<Document>,
    reference: String,
    proof: Option<semantic::Proof>,
}

impl Session {
    pub fn new(
        project: &Entity<Project>,
        buffer: &Entity<Buffer>,
        range: Range<usize>,
        edits: bool,
        cx: &mut App,
    ) -> Result<Self> {
        ensure!(ide::allowed(project, cx), "restricted");
        let trust = Trust::new(project, &project.read(cx).default_path_list(cx), cx)?;
        let selection = Document::capture(project.read(cx), buffer, range, false, cx)?;
        selection.excerpt(cx)?;
        let reference = Uuid::new_v4().to_string();
        let report = Report::new(&selection, edits, cx);
        let initial_version = selection.version.clone();
        let baseline = buffer.read(cx).is_dirty()
            || project
                .read(cx)
                .git_store()
                .read(cx)
                .project_path_git_status(&selection.path, cx)
                .is_some();
        let session = Self(Rc::new(Scope {
            project: project.downgrade(),
            trust,
            baseline,
            initial_version,
            selection: RefCell::new(selection),
            reference: RefCell::new(reference),
            edits,
            tasks: Cell::default(),
            task_generation: Cell::default(),
            revoked: Default::default(),
            history: RefCell::default(),
            diagnostics: RefCell::default(),
            actions: RefCell::default(),
            report: RefCell::new(report),
            busy: Cell::default(),
        }));
        session.0.report.borrow_mut().bind(&session, None);
        Ok(session)
    }

    fn project(&self, cx: &mut App) -> Result<Entity<Project>> {
        let project = self.0.project.upgrade().context("stale")?;
        ensure!(
            !self.0.revoked.load(std::sync::atomic::Ordering::Acquire)
                && ide::allowed(&project, cx),
            "revoked"
        );
        self.0
            .trust
            .check(cx)
            .map_err(|_| anyhow::anyhow!("revoked"))?;
        Ok(project)
    }

    fn validate(
        &self,
        request: &Request,
        reference: &str,
        cx: &mut App,
    ) -> Result<Entity<Project>> {
        let project = self.project(cx)?;
        ensure!(
            *self.0.reference.borrow() == reference
                && request
                    .reference
                    .as_deref()
                    .is_none_or(|target| target == reference),
            "stale"
        );
        ensure!(!request.writes() || self.0.edits, "read_only");
        ensure!(!request.runs() || self.0.tasks.get(), "tasks_disabled");
        self.0
            .selection
            .borrow()
            .validate(project.read(cx), request.writes(), false, cx)?;
        Ok(project)
    }

    pub fn prepare(&self, request: Request, cx: &mut App) -> Task<Result<Plan>> {
        let session = self.clone();
        let reference = self.0.reference.borrow().clone();
        let start = (|| {
            request.validate()?;
            let project = self.validate(&request, &reference, cx)?;
            let source = self.0.selection.borrow().clone();
            let source = Document::capture(
                project.read(cx),
                &source.buffer,
                source.range,
                request.writes(),
                cx,
            )?;
            let text = source.excerpt(cx)?;
            if request.action == "apply_action" {
                let allowed = std::mem::take(&mut *self.0.actions.borrow_mut());
                ensure!(
                    request
                        .value
                        .as_ref()
                        .is_some_and(|id| allowed.contains(id)),
                    "stale_action"
                );
            }
            anyhow::Ok((project, source, text))
        })();
        cx.spawn(async move |cx| {
            let (project, source, text) = start?;
            let action_name = request.action.clone();
            let action = action_name.as_str();
            let value = request.value.as_deref();
            let output = match action {
                "selection" => cx.update(|cx| semantic::Semantic {
                    data: json!({"text":text,"unsaved":source.buffer.read(cx).is_dirty(),"truncated":false}),
                    ..Default::default()
                }),
                "replace" | "patch" => {
                    let replacement = value.context("missing_value")?;
                    let replacement = if action == "patch" {
                        let patch = diffy::Patch::from_str(replacement).map_err(|_| anyhow::anyhow!("invalid_patch"))?;
                        diffy::apply(&text, &patch).map_err(|_| anyhow::anyhow!("patch_conflict"))?
                    } else {
                        replacement.to_owned()
                    };
                    ensure!(replacement != text && !blocked(&replacement) && replacement.len() <= MAX_SHARE, "invalid_edit");
                    semantic::Semantic {
                        edits: vec![(source.buffer.clone(), source.version.clone(), vec![(source.range.clone(), replacement)])],
                        ..Default::default()
                    }
                }
                "test" | "build" | "undo" => semantic::Semantic::default(),
                "git" | "diff" | "debug" => cx.update(|cx| verification::inspect(project.clone(), &source, action, cx)).await?,
                _ => {
                    cx.update(|cx| semantic::query(project.clone(), source.buffer.clone(), source.range.clone(), action, value, cx))
                        .await?
                }
            };
            cx.update(|cx| session.build_plan(request, reference, source, output, cx))
        })
    }

    fn build_plan(
        self,
        request: Request,
        reference: String,
        source: Document,
        mut output: semantic::Semantic,
        cx: &mut App,
    ) -> Result<Plan> {
        let action = request.action.as_str();
        let project = self.validate(&request, &reference, cx)?;
        if let Some(proof) = &output.proof {
            proof.verify(&project, &source.buffer, cx)?;
        }
        let project = project.read(cx);
        source.validate(project, request.writes(), true, cx)?;
        if matches!(action, "git" | "diff") {
            let attribution = if self
                .0
                .history
                .borrow()
                .iter()
                .rev()
                .flat_map(|change| &change.files)
                .any(|(document, _)| {
                    document.buffer == source.buffer && document.version == source.version
                }) {
                "verified_editor_transaction"
            } else if source.version != self.0.initial_version {
                "concurrent_or_external"
            } else {
                "unknown"
            };
            output.data["bufferOrigin"] = json!(attribution);
            output.data["preexistingChanges"] = json!(self.0.baseline);
        }
        let location = source.location(cx);
        let mut detail = format!(
            "{} · {}:{}:{}\n",
            action,
            source.path.path.as_unix_str(),
            location.line,
            location.column
        );
        let mut locations = vec![source.clone()];
        for (buffer, range) in output.locations.into_iter().take(40) {
            let target = Document::capture(project, &buffer, range, false, cx)?;
            if !locations
                .iter()
                .any(|item| item.buffer == target.buffer && item.range == target.range)
            {
                locations.push(target);
            }
        }
        let operation = if request.runs() {
            let job = verification::Job::new(project, &source, &request, cx)?;
            output.proof = job.proof();
            detail.push_str(&job.preview());
            Operation::Task(job)
        } else if action == "undo" {
            let history = self.0.history.borrow();
            let change = history.last().context("nothing_to_undo")?;
            change.validate(project, cx)?;
            detail.push_str(&change.preview);
            Operation::Undo
        } else if !output.edits.is_empty() {
            ensure!(request.writes() && output.edits.len() <= 16, "invalid_edit");
            let mut edits = Vec::new();
            let mut unique = BTreeSet::new();
            for (buffer, version, mut changes) in output.edits {
                ensure!(
                    !changes.is_empty()
                        && changes.len() <= 128
                        && unique.insert(buffer.entity_id().as_u64()),
                    "invalid_edit"
                );
                changes.sort_by_key(|(range, _)| range.start);
                let target = Document::capture(
                    project,
                    &buffer,
                    changes.first().context("invalid_edit")?.0.clone(),
                    true,
                    cx,
                )?;
                ensure!(
                    target.version == version
                        && !changes
                            .windows(2)
                            .any(|pair| pair[0].0.end > pair[1].0.start
                                || pair[0].0.start == pair[1].0.start),
                    "stale"
                );
                for (range, new) in &changes {
                    let region = Document::capture(project, &buffer, range.clone(), true, cx)?;
                    let old = region.excerpt(cx)?;
                    ensure!(
                        new != &old
                            && !blocked(new)
                            && new.len() <= MAX_SHARE
                            && !new.contains('\r'),
                        "invalid_edit"
                    );
                    let site = region.location(cx);
                    if region.path != source.path || region.range != source.range {
                        detail.push_str(&format!(
                            "\n{}:{}:{}\n",
                            region.path.path.as_unix_str(),
                            site.line,
                            site.column
                        ));
                    }
                    detail.push_str(&format!(
                        "\n- {}\n+ {}\n",
                        old.replace('\n', "\n- "),
                        new.replace('\n', "\n+ ")
                    ));
                    ensure!(detail.len() <= MAX_OUTPUT, "too_large");
                }
                let start = target.range.start;
                let end = start + changes.first().context("invalid_edit")?.1.len();
                edits.push(Edit {
                    target,
                    result_range: start..end,
                    edits: changes,
                });
            }
            Operation::Edit(edits)
        } else {
            ensure!(!request.writes(), "no_edits");
            if matches!(action, "diagnostics" | "quality") {
                self.changes(action, &mut output.data);
            }
            let bytes = serde_json::to_string_pretty(&output.data)?;
            ensure!(
                bytes.len() <= MAX_OUTPUT && !sensitive(&bytes),
                "restricted_or_too_large"
            );
            for item in locations.iter().skip(1) {
                let site = item.location(cx);
                detail.push_str(&format!(
                    "→ {}:{}:{}\n",
                    item.path.path.as_unix_str(),
                    site.line,
                    site.column
                ));
            }
            detail.push_str(&summary(action, &output.data));
            ensure!(detail.len() <= MAX_OUTPUT, "too_large");
            Operation::Read(output.data)
        };
        Ok(Plan {
            session: self,
            request,
            reference,
            source,
            operation,
            locations,
            detail,
            proof: output.proof,
        })
    }

    fn changes(&self, action: &str, data: &mut Value) {
        if data["status"] == "published"
            && let Some(rows) = data["diagnostics"].as_array()
        {
            let now = rows
                .iter()
                .filter_map(|row| row["id"].as_str().map(str::to_owned))
                .collect::<BTreeSet<_>>();
            if let Some(previous) = self.0.diagnostics.borrow().get(action) {
                data["added"] = json!(now.difference(previous).collect::<Vec<_>>());
                data["removed"] = json!(previous.difference(&now).collect::<Vec<_>>());
            }
        }
    }
}

impl Change {
    fn validate(&self, project: &Project, cx: &App) -> Result<()> {
        for (file, id) in &self.files {
            file.validate(project, true, false, cx)?;
            ensure!(
                file.buffer
                    .read(cx)
                    .peek_undo_stack()
                    .is_some_and(|entry| entry.transaction_id() == *id),
                "undo_conflict"
            );
        }
        Ok(())
    }
}

impl Plan {
    pub fn execute(self, cx: &mut App) -> Task<Result<Value>> {
        let project = match self.session.validate(&self.request, &self.reference, cx) {
            Ok(project) => project,
            Err(error) => return Task::ready(Err(error)),
        };
        // Only background jobs can yield. All editor mutations share one
        // foreground turn with the final, all-document preflight.
        let Self {
            session,
            request,
            source,
            operation,
            mut locations,
            detail,
            reference,
            proof,
        } = self;
        let prepared = (|| {
            if request.action == "debug" {
                let current = verification::paused(&project, &source, cx)?;
                ensure!(
                    current.locations.iter().all(|(buffer, range)| locations
                        .iter()
                        .skip(1)
                        .any(|site| site.buffer == *buffer && site.range == *range)),
                    "stale"
                );
            }
            if let Some(proof) = &proof {
                proof.verify(&project, &source.buffer, cx)?;
            }
            let project = project.read(cx);
            if matches!(request.action.as_str(), "git" | "diff") {
                verification::git_access(project, &source, request.action == "diff", cx)?;
            }
            source.validate(project, request.writes(), true, cx)?;
            for document in &locations {
                document.validate(project, false, true, cx)?;
            }
            match &operation {
                Operation::Edit(changes) => {
                    for edit in changes {
                        edit.target.validate(project, true, true, cx)?;
                    }
                }
                Operation::Undo => session
                    .0
                    .history
                    .borrow()
                    .last()
                    .context("nothing_to_undo")?
                    .validate(project, cx)?,
                Operation::Task(job) => job.validate(project, &source, cx)?,
                _ => {}
            }
            anyhow::Ok(())
        })();
        if let Err(error) = prepared {
            return Task::ready(Err(error));
        }
        let result = (|| {
            let action = request.action.as_str();
            match operation {
                Operation::Read(data) => {
                    if matches!(action, "diagnostics" | "quality")
                        && data["status"] == "published"
                        && let Some(list) = data["diagnostics"].as_array()
                    {
                        session.0.diagnostics.borrow_mut().insert(
                            action.to_owned(),
                            list.iter()
                                .filter_map(|row| row["id"].as_str().map(str::to_owned))
                                .collect(),
                        );
                    }
                    if action == "actions" {
                        *session.0.actions.borrow_mut() = data["actions"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|row| row["id"].as_str().map(str::to_owned))
                            .collect();
                    }
                    Ok(Task::ready(Ok(data)))
                }
                Operation::Edit(changes) => {
                    let mut changed = Change {
                        previous: source.clone(),
                        files: Vec::new(),
                        preview: detail.clone(),
                    };
                    locations.clear();
                    let snapshots = (!project.read(cx).fs().is_fake()).then(|| {
                        changes
                            .iter()
                            .map(|change| {
                                let buffer = &change.target.buffer;
                                (buffer.clone(), buffer.read(cx).text_snapshot())
                            })
                            .collect()
                    });
                    // A foreign outer transaction would absorb our edit and leave
                    // us without an undo ID. Reserve every buffer before writing.
                    let mut reserved = Vec::new();
                    for edit in &changes {
                        let file = &edit.target.buffer;
                        let id = file.update(cx, |buffer, _| {
                            buffer.finalize_last_transaction();
                            buffer.start_transaction()
                        });
                        if let Some(id) = id {
                            reserved.push((file.clone(), id));
                        } else {
                            file.update(cx, |buffer, cx| {
                                buffer.end_transaction(cx);
                            });
                            for (previous, _) in reserved {
                                previous.update(cx, |buffer, cx| {
                                    buffer.end_transaction(cx);
                                });
                            }
                            bail!("transaction_busy");
                        }
                    }
                    for (edit, (_, id)) in changes.into_iter().zip(reserved) {
                        let file = &edit.target.buffer;
                        let mut shift = 0isize;
                        let mut selected = None;
                        if *file == source.buffer {
                            for (range, text) in &edit.edits {
                                if range.end <= source.range.start && range != &source.range {
                                    shift += text.len() as isize - range.len() as isize;
                                } else if range.start <= source.range.start
                                    && range.end >= source.range.end
                                {
                                    let start = range.start.saturating_add_signed(shift);
                                    selected = Some(start..start + text.len());
                                }
                            }
                        }
                        let result_range = edit.result_range;
                        let version = file.update(cx, |buffer, cx| {
                            buffer.edit(edit.edits, None, cx);
                            let ended = buffer
                                .end_transaction_with_source(language::BufferEditSource::Agent, cx);
                            debug_assert_eq!(ended, Some(id));
                            buffer.finalize_last_transaction();
                            buffer.version()
                        });
                        let document = Document {
                            range: result_range.clone(),
                            version,
                            ..edit.target.clone()
                        };
                        if *file == source.buffer {
                            let selection = selected.unwrap_or_else(|| {
                                if shift == 0 {
                                    result_range
                                } else {
                                    let offset = source
                                        .range
                                        .start
                                        .saturating_add_signed(shift)
                                        .min(file.read(cx).len());
                                    let offset =
                                        file.read(cx).clip_offset(offset, text::Bias::Left);
                                    offset..offset
                                }
                            });
                            *session.0.selection.borrow_mut() = Document {
                                range: selection,
                                ..document.clone()
                            };
                        }
                        locations.push(document.clone());
                        changed.files.push((document, id));
                    }
                    if let Some(snapshots) = snapshots {
                        project
                            .update(cx, |project, cx| {
                                project.record_buffer_history(
                                    project::local_history::HistorySource::Agent,
                                    snapshots,
                                    cx,
                                )
                            })
                            .detach_and_log_err(cx);
                    }
                    let mut history = session.0.history.borrow_mut();
                    if history.len() >= 16 {
                        history.remove(0);
                    }
                    let count = changed.files.len();
                    history.push(changed);
                    session.rotate();
                    Ok(Task::ready(Ok(
                        json!({"applied":true,"files":count,"saved":false}),
                    )))
                }
                Operation::Undo => {
                    let mut history = session.0.history.borrow_mut();
                    let change = history.pop().context("nothing_to_undo")?;
                    let mut restored = Vec::new();
                    for (file, id) in change.files {
                        ensure!(
                            file.buffer
                                .update(cx, |buffer, cx| buffer.undo_transaction(id, cx)),
                            "undo_conflict"
                        );
                        restored.push(file.buffer);
                    }
                    let previous = change.previous;
                    let bound = Document::capture(
                        project.read(cx),
                        &previous.buffer,
                        previous.range,
                        true,
                        cx,
                    )?;
                    locations = vec![bound.clone()];
                    *session.0.selection.borrow_mut() = bound;
                    if let Some(last) = history.last_mut() {
                        for (file, id) in &mut last.files {
                            let buffer = file.buffer.read(cx);
                            if restored.contains(&file.buffer)
                                && buffer
                                    .peek_undo_stack()
                                    .is_some_and(|e| e.transaction_id() == *id)
                            {
                                file.version = buffer.version();
                            }
                        }
                    }
                    session.rotate();
                    Ok(Task::ready(Ok(json!({"undone":true,"saved":false}))))
                }
                Operation::Task(job) => Ok(job.start(cx)),
            }
        })();
        let result: Task<Result<Value>> = match result {
            Ok(task) => task,
            Err(error) => return Task::ready(Err(error)),
        };
        let after = session.0.reference.borrow().clone();
        cx.spawn(async move |cx| {
            let mut data = result.await?;
            if request.runs() {
                verification::failure_sites(&session,&source,&mut data,&mut locations,cx).await?;
            }
            cx.update(|cx| {
                let project = session.project(cx)?;
                ensure!(after == *session.0.reference.borrow() && (request.writes() || reference == after), "stale");
                if request.runs() {
                    ensure!(session.0.tasks.get(), "revoked");
                    source.validate(project.read(cx), false, true, cx)?;
                }
                if let Some(proof) = &proof
                    && !request.writes()
                {
                    proof.verify(&project, &source.buffer, cx)?;
                }
                if matches!(request.action.as_str(), "git" | "diff") {
                    verification::git_access(project.read(cx), &source, request.action == "diff", cx)?;
                }
                let mut links = Vec::new();
                for target in &locations {
                    target.validate(project.read(cx), false, false, cx)?;
                    links.push(target.location(cx));
                }
                let value = json!({"version":1,"reference":after,"action":request.action,"data":data,
                    "locations":links.iter().map(|location|location.display(cx)).collect::<Vec<_>>()});
                let bytes = serde_json::to_string(&value)?;
                ensure!(bytes.len() <= MAX_OUTPUT && !sensitive(&bytes), "restricted_or_too_large");
                let mut report = session.0.report.borrow_mut();
                report.locations = links;
                report.action = request.action.clone();
                report.bind(&session, if request.writes() && !request.runs() { None } else { proof });
                report.summary = summary(&request.action, &data);
                report.hunks.clear();
                if request.action == "diff" {
                    for stage in ["unstaged", "staged"] {
                        let Some(diff) = data[stage].as_str() else { continue };
                        for hunk in diff.split("\n@@ ").skip(1).take(8) {
                            report.hunks.push(format!("{stage}\n@@ {hunk}"));
                        }
                    }
                }
                report.undo_available = !session.0.history.borrow().is_empty();
                Ok(value)
            })
        })
    }
}

impl Session {
    fn rotate(&self) {
        *self.0.reference.borrow_mut() = Uuid::new_v4().to_string();
        self.0.actions.borrow_mut().clear();
    }
}

fn summary(action: &str, data: &Value) -> String {
    match action {
        "selection" => format!(
            "{} · {} B\n{}",
            if data["unsaved"] == true {
                ui::t("Unsaved")
            } else {
                ui::t("Saved")
            },
            data["text"].as_str().map_or(0, str::len),
            data["text"].as_str().unwrap_or_default()
        ),
        "git" | "diff" => {
            let mut text = format!(
                "{} · {} · {} {}\n{}",
                data["worktree"].as_str().unwrap_or_default(),
                match data["bufferOrigin"].as_str() {
                    Some("verified_editor_transaction") => ui::t("IDE edit"),
                    Some("concurrent_or_external") => ui::t("External change"),
                    _ => ui::t("Unknown"),
                },
                ui::t("Pre-existing changes"),
                if data["preexistingChanges"] == true {
                    ui::t("Yes")
                } else {
                    ui::t("No")
                },
                data["status"].as_str().unwrap_or_default()
            );
            for (key, title) in [
                ("unstaged", ui::t("Review unstaged changes")),
                ("staged", ui::t("Review staged changes")),
            ] {
                if let Some(diff) = data[key].as_str() {
                    text.push_str(&format!("\n{title}\n{diff}"));
                }
            }
            text
        }
        "test" | "build" => format!(
            "{} · {} {}\n{}",
            match data["outcome"].as_str() {
                _ if data["stale"] == true => ui::t("Test results are out of date"),
                Some("all_skipped") => ui::t("All tests skipped"),
                Some("no_target") => ui::t("No tests ran"),
                Some("cancelled") => ui::t("Cancelled"),
                Some("truncated") => ui::t("Test report truncated"),
                Some("missing_report") => ui::t("Incomplete test report"),
                _ if data["success"] == true => ui::t("Completed"),
                _ => ui::t("Failed"),
            },
            ui::t("Exit code"),
            data["exitCode"],
            data["tests"]
                .as_str()
                .unwrap_or_else(|| ui::t("No test report"))
        ),
        "undo" => ui::t("Editor change undone").into(),
        _ if data["applied"] == true => ui::t("Editor change applied").into(),
        "diagnostics" | "quality" if data["diagnostics"].is_array() => {
            let rows = data["diagnostics"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|row| {
                    format!(
                        "{} · {} · {}",
                        row["source"].as_str().unwrap_or("LSP"),
                        row["code"],
                        row["message"].as_str().unwrap_or("—")
                    )
                })
                .collect::<Vec<_>>();
            let text = if rows.is_empty() {
                ui::t("No diagnostics recorded").to_string()
            } else {
                rows.join("\n")
            };
            let delta = match (data["added"].as_array(), data["removed"].as_array()) {
                (Some(added), Some(removed)) => format!("\n+{}  −{}", added.len(), removed.len()),
                _ => String::new(),
            };
            format!(
                "{} · {}\n{text}{delta}",
                if data["status"] == "partial" {
                    ui::t("Partial results")
                } else {
                    ui::t("Completed")
                },
                ui::t("Latest published diagnostics")
            )
        }
        "java" | "spring"
            if data["records"]
                .as_array()
                .is_some_and(|list| !list.is_empty()) =>
        {
            let mut lines = Vec::new();
            for row in data["records"].as_array().into_iter().flatten() {
                let details = match row["detail"].as_object() {
                    Some(fields) => fields
                        .iter()
                        .map(|(key, value)| {
                            format!(
                                "{key} {}",
                                value
                                    .as_str()
                                    .map_or_else(|| value.to_string(), str::to_owned)
                            )
                        })
                        .collect::<Vec<_>>()
                        .join(" · "),
                    None => row["detail"].to_string(),
                };
                lines.push(format!(
                    "{} · {} · {}\n{}  {}",
                    row["source"].as_str().unwrap_or("IDE"),
                    row["kind"].as_str().unwrap_or(""),
                    row["name"].as_str().unwrap_or(""),
                    row["path"].as_str().unwrap_or(""),
                    details
                ));
            }
            format!(
                "{} · {}\n{}",
                if data["status"] == "ok" {
                    ui::t("Completed")
                } else {
                    ui::t("Partial results")
                },
                lines.len(),
                lines.join("\n")
            )
        }
        _ if data["status"] == "not_ready" => format!(
            "{}\n{}",
            ui::t("Awaiting index"),
            data["reason"].as_str().unwrap_or("not_ready")
        ),
        _ if data["status"] == "ok"
            && data.as_object().is_some_and(|object| {
                object
                    .keys()
                    .all(|key| matches!(key.as_str(), "status" | "truncated"))
            }) =>
        {
            if data["truncated"] == true {
                ui::t("Truncated").into()
            } else {
                ui::t("Completed").into()
            }
        }
        _ => serde_json::to_string_pretty(data).unwrap_or_else(|_| ui::t("Unavailable").into()),
    }
}

#[cfg(test)]
mod tests;
