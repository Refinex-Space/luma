use super::*;
use anyhow::{Result, ensure};
use project::git_store::{LocalRepositoryState, RepositoryState};
use std::{collections::BTreeSet, path::PathBuf};

const STORAGE: &str = "git-panel-changelists";

#[derive(Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct Lists {
    names: BTreeSet<String>,
    files: BTreeMap<String, String>,
}

#[derive(Default)]
pub(super) struct Changelists {
    repository: Option<gpui::EntityId>,
    lists: Option<Lists>,
    loading: Option<Task<()>>,
    writing: bool,
    selected: Option<String>,
    collapsed: bool,
    operation_pending: bool,
}

#[derive(Clone)]
pub(super) struct RepositoryTarget {
    pub(super) repository: Entity<Repository>,
    head: Option<SharedString>,
    branch: Option<SharedString>,
}

#[derive(Clone)]
enum Edit {
    Create(Vec<RepoPath>),
    Rename(String),
    Delete(String),
    Move(Vec<RepoPath>, Option<String>),
}

fn changed() -> &'static str {
    ui::t("The repository or selection changed. Check the selected files and try again.")
}

fn outside_index() -> &'static str {
    ui::t("Other files are staged. Unstage them before continuing.")
}

fn blocked_file() -> &'static str {
    ui::t("Save the selected files and resolve conflicts before continuing.")
}

fn validate_git_environment(environment: &HashMap<String, String>) -> Result<()> {
    // Git's status/branch reads use the original checkout. A directory-local
    // environment must not redirect the subsequent write to another index.
    let redirects = [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_NAMESPACE",
        "GIT_QUARANTINE_PATH",
    ];
    ensure!(
        !environment
            .keys()
            .any(|key| redirects.iter().any(|name| key.eq_ignore_ascii_case(name))),
        ui::t("Git environment overrides the repository or index.")
    );
    Ok(())
}

impl RepositoryTarget {
    pub(super) async fn validate_backend(&self, local: &LocalRepositoryState) -> Result<()> {
        validate_git_environment(&local.environment)?;
        ensure!(
            local.backend.is_trusted()
                && matches!(local.backend.check_access().await, Ok(GitAccess::Yes)),
            ui::t("Repository access denied")
        );
        let branches = local.backend.branches().await?;
        ensure!(
            branches.error.is_none()
                && branches
                    .branches
                    .iter()
                    .find(|branch| branch.is_head)
                    .map(|branch| &branch.ref_name)
                    == self.branch.as_ref()
                && local.backend.head_sha().await.as_deref() == self.head.as_deref(),
            changed()
        );
        Ok(())
    }

    pub(super) fn capture(panel: &GitPanel, cx: &App) -> Option<Self> {
        let repository = panel.active_repository.clone()?;
        let repo = repository.read(cx);
        Some(Self {
            head: repo.head_commit.as_ref().map(|commit| commit.sha.clone()),
            branch: repo.branch.as_ref().map(|branch| branch.ref_name.clone()),
            repository,
        })
    }

    fn validate(&self, panel: &GitPanel, cx: &App) -> Result<()> {
        ensure!(
            panel.active_tab == GitPanelTab::Changes && !panel.is_branch_mode(),
            changed()
        );
        self.validate_repository(panel, cx)
    }

    pub(super) fn validate_repository(&self, panel: &GitPanel, cx: &App) -> Result<()> {
        let repo = self.repository.read(cx);
        ensure!(
            panel.active_repository.as_ref() == Some(&self.repository)
                && panel.project.read(cx).active_repository(cx).as_ref() == Some(&self.repository)
                && panel.changelists.repository == Some(self.repository.entity_id())
                && repo.head_commit.as_ref().map(|commit| &commit.sha) == self.head.as_ref()
                && repo.branch.as_ref().map(|branch| &branch.ref_name) == self.branch.as_ref(),
            changed()
        );
        ensure!(
            panel.project.read(cx).is_local()
                && panel.has_write_access(cx)
                && matches!(panel.git_access, Some(Ok(GitAccess::Yes))),
            ui::t("Repository access denied")
        );
        ensure!(repo.is_trusted(), ui::t("Requires a trusted repository"));
        Ok(())
    }
}

#[derive(Debug)]
pub(super) struct StagedCheckFailed;

impl std::fmt::Display for StagedCheckFailed {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(ui::t(
            "Staged changes check failed. Review whitespace and conflict markers.",
        ))
    }
}

impl std::error::Error for StagedCheckFailed {}

pub(super) struct CommitGuard {
    target: RepositoryTarget,
    expected: Option<BTreeSet<RepoPath>>,
    panel: WeakEntity<GitPanel>,
    group: Option<String>,
    check: bool,
    strict: Option<super::commit_checks::StrictGuard>,
}

impl CommitGuard {
    pub(super) fn before_staging(&self, cx: &mut Context<GitPanel>) -> Task<Result<()>> {
        let target = self.target.clone();
        let panel = self.panel.clone();
        let guard = self.target.repository.update(cx, |repository, _| {
            repository.send_job("check_commit_target", None, move |state, cx| async move {
                let RepositoryState::Local(local) = state else {
                    anyhow::bail!(ui::t("Requires a local repository"));
                };
                target.validate_backend(&local).await?;
                panel.read_with(&cx, |panel, cx| target.validate_repository(panel, cx))?
            })
        });
        cx.background_spawn(async move { guard.await? })
    }

    pub(super) async fn verify(
        self,
        state: RepositoryState,
        amend: bool,
        cx: AsyncApp,
    ) -> Result<()> {
        let RepositoryState::Local(local) = state else {
            anyhow::bail!(ui::t("Requires a local repository"));
        };
        self.target.validate_backend(&local).await?;
        if let Some(expected) = &self.expected {
            let status = local.backend.status(&[RepoPath::new("")?]).await?;
            let mut staged = 0;
            for (path, status) in status.entries.iter() {
                ensure!(!status.is_conflicted(), blocked_file());
                if status.staging().has_staged() {
                    ensure!(expected.contains(path), outside_index());
                    staged += 1;
                }
            }
            ensure!(staged == expected.len() && (staged > 0 || amend), changed());
        }
        if self.check {
            local
                .backend
                .check_staged_changes()
                .await
                .map_err(|_| StagedCheckFailed)?;
        }
        if let Some(strict) = &self.strict {
            strict
                .verify(&self.panel, &self.target, &local, &cx)
                .await?;
        }
        self.panel.read_with(&cx, |panel, cx| {
            self.target.validate_repository(panel, cx)?;
            ensure!(
                self.strict.is_some() == panel.strict_commit_checks(),
                changed()
            );
            ensure!(
                self.group == panel.changelists.selected && !panel.changelists.writing,
                changed()
            );
            if let (Some(group), Some(expected)) = (self.group.as_deref(), self.expected.as_ref()) {
                ensure!(
                    expected
                        .iter()
                        .all(|path| panel.list_for_path(path) == Some(group)),
                    outside_index()
                );
            }
            Ok(())
        })?
    }
}

impl Lists {
    fn apply(&mut self, edit: Edit, name: &str) -> Result<()> {
        let name = name.trim();
        if matches!(edit, Edit::Create(_) | Edit::Rename(_)) {
            ensure!(
                !name.is_empty()
                    && !name.contains(char::is_control)
                    && name.chars().count() <= 80
                    && !self.names.contains(name),
                ui::t("Enter a unique changelist name.")
            );
        }
        match edit {
            Edit::Create(paths) => {
                self.names.insert(name.to_owned());
                for path in paths {
                    self.files
                        .insert(path.as_unix_str().to_owned(), name.to_owned());
                }
            }
            Edit::Rename(previous) => {
                ensure!(self.names.remove(&previous), changed());
                self.names.insert(name.to_owned());
                for group in self.files.values_mut() {
                    if *group == previous {
                        *group = name.to_owned();
                    }
                }
            }
            Edit::Delete(group) => {
                ensure!(self.names.remove(&group), changed());
                self.files.retain(|_, value| *value != group);
            }
            Edit::Move(paths, group) => {
                ensure!(!paths.is_empty(), ui::t("Select changed files first."));
                ensure!(
                    group
                        .as_ref()
                        .is_none_or(|group| self.names.contains(group)),
                    changed()
                );
                for path in paths {
                    if let Some(group) = &group {
                        self.files
                            .insert(path.as_unix_str().to_owned(), group.clone());
                    } else {
                        self.files.remove(path.as_unix_str());
                    }
                }
            }
        }
        Ok(())
    }
}

impl GitPanel {
    pub(super) fn changelist_actions_available(&self, cx: &App) -> bool {
        !self.changelists.writing
            && !self.changelists.operation_pending
            && self.changelists.lists.is_some()
            && RepositoryTarget::capture(self, cx)
                .is_some_and(|target| target.validate(self, cx).is_ok())
    }

    pub(super) fn create_changelist(
        &self,
        with_selection: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(target) = RepositoryTarget::capture(self, cx) else {
            return;
        };
        let paths = if with_selection {
            let paths = self.selected_paths();
            if paths.is_empty() {
                self.show_error_toast(
                    ui::t("Move to Changelist"),
                    anyhow::anyhow!(ui::t("Select changed files first.")),
                    cx,
                );
                return;
            }
            paths
        } else {
            Vec::new()
        };
        self.ask_for_changelist_name(target, Edit::Create(paths), window, cx);
    }

    pub(super) fn shelve_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(target) = RepositoryTarget::capture(self, cx) {
            self.prepare_selection(target, None, window, cx);
        }
    }

    pub(super) fn sync_changelists(&mut self, cx: &mut Context<Self>) {
        let repository = self
            .active_repository
            .as_ref()
            .filter(|_| self.project.read(cx).is_local());
        let id = repository.map(Entity::entity_id);
        if self.changelists.repository == id {
            return;
        }
        self.changelists = Changelists {
            repository: id,
            ..Default::default()
        };
        let Some(key) = repository
            .and_then(|repo| repo.read(cx).work_directory_abs_path.to_str())
            .map(str::to_owned)
        else {
            return;
        };
        let db = KeyValueStore::global(cx);
        self.changelists.loading = Some(cx.spawn(async move |panel, cx| {
            let loaded = cx
                .background_spawn(async move {
                    let serialized = db.scoped(STORAGE).read(&key)?;
                    let lists = serialized
                        .map(|data| serde_json::from_str::<Lists>(&data))
                        .transpose()?;
                    anyhow::Ok(lists.unwrap_or_default())
                })
                .await;
            panel
                .update(cx, |panel, cx| {
                    if panel.changelists.repository != id {
                        return;
                    }
                    panel.changelists.loading.take();
                    match loaded {
                        Ok(lists) => panel.changelists.lists = Some(lists),
                        Err(error) => panel.show_error_toast(ui::t("Changelists"), error, cx),
                    }
                    cx.notify();
                })
                .log_err();
        }));
    }

    fn edit_changelists(
        &mut self,
        target: &RepositoryTarget,
        edit: Edit,
        name: &str,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        target.validate(self, cx)?;
        ensure!(
            !self.changelists.writing && !self.changelists.operation_pending,
            ui::t("Git operation in progress")
        );
        let repo = target.repository.read(cx);
        if let Edit::Create(paths) | Edit::Move(paths, _) = &edit {
            ensure!(
                paths.iter().all(|path| repo
                    .status_for_path(path)
                    .is_some_and(|entry| entry.status.has_changes())),
                changed()
            );
        }
        let mut lists = self.changelists.lists.clone().context(changed())?;
        lists.apply(edit, name)?;
        let root = repo
            .work_directory_abs_path
            .to_str()
            .context(changed())?
            .to_owned();
        let serialized = serde_json::to_string(&lists)?;
        let db = KeyValueStore::global(cx);
        let repository = target.repository.entity_id();
        self.changelists.writing = true;
        cx.notify();
        cx.spawn(async move |panel, cx| {
            let result = db.scoped(STORAGE).write(root, serialized).await;
            panel
                .update(cx, |panel, cx| {
                    if panel.changelists.repository != Some(repository) {
                        return;
                    }
                    panel.changelists.writing = false;
                    match result {
                        Ok(()) => {
                            panel.changelists.lists = Some(lists);
                            panel.changelists.selected = None;
                            panel.changelists.collapsed = false;
                        }
                        Err(error) => panel.show_error_toast(ui::t("Changelists"), error, cx),
                    }
                    cx.notify();
                })
                .log_err();
        })
        .detach();
        Ok(())
    }

    pub(super) fn list_for_path(&self, path: &RepoPath) -> Option<&str> {
        self.changelists
            .lists
            .as_ref()?
            .files
            .get(path.as_unix_str())
            .map(String::as_str)
    }

    pub(super) fn has_changelists(&self) -> bool {
        self.changelists
            .lists
            .as_ref()
            .is_some_and(|lists| !lists.names.is_empty())
    }

    pub(super) fn can_check_staged_changes(&self, cx: &App) -> bool {
        self.project.read(cx).is_local()
            && self.has_write_access(cx)
            && matches!(self.git_access, Some(Ok(GitAccess::Yes)))
            && self.active_repository.as_ref().is_some_and(|repository| {
                self.project.read(cx).active_repository(cx).as_ref() == Some(repository)
                    && repository.read(cx).is_trusted()
            })
    }

    pub(super) fn commit_guard(&self, cx: &Context<Self>) -> Option<CommitGuard> {
        if !self.has_changelists() && !self.check_staged_changes && !self.strict_commit_checks() {
            return None;
        }
        let target = RepositoryTarget::capture(self, cx)?;
        let expected = self.has_changelists().then(|| {
            target
                .repository
                .read(cx)
                .cached_status()
                .filter(|entry| entry.status.staging().has_staged())
                .map(|entry| entry.repo_path)
                .collect()
        });
        Some(CommitGuard {
            target,
            expected,
            panel: cx.weak_entity(),
            group: self.changelists.selected.clone(),
            check: self.check_staged_changes,
            strict: super::commit_checks::StrictGuard::capture(self, cx),
        })
    }

    pub(super) fn changelist_commit_blocker(&self, cx: &App) -> Option<&'static str> {
        if let Some(reason) = self.checks_blocker(cx) {
            return Some(reason);
        }
        if self.check_staged_changes && !self.can_check_staged_changes(cx) {
            return Some(ui::t(
                "Requires a trusted local repository with write access.",
            ));
        }
        if self.changelists.operation_pending
            || self.changelists.writing
            || self.changelists.loading.is_some()
        {
            return Some(ui::t("Git operation in progress"));
        }
        if !self.has_changelists() {
            return None;
        }
        // A list selects rows, not index entries. Never let the tracked-files
        // fallback turn this into a commit of every list in the repository.
        if !self.has_staged_changes() && self.has_tracked_changes() {
            return Some(ui::t("Stage files before committing a changelist."));
        }
        if let Some(group) = &self.changelists.selected {
            let repository = self.active_repository.as_ref()?.read(cx);
            if repository
                .pending_ops()
                .any(|pending| pending.ops.iter().any(|operation| operation.running()))
            {
                return Some(ui::t("Git operation in progress"));
            }
            if repository.cached_status().any(|entry| {
                entry.status.staging().has_staged()
                    && self.list_for_path(&entry.repo_path) != Some(group.as_str())
            }) {
                return Some(outside_index());
            }
        }
        None
    }

    pub(super) fn clear_selected_changelist(&mut self) {
        self.changelists.selected = None;
    }

    fn changelist_paths(&self, group: &str) -> Vec<RepoPath> {
        self.change_entries
            .iter()
            .filter(|entry| self.list_for_path(&entry.repo_path) == Some(group))
            .map(|entry| entry.repo_path.clone())
            .collect()
    }

    fn selected_paths(&self) -> Vec<RepoPath> {
        self.effective_status_entries()
            .into_iter()
            .map(|entry| entry.repo_path)
            .unique()
            .collect()
    }

    pub(super) fn restore_changelist_marks(&mut self) {
        if self.is_branch_mode() {
            return;
        }
        let Some(group) = self.changelists.selected.clone() else {
            return;
        };
        self.marked_entries.clear();
        self.marked_directories.clear();
        let mut first = None;
        for index in 0..self.entries.len() {
            if self
                .entries
                .get(index)
                .and_then(GitListEntry::status_entry)
                .is_some_and(|entry| self.list_for_path(&entry.repo_path) == Some(&group))
            {
                first.get_or_insert(index);
                self.mark_row(index);
            }
        }
        if !self
            .selected_entry
            .is_some_and(|index| self.row_is_marked(index))
        {
            self.selected_entry = first;
        }
    }

    fn select_changelist(&mut self, group: &str, window: &mut Window, cx: &mut Context<Self>) {
        let clear = self.changelists.selected.as_deref() == Some(group);
        self.clear_marks();
        if !clear {
            let paths = self
                .changelist_paths(group)
                .into_iter()
                .collect::<HashSet<_>>();
            self.collapsed_sections.clear();
            if let Some(tree) = self.view_mode.tree_state_mut() {
                for (directory, expanded) in &mut tree.expanded_dirs {
                    if paths.iter().any(|path| path.starts_with(&directory.path)) {
                        *expanded = true;
                    }
                }
            }
            self.selected_entry = None;
            self.changelists.selected = Some(group.to_owned());
            self.update_visible_entries(window, cx);
            self.scroll_to_selected_entry(cx);
        }
        self.list_focus_handle.focus(window, cx);
        cx.notify();
    }
}

#[derive(Clone, Copy)]
enum Operation {
    Stage,
    Shelve,
}

impl Operation {
    fn label(self) -> &'static str {
        match self {
            Self::Stage => ui::t("Stage Changelist"),
            Self::Shelve => ui::t("Shelve"),
        }
    }
}

#[derive(PartialEq, Eq)]
struct SelectedFile {
    project_path: ProjectPath,
    status: FileStatus,
    stamp: Option<(u64, Option<project::MTime>, u64)>,
}

struct Selection {
    target: RepositoryTarget,
    root: PathBuf,
    files: BTreeMap<RepoPath, SelectedFile>,
    group: Option<String>,
}

impl SelectedFile {
    fn inspect(
        panel: &GitPanel,
        repo: &Entity<Repository>,
        path: &RepoPath,
        cx: &App,
    ) -> Result<Self> {
        let repository = repo.read(cx);
        let project = panel.project.read(cx);
        let status = repository.status_for_path(path).context(changed())?.status;
        ensure!(
            !path.is_empty() && status.has_changes() && !status.is_conflicted(),
            blocked_file()
        );
        let project_path = repository
            .repo_path_to_project_path(path, cx)
            .context(changed())?;
        let (owner, mapped) = project
            .git_store()
            .read(cx)
            .repository_and_path_for_project_path(&project_path, cx)
            .context(changed())?;
        ensure!(owner == *repo && mapped == *path, changed());
        if let Some(buffer) = project.buffer_store().read(cx).get_by_path(&project_path) {
            let buffer = buffer.read(cx);
            ensure!(
                !buffer.has_unsaved_edits() && !buffer.has_conflict() && !buffer.read_only(),
                blocked_file()
            );
        }
        let stamp = if let Some(file) = project.entry_for_path(&project_path, cx) {
            ensure!(
                file.is_file()
                    && !file.is_external
                    && file.canonical_path.is_none()
                    && !file.is_fifo,
                changed()
            );
            Some((file.inode, file.mtime, file.size))
        } else {
            ensure!(status.is_deleted(), changed());
            None
        };
        Ok(Self {
            project_path,
            status,
            stamp,
        })
    }
}

impl Selection {
    fn capture(
        panel: &GitPanel,
        target: RepositoryTarget,
        paths: Vec<RepoPath>,
        group: Option<String>,
        cx: &App,
    ) -> Result<Self> {
        target.validate(panel, cx)?;
        ensure!(!paths.is_empty(), ui::t("Select changed files first."));
        ensure!(
            !panel.changelists.operation_pending
                && !panel.changelists.writing
                && panel.pending_commit.is_none(),
            ui::t("Git operation in progress")
        );
        let repo = target.repository.read(cx);
        let root = repo.work_directory_abs_path.to_path_buf();
        let mut files = BTreeMap::new();
        for path in paths {
            let file = SelectedFile::inspect(panel, &target.repository, &path, cx)?;
            files.insert(path, file);
        }
        let selection = Self {
            target,
            root,
            files,
            group,
        };
        selection.validate(panel, cx)?;
        Ok(selection)
    }

    fn validate(&self, panel: &GitPanel, cx: &App) -> Result<()> {
        self.target.validate(panel, cx)?;
        let repo = self.target.repository.read(cx);
        ensure!(
            panel.pending_commit.is_none() && !panel.changelists.writing,
            ui::t("Git operation in progress")
        );
        let current = match &self.group {
            Some(group) => panel.changelist_paths(group),
            None => panel.selected_paths(),
        };
        ensure!(
            current.len() == self.files.len()
                && current.iter().all(|path| self.files.contains_key(path)),
            changed()
        );
        for (path, expected) in &self.files {
            ensure!(
                SelectedFile::inspect(panel, &self.target.repository, path, cx)? == *expected,
                changed()
            );
        }
        for entry in repo.cached_status() {
            ensure!(!entry.status.is_conflicted(), blocked_file());
            ensure!(
                !entry.status.staging().has_staged() || self.files.contains_key(&entry.repo_path),
                outside_index()
            );
        }
        Ok(())
    }

    async fn validate_on_queue(
        &self,
        local: &LocalRepositoryState,
        panel: &WeakEntity<GitPanel>,
        cx: &AsyncApp,
    ) -> Result<()> {
        self.target.validate_backend(local).await?;
        // A path-limited stash still records the full index as a parent. Do not
        // let a queued index write bring an unrelated file into the stash.
        let status = local.backend.status(&[RepoPath::new("")?]).await?;
        let mut found = 0;
        for (path, status) in status.entries.iter() {
            ensure!(!status.is_conflicted(), blocked_file());
            if let Some(file) = self.files.get(path) {
                ensure!(*status == file.status, changed());
                found += 1;
            } else {
                ensure!(!status.staging().has_staged(), outside_index());
            }
        }
        ensure!(found == self.files.len(), changed());
        for (path, file) in &self.files {
            let metadata = local
                .fs
                .metadata(&self.root.join(path.as_std_path()))
                .await?;
            let stamp = match metadata {
                Some(metadata) => {
                    ensure!(
                        !metadata.is_dir && !metadata.is_symlink && !metadata.is_fifo,
                        changed()
                    );
                    Some((metadata.inode, Some(metadata.mtime), metadata.len))
                }
                None => None,
            };
            ensure!(stamp == file.stamp, changed());
        }
        panel.read_with(cx, |panel, cx| self.validate(panel, cx))?
    }
}

impl GitPanel {
    fn run_selection(
        &mut self,
        selection: Selection,
        operation: Operation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let repository = selection.target.repository.clone();
        let mut detail = format!(
            "{} · {}\n\n",
            MarkdownInlineCode(&repository_display_name(
                Some(&repository),
                &self.project,
                cx
            )),
            selection.files.len()
        );
        if matches!(operation, Operation::Shelve) {
            detail.push_str(ui::t("The selected files will be stored in Git stash, including staged and unstaged changes."));
            detail.push_str("\n\n");
        }
        detail.push_str(
            &selection
                .files
                .keys()
                .map(|path| MarkdownInlineCode(path.as_unix_str()).to_string())
                .join("\n"),
        );
        let answer = window.prompt(
            PromptLevel::Warning,
            match operation {
                Operation::Stage => ui::t("Stage all changes in these files?"),
                Operation::Shelve => ui::t("Shelve selected files?"),
            },
            Some(&detail),
            &[
                gpui::PromptButton::new(operation.label()),
                gpui::PromptButton::cancel(ui::t("Cancel")),
            ],
            cx,
        );
        self.changelists.operation_pending = true;
        cx.notify();
        cx.spawn(async move |panel, cx| {
            let id = repository.entity_id();
            let staged_group = selection.group.clone();
            let _clear_pending = cx.on_drop(&panel, move |panel, cx| {
                if panel.changelists.repository == Some(id) {
                    panel.changelists.operation_pending = false;
                    cx.notify();
                }
            });
            if !matches!(answer.await, Ok(0)) {
                return;
            }
            let result = async {
                panel.read_with(cx, |panel, cx| selection.validate(panel, cx))??;
                let paths = selection.files.keys().cloned().collect::<Vec<_>>();
                let weak = panel.clone();
                match operation {
                    Operation::Shelve => {
                        repository
                            .update(cx, |repo, cx| {
                                repo.stash_entries_with_guard(
                                    paths,
                                    selection.group.clone(),
                                    move |state, cx| async move {
                                        let RepositoryState::Local(local) = state else {
                                            anyhow::bail!(ui::t("Requires a local repository"));
                                        };
                                        selection.validate_on_queue(&local, &weak, &cx).await
                                    },
                                    cx,
                                )
                            })
                            .await?;
                    }
                    Operation::Stage => {
                        repository
                            .update(cx, |repo, _| {
                                repo.send_job(
                                    "stage_changelist",
                                    None,
                                    move |state, cx| async move {
                                        let RepositoryState::Local(local) = state else {
                                            anyhow::bail!(ui::t("Requires a local repository"));
                                        };
                                        selection.validate_on_queue(&local, &weak, &cx).await?;
                                        local.backend.stage_paths(paths, local.environment).await
                                    },
                                )
                            })
                            .await??;
                    }
                }
                repository.update(cx, Repository::refresh_status);
                anyhow::Ok(())
            }
            .await;
            panel
                .update(cx, |panel, cx| {
                    if let Err(error) = result {
                        panel.show_error_toast(operation.label(), error, cx);
                    } else if panel.active_repository.as_ref() == Some(&repository) {
                        if matches!(operation, Operation::Shelve) {
                            panel.clear_marks();
                        } else {
                            panel.changelists.selected = staged_group;
                            panel.restore_changelist_marks();
                        }
                        cx.notify();
                    }
                })
                .log_err();
        })
        .detach();
    }

    fn prepare_selection(
        &mut self,
        target: RepositoryTarget,
        group: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (operation, paths) = match group.as_deref() {
            Some(name) => (Operation::Stage, self.changelist_paths(name)),
            None => (Operation::Shelve, self.selected_paths()),
        };
        match Selection::capture(self, target, paths, group, cx) {
            Ok(selection) => self.run_selection(selection, operation, window, cx),
            Err(error) => {
                let warning = window.prompt(
                    PromptLevel::Warning,
                    &error.to_string(),
                    None,
                    &[gpui::PromptButton::ok(ui::t("OK"))],
                    cx,
                );
                cx.spawn(async move |_, _| {
                    warning.await.ok();
                })
                .detach();
            }
        }
    }
}

struct NameModal {
    panel: WeakEntity<GitPanel>,
    target: RepositoryTarget,
    edit: Edit,
    editor: Entity<Editor>,
    error: Option<SharedString>,
}

impl NameModal {
    fn confirm(&mut self, _: &menu::Confirm, _window: &mut Window, cx: &mut Context<Self>) {
        let name = self.editor.read(cx).text(cx);
        let result = self
            .panel
            .update(cx, |panel, cx| {
                panel.edit_changelists(&self.target, self.edit.clone(), &name, cx)
            })
            .and_then(|result| result);
        match result {
            Ok(()) => cx.emit(DismissEvent),
            Err(error) => {
                self.error = Some(error.to_string().into());
                cx.notify();
            }
        }
    }
}

impl EventEmitter<DismissEvent> for NameModal {}
impl ModalView for NameModal {}
impl Focusable for NameModal {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.editor.focus_handle(cx)
    }
}

impl Render for NameModal {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let rename = matches!(self.edit, Edit::Rename(_));
        v_flex()
            .key_context("GitChangelistModal")
            .debug_selector(|| "git-changelist-input".into())
            .elevation_2(cx)
            .w(rems(26.))
            .p_3()
            .gap_2()
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| cx.emit(DismissEvent)))
            .child(Label::new(ui::t("Changelist Name")).weight(gpui::FontWeight::SEMIBOLD))
            .child(
                div()
                    .px_2()
                    .py_1p5()
                    .rounded_sm()
                    .bg(cx.theme().colors().editor_background)
                    .border_1()
                    .border_color(cx.theme().colors().border_focused)
                    .child(self.editor.clone()),
            )
            .when_some(self.error.clone(), |view, error| {
                view.child(Label::new(error).color(Color::Error).size(LabelSize::Small))
            })
            .child(
                h_flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("cancel", ui::t("Cancel"))
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                    )
                    .child(
                        Button::new(
                            "save",
                            if rename {
                                ui::t("Rename")
                            } else {
                                ui::t("Create")
                            },
                        )
                        .style(ButtonStyle::Tinted(TintColor::Accent))
                        .on_click(cx.listener(|modal, _, window, cx| {
                            modal.confirm(&menu::Confirm, window, cx)
                        })),
                    ),
            )
    }
}

impl GitPanel {
    fn ask_for_changelist_name(
        &self,
        target: RepositoryTarget,
        edit: Edit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let panel = cx.weak_entity();
        let workspace = self.workspace.clone();
        window.defer(cx, move |window, cx| {
            workspace
                .update(cx, |workspace, cx| {
                    workspace.toggle_modal(window, cx, |window, cx| {
                        let editor = cx.new(|cx| {
                            let mut editor = Editor::single_line(window, cx);
                            editor.set_placeholder_text(ui::t("Changelist Name"), window, cx);
                            if let Edit::Rename(name) = &edit {
                                editor.set_text(name.clone(), window, cx);
                                editor.select_all(&Default::default(), window, cx);
                            }
                            editor
                        });
                        NameModal {
                            panel,
                            target,
                            edit,
                            editor,
                            error: None,
                        }
                    });
                })
                .log_err();
        });
    }

    fn ask_delete_changelist(
        &self,
        target: RepositoryTarget,
        group: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let detail = format!(
            "{}\n\n{}",
            MarkdownInlineCode(&group),
            ui::t("Only the grouping will be removed. Files and staged changes will be kept.")
        );
        let answer = window.prompt(
            PromptLevel::Warning,
            ui::t("Delete changelist?"),
            Some(&detail),
            &[
                gpui::PromptButton::new(ui::t("Delete")),
                gpui::PromptButton::cancel(ui::t("Cancel")),
            ],
            cx,
        );
        cx.spawn(async move |panel, cx| {
            if matches!(answer.await, Ok(0)) {
                panel
                    .update(cx, |panel, cx| {
                        if let Err(error) =
                            panel.edit_changelists(&target, Edit::Delete(group), "", cx)
                        {
                            panel.show_error_toast(ui::t("Changelists"), error, cx);
                        }
                    })
                    .log_err();
            }
        })
        .detach();
    }

    fn move_menu(
        menu: ContextMenu,
        panel: WeakEntity<GitPanel>,
        target: RepositoryTarget,
        paths: Vec<RepoPath>,
        cx: &App,
    ) -> ContextMenu {
        let groups = panel
            .read_with(cx, |panel, _| {
                panel
                    .changelists
                    .lists
                    .as_ref()
                    .map(|lists| lists.names.clone())
                    .unwrap_or_default()
            })
            .unwrap_or_default();
        let mut menu = menu.entry(ui::t("New Changelist…"), None, {
            let panel = panel.clone();
            let target = target.clone();
            let paths = paths.clone();
            move |window, cx| {
                panel
                    .update(cx, |panel, cx| {
                        panel.ask_for_changelist_name(
                            target.clone(),
                            Edit::Create(paths.clone()),
                            window,
                            cx,
                        )
                    })
                    .log_err();
            }
        });
        if !groups.is_empty() {
            menu = menu.separator();
            for group in groups.into_iter().map(Some).chain(std::iter::once(None)) {
                let label = group
                    .clone()
                    .unwrap_or_else(|| ui::t("Remove from Changelist").to_owned());
                let target = target.clone();
                let paths = paths.clone();
                let panel = panel.clone();
                menu = menu.entry(label, None, move |_, cx| {
                    panel
                        .update(cx, |panel, cx| {
                            if let Err(error) = panel.edit_changelists(
                                &target,
                                Edit::Move(paths.clone(), group.clone()),
                                "",
                                cx,
                            ) {
                                panel.show_error_toast(ui::t("Move to Changelist"), error, cx);
                            }
                        })
                        .log_err();
                });
            }
        }
        menu
    }

    pub(super) fn add_changelist_menu(
        &self,
        menu: ContextMenu,
        panel: WeakEntity<GitPanel>,
        cx: &App,
    ) -> ContextMenu {
        let Some(target) = RepositoryTarget::capture(self, cx) else {
            return menu;
        };
        if target.validate(self, cx).is_err() || self.changelists.lists.is_none() {
            return menu;
        }
        let paths = self.selected_paths();
        if paths.is_empty() {
            return menu;
        }
        menu.separator()
            .submenu(ui::t("Move to Changelist"), {
                let panel = panel.clone();
                let target = target.clone();
                let paths = paths.clone();
                move |menu, _, cx| {
                    Self::move_menu(menu, panel.clone(), target.clone(), paths.clone(), cx)
                }
            })
            .item(
                ContextMenuEntry::new(ui::t("Shelve Selected Changes…"))
                    .icon(IconName::Archive)
                    .handler(move |window, cx| {
                        panel
                            .update(cx, |panel, cx| {
                                if panel.selected_paths() != paths {
                                    return;
                                }
                                panel.prepare_selection(target.clone(), None, window, cx)
                            })
                            .log_err();
                    }),
            )
            .action(
                ui::t("View Stash"),
                zed_actions::git::ViewStash.boxed_clone(),
            )
    }

    pub(super) fn render_changelists(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let target = RepositoryTarget::capture(self, cx)?;
        target.validate(self, cx).ok()?;
        let lists = self.changelists.lists.as_ref()?;
        let panel = cx.weak_entity();
        let busy = self.changelists.operation_pending || self.changelists.writing;
        let selected = self.selection_target_kind().is_some();
        let expanded = !self.changelists.collapsed;
        let bindings = h_flex()
            .h(self.list_item_height())
            .px_1p5()
            .gap_0p5()
            .child(
                Button::new("toggle-changelists", ui::t("Changelists"))
                    .size(ButtonSize::Compact)
                    .label_size(LabelSize::Small)
                    .when(!lists.names.is_empty(), |button| {
                        button.start_icon(
                            Icon::new(if expanded {
                                IconName::ChevronDown
                            } else {
                                IconName::ChevronRight
                            })
                            .size(IconSize::XSmall),
                        )
                    })
                    .on_click(cx.listener(|panel, _, _, cx| {
                        panel.changelists.collapsed = !panel.changelists.collapsed;
                        cx.notify();
                    })),
            )
            .child(div().flex_1())
            .child(
                div().debug_selector(|| "git-new-changelist".into()).child(
                    IconButton::new("new-changelist", IconName::Plus)
                        .aria_label(ui::t("New Changelist…"))
                        .icon_size(IconSize::Small)
                        .tooltip(Tooltip::text(ui::t("New Changelist…")))
                        .disabled(busy)
                        .on_click(cx.listener({
                            let target = target.clone();
                            move |panel, _, window, cx| {
                                panel.ask_for_changelist_name(
                                    target.clone(),
                                    Edit::Create(Vec::new()),
                                    window,
                                    cx,
                                )
                            }
                        })),
                ),
            )
            .child(
                PopoverMenu::new("move-changelist-menu")
                    .trigger_with_tooltip(
                        IconButton::new("move-to-changelist", IconName::ArrowRightLeft)
                            .aria_label(ui::t("Move to Changelist"))
                            .icon_size(IconSize::Small)
                            .disabled(!selected || busy),
                        Tooltip::text(ui::t("Move to Changelist")),
                    )
                    .anchor(Anchor::TopRight)
                    .menu({
                        let panel = panel.clone();
                        let target = target.clone();
                        move |window, cx| {
                            let paths = panel
                                .read_with(cx, |panel, _| panel.selected_paths())
                                .ok()?;
                            Some(ContextMenu::build(window, cx, |menu, _, cx| {
                                Self::move_menu(menu, panel.clone(), target.clone(), paths, cx)
                            }))
                        }
                    }),
            )
            .child(
                div().debug_selector(|| "git-shelve-selected".into()).child(
                    IconButton::new("shelve-selected", IconName::Archive)
                        .aria_label(ui::t("Shelve Selected Changes…"))
                        .icon_size(IconSize::Small)
                        .tooltip(Tooltip::text(ui::t("Shelve Selected Changes…")))
                        .disabled(!selected || busy)
                        .on_click(cx.listener({
                            let target = target.clone();
                            move |panel, _, window, cx| {
                                panel.prepare_selection(target.clone(), None, window, cx)
                            }
                        })),
                ),
            )
            .child(
                IconButton::new("review-stashes", IconName::BoxOpen)
                    .aria_label(ui::t("View Stash"))
                    .icon_size(IconSize::Small)
                    .tooltip(Tooltip::for_action_title_in(
                        ui::t("View Stash"),
                        &zed_actions::git::ViewStash,
                        &self.list_focus_handle,
                    ))
                    .on_click(|_, window, cx| {
                        window.dispatch_action(zed_actions::git::ViewStash.boxed_clone(), cx)
                    }),
            );
        let rows = v_flex()
            .id("changelist-rows")
            .max_h(self.list_item_height() * 3.)
            .overflow_y_scroll()
            .children(lists.names.iter().enumerate().map(|(index, name)| {
                let count = self.changelist_paths(name).len();
                let selected = self.changelists.selected.as_ref() == Some(name);
                h_flex()
                    .id(("changelist", index))
                    .debug_selector(move || format!("git-changelist-{index}"))
                    .h(self.list_item_height())
                    .flex_none()
                    .pl_3()
                    .pr_1p5()
                    .gap_1()
                    .when(selected, |row| {
                        row.bg(cx.theme().colors().ghost_element_selected)
                    })
                    .child(
                        h_flex()
                            .id(("select-changelist", index))
                            .flex_1()
                            .min_w_0()
                            .gap_1p5()
                            .cursor_pointer()
                            .child(Icon::new(IconName::ListTodo).size(IconSize::Small).color(
                                if selected {
                                    Color::Accent
                                } else {
                                    Color::Muted
                                },
                            ))
                            .child(Label::new(name.clone()).size(LabelSize::Small).truncate())
                            .child(
                                Label::new(count.to_string())
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            )
                            .tooltip(Tooltip::text(name.clone()))
                            .on_click(cx.listener({
                                let name = name.clone();
                                move |panel, _, window, cx| {
                                    panel.select_changelist(&name, window, cx)
                                }
                            })),
                    )
                    .child(
                        div()
                            .debug_selector(move || format!("git-changelist-stage-{index}"))
                            .child(
                                IconButton::new(("stage-changelist", index), IconName::SquarePlus)
                                    .aria_label(ui::t("Stage Changelist"))
                                    .icon_size(IconSize::Small)
                                    .disabled(count == 0 || busy)
                                    .tooltip(Tooltip::text(ui::t("Stage Changelist")))
                                    .on_click(cx.listener({
                                        let name = name.clone();
                                        let target = target.clone();
                                        move |panel, _, window, cx| {
                                            panel.prepare_selection(
                                                target.clone(),
                                                Some(name.clone()),
                                                window,
                                                cx,
                                            )
                                        }
                                    })),
                            ),
                    )
                    .child(
                        PopoverMenu::new(("changelist-menu", index))
                            .trigger_with_tooltip(
                                IconButton::new(("edit-changelist", index), IconName::Ellipsis)
                                    .aria_label(ui::t("Changelists"))
                                    .icon_size(IconSize::Small)
                                    .disabled(busy),
                                Tooltip::text(ui::t("Changelists")),
                            )
                            .anchor(Anchor::TopRight)
                            .menu({
                                let target = target.clone();
                                let panel = panel.clone();
                                let name = name.clone();
                                move |window, cx| {
                                    Some(ContextMenu::build(window, cx, |menu, _, _| {
                                        menu.entry(ui::t("Rename Changelist…"), None, {
                                            let panel = panel.clone();
                                            let target = target.clone();
                                            let name = name.clone();
                                            move |window, cx| {
                                                panel
                                                    .update(cx, |panel, cx| {
                                                        panel.ask_for_changelist_name(
                                                            target.clone(),
                                                            Edit::Rename(name.clone()),
                                                            window,
                                                            cx,
                                                        )
                                                    })
                                                    .log_err();
                                            }
                                        })
                                        .entry(
                                            ui::t("Delete Changelist…"),
                                            None,
                                            {
                                                let panel = panel.clone();
                                                let target = target.clone();
                                                let name = name.clone();
                                                move |window, cx| {
                                                    panel
                                                        .update(cx, |panel, cx| {
                                                            panel.ask_delete_changelist(
                                                                target.clone(),
                                                                name.clone(),
                                                                window,
                                                                cx,
                                                            )
                                                        })
                                                        .log_err();
                                                }
                                            },
                                        )
                                    }))
                                }
                            }),
                    )
            }));
        Some(
            v_flex()
                .debug_selector(|| "git-changelists".into())
                .w_full()
                .flex_none()
                .border_b_1()
                .border_color(cx.theme().colors().border_variant)
                .child(bindings)
                .when(expanded, |view| view.child(rows))
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git_panel::tests::{
        draw_panel_frames, init_test, mount_git_panel, register_git_commit_language,
        settle_git_panel,
    };
    use git::repository::repo_path;
    use gpui::{Modifiers, TestAppContext, VisualTestContext};
    use project::{
        FakeFs,
        trusted_worktrees::{DbTrustedPaths, PathTrust, TrustedWorktrees},
    };
    use serde_json::json;
    use util::path;
    use workspace::MultiWorkspace;

    struct Fixture {
        fs: Arc<FakeFs>,
        project: Entity<Project>,
        workspace: Entity<Workspace>,
        panel: Entity<GitPanel>,
        repository: Entity<Repository>,
        other: Entity<Repository>,
        cx: VisualTestContext,
    }

    async fn fixture(cx: &mut TestAppContext) -> Fixture {
        // These fixtures deliberately reopen the same worktree paths. The
        // fallback database is shared by parallel tests and scheduler seeds.
        cx.update(|cx| cx.set_global(db::AppDatabase::test_new()));
        init_test(cx);
        cx.update(|cx| project::trusted_worktrees::init(DbTrustedPaths::default(), cx));
        let fs = FakeFs::new(cx.background_executor.clone());
        let first = Path::new(path!("/a/repo"));
        let second = Path::new(path!("/b/repo"));
        for root in [first, second] {
            fs.insert_tree(
                root,
                json!({".git": {}, "a[1].rs": "new", "a1.rs": "other", "b.rs": "third"}),
            )
            .await;
            fs.set_head_and_index_for_repo(
                &root.join(".git"),
                &[
                    ("a[1].rs", "old".into()),
                    ("a1.rs", "old".into()),
                    ("b.rs", "old".into()),
                ],
            );
            fs.set_branch_name(&root.join(".git"), Some("main"));
        }
        let project = Project::test_with_worktree_trust(fs.clone(), [first, second], cx).await;
        let store = project.read_with(cx, |project, _| project.worktree_store());
        let paths = store.read_with(cx, |store, cx| {
            store
                .worktrees()
                .map(|tree| PathTrust::Worktree(tree.read(cx).id()))
                .collect()
        });
        let trust = cx.update(|cx| TrustedWorktrees::try_get_global(cx).expect("worktree trust"));
        trust.update(cx, |trust, cx| trust.trust(&store, paths, cx));
        cx.run_until_parked();
        let lookup = |root: &Path| {
            project.read_with(cx, |project, cx| {
                project
                    .repositories(cx)
                    .values()
                    .find(|repo| repo.read(cx).work_directory_abs_path.as_ref() == root)
                    .cloned()
                    .expect("test repository")
            })
        };
        let repository = lookup(first);
        let other = lookup(second);
        repository.update(cx, |repo, cx| repo.set_as_active_repository(cx));
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window
            .read_with(cx, |multi, _| multi.workspace().clone())
            .expect("workspace");
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        register_git_commit_language(&project, &mut cx);
        let panel = workspace.update_in(&mut cx, GitPanel::new);
        settle_git_panel(&project, &panel, &mut cx).await;
        mount_git_panel(&workspace, &panel, &mut cx);
        panel.update_in(&mut cx, |panel, _, cx| {
            let target = RepositoryTarget::capture(panel, cx).expect("active repository");
            target
                .validate(panel, cx)
                .expect("local trusted repository");
            assert!(panel.changelists.lists.is_some());
            panel.selected_entry = panel.entry_by_path(&repo_path("a[1].rs"));
            cx.notify();
        });
        draw_panel_frames(&mut cx);
        Fixture {
            fs,
            project,
            workspace,
            panel,
            repository,
            other,
            cx,
        }
    }

    fn click(cx: &mut VisualTestContext, id: &'static str) {
        let bounds = cx
            .debug_bounds(id)
            .unwrap_or_else(|| panic!("missing {id}"));
        cx.simulate_click(bounds.center(), Modifiers::none());
        draw_panel_frames(cx);
    }

    fn answer_name(workspace: &Entity<Workspace>, name: &str, cx: &mut VisualTestContext) {
        let modal = workspace
            .read_with(cx, |workspace, cx| workspace.active_modal::<NameModal>(cx))
            .expect("changelist name modal");
        modal.update_in(cx, |modal, window, cx| {
            modal.editor.update(cx, |editor, cx| {
                editor.set_text(name.to_owned(), window, cx)
            });
        });
        cx.dispatch_action(menu::Confirm);
        draw_panel_frames(cx);
    }

    #[gpui::test]
    async fn test_changelist_creation_move_selection_rename_and_repo_restore(
        cx: &mut TestAppContext,
    ) {
        let Fixture {
            fs,
            project,
            workspace,
            panel,
            repository,
            other,
            mut cx,
        } = fixture(cx).await;
        click(&mut cx, "git-new-changelist");
        answer_name(&workspace, "Feature", &mut cx);
        assert!(cx.debug_bounds("git-changelist-0").is_some());
        click(&mut cx, "ICON-ArrowRightLeft");
        cx.dispatch_action(menu::SelectFirst);
        cx.dispatch_action(menu::SelectNext);
        cx.dispatch_action(menu::Confirm);
        draw_panel_frames(&mut cx);
        panel.read_with(&cx, |panel, _| {
            assert_eq!(panel.list_for_path(&repo_path("a[1].rs")), Some("Feature"));
            assert!(panel.list_for_path(&repo_path("a1.rs")).is_none());
        });
        click(&mut cx, "git-changelist-0");
        panel.update_in(&mut cx, |panel, window, cx| {
            assert_eq!(panel.selected_paths(), vec![repo_path("a[1].rs")]);
            assert_eq!(panel.changelists.selected.as_deref(), Some("Feature"));
            assert_eq!(panel.total_staged_count(), 0);
            assert_eq!(
                panel.changelist_commit_blocker(cx),
                Some(ui::t("Stage files before committing a changelist."))
            );
            let target = RepositoryTarget::capture(panel, cx).expect("active");
            panel.ask_for_changelist_name(target, Edit::Rename("Feature".into()), window, cx);
        });
        draw_panel_frames(&mut cx);
        answer_name(&workspace, "Release", &mut cx);
        let reopened = workspace.update_in(&mut cx, GitPanel::new);
        settle_git_panel(&project, &reopened, &mut cx).await;
        reopened.read_with(&cx, |panel, _| {
            assert_eq!(panel.list_for_path(&repo_path("a[1].rs")), Some("Release"))
        });
        other.update(&mut cx, |repo, cx| repo.set_as_active_repository(cx));
        settle_git_panel(&project, &panel, &mut cx).await;
        panel.read_with(&cx, |panel, _| assert!(!panel.has_changelists()));
        repository.update(&mut cx, |repo, cx| repo.set_as_active_repository(cx));
        settle_git_panel(&project, &panel, &mut cx).await;
        for cancel in [true, false] {
            panel.update_in(&mut cx, |panel, window, cx| {
                let target = RepositoryTarget::capture(panel, cx).expect("target");
                panel.ask_delete_changelist(target, "Release".into(), window, cx);
            });
            cx.simulate_prompt_answer(if cancel {
                ui::t("Cancel")
            } else {
                ui::t("Delete")
            });
            draw_panel_frames(&mut cx);
            panel.read_with(&cx, |panel, _| assert_eq!(panel.has_changelists(), cancel));
        }
        assert_eq!(
            fs.load(path!("/a/repo/a[1].rs").as_ref())
                .await
                .expect("unchanged"),
            "new"
        );
        fs.with_git_state(path!("/a/repo/.git").as_ref(), false, |state| {
            assert_eq!(state.index_contents, state.head_contents)
        })
        .expect("index");
    }

    #[gpui::test]
    async fn test_changelist_stage_only_changes_its_own_files(cx: &mut TestAppContext) {
        let Fixture {
            fs,
            project,
            panel,
            mut cx,
            ..
        } = fixture(cx).await;
        panel.update_in(&mut cx, |panel, _, cx| {
            let target = RepositoryTarget::capture(panel, cx).expect("active");
            panel
                .edit_changelists(&target, Edit::Create(panel.selected_paths()), "Check", cx)
                .expect("create");
        });
        draw_panel_frames(&mut cx);
        click(&mut cx, "git-changelist-stage-0");
        cx.simulate_prompt_answer(ui::t("Stage Changelist"));
        draw_panel_frames(&mut cx);
        fs.with_git_state(path!("/a/repo/.git").as_ref(), false, |state| {
            assert_eq!(
                state
                    .index_contents
                    .get(&repo_path("a[1].rs"))
                    .map(Vec::as_slice),
                Some(b"new".as_slice())
            );
            assert_eq!(
                state.index_contents.get(&repo_path("a1.rs")),
                state.head_contents.get(&repo_path("a1.rs"))
            );
        })
        .expect("index");
        settle_git_panel(&project, &panel, &mut cx).await;
        panel.update_in(&mut cx, |panel, window, cx| {
            assert_eq!(panel.changelists.selected.as_deref(), Some("Check"));
            panel
                .commit_message_buffer(cx)
                .update(cx, |buffer, cx| buffer.set_text("Commit one list", cx));
            assert!(panel.commit_changes(panel.commit_options(), window, cx));
        });
        cx.run_until_parked();
        fs.with_git_state(path!("/a/repo/.git").as_ref(), false, |state| {
            assert_eq!(state.commit_history.len(), 1);
            assert_eq!(
                state
                    .head_contents
                    .get(&repo_path("a[1].rs"))
                    .map(Vec::as_slice),
                Some(b"new".as_slice())
            );
            assert_eq!(
                state
                    .head_contents
                    .get(&repo_path("a1.rs"))
                    .map(Vec::as_slice),
                Some(b"old".as_slice())
            );
        })
        .expect("only the staged list was committed");
    }

    #[gpui::test]
    async fn test_shelve_selected_cancel_and_exact_paths(cx: &mut TestAppContext) {
        let Fixture { fs, mut cx, .. } = fixture(cx).await;
        for cancel in [true, false] {
            click(&mut cx, "git-shelve-selected");
            let (title, detail) = cx.pending_prompt().expect("shelve confirmation");
            assert_eq!(title, ui::t("Shelve selected files?"));
            assert!(detail.contains("a[1].rs"));
            assert!(!detail.contains("a1.rs"));
            cx.simulate_prompt_answer(if cancel {
                ui::t("Cancel")
            } else {
                ui::t("Shelve")
            });
            draw_panel_frames(&mut cx);
            fs.with_git_state(path!("/a/repo/.git").as_ref(), false, |state| {
                if cancel {
                    assert!(state.stashed_paths.is_empty());
                } else {
                    assert_eq!(state.stashed_paths, vec![vec![repo_path("a[1].rs")]]);
                }
            })
            .expect("stash calls");
        }
    }

    #[gpui::test]
    async fn test_empty_selection_conflicts_and_unrelated_staged_files_are_rejected(
        cx: &mut TestAppContext,
    ) {
        use git::status::{UnmergedStatus, UnmergedStatusCode};
        let Fixture {
            fs,
            project,
            panel,
            repository,
            mut cx,
            ..
        } = fixture(cx).await;
        let dot_git = Path::new(path!("/a/repo/.git"));
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.selected_entry = None;
            panel.clear_marks();
            panel.shelve_selected(window, cx);
        });
        assert_eq!(
            cx.pending_prompt().expect("selection warning").0,
            ui::t("Select changed files first.")
        );
        cx.simulate_prompt_answer(ui::t("OK"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .index_contents
                .insert(repo_path("b.rs"), b"pending".to_vec());
        })
        .expect("stage file outside the list");
        settle_git_panel(&project, &panel, &mut cx).await;
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.selected_entry = panel.entry_by_path(&repo_path("a[1].rs"));
            panel.shelve_selected(window, cx);
        });
        assert_eq!(
            cx.pending_prompt().expect("index warning").0,
            outside_index()
        );
        cx.simulate_prompt_answer(ui::t("OK"));
        fs.with_git_state(dot_git, true, |state| {
            state.index_contents = state.head_contents.clone();
            state.unmerged_paths.insert(
                repo_path("a[1].rs"),
                UnmergedStatus {
                    first_head: UnmergedStatusCode::Updated,
                    second_head: UnmergedStatusCode::Updated,
                },
            );
        })
        .expect("conflict");
        settle_git_panel(&project, &panel, &mut cx).await;
        panel.update_in(&mut cx, |panel, window, cx| {
            let path = repo_path("a[1].rs");
            panel.selected_entry = panel.entry_by_path(&path);
            assert!(panel.can_resolve_conflict(&repository, &path, cx));
            assert!(!panel.can_resolve_conflict(&repository, &repo_path("b.rs"), cx));
            panel.shelve_selected(window, cx);
        });
        assert_eq!(
            cx.pending_prompt().expect("conflict warning").0,
            blocked_file()
        );
        cx.simulate_prompt_answer(ui::t("OK"));
        fs.with_git_state(dot_git, false, |state| {
            assert!(state.stashed_paths.is_empty())
        })
        .expect("no stash");
    }

    #[test]
    fn test_only_target_overrides_block_changelist_writes() {
        let mut environment = HashMap::from_iter([
            ("GIT_AUTHOR_NAME".into(), "Test".into()),
            ("PATH".into(), "/tmp".into()),
        ]);
        assert!(validate_git_environment(&environment).is_ok());
        for key in [
            "GIT_DIR",
            "GIT_INDEX_FILE",
            "GIT_WORK_TREE",
            "GIT_COMMON_DIR",
            "GIT_OBJECT_DIRECTORY",
            "GIT_NAMESPACE",
        ] {
            environment.insert(key.into(), "another-target".into());
            assert!(validate_git_environment(&environment).is_err(), "{key}");
            environment.remove(key);
        }
    }

    #[gpui::test]
    async fn test_directory_environment_cannot_redirect_a_selected_file_to_another_checkout(
        cx: &mut TestAppContext,
    ) {
        let Fixture {
            fs,
            panel,
            repository,
            mut cx,
            ..
        } = fixture(cx).await;
        let selection = panel.read_with(&cx, |panel, cx| {
            Selection::capture(
                panel,
                RepositoryTarget::capture(panel, cx).expect("target"),
                panel.selected_paths(),
                None,
                cx,
            )
            .expect("valid selection")
        });
        let weak = panel.downgrade();
        let checked = repository.update(&mut cx, |repository, _| {
            repository.send_job("test_selection_target", None, move |state, cx| async move {
                let RepositoryState::Local(mut local) = state else {
                    panic!("expected local repository")
                };
                local.environment = Arc::new(HashMap::from_iter([(
                    "GIT_DIR".into(),
                    path!("/b/repo/.git").into(),
                )]));
                selection.validate_on_queue(&local, &weak, &cx).await
            })
        });
        let error = checked
            .await
            .expect("job completed")
            .expect_err("target override should block the operation");
        assert_eq!(
            error.to_string(),
            ui::t("Git environment overrides the repository or index.")
        );
        for root in [path!("/a/repo/.git"), path!("/b/repo/.git")] {
            fs.with_git_state(root.as_ref(), false, |state| {
                assert!(state.stashed_paths.is_empty());
                assert_eq!(state.index_contents, state.head_contents);
            })
            .expect("untouched repository");
        }
    }

    #[gpui::test]
    async fn git_panel_badge_preserves_new_drafts_on_uncommit(cx: &mut TestAppContext) {
        for (template, prior_draft, next_draft) in [
            (None, None, None),
            (None, None, Some("Another draft")),
            (Some("Subject\n"), Some("Subject\nEdited"), None),
            (Some("Subject\n"), None, None),
        ] {
            let Fixture {
                fs,
                panel,
                project,
                mut cx,
                ..
            } = fixture(cx).await;
            panel.update_in(&mut cx, |panel, window, cx| {
                panel
                    .commit_message_buffer(cx)
                    .update(cx, |buffer, cx| buffer.set_text("Local change", cx));
                assert!(panel.commit_changes(panel.commit_options(), window, cx));
            });
            settle_git_panel(&project, &panel, &mut cx).await;
            panel.read_with(&cx, |panel, cx| {
                assert_eq!(panel.button_status(cx).activity, PanelActivity::Completed);
                RepositoryTarget::capture(panel, cx)
                    .expect("checked out project")
                    .validate_repository(panel, cx)
                    .expect("local trusted repository");
            });
            if let Some(template) = template {
                fs.with_git_state(path!("/a/repo/.git").as_ref(), false, |state| {
                    state.commit_template = Some(GitCommitTemplate {
                        template: template.to_owned(),
                    });
                })
                .expect("template");
                panel.update_in(&mut cx, GitPanel::reopen_commit_buffer);
                cx.run_until_parked();
            }
            panel.update_in(&mut cx, |panel, window, cx| {
                let buffer = panel.commit_message_buffer(cx);
                assert_eq!(buffer.read(cx).text(), template.unwrap_or_default());
                if let Some(draft) = prior_draft {
                    buffer.update(cx, |buffer, cx| buffer.set_text(draft, cx));
                }
                panel.uncommit(window, cx);
                assert_eq!(panel.button_status(cx).activity, PanelActivity::Running);
                if let Some(text) = next_draft {
                    panel
                        .commit_message_buffer(cx)
                        .update(cx, |buffer, cx| buffer.set_text(text, cx));
                }
            });
            cx.run_until_parked();
            panel.read_with(&cx, |panel, cx| {
                assert_eq!(panel.button_status(cx).activity, PanelActivity::Completed);
                assert_eq!(
                    panel.commit_message_buffer(cx).read(cx).text(),
                    next_draft.or(prior_draft).unwrap_or("initial commit")
                );
            });
            fs.with_git_state(path!("/a/repo/.git").as_ref(), false, |state| {
                assert!(state.commit_history.is_empty());
            })
            .expect("the local commit was undone");
        }
    }

    #[gpui::test]
    async fn git_panel_badge_drops_in_flight_checks_on_repository_switch(cx: &mut TestAppContext) {
        let Fixture {
            panel,
            project,
            other,
            mut cx,
            ..
        } = fixture(cx).await;
        panel.update(&mut cx, |panel, cx| {
            panel.run_commit_checks(cx);
            assert_eq!(panel.button_status(cx).activity, PanelActivity::Running);
            other.update(cx, |repository, cx| repository.set_as_active_repository(cx));
            // The store has switched, but the panel's observer hasn't run yet.
            assert_eq!(panel.button_status(cx), PanelStatus::default());
        });
        settle_git_panel(&project, &panel, &mut cx).await;
        panel.read_with(&cx, |panel, cx| {
            assert_eq!(panel.active_repository(), Some(&other));
            assert_eq!(panel.button_status(cx).activity, PanelActivity::Idle);
        });
    }

    #[gpui::test]
    async fn commit_checks_strict_mode_never_auto_stages_or_drops_the_draft(
        cx: &mut TestAppContext,
    ) {
        let Fixture {
            fs,
            panel,
            other,
            mut cx,
            ..
        } = fixture(cx).await;
        panel.update_in(&mut cx, |panel, window, cx| {
            assert!(!panel.strict_commit_checks());
            panel
                .commit_message_buffer(cx)
                .update(cx, |buffer, cx| buffer.set_text("Retain this draft", cx));
            panel.commit_menu_handle.show(window, cx);
        });
        draw_panel_frames(&mut cx);
        cx.dispatch_action(menu::SelectFirst);
        for _ in 0..5 {
            cx.dispatch_action(menu::SelectNext);
        }
        cx.dispatch_action(menu::Confirm);
        draw_panel_frames(&mut cx);
        panel.update_in(&mut cx, |panel, window, cx| {
            assert!(panel.strict_commit_checks());
            assert!(panel.checks_blocker(cx).is_some());
            assert!(!panel.start_commit(panel.commit_options(), CommitAction::Local, window, cx));
            assert_eq!(panel.commit_editor.read(cx).text(cx), "Retain this draft");
            assert!(panel.pending_commit.is_none());
        });
        fs.with_git_state(Path::new(path!("/a/repo/.git")), false, |state| {
            assert_eq!(state.head_contents, state.index_contents);
            assert!(state.commit_history.is_empty());
        })
        .expect("untouched repository");
        other.update(&mut cx, |repo, cx| repo.set_as_active_repository(cx));
        cx.run_until_parked();
        panel.read_with(&cx, |panel, _| assert!(!panel.strict_commit_checks()));
    }

    #[gpui::test]
    async fn test_commit_check_runs_after_staging_and_keeps_the_draft_on_failure(
        cx: &mut TestAppContext,
    ) {
        let Fixture {
            fs,
            project,
            panel,
            other,
            mut cx,
            ..
        } = fixture(cx).await;
        let dot_git = Path::new(path!("/a/repo/.git"));
        panel.update_in(&mut cx, |panel, window, cx| {
            assert!(!panel.check_staged_changes);
            assert!(panel.can_check_staged_changes(cx));
            assert!(panel.head_commit(cx).is_some());
            panel.commit_menu_handle.show(window, cx);
        });
        draw_panel_frames(&mut cx);
        cx.dispatch_action(menu::SelectFirst);
        for _ in 0..3 {
            cx.dispatch_action(menu::SelectNext);
        }
        cx.dispatch_action(menu::Confirm);
        draw_panel_frames(&mut cx);
        fs.with_git_state(dot_git, false, |state| state.staged_check_failed = true)
            .expect("failed staged check");
        panel.update_in(&mut cx, |panel, window, cx| {
            assert!(panel.check_staged_changes);
            assert!(!panel.has_staged_changes());
            panel
                .commit_message_buffer(cx)
                .update(cx, |buffer, cx| buffer.set_text("Keep this draft", cx));
            assert!(panel.start_commit(panel.commit_options(), CommitAction::Push, window, cx));
        });
        cx.run_until_parked();
        assert_eq!(
            cx.pending_prompt().expect("check failed").0,
            StagedCheckFailed.to_string()
        );
        cx.simulate_prompt_answer(ui::t("OK"));
        fs.with_git_state(dot_git, false, |state| {
            assert_ne!(
                state.index_contents, state.head_contents,
                "the check follows automatic staging"
            );
            assert!(state.commit_history.is_empty());
            assert!(state.pushes.is_empty());
            state.staged_check_failed = false;
        })
        .expect("no commit or push");
        settle_git_panel(&project, &panel, &mut cx).await;
        panel.update_in(&mut cx, |panel, window, cx| {
            assert!(panel.check_staged_changes);
            assert_eq!(panel.commit_editor.read(cx).text(cx), "Keep this draft");
            assert!(panel.has_staged_changes());
            assert!(panel.commit_changes(panel.commit_options(), window, cx));
        });
        cx.run_until_parked();
        fs.with_git_state(dot_git, false, |state| {
            assert_eq!(state.commit_history.len(), 1)
        })
        .expect("retry succeeded");
        other.update(&mut cx, |repo, cx| repo.set_as_active_repository(cx));
        cx.run_until_parked();
        panel.read_with(&cx, |panel, _| assert!(!panel.check_staged_changes));
    }

    #[gpui::test]
    async fn test_trust_events_are_scoped_to_the_store_and_worktree(cx: &mut TestAppContext) {
        let outside = FakeFs::new(cx.background_executor.clone());
        outside
            .insert_tree(path!("/foreign"), json!({".git": {}}))
            .await;
        let Fixture {
            project,
            repository,
            other,
            mut cx,
            ..
        } = fixture(cx).await;
        let trust = cx.update(|_, cx| TrustedWorktrees::try_get_global(cx).expect("trust store"));
        let store = project.read_with(&cx, |project, _| project.worktree_store());
        let id = project.read_with(&cx, |project, cx| {
            project
                .find_project_path(path!("/a/repo/a[1].rs"), cx)
                .expect("original worktree")
                .worktree_id
        });
        let foreign =
            Project::test_with_worktree_trust(outside, [Path::new(path!("/foreign"))], &mut cx)
                .await;
        let foreign_store = foreign.read_with(&cx, |project, _| project.worktree_store());
        let trusted = |repo: &Entity<Repository>, cx: &VisualTestContext| {
            repo.read_with(cx, |repo, _| repo.is_trusted())
        };
        assert!(trusted(&repository, &cx) && trusted(&other, &cx));
        trust.update(&mut cx, |trust, cx| {
            trust.restrict(
                foreign_store.downgrade(),
                HashSet::from_iter([PathTrust::Worktree(id)]),
                cx,
            )
        });
        cx.run_until_parked();
        assert!(
            trusted(&repository, &cx) && trusted(&other, &cx),
            "a foreign store cannot revoke this store's trust"
        );
        trust.update(&mut cx, |trust, cx| {
            trust.restrict(
                store.downgrade(),
                HashSet::from_iter([PathTrust::Worktree(id)]),
                cx,
            )
        });
        cx.run_until_parked();
        assert!(
            !trusted(&repository, &cx) && trusted(&other, &cx),
            "only the named worktree should be restricted"
        );
        trust.update(&mut cx, |trust, cx| trust.clear_trusted_paths(cx));
        cx.run_until_parked();
        assert!(!trusted(&repository, &cx) && !trusted(&other, &cx));
    }

    #[gpui::test]
    async fn test_staged_check_remains_opt_in_and_refuses_revoked_trust(cx: &mut TestAppContext) {
        let Fixture {
            fs, panel, mut cx, ..
        } = fixture(cx).await;
        let dot_git = Path::new(path!("/a/repo/.git"));
        fs.with_git_state(dot_git, false, |state| state.staged_check_failed = true)
            .expect("failed staged check");
        panel.update_in(&mut cx, |panel, window, cx| {
            assert!(!panel.check_staged_changes);
            panel
                .commit_message_buffer(cx)
                .update(cx, |buffer, cx| buffer.set_text("Normal commit", cx));
            assert!(panel.commit_changes(panel.commit_options(), window, cx));
        });
        cx.run_until_parked();
        fs.with_git_state(dot_git, false, |state| {
            assert_eq!(state.commit_history.len(), 1)
        })
        .expect("disabled check");
        panel.update_in(&mut cx, |panel, _, _| panel.check_staged_changes = true);
        let trusted = cx.update(|_, cx| TrustedWorktrees::try_get_global(cx).expect("trust store"));
        trusted.update(&mut cx, |trust, cx| trust.clear_trusted_paths(cx));
        cx.run_until_parked();
        panel.update_in(&mut cx, |panel, window, cx| {
            assert!(!panel.can_check_staged_changes(cx));
            assert!(panel.changelist_commit_blocker(cx).is_some());
            assert!(!panel.commit_changes(panel.commit_options(), window, cx));
        });
    }

    #[gpui::test]
    async fn test_changelist_commit_rechecks_the_index_after_queueing(cx: &mut TestAppContext) {
        let Fixture {
            fs,
            project,
            panel,
            repository,
            mut cx,
            ..
        } = fixture(cx).await;
        let dot_git = Path::new(path!("/a/repo/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .index_contents
                .insert(repo_path("a[1].rs"), b"new".to_vec());
        })
        .expect("stage one file");
        settle_git_panel(&project, &panel, &mut cx).await;
        panel.update_in(&mut cx, |panel, _, cx| {
            let target = RepositoryTarget::capture(panel, cx).expect("repository");
            panel
                .edit_changelists(
                    &target,
                    Edit::Create(vec![repo_path("a[1].rs")]),
                    "Only selected",
                    cx,
                )
                .expect("group");
            panel
                .commit_message_buffer(cx)
                .update(cx, |buffer, cx| buffer.set_text("Selected change", cx));
        });
        draw_panel_frames(&mut cx);
        click(&mut cx, "git-changelist-0");
        let (release, hold) = futures::channel::oneshot::channel::<()>();
        let held = repository.update(&mut cx, |repository, _| {
            repository.send_job("hold", None, move |_, _| async move {
                hold.await.expect("release queue")
            })
        });
        panel.update_in(&mut cx, |panel, window, cx| {
            assert!(panel.has_staged_changes());
            assert_eq!(panel.changelists.selected.as_deref(), Some("Only selected"));
            assert!(panel.commit_changes(panel.commit_options(), window, cx));
        });
        cx.run_until_parked();
        fs.with_git_state(dot_git, false, |state| {
            state
                .index_contents
                .insert(repo_path("a1.rs"), b"another task".to_vec());
        })
        .expect("index changed during queue wait");
        release.send(()).expect("release queue");
        held.await.expect("older job completed");
        cx.run_until_parked();
        fs.with_git_state(dot_git, false, |state| {
            assert!(
                state.commit_history.is_empty(),
                "the commit included work outside the selected list"
            );
            assert_eq!(
                state
                    .index_contents
                    .get(&repo_path("a1.rs"))
                    .map(Vec::as_slice),
                Some(b"another task".as_slice())
            );
        })
        .expect("check repository");
        panel.read_with(&cx, |panel, cx| {
            assert_eq!(panel.commit_editor.read(cx).text(cx), "Selected change")
        });
    }

    #[gpui::test]
    async fn test_shelve_guard_follows_queued_index_writes(cx: &mut TestAppContext) {
        let Fixture {
            fs,
            panel,
            repository,
            mut cx,
            ..
        } = fixture(cx).await;
        let dot_git = Path::new(path!("/a/repo/.git"));
        let (release, hold) = futures::channel::oneshot::channel::<()>();
        let held = repository.update(&mut cx, |repository, _| {
            repository.send_job("hold", None, move |_, _| async move {
                hold.await.expect("release queue")
            })
        });
        panel.update_in(&mut cx, |panel, window, cx| {
            panel.shelve_selected(window, cx)
        });
        cx.simulate_prompt_answer(ui::t("Shelve"));
        cx.run_until_parked();
        assert!(panel.read_with(&cx, |panel, _| panel.changelists.operation_pending));
        fs.with_git_state(dot_git, false, |state| {
            state
                .index_contents
                .insert(repo_path("a1.rs"), b"other file".to_vec());
        })
        .expect("simulate an earlier index write");
        release.send(()).expect("release queue");
        held.await.expect("earlier write completed");
        cx.run_until_parked();
        fs.with_git_state(dot_git, false, |state| {
            assert!(state.stashed_paths.is_empty())
        })
        .expect("stash refused");
        assert!(!panel.read_with(&cx, |panel, _| panel.changelists.operation_pending));
    }

    #[gpui::test]
    async fn test_shelve_revalidates_files_index_and_repository(cx: &mut TestAppContext) {
        let Fixture {
            fs,
            project,
            panel,
            other,
            mut cx,
            ..
        } = fixture(cx).await;
        let dot_git = Path::new(path!("/a/repo/.git"));
        for change in [
            "edited",
            "index",
            "head",
            "access",
            "stash error",
            "repository",
        ] {
            click(&mut cx, "git-shelve-selected");
            let (title, _) = cx.pending_prompt().expect("shelve confirmation");
            assert_eq!(title, ui::t("Shelve selected files?"));
            let mut buffer = None;
            if change == "edited" {
                let path = project
                    .read_with(&cx, |project, cx| {
                        project.find_project_path(path!("/a/repo/a[1].rs"), cx)
                    })
                    .expect("project path");
                let edited = project
                    .update(&mut cx, |project, cx| project.open_buffer(path, cx))
                    .await
                    .expect("open buffer");
                edited.update(&mut cx, |buffer, cx| buffer.set_text("unsaved", cx));
                buffer = Some(edited);
            } else if change == "repository" {
                other.update(&mut cx, |repo, cx| repo.set_as_active_repository(cx));
                cx.run_until_parked();
            } else {
                fs.with_git_state(dot_git, false, |state| match change {
                    "index" => {
                        state
                            .index_contents
                            .insert(repo_path("a1.rs"), b"queued outside change".to_vec());
                    }
                    "head" => {
                        state.refs.insert("HEAD".into(), "different".into());
                    }
                    "access" => state.access = GitAccess::No,
                    "stash error" => state.simulated_stash_error = Some("index busy".into()),
                    _ => unreachable!(),
                })
                .expect("inject stale state");
            }
            cx.simulate_prompt_answer(ui::t("Shelve"));
            draw_panel_frames(&mut cx);
            if let Some(buffer) = buffer {
                buffer.read_with(&cx, |buffer, _| assert!(buffer.has_unsaved_edits()));
            }
            fs.with_git_state(dot_git, false, |state| {
                assert!(state.stashed_paths.is_empty(), "{change}");
                state.index_contents = state.head_contents.clone();
                state.refs.insert("HEAD".into(), "abc".into());
                state.access = GitAccess::Yes;
                state.simulated_stash_error = None;
            })
            .expect("no stash when unsafe");
            panel.read_with(&cx, |panel, _| {
                assert!(!panel.changelists.operation_pending)
            });
        }
    }
}
