use super::*;
use anyhow::{Context as _, ensure};
use gpui::EntityId;
use ide_ai::prompt_enhancer::is_sensitive;
use project::{DisableAiSettings, ProjectItem as _, trusted_worktrees::TrustedWorktrees};
use serde::{Deserialize, Serialize};
use std::{
    hash::{BuildHasher as _, RandomState},
    path::{Component, Path},
    sync::LazyLock,
};
use text::{ToOffset as _, ToPoint as _};
use util::{path_list::PathList, rel_path::RelPath};

const SNAPSHOT_KEY: &str = "luma.dev/editor-context";
pub(super) const SYMBOL_ORIGIN_KEY: &str = "luma.dev/symbol-origin";
const SNAPSHOT_BYTES: usize = 8 * 1024;
const CONTEXT_BYTES: usize = 64 * 1024;
const CURSOR_LINES: u32 = 4;

pub(crate) fn unavailable() -> &'static str {
    ui::t(
        "This context is private, outside the workspace or no longer available. Remove it before sending.",
    )
}

pub(crate) fn reselect_symbol() -> &'static str {
    ui::t("This symbol is no longer available. Remove it and select it again.")
}

fn single_local_folder(project: &Project, cx: &App) -> Result<Entity<Worktree>> {
    let mut folders = project.visible_worktrees(cx);
    let folder = folders
        .next()
        .context(ui::t("Open a workspace folder to share context."))?;
    ensure!(
        project.is_local()
            && !project.is_shared()
            && folders.next().is_none()
            && folder.read(cx).is_local()
            && !folder.read(cx).is_single_file(),
        ui::t("Context requires one local, unshared workspace folder.")
    );
    Ok(folder)
}

pub(crate) fn trusted_folder(project: &Entity<Project>, cx: &mut App) -> Result<Entity<Worktree>> {
    let folder = single_local_folder(project.read(cx), cx)?;
    let store = project.read(cx).worktree_store();
    let id = folder.read(cx).id();
    ensure!(
        ai_allowed(folder.read(cx), RelPath::empty(), cx),
        ui::t("AI is disabled for this project.")
    );
    let authorized = TrustedWorktrees::try_get_global(cx)
        .is_some_and(|trusted| trusted.update(cx, |trusted, cx| trusted.can_trust(&store, id, cx)));
    ensure!(
        authorized,
        ui::t("Trust this workspace before sharing context.")
    );
    Ok(folder)
}

fn ai_allowed(tree: &Worktree, path: &RelPath, cx: &App) -> bool {
    !DisableAiSettings::get_global(cx).disable_ai
        && !DisableAiSettings::get(
            Some(settings::SettingsLocation {
                worktree_id: tree.id(),
                path,
            }),
            cx,
        )
        .disable_ai
}

pub(crate) use agent_servers::code::shareable_path;

pub(crate) fn permitted_entry(tree: &Worktree, path: &RelPath) -> bool {
    permitted_entry_for_source(tree, path, false)
}

fn permitted_entry_for_source(tree: &Worktree, path: &RelPath, skill: bool) -> bool {
    (path.is_empty() || shareable_path(path))
        && path.ancestors().all(|part| {
            tree.entry_for_path(part)
                .is_some_and(|entry| shareable_entry(entry, skill))
        })
}

fn shareable_entry(entry: &project::Entry, skill: bool) -> bool {
    !entry.is_private
        && !entry.is_ignored
        && !entry.is_external
        && !entry.is_fifo
        && (!entry.is_hidden || skill)
        && entry.canonical_path.is_none()
}

/// Opening the completion menu must never prompt for or change trust.
pub(crate) fn symbol_scope(
    project: &Project,
    cx: &App,
) -> Option<impl Fn(&ProjectPath) -> bool + Send + Sync + 'static + use<>> {
    let folder = single_local_folder(project, cx).ok()?;
    let tree = folder.read(cx);
    let id = tree.id();
    if !ai_allowed(tree, RelPath::empty(), cx) {
        return None;
    }
    TrustedWorktrees::try_get_global(cx)?
        .read(cx)
        .worktree_trust_version(&project.worktree_store(), id, cx)?;
    let visible = project::symbol_index::source_scope(project, id, cx)?;
    let disabled = cx
        .global::<settings::SettingsStore>()
        .local_settings(id)
        .filter_map(|(path, _)| (!ai_allowed(tree, &path, cx)).then_some(path))
        .collect::<Vec<_>>();
    Some(move |path: &ProjectPath| {
        path.worktree_id == id
            && !path.path.is_empty()
            && !disabled
                .iter()
                .any(|directory| path.path.starts_with(directory))
            && shareable_path(&path.path)
            && visible(path)
    })
}

pub(crate) fn checked_path(
    project: &Entity<Project>,
    absolute: &Path,
    cx: &mut App,
) -> Result<ProjectPath> {
    let folder = trusted_folder(project, cx)?;
    check_project_path(project.read(cx), folder.read(cx), absolute, false, cx)
}

pub(super) fn restored_origin(resource: &acp_v2::TextResourceContents) -> Option<&str> {
    resource
        .meta
        .as_ref()?
        .get(SYMBOL_ORIGIN_KEY)
        .map(|value| value.as_str().unwrap_or_default())
}

pub(crate) fn symbol_origin(
    project: &Entity<Project>,
    uri: &MentionUri,
    content: &str,
    cx: &App,
) -> Result<String> {
    let MentionUri::Symbol { abs_path, .. } = uri else {
        anyhow::bail!(reselect_symbol());
    };
    let owner = project.read(cx);
    let folder = single_local_folder(owner, cx)?;
    let tree = folder.read(cx);
    let trust = TrustedWorktrees::try_get_global(cx).context(reselect_symbol())?;
    let version = trust
        .read(cx)
        .worktree_trust_version(&owner.worktree_store(), tree.id(), cx)
        .context(reselect_symbol())?;
    let path = check_project_path(owner, tree, abs_path, false, cx)?;
    ensure!(
        project::symbol_index::can_inspect_source(owner, &path, false, cx)
            && path.path.ancestors().all(|part| ai_allowed(tree, part, cx)),
        reselect_symbol()
    );
    let root = tree
        .entry_for_path(RelPath::empty())
        .context(reselect_symbol())?;
    let entry = tree.entry_for_path(&path.path).context(reselect_symbol())?;
    // The worktree can retain an entry ID across a same-path replacement, and
    // filesystem notifications can arrive after the user confirms a send.
    let created = if owner.fs().is_fake() {
        None
    } else {
        let metadata = abs_path
            .symlink_metadata()
            .map_err(|_| anyhow!(reselect_symbol()))?;
        ensure!(metadata.is_file(), reselect_symbol());
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            ensure!(entry.inode == metadata.ino(), reselect_symbol());
        }
        metadata.created().ok()
    };
    // This process-local fingerprint grants no access. After restarting, the
    // original period of trust cannot be established, so require reselection.
    static SESSION: LazyLock<RandomState> = LazyLock::new(RandomState::new);
    let fingerprint = SESSION.hash_one((
        project.entity_id(),
        folder.entity_id(),
        trust.entity_id(),
        version,
        root.id,
        root.inode,
        entry.id,
        entry.inode,
        created,
        uri,
        content,
    ));
    Ok(format!("{fingerprint:016x}"))
}

pub(crate) fn check_symbol_origin(
    project: &Entity<Project>,
    uri: &MentionUri,
    content: &str,
    origin: Option<&str>,
    cx: &App,
) -> Result<()> {
    if !matches!(uri, MentionUri::Symbol { .. }) && origin.is_none() {
        return Ok(());
    }
    let origin = origin.context(reselect_symbol())?;
    ensure!(
        symbol_origin(project, uri, content, cx)? == origin,
        reselect_symbol()
    );
    Ok(())
}

fn check_project_path(
    project: &Project,
    tree: &Worktree,
    absolute: &Path,
    skill: bool,
    cx: &App,
) -> Result<ProjectPath> {
    ensure!(
        absolute.is_absolute()
            && !absolute
                .components()
                .any(|part| matches!(part, Component::ParentDir)),
        unavailable()
    );
    let project_path = project
        .project_path_for_absolute_path(absolute, cx)
        .context(unavailable())?;
    ensure!(
        tree.id() == project_path.worktree_id
            && ai_allowed(tree, &project_path.path, cx)
            && permitted_entry_for_source(tree, &project_path.path, skill),
        unavailable()
    );
    // The index may not yet have observed a symlink replacement. Recheck on
    // attachment and dispatch; only the immutable buffer snapshot is shared.
    if !project.fs().is_fake() {
        let root = std::fs::canonicalize(tree.abs_path()).map_err(|_| anyhow!(unavailable()))?;
        let file = std::fs::canonicalize(absolute).map_err(|_| anyhow!(unavailable()))?;
        let relative = absolute
            .strip_prefix(tree.abs_path())
            .map_err(|_| anyhow!(unavailable()))?;
        ensure!(root.join(relative) == file, unavailable());
    }
    Ok(project_path)
}

pub(crate) fn check_git_diff(project: &Entity<Project>, text: &str, cx: &mut App) -> Result<()> {
    let tree = trusted_folder(project, cx)?;
    check_git_diff_targets(project.read(cx), tree.read(cx), text, cx)
}

fn check_skill_path(
    project: &Project,
    tree: &Worktree,
    name: &str,
    source: &str,
    file: &Path,
    cx: &App,
) -> Result<()> {
    if agent_skills::builtin_skill_content(file).is_some() {
        return Ok(());
    }
    ensure!(agent_skills::validate_name(name).is_ok(), unavailable());
    let global = source == agent_skills::SkillSource::Global.display_label() || source.is_empty();
    let expected = Path::new(name).join(agent_skills::SKILL_FILE_NAME);
    let local = tree
        .abs_path()
        .join(agent_skills::project_skills_relative_path())
        .join(&expected);
    if file == local {
        ensure!(global || source == tree.root_name_str(), unavailable());
        // This one manifest lives in a directory hidden by the default file
        // picker. The private, ignored and symlink checks still apply.
        check_project_path(project, tree, file, true, cx)?;
        return Ok(());
    }
    let root = agent_skills::global_skills_dir();
    ensure!(
        global && file == root.join(&expected) && !file.starts_with(tree.abs_path()),
        unavailable()
    );
    let canonical = std::fs::canonicalize(&root).map_err(|_| anyhow!(unavailable()))?;
    let resolved = std::fs::canonicalize(file).map_err(|_| anyhow!(unavailable()))?;
    ensure!(
        resolved == canonical.join(expected) && resolved.is_file(),
        unavailable()
    );
    Ok(())
}

fn check_git_diff_targets(project: &Project, tree: &Worktree, text: &str, cx: &App) -> Result<()> {
    ensure!(!text.trim().is_empty(), ui::t("No changes"));
    ensure!(
        text.len() <= CONTEXT_BYTES,
        ui::t("Attached text exceeds 64 KiB. Select a smaller excerpt or remove an attachment.")
    );
    check_text(text)?;
    let root = tree.abs_path();
    let repo = project.active_repository(cx).context(unavailable())?;
    ensure!(repo.read(cx).work_directory_abs_path == root, unavailable());
    let mut header = None;
    let mut in_hunk = false;
    let mut checked = collections::HashSet::default();
    for line in text.lines() {
        if line.starts_with("diff ") {
            let paths = line.strip_prefix("diff --git a/").context(unavailable())?;
            let (previous, current) = paths.split_once(" b/").context(unavailable())?;
            ensure!(!current.contains(" b/"), unavailable());
            for path in [previous, current] {
                if !checked.insert(path) {
                    continue;
                }
                ensure!(
                    !path.is_empty()
                        && !path.contains(['\\', '"'])
                        && !path.contains(char::is_control)
                        && Path::new(path)
                            .components()
                            .all(|part| matches!(part, Component::Normal(_))),
                    unavailable()
                );
                let path = check_project_path(project, tree, &root.join(path), false, cx)?;
                ensure!(
                    tree.entry_for_path(&path.path)
                        .is_some_and(|entry| entry.is_file()),
                    unavailable()
                );
            }
            header = Some((previous, current));
            in_hunk = false;
            continue;
        }
        let (previous, current) = header.context(unavailable())?;
        in_hunk |= line.starts_with("@@");
        if !in_hunk {
            // Pasted and restored patches are not necessarily the output of Git.
            // A benign file header cannot authorize a second target in its metadata.
            if let Some(path) = line.strip_prefix("--- ") {
                ensure!(
                    path == "/dev/null"
                        || path.trim_end_matches('\t').strip_prefix("a/") == Some(previous),
                    unavailable()
                );
            } else if let Some(path) = line.strip_prefix("+++ ") {
                ensure!(
                    path == "/dev/null"
                        || path.trim_end_matches('\t').strip_prefix("b/") == Some(current),
                    unavailable()
                );
            } else if let Some(path) = line
                .strip_prefix("rename from ")
                .or_else(|| line.strip_prefix("copy from "))
            {
                ensure!(path == previous, unavailable());
            } else if let Some(path) = line
                .strip_prefix("rename to ")
                .or_else(|| line.strip_prefix("copy to "))
            {
                ensure!(path == current, unavailable());
            }
        }
    }
    ensure!(header.is_some(), unavailable());
    Ok(())
}

pub(crate) fn check_text(text: &str) -> Result<()> {
    ensure!(
        !text.contains('\0') && !is_sensitive(text),
        ui::t("This attachment may contain credentials. Remove it before sending.")
    );
    Ok(())
}

pub(crate) fn check_excerpt(
    snapshot: &language::BufferSnapshot,
    range: Range<usize>,
) -> Result<String> {
    ensure!(
        range.start <= range.end && range.end <= snapshot.len(),
        unavailable()
    );
    ensure!(
        range.len() <= CONTEXT_BYTES,
        ui::t("Attached text exceeds 64 KiB. Select a smaller excerpt or remove an attachment.")
    );
    // A selection may begin inside a value, after the sensitive key.
    let row = snapshot.offset_to_point(range.start).row;
    let prefix = snapshot.point_to_offset(Point::new(row, 0));
    let nearby = snapshot.clip_offset(
        range.start.saturating_sub(256).max(prefix),
        text::Bias::Right,
    );
    let nearby_end = snapshot.clip_offset((range.end + 256).min(snapshot.len()), text::Bias::Left);
    check_text(
        &snapshot
            .text_for_range(nearby..nearby_end)
            .collect::<String>(),
    )?;
    Ok(snapshot.text_for_range(range).collect())
}

pub(crate) fn check_history_origin(
    project: &Entity<Project>,
    id: &agent_client_protocol::v2::schema::SessionId,
    cx: &mut App,
) -> Result<()> {
    let folder = trusted_folder(project, cx)?;
    let root = folder.read(cx).abs_path();
    let history = ide_ai::ThreadStore::try_global(cx).context(unavailable())?;
    let index =
        crate::thread_metadata_store::ThreadMetadataStore::try_global(cx).context(unavailable())?;
    let source = history
        .read(cx)
        .thread_from_session_id(id)
        .context(unavailable())?;
    ensure!(
        !history.read(cx).read_failed()
            && matches!(source.folder_paths.paths(),[path] if path.as_path()==root.as_ref())
            && index
                .read(cx)
                .history_for_mention(id, root.as_ref())
                .is_some(),
        unavailable()
    );
    Ok(())
}

pub(crate) fn check_mention(
    project: &Entity<Project>,
    uri: &MentionUri,
    cx: &mut App,
) -> Result<()> {
    match uri {
        MentionUri::File { abs_path }
        | MentionUri::Directory { abs_path }
        | MentionUri::Selection {
            abs_path: Some(abs_path),
            ..
        }
        | MentionUri::Symbol { abs_path, .. } => {
            checked_path(project, abs_path, cx)?;
        }
        MentionUri::MergeConflict { file_path } => {
            let tree = trusted_folder(project, cx)?;
            let path = tree.read(cx).abs_path().join(file_path);
            checked_path(project, &path, cx)?;
        }
        MentionUri::GitDiff { base_ref } => {
            ensure!(
                !base_ref.trim().is_empty()
                    && !base_ref.starts_with('-')
                    && !base_ref.contains(char::is_control),
                unavailable()
            );
            check_text(base_ref)?;
            trusted_folder(project, cx)?;
        }
        MentionUri::Skill {
            name,
            source,
            skill_file_path,
        } => {
            let tree = trusted_folder(project, cx)?;
            check_skill_path(
                project.read(cx),
                tree.read(cx),
                name,
                source,
                skill_file_path,
                cx,
            )?;
        }
        MentionUri::Thread { id, .. } => check_history_origin(project, id, cx)?,
        MentionUri::Rule { .. } => anyhow::bail!(unavailable()),
        MentionUri::Fetch { url } => {
            ensure!(
                matches!(url.scheme(), "http" | "https")
                    && url.username().is_empty()
                    && url.password().is_none(),
                unavailable()
            );
            check_text(url.as_str())?;
        }
        MentionUri::PastedImage { name } => {
            ensure!(!name.contains(['/', '\\']), unavailable());
        }
        _ => {
            trusted_folder(project, cx)?;
        }
    }
    Ok(())
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct DraftRevision {
    editor: EntityId,
    edits: usize,
    mentions: Vec<CreaseId>,
    context: usize,
    paste: usize,
}

#[derive(Default)]
pub(super) struct EditorContext {
    pub(super) enabled: bool,
    pub(super) pinned: bool,
    pub(super) path_only: bool,
    pub(super) expanded: bool,
    pub(super) snapshot: Option<EditorSnapshot>,
    pub(super) error: Option<SharedString>,
    pub(super) generation: usize,
    pub(super) revoked: bool,
    folder: Option<EntityId>,
    git_repository: std::cell::OnceCell<EntityId>,
    roots: Option<PathList>,
    subscriptions: Vec<Subscription>,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
struct EditorSource {
    project: u64,
    tree: u64,
    entry: u64,
    agent: AgentId,
    path: String,
    first_line: u32,
    last_line: u32,
    version: u64,
    selection: bool,
    dirty: bool,
    truncated: bool,
    path_only: bool,
}

#[derive(Clone, Eq, PartialEq)]
pub(super) struct EditorSnapshot {
    source: EditorSource,
    text: String,
}

impl EditorSnapshot {
    pub(super) fn label(&self) -> String {
        let source = &self.source;
        if source.path_only {
            source.path.clone()
        } else {
            format!("{}:{}–{}", source.path, source.first_line, source.last_line)
        }
    }

    pub(super) fn preview(&self) -> &str {
        if self.source.path_only {
            &self.source.path
        } else {
            &self.text
        }
    }

    pub(super) fn details(&self) -> String {
        let source = &self.source;
        let kind = if source.path_only {
            ui::t("Path only")
        } else if source.selection {
            ui::t("Selection")
        } else {
            ui::t("Near cursor")
        };
        let saved = if source.dirty {
            ui::t("Unsaved")
        } else {
            ui::t("Saved")
        };
        let status = if source.truncated && !source.path_only {
            ui::t("Truncated")
        } else {
            ui::t("Complete")
        };
        let size = self.preview().len();
        let target = agent_servers::NativeProvider::from_id(&source.agent)
            .map(|provider| {
                provider
                    .label()
                    .split('·')
                    .next()
                    .unwrap_or_default()
                    .trim()
            })
            .unwrap_or(&source.agent.0);
        format!(
            "{target} · {kind} · {saved} v{} · {status} · {size}/{SNAPSHOT_BYTES} B",
            source.version
        )
    }

    fn block(&self) -> Result<acp_v2::ContentBlock> {
        let source = &self.source;
        let payload = if source.path_only {
            source.path.clone()
        } else {
            let state = if source.dirty { "unsaved" } else { "saved" };
            let kind = if source.selection {
                "selection"
            } else {
                "cursor"
            };
            let truncation = if source.truncated { ", truncated" } else { "" };
            format!(
                "\n\n[Editor {kind}, {state} v{}{truncation} · {}]\n{}",
                source.version,
                self.label(),
                self.text
            )
        };
        Ok(acp_v2::ContentBlock::Text(
            acp_v2::TextContent::new(payload).meta(acp_v2::Meta::from_iter([(
                SNAPSHOT_KEY.to_string(),
                serde_json::to_value(source)?,
            )])),
        ))
    }

    fn from_text(block: &acp_v2::TextContent) -> Result<Option<Self>> {
        let Some(source) = block.meta.as_ref().and_then(|meta| meta.get(SNAPSHOT_KEY)) else {
            return Ok(None);
        };
        let source: EditorSource =
            serde_json::from_value(source.clone()).map_err(|_| anyhow!(unavailable()))?;
        let text = if source.path_only {
            String::new()
        } else {
            block
                .text
                .split_once("]\n")
                .context(unavailable())?
                .1
                .to_string()
        };
        let snapshot = Self { source, text };
        ensure!(
            snapshot.text.len() <= SNAPSHOT_BYTES
                && snapshot.block()? == acp_v2::ContentBlock::Text(block.clone()),
            unavailable()
        );
        Ok(Some(snapshot))
    }
}

impl MessageEditor {
    pub(super) fn watch_context_trust(
        project: &WeakEntity<Project>,
        cx: &mut Context<Self>,
    ) -> Option<Subscription> {
        use project::trusted_worktrees::TrustedWorktreesEvent;
        let store = project.upgrade()?.read(cx).worktree_store().downgrade();
        Some(cx.subscribe(
            &TrustedWorktrees::try_get_global(cx)?,
            move |this, _, event, cx| {
                match event {
                    TrustedWorktreesEvent::Restricted(changed, _) if changed == &store => {
                        this.context.revoked = true;
                        this.context.generation += 1;
                        if this.context.enabled {
                            this.context.snapshot = None;
                            this.context.error = Some(unavailable().into());
                        }
                    }
                    TrustedWorktreesEvent::Trusted(changed, _) if changed == &store => {
                        this.context.revoked = false;
                        if this.context.enabled && !this.context.pinned {
                            this.refresh_editor_snapshot(cx);
                        }
                    }
                    _ => return,
                }
                cx.notify();
            },
        ))
    }

    pub(super) fn can_store_mention(&self, uri: &MentionUri, mention: &Mention, cx: &App) -> bool {
        if matches!(mention, Mention::Text { content, .. } if content.len() > CONTEXT_BYTES || check_text(content).is_err())
        {
            return false;
        }
        if let MentionUri::PastedImage { name } = uri {
            return matches!(mention, Mention::Image(_)) && !name.contains(['/', '\\']);
        }
        let Some(project) = self.project.upgrade() else {
            return false;
        };
        if mention.check_symbol_source(&project, uri, cx).is_err() {
            return false;
        }
        let project = project.read(cx);
        if self.context.revoked
            || !project.is_local()
            || project.is_shared()
            || TrustedWorktrees::try_get_global(cx).is_none()
            || TrustedWorktrees::has_restricted_worktrees(&project.worktree_store(), cx)
        {
            return false;
        }
        let mut trees = project.visible_worktrees(cx);
        let Some(tree) = trees.next() else {
            return false;
        };
        if Some(tree.entity_id()) != self.context.folder
            || trees.next().is_some()
            || !ai_allowed(tree.read(cx), RelPath::empty(), cx)
            || self.context.roots.as_ref().is_some_and(|roots| !matches!(roots.paths(), [root] if root == tree.read(cx).abs_path().as_ref()))
        {
            return false;
        }
        let file = match uri {
            MentionUri::GitDiff { .. } => {
                return matches!(mention, Mention::Text { content, .. }
                    if check_git_diff_targets(project, tree.read(cx), content, cx).is_ok()
                        && self.context.matches_repository(project, cx));
            }
            MentionUri::File { abs_path }
            | MentionUri::Directory { abs_path }
            | MentionUri::Symbol { abs_path, .. }
            | MentionUri::Selection {
                abs_path: Some(abs_path),
                ..
            } => abs_path,
            MentionUri::Skill {
                name,
                source,
                skill_file_path,
            } => {
                return check_skill_path(project, tree.read(cx), name, source, skill_file_path, cx)
                    .is_ok();
            }
            MentionUri::Rule { .. } | MentionUri::Selection { abs_path: None, .. } => return false,
            _ => return check_text(uri.to_uri().as_str()).is_ok(),
        };
        project
            .project_path_for_absolute_path(file, cx)
            .is_some_and(|path| {
                path.worktree_id == tree.read(cx).id()
                    && ai_allowed(tree.read(cx), &path.path, cx)
                    && permitted_entry(tree.read(cx), &path.path)
            })
    }

    pub(crate) fn bind_context_worktree(&mut self, roots: Option<&PathList>) {
        self.context.roots = roots.cloned();
    }

    pub(crate) fn is_composing(&self, cx: &App) -> bool {
        self.editor
            .read(cx)
            .text_highlights(editor::HighlightKey::InputComposition, cx)
            .is_some()
    }

    pub(crate) fn draft_revision(&self, cx: &App) -> DraftRevision {
        let editor = self.editor.read(cx);
        DraftRevision {
            editor: self.editor.entity_id(),
            edits: editor.buffer().read(cx).read(cx).edit_count(),
            mentions: self.mention_set.read(cx).crease_ids(),
            context: self.context.generation,
            paste: self.paste_generation,
        }
    }

    pub(crate) fn matches_draft(&self, revision: &DraftRevision, cx: &App) -> bool {
        if self.is_composing(cx) {
            return false;
        }
        let current = self.draft_revision(cx);
        if current == *revision {
            return true;
        }
        let mut expected = revision.clone();
        // Only edits made by the already-running paste may advance a submission.
        for (before, after) in self.paste_edits.iter() {
            if before == &expected {
                expected = after.clone();
            }
        }
        current == expected
    }

    pub(crate) fn editor_context_enabled(&self) -> bool {
        self.context.enabled
    }

    pub(crate) fn toggle_editor_context(&mut self, cx: &mut Context<Self>) {
        self.context.enabled = !self.context.enabled;
        self.context.pinned = false;
        self.context.expanded = false;
        self.context.path_only = false;
        self.context.generation += 1;
        self.context.snapshot = None;
        self.context.error = None;
        self.context.subscriptions.clear();
        if self.context.enabled {
            self.track_editor(cx);
        }
        cx.notify();
    }

    pub(super) fn track_editor(&mut self, cx: &mut Context<Self>) {
        self.context.subscriptions.clear();
        if self.context.pinned || !self.context.enabled {
            return;
        }
        if let Some(workspace) = self.workspace.upgrade() {
            self.context
                .subscriptions
                .push(cx.subscribe(&workspace, |this, _, event, cx| {
                    if matches!(event, workspace::Event::ActiveItemChanged) {
                        this.track_editor(cx);
                    }
                }));
            if let Some(editor) = workspace.read(cx).active_item_as::<Editor>(cx) {
                self.context
                    .subscriptions
                    .push(cx.subscribe(&editor, |this, _, event, cx| {
                        if matches!(
                            event,
                            EditorEvent::SelectionsChanged { .. }
                                | EditorEvent::BufferEdited
                                | EditorEvent::DirtyChanged
                                | EditorEvent::Saved
                                | EditorEvent::FileHandleChanged
                        ) {
                            this.refresh_editor_snapshot(cx);
                        }
                    }));
            }
        }
        self.refresh_editor_snapshot(cx);
    }

    fn refresh_editor_snapshot(&mut self, cx: &mut Context<Self>) {
        let (snapshot, error) = match self.capture_editor_snapshot(cx) {
            Ok(snapshot) => (Some(snapshot), None),
            Err(error) => (None, Some(SharedString::from(error.to_string()))),
        };
        if self.context.snapshot != snapshot || self.context.error != error {
            self.context.snapshot = snapshot;
            self.context.error = error;
            self.context.generation += 1;
            cx.notify();
        }
    }

    fn context_project(&self, cx: &mut App) -> Result<Entity<Project>> {
        let project = self.project.upgrade().context(unavailable())?;
        let folder = trusted_folder(&project, cx)?;
        let root = folder.read(cx).abs_path();
        ensure!(
            self.context.folder == Some(folder.entity_id())
                && self
                    .context
                    .roots
                    .as_ref()
                    .is_none_or(|roots| matches!(roots.paths(), [path] if path == root.as_ref())),
            unavailable()
        );
        Ok(project)
    }

    fn capture_editor_snapshot(&self, cx: &mut App) -> Result<EditorSnapshot> {
        let project = self.context_project(cx)?;
        let workspace = self.workspace.upgrade().context(unavailable())?;
        let workspace = workspace.read(cx);
        ensure!(workspace.project() == &project, unavailable());
        let editor = workspace.active_item_as::<Editor>(cx).context(ui::t(
            "Open a file in this workspace to include editor context.",
        ))?;
        let editor = editor.read(cx);
        let multi = editor.buffer().read(cx);
        let buffer = multi.as_singleton().context(unavailable())?;
        let file = buffer.read(cx);
        let path = file.project_path(cx).context(unavailable())?;
        let tree = project
            .read(cx)
            .worktree_for_id(path.worktree_id, cx)
            .context(unavailable())?;
        ensure!(
            Some(tree.entity_id()) == self.context.folder
                && ai_allowed(tree.read(cx), &path.path, cx)
                && permitted_entry(tree.read(cx), &path.path)
                && !file.file().is_some_and(|file| file.is_private()),
            unavailable()
        );
        let entry = tree
            .read(cx)
            .entry_for_path(&path.path)
            .context(unavailable())?;
        let path = path.path.as_unix_str();
        ensure!(
            !path.contains(char::is_control) && path.len() <= 512,
            unavailable()
        );
        let snapshot = multi.snapshot(cx);
        let selection = editor
            .selections
            .disjoint_anchors()
            .iter()
            .filter(|selection| selection.start != selection.end)
            .max_by_key(|selection| selection.id)
            .unwrap_or_else(|| editor.selections.newest_anchor());
        let (start, _) = snapshot
            .anchor_to_buffer_anchor(selection.start)
            .context(unavailable())?;
        let (end, _) = snapshot
            .anchor_to_buffer_anchor(selection.end)
            .context(unavailable())?;
        let snapshot = file.snapshot();
        let mut first_line = start.to_point(&snapshot).row;
        let mut last_line = end.to_point(&snapshot).row;
        let mut start = start.to_offset(&snapshot);
        let mut end = end.to_offset(&snapshot);
        let selected = start < end;
        if !selected {
            first_line = first_line.saturating_sub(CURSOR_LINES);
            last_line = (last_line + CURSOR_LINES).min(snapshot.max_point().row);
            start = snapshot.point_to_offset(Point::new(first_line, 0));
            end = snapshot.point_to_offset(Point::new(last_line, snapshot.line_len(last_line)));
        }
        let clipped = snapshot.clip_offset(end.min(start + SNAPSHOT_BYTES), text::Bias::Left);
        if clipped < end {
            last_line = snapshot.offset_to_point(clipped).row;
        }
        if last_line > first_line && snapshot.offset_to_point(clipped).column == 0 {
            last_line -= 1;
        }
        let text = check_excerpt(&snapshot, start..clipped)?;
        Ok(EditorSnapshot {
            source: EditorSource {
                project: project.entity_id().as_u64(),
                tree: tree.entity_id().as_u64(),
                entry: entry.id.to_proto(),
                agent: self.agent_id.clone(),
                path: path.to_string(),
                first_line: first_line + 1,
                last_line: last_line + 1,
                version: snapshot
                    .version()
                    .iter()
                    .map(|stamp| u64::from(stamp.value))
                    .sum(),
                selection: selected,
                dirty: file.is_dirty(),
                truncated: clipped < end,
                path_only: false,
            },
            text,
        })
    }

    pub(super) fn outgoing_snapshot(&self, cx: &App) -> Result<Option<EditorSnapshot>> {
        if !self.context.enabled {
            return Ok(None);
        }
        if let Some(error) = &self.context.error {
            anyhow::bail!("{}", error);
        }
        let mut snapshot = self.context.snapshot.clone().context(unavailable())?;
        let project = self.project.upgrade().context(unavailable())?;
        let tree = project
            .read(cx)
            .visible_worktrees(cx)
            .find(|tree| tree.entity_id().as_u64() == snapshot.source.tree)
            .context(unavailable())?;
        let path = RelPath::from_unix_str(&snapshot.source.path)
            .ok()
            .context(unavailable())?;
        ensure!(
            ai_allowed(tree.read(cx), RelPath::empty(), cx) && ai_allowed(tree.read(cx), &path, cx),
            ui::t("AI is disabled for this project.")
        );
        snapshot.source.path_only = self.context.path_only;
        let store = self.mention_set.read(cx);
        let mut remaining = CONTEXT_BYTES;
        let mut seen = collections::HashSet::default();
        for id in store.crease_ids() {
            let Some((uri, Some(Ok(Mention::Text { content, .. })), _)) = store.preview(id) else {
                continue;
            };
            if !seen.insert((uri, content)) {
                continue;
            }
            let embeds = self.session_capabilities.read().supports_embedded_context();
            if let MentionUri::File { abs_path }
            | MentionUri::Selection {
                abs_path: Some(abs_path),
                ..
            }
            | MentionUri::Symbol { abs_path, .. } = uri
                && let Some(project) = self.project.upgrade()
                && let Some(path) = project
                    .read(cx)
                    .project_path_for_absolute_path(abs_path, cx)
                && path.path.as_unix_str() == snapshot.source.path
                && (snapshot.source.path_only
                    || (embeds
                        && (content == &snapshot.text
                            || (matches!(uri, MentionUri::File { .. })
                                && content.contains(&snapshot.text)))))
            {
                return Ok(None);
            }
            if embeds {
                remaining = remaining.saturating_sub(content.len());
            }
        }
        if !snapshot.source.path_only && snapshot.text.len() > remaining {
            let end = snapshot.text.floor_char_boundary(remaining);
            ensure!(
                end > 0,
                ui::t("The context budget is full. Remove an attachment or use path only.")
            );
            snapshot.text.truncate(end);
            snapshot.source.truncated = true;
            snapshot.source.last_line =
                snapshot.source.first_line + snapshot.text.lines().count().saturating_sub(1) as u32;
        }
        Ok(Some(snapshot))
    }

    pub(super) fn append_editor_snapshot(
        &self,
        blocks: &mut Vec<acp_v2::ContentBlock>,
        cx: &App,
    ) -> Result<()> {
        if !blocks.is_empty()
            && let Some(snapshot) = self.outgoing_snapshot(cx)?
        {
            blocks.push(snapshot.block()?);
        }
        Ok(())
    }

    pub(super) fn restore_editor_snapshot(&mut self, block: &acp_v2::TextContent) -> bool {
        match EditorSnapshot::from_text(block) {
            Ok(None) => return false,
            Ok(Some(snapshot)) => {
                self.context.path_only = snapshot.source.path_only;
                self.context.snapshot = Some(snapshot);
                self.context.error = None;
            }
            Err(_) => {
                self.context.snapshot = None;
                self.context.error = Some(unavailable().into());
            }
        }
        self.context.enabled = true;
        self.context.pinned = true;
        self.context.subscriptions.clear();
        self.context.generation += 1;
        true
    }

    pub(crate) fn without_editor_context(
        blocks: &[acp_v2::ContentBlock],
    ) -> Vec<acp_v2::ContentBlock> {
        blocks
            .iter()
            .filter(|block| {
                !matches!(block, acp_v2::ContentBlock::Text(text)
                if text.meta.as_ref().is_some_and(|meta| meta.contains_key(SNAPSHOT_KEY)))
            })
            .cloned()
            .collect()
    }

    pub(crate) fn validate_context(
        &self,
        blocks: &[acp_v2::ContentBlock],
        cx: &mut App,
    ) -> Result<()> {
        let mut bytes = 0usize;
        for block in blocks {
            let (uri, text) = match block {
                acp_v2::ContentBlock::Text(block) => {
                    if let Some(snapshot) = EditorSnapshot::from_text(block)? {
                        let source = &snapshot.source;
                        let project = self.context_project(cx)?;
                        let tree = trusted_folder(&project, cx)?;
                        ensure!(
                            project.entity_id().as_u64() == source.project
                                && tree.entity_id().as_u64() == source.tree
                                && source.agent == self.agent_id,
                            unavailable()
                        );
                        let path = tree.read(cx).abs_path().join(&source.path);
                        let checked = checked_path(&project, &path, cx)?;
                        ensure!(
                            checked.path.as_unix_str() == source.path
                                && project
                                    .read(cx)
                                    .entry_for_path(&checked, cx)
                                    .is_some_and(|entry| entry.id.to_proto() == source.entry),
                            unavailable()
                        );
                        check_text(&snapshot.text)?;
                        bytes = bytes.saturating_add(snapshot.text.len());
                    } else {
                        // A failed or deleted crease must not fall back to a raw local link.
                        ensure!(
                            parse_mention_links(&block.text, PathStyle::local()).is_empty(),
                            unavailable()
                        );
                    }
                    continue;
                }
                acp_v2::ContentBlock::Image(image) => {
                    let Some(uri) = image.uri.as_deref() else {
                        continue;
                    };
                    (uri, None)
                }
                acp_v2::ContentBlock::ResourceLink(link) => (link.uri.as_str(), None),
                acp_v2::ContentBlock::Resource(acp_v2::EmbeddedResource {
                    resource: acp_v2::EmbeddedResourceResource::TextResourceContents(resource),
                    ..
                }) => (resource.uri.as_str(), Some(resource.text.as_str())),
                acp_v2::ContentBlock::Resource(acp_v2::EmbeddedResource {
                    resource: acp_v2::EmbeddedResourceResource::BlobResourceContents(resource),
                    ..
                }) => (resource.uri.as_str(), None),
                _ => continue,
            };
            let uri =
                MentionUri::parse(uri, PathStyle::local()).map_err(|_| anyhow!(unavailable()))?;
            if let Some(text) = text {
                check_text(text)?;
                bytes = bytes.saturating_add(text.len());
            } else if matches!(block, acp_v2::ContentBlock::ResourceLink(_)) {
                ensure!(
                    matches!(
                        uri,
                        MentionUri::File { .. }
                            | MentionUri::Directory { .. }
                            | MentionUri::Fetch { .. }
                    ),
                    ui::t(
                        "This model cannot receive the attached content. Switch models or remove the attachment."
                    )
                );
            }
            let project = if matches!(
                uri,
                MentionUri::PastedImage { .. } | MentionUri::Fetch { .. }
            ) {
                self.project.upgrade().context(unavailable())?
            } else {
                self.context_project(cx)?
            };
            check_mention(&project, &uri, cx)?;
            if let acp_v2::ContentBlock::Resource(acp_v2::EmbeddedResource {
                resource: acp_v2::EmbeddedResourceResource::TextResourceContents(resource),
                ..
            }) = block
            {
                check_symbol_origin(
                    &project,
                    &uri,
                    &resource.text,
                    restored_origin(resource),
                    cx,
                )?;
            } else {
                ensure!(!matches!(uri, MentionUri::Symbol { .. }), reselect_symbol());
            }
            if matches!(uri, MentionUri::GitDiff { .. }) {
                check_git_diff(&project, text.context(unavailable())?, cx)?;
                ensure!(
                    self.context.matches_repository(project.read(cx), cx),
                    unavailable()
                );
            }
        }
        ensure!(
            bytes <= CONTEXT_BYTES,
            ui::t(
                "Attached text exceeds 64 KiB. Select a smaller excerpt or remove an attachment."
            )
        );
        Ok(())
    }
}

impl EditorContext {
    fn matches_repository(&self, project: &Project, cx: &App) -> bool {
        project.active_repository(cx).is_some_and(|repository| {
            // A posting may be queued before the repository is removed and
            // replaced at the same path. Bind at first use, after discovery.
            *self.git_repository.get_or_init(|| repository.entity_id()) == repository.entity_id()
        })
    }

    pub(super) fn new(project: &WeakEntity<Project>, cx: &App) -> Self {
        Self {
            folder: project.upgrade().and_then(|project| {
                let mut trees = project.read(cx).visible_worktrees(cx);
                let first = trees.next()?;
                trees.next().is_none().then_some(first.entity_id())
            }),
            ..Default::default()
        }
    }
}

#[cfg(test)]
pub(crate) fn trust_for_test(project: &Entity<Project>, cx: &mut gpui::TestAppContext) {
    use project::trusted_worktrees::{self, PathTrust};
    cx.update(|cx| {
        if TrustedWorktrees::try_get_global(cx).is_none() {
            trusted_worktrees::init(Default::default(), cx);
        }
        let trusted = TrustedWorktrees::try_get_global(cx).expect("test trust store");
        let store = project.read(cx).worktree_store();
        let paths = project
            .read(cx)
            .visible_worktrees(cx)
            .map(|tree| PathTrust::Worktree(tree.read(cx).id()))
            .collect();
        trusted.update(cx, |trusted, cx| trusted.trust(&store, paths, cx));
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{BorrowAppContext as _, TestAppContext, VisualTestContext};
    use serde_json::json;
    use settings::{LocalSettingsKind, LocalSettingsPath, SettingsStore};
    use util::path;
    use workspace::MultiWorkspace;

    async fn git_editor(
        cx: &mut TestAppContext,
    ) -> (Entity<MessageEditor>, &mut VisualTestContext) {
        crate::conversation_view::tests::init_test(cx);
        let fs = fs::FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {}, "file.rs": "", "sub": {"file.rs": "", "cache.db": ""},
            }),
        )
        .await;
        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;
        trust_for_test(&project, cx);
        let (multi, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi.read_with(cx, |multi, _| multi.workspace().downgrade());
        cx.run_until_parked();
        let editor = cx.update(|window, cx| {
            let repository = project
                .read(cx)
                .repositories(cx)
                .values()
                .next()
                .expect("test repository")
                .clone();
            repository.update(cx, |repo, cx| repo.set_as_active_repository(cx));
            cx.new(|cx| {
                let editor = MessageEditor::new(
                    workspace,
                    project.downgrade(),
                    None,
                    Default::default(),
                    "Test Agent".into(),
                    "",
                    EditorMode::AutoHeight {
                        min_lines: 1,
                        max_lines: None,
                    },
                    window,
                    cx,
                );
                editor.session_capabilities.write().set_prompt_capabilities(
                    acp_v2::PromptCapabilities::new()
                        .embedded_context(acp_v2::PromptEmbeddedContextCapabilities::new()),
                );
                editor
            })
        });
        cx.run_until_parked();
        (editor, cx)
    }

    fn set_disabled(editor: &MessageEditor, path: &str, cx: &mut App) {
        let project = editor.project.upgrade().expect("project");
        let tree = project
            .read(cx)
            .visible_worktrees(cx)
            .next()
            .expect("worktree")
            .read(cx)
            .id();
        cx.update_global::<SettingsStore, _>(|settings, cx| {
            settings
                .set_local_settings(
                    tree,
                    LocalSettingsPath::InWorktree(
                        RelPath::from_unix_str(path).expect("folder").into(),
                    ),
                    LocalSettingsKind::Settings,
                    Some(r#"{"disable_ai":true}"#),
                    cx,
                )
                .expect("local AI setting");
        });
        // Local opt-outs are ORed into the global switch. Isolate the per-path
        // check as well so a future global-only check cannot pass this test.
        assert!(DisableAiSettings::get_global(cx).disable_ai);
        assert!(trusted_folder(&project, cx).is_err());
        DisableAiSettings::override_global(DisableAiSettings { disable_ai: false }, cx);
    }

    fn review(text: &str) -> Vec<acp_v2::ContentBlock> {
        let uri = MentionUri::GitDiff {
            base_ref: "main".to_owned(),
        };
        vec![acp_v2::ContentBlock::Resource(
            acp_v2::EmbeddedResource::new(acp_v2::EmbeddedResourceResource::TextResourceContents(
                acp_v2::TextResourceContents::new(text, uri.to_uri().to_string()),
            )),
        )]
    }

    #[gpui::test]
    async fn workspace_context_git_diff_checks_every_target_and_restored_draft(
        cx: &mut TestAppContext,
    ) {
        let (editor, cx) = git_editor(cx).await;
        editor.update_in(cx, |editor, window, cx| {
            let normal = "diff --git a/file.rs b/file.rs\n+ok\n";
            editor
                .validate_context(&review(normal), cx)
                .expect("allowed target");
            for target in [
                "diff --git a/sub/cache.db b/sub/cache.db\n+opaque\n",
                "diff --git a/file.rs b/sub/cache.db\n+opaque\n",
                "diff --git a/sub/cache.db b/file.rs\n+opaque\n",
                "diff --git a/file.rs b/../other.rs\n+opaque\n",
                "diff --git malformed\n+opaque\n",
                "diff --git a/file.rs b/file.rs\n--- a/file.rs\n+++ b/sub/cache.db\n+opaque\n",
                "diff --git a/file.rs b/file.rs\nrename from file.rs\nrename to sub/cache.db\n",
            ] {
                let blocks = review(&format!("{normal}{target}"));
                assert!(editor.validate_context(&blocks, cx).is_err(), "{target}");
                editor.set_source_message(blocks, window, cx);
                assert!(
                    editor.draft_content_blocks_snapshot(cx).is_empty(),
                    "must not persist a blocked diff"
                );
            }
            assert!(
                editor
                    .validate_context(&review("+unattributed text"), cx)
                    .is_err()
            );
            let uri = MentionUri::GitDiff {
                base_ref: "main".to_owned(),
            }
            .to_uri()
            .to_string();
            let blob = acp_v2::ContentBlock::Resource(acp_v2::EmbeddedResource::new(
                acp_v2::EmbeddedResourceResource::BlobResourceContents(
                    acp_v2::BlobResourceContents::new("AQ==", uri.clone()),
                ),
            ));
            assert!(editor.validate_context(&[blob], cx).is_err());
            let link = acp_v2::ContentBlock::ResourceLink(acp_v2::ResourceLink::new("Review", uri));
            assert!(editor.validate_context(&[link], cx).is_err());
        });
    }

    #[gpui::test]
    async fn workspace_context_git_diff_rechecks_nested_ai_setting_on_queue_and_restore(
        cx: &mut TestAppContext,
    ) {
        let (editor, cx) = git_editor(cx).await;
        let draft = editor.update_in(cx, |editor, window, cx| {
            let queued = review("diff --git a/file.rs b/file.rs\n+ok\ndiff --git a/sub/file.rs b/sub/file.rs\n+ordinary\n");
            editor.validate_context(&queued, cx).expect("valid before policy update");
            editor.set_source_message(queued.clone(), window, cx);
            assert_eq!(editor.draft_content_blocks_snapshot(cx), queued);
            set_disabled(editor, "sub", cx);
            assert!(!project::DisableAiSettings::get_global(cx).disable_ai);
            assert!(editor.validate_context(&queued, cx).is_err(), "queued before directory opt-out");
            assert!(editor.draft_content_blocks_snapshot(cx).is_empty());
            editor.validate_context(&review("diff --git a/file.rs b/file.rs\n+ok\n"), cx).expect("other file remains allowed");
            editor.draft_contents(cx)
        });
        assert!(
            draft.await.is_err(),
            "asynchronous persistence must revalidate too"
        );
    }

    #[gpui::test]
    async fn symbol_attachment_scope_is_passive_and_rechecks_nested_policy(
        cx: &mut TestAppContext,
    ) {
        let (editor, cx) = git_editor(cx).await;
        editor.update(cx, |editor, cx| {
            let project = editor.project.upgrade().expect("project");
            let owner = project.read(cx);
            let path = |name: &str| {
                owner
                    .project_path_for_absolute_path(&Path::new(path!("/project")).join(name), cx)
                    .expect("project file")
            };
            let nested = path("sub/file.rs");
            let public = path("file.rs");
            let initial = symbol_scope(owner, cx).expect("trusted root");
            assert!(initial(&nested) && initial(&public));
            assert!(!initial(&path("sub/cache.db")));
            let uri = MentionUri::Symbol {
                abs_path: owner.absolute_path(&nested, cx).expect("source"),
                name: "Queue".into(),
                line_range: 0..=0,
            };
            let origin = symbol_origin(&project, &uri, "struct Queue;", cx).expect("source");
            set_disabled(editor, "sub", cx);
            let current = symbol_scope(project.read(cx), cx).expect("root policy");
            assert!(current(&public) && !current(&nested));
            assert!(
                check_symbol_origin(&project, &uri, "struct Queue;", Some(&origin), cx).is_err()
            );
            let store = project.read(cx).worktree_store();
            TrustedWorktrees::try_get_global(cx)
                .expect("trust")
                .update(cx, |trust, cx| trust.clear_trusted_paths(cx));
            assert!(!TrustedWorktrees::has_restricted_worktrees(&store, cx));
            assert!(symbol_scope(project.read(cx), cx).is_none());
            assert!(!TrustedWorktrees::has_restricted_worktrees(&store, cx));
        });
    }

    #[gpui::test]
    async fn workspace_context_respects_project_ai_opt_out(cx: &mut TestAppContext) {
        let (editor, cx) = git_editor(cx).await;
        editor.update(cx, |editor, cx| {
            let project = editor.project.upgrade().expect("project");
            let path = Path::new(path!("/project/file.rs"));
            checked_path(&project, path, cx).expect("allowed before opt-out");
            set_disabled(editor, "", cx);
            assert!(!project::DisableAiSettings::get_global(cx).disable_ai);
            assert!(trusted_folder(&project, cx).is_err());
            assert!(checked_path(&project, path, cx).is_err());
        });
    }
}
