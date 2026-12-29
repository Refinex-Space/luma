use crate::{Project, ProjectEntryId, ProjectPath, WorktreeId, WorktreeSettings};
use anyhow::{Context as _, Result, ensure};
use collections::HashMap;
use fs::Fs;
use futures::StreamExt as _;
use gpui::{App, EntityId, Task};
use settings::{Settings as _, SettingsStore};
use std::{path::Path, sync::Arc};
use util::{
    paths::{PathMatcher, PathStyle},
    rel_path::RelPath,
};

#[derive(Eq, PartialEq)]
struct Rules {
    tree: EntityId,
    root: Arc<Path>,
    scopes: HashMap<Arc<RelPath>, PathMatcher>,
}

impl Rules {
    fn capture(project: &Project, id: WorktreeId, cx: &App) -> Option<Self> {
        let tree = project.worktree_for_id(id, cx)?;
        if !tree.read(cx).is_local() {
            return None;
        }
        let mut scopes = HashMap::default();
        scopes.insert(
            RelPath::empty_arc(),
            WorktreeSettings::get_global(cx).read_only_files.clone(),
        );
        for (worktree, directory, settings) in cx
            .global::<SettingsStore>()
            .get_all_locals::<WorktreeSettings>()
        {
            if id == worktree {
                scopes.insert(directory, settings.read_only_files.clone());
            }
        }
        Some(Self {
            tree: tree.entity_id(),
            root: tree.read(cx).abs_path(),
            scopes,
        })
    }

    fn active(&self) -> bool {
        self.scopes
            .values()
            .any(|matcher| matcher.sources().next().is_some())
    }

    fn allows(&self, path: &RelPath) -> bool {
        // Check each directory as it is visited. A nested list can override
        // inherited file globs, but cannot make its own parent writable.
        path.ancestors()
            .skip(1)
            .find_map(|dir| self.scopes.get(dir))
            .is_none_or(|matcher| !matcher.is_match(path))
    }
}

/// The worktree deliberately omits excluded and not-yet-expanded entries.
/// A recursive filesystem operation can still affect them. Walk names only
/// when there are policy patterns to check and never follow directory links.
pub struct CheckedDirectories {
    rules: HashMap<WorktreeId, Rules>,
    entries: Vec<(ProjectPath, Option<(ProjectEntryId, u64)>)>,
}

impl CheckedDirectories {
    pub fn validate(&self, project: &Project, cx: &App) -> Result<()> {
        let stale = i18n::t("The file is no longer available.");
        for (&id, rules) in &self.rules {
            ensure!(
                Rules::capture(project, id, cx).as_ref() == Some(rules),
                "{stale}"
            );
        }
        for (path, original) in &self.entries {
            ensure!(
                project
                    .entry_for_path(path, cx)
                    .map(|entry| (entry.id, entry.inode))
                    == *original,
                "{stale}"
            );
            project.check_entry_write(path, Some(path), cx)?;
        }
        Ok(())
    }

    async fn inspect(&self, fs: &dyn Fs, source: &Path, target: &ProjectPath) -> Result<()> {
        let rules = self
            .rules
            .get(&target.worktree_id)
            .context("Missing worktree")?;
        if !rules.active() {
            return Ok(());
        }
        let denied = i18n::t("Read-only");
        let mut pending = vec![source.to_owned()];
        while let Some(path) = pending.pop() {
            let metadata = fs.metadata(&path).await?.context(denied)?;
            ensure!(!metadata.is_symlink && !metadata.is_fifo, "{denied}");
            if path != source {
                let suffix = RelPath::new(path.strip_prefix(source)?, PathStyle::local())?;
                ensure!(rules.allows(&target.path.join(&suffix)), "{denied}");
            }
            if metadata.is_dir {
                let mut items = fs.read_dir(&path).await?;
                while let Some(item) = items.next().await {
                    let item = item?;
                    ensure!(item.parent() == Some(path.as_path()), "{denied}");
                    pending.push(item);
                }
            }
        }
        Ok(())
    }
}

impl Project {
    pub fn check_external_destinations(
        &self,
        copies: Vec<(Arc<Path>, ProjectPath)>,
        cx: &App,
    ) -> Task<Result<CheckedDirectories>> {
        self.check_directories(copies, true, cx)
    }

    fn check_directories(
        &self,
        copies: Vec<(Arc<Path>, ProjectPath)>,
        external: bool,
        cx: &App,
    ) -> Task<Result<CheckedDirectories>> {
        let mut check = CheckedDirectories {
            rules: HashMap::default(),
            entries: Vec::new(),
        };
        if !self.is_local() {
            return Task::ready(Ok(check));
        }
        for (_, target) in &copies {
            if let Err(error) = self.check_entry_write(target, Some(target), cx) {
                return Task::ready(Err(error));
            }
            if let std::collections::hash_map::Entry::Vacant(slot) =
                check.rules.entry(target.worktree_id)
            {
                let Some(rules) = Rules::capture(self, target.worktree_id, cx) else {
                    return Task::ready(Err(anyhow::anyhow!("Missing local worktree")));
                };
                slot.insert(rules);
            }
            let previous = self
                .entry_for_path(target, cx)
                .map(|entry| (entry.id, entry.inode));
            check.entries.push((target.clone(), previous));
        }
        if !external && !check.rules.values().any(Rules::active) {
            return Task::ready(Ok(check));
        }
        let fs = self.fs().clone();
        cx.background_executor().spawn(async move {
            for ((source, target), (_, existing)) in copies.into_iter().zip(&check.entries) {
                let rules = check
                    .rules
                    .get(&target.worktree_id)
                    .context("Missing worktree")?;
                let destination = rules.root.join(target.path.as_std_path());
                if external {
                    // A scanner exclusion or a delayed event can hide a real
                    // directory. The user has not approved replacing it.
                    let current = fs.metadata(&destination).await?;
                    ensure!(
                        current.is_none_or(|entry| !entry.is_symlink && !entry.is_fifo)
                            && current.map(|entry| entry.inode) == existing.map(|(_, inode)| inode),
                        "{}",
                        i18n::t("The file is no longer available.")
                    );
                }
                if existing.is_some() && destination.as_path() != source.as_ref() {
                    check.inspect(fs.as_ref(), &destination, &target).await?;
                }
                check.inspect(fs.as_ref(), &source, &target).await?;
            }
            Ok(check)
        })
    }

    pub(crate) fn check_directory_change(
        &self,
        source: &ProjectPath,
        target: Option<&ProjectPath>,
        remove: bool,
        cx: &App,
    ) -> Option<Task<Result<CheckedDirectories>>> {
        if !self.is_local() || !self.entry_for_path(source, cx)?.is_dir() {
            return None;
        }
        let protected = |path: &ProjectPath| {
            Rules::capture(self, path.worktree_id, cx).is_none_or(|rules| rules.active())
        };
        if !(remove && protected(source) || target.is_some_and(protected)) {
            return None;
        }
        let absolute: Arc<Path> = self.absolute_path(source, cx)?.into();
        let mut plans = Vec::new();
        if remove {
            plans.push((absolute.clone(), source.clone()));
        }
        if let Some(target) = target {
            plans.push((absolute, target.clone()));
        }
        Some(self.check_directories(plans, false, cx))
    }
}
