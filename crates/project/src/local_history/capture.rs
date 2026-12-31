use super::{
    BLOCKED, Event, HistoryChange, HistorySource, Project, ProjectPath, RESTRICTED, STALE, Session,
    Watches, storage,
};
use crate::{
    trusted_worktrees::{TrustedWorktrees, WorktreeTrustVersion},
    worktree_store::WorktreeStore,
};
use anyhow::{Context as _, Result, ensure};
use gpui::{App, AppContext as _, AsyncApp, Entity, WeakEntity};
use std::{
    path::{Path, PathBuf},
    sync::atomic::Ordering,
};
use text::{LineEnding, Rope};

pub(crate) struct Access {
    owner: WeakEntity<Project>,
    generation: u64,
    trust: WorktreeTrustVersion,
}

impl Access {
    pub(crate) fn capture(
        owner: &WeakEntity<Project>,
        store: &Entity<WorktreeStore>,
        tree: crate::WorktreeId,
        cx: &App,
    ) -> Option<Self> {
        if store.read(cx).is_shared() {
            return None;
        }
        let trust = TrustedWorktrees::try_get_global(cx)?
            .read(cx)
            .worktree_trust_version(store, tree, cx)?;
        let generation = cx
            .try_global::<Watches>()
            .and_then(|watches| watches.epochs.get(&(owner.entity_id(), tree)))
            .map_or(0, |epoch| epoch.load(Ordering::Acquire));
        Some(Self {
            owner: owner.clone(),
            generation,
            trust,
        })
    }
}

pub(crate) struct Capture {
    owner: WeakEntity<Project>,
    session: Session,
    action: HistorySource,
    changes: Vec<HistoryChange>,
    before: Vec<Option<storage::Fingerprint>>,
}

impl Access {
    pub(crate) async fn before_save(
        &self,
        target: &ProjectPath,
        original: Option<&ProjectPath>,
        text: Rope,
        line_ending: LineEnding,
        cx: &mut AsyncApp,
    ) -> Option<Capture> {
        if text.len() > storage::FILE_LIMIT {
            return None;
        }
        let (session, path) = self
            .owner
            .update(cx, |project, cx| {
                let session = self.start(project, target, cx)?;
                if let Some(original) = original {
                    session.checked_path(project, original, cx)?;
                }
                let path = session.checked_path(project, target, cx)?;
                Some((session, path))
            })
            .ok()??;
        let scope = session.scope.clone();
        let (action, change, before) = cx
            .background_spawn(async move {
                let after = match line_ending {
                    LineEnding::Unix => text.to_string(),
                    LineEnding::Windows => text.to_string().replace('\n', "\r\n"),
                };
                if !storage::text_allowed(&after) {
                    return None;
                }
                let name = storage::relative(&scope.root, &path).ok()?;
                let original = scope.source(&name).ok()?;
                let (action, old_path, before, identity) = match original {
                    Some((before, identity)) => (
                        HistorySource::Save,
                        Some(path.clone()),
                        before,
                        Some(identity),
                    ),
                    None => (HistorySource::Create, None, String::new(), None),
                };
                Some((
                    action,
                    HistoryChange {
                        old_path,
                        new_path: Some(path),
                        before,
                        after,
                    },
                    identity,
                ))
            })
            .await?;
        Some(Capture {
            owner: self.owner.clone(),
            session,
            action,
            changes: vec![change],
            before: vec![before],
        })
    }

    pub(crate) async fn before_move(
        &self,
        source: &ProjectPath,
        target: Option<&ProjectPath>,
        directory: bool,
        cx: &mut AsyncApp,
    ) -> Option<Capture> {
        let (session, paths) = self
            .owner
            .update(cx, |project, cx| {
                let session = self.start(project, source, cx)?;
                let old = session.checked_path(project, source, cx)?;
                let new = match target {
                    Some(target) => Some(session.checked_path(project, target, cx)?),
                    None => None,
                };
                let mut paths = Vec::new();
                if directory {
                    let handle = session.handle.upgrade()?;
                    let tree = handle.read(cx);
                    let snapshot = tree.snapshot();
                    let mut total = 0_u64;
                    for entry in snapshot
                        .traverse_from_path(true, false, false, &source.path)
                        .take_while(|entry| entry.path.starts_with(&source.path))
                    {
                        let current = tree.absolutize(&entry.path);
                        let destination = match new.as_ref() {
                            Some(path) => Some(path.join(current.strip_prefix(&old).ok()?)),
                            None => None,
                        };
                        if !session.permits(project, &current, cx)
                            || destination
                                .as_ref()
                                .is_some_and(|target| !session.permits(project, target, cx))
                        {
                            continue;
                        }
                        total = total.checked_add(entry.size)?;
                        if total > storage::GROUP_LIMIT as u64 || paths.len() >= storage::FILE_COUNT
                        {
                            return None;
                        }
                        paths.push((current, destination));
                    }
                } else {
                    paths.push((old, new));
                }
                (!paths.is_empty()).then_some((session, paths))
            })
            .ok()??;
        let action = if target.is_some() {
            HistorySource::Rename
        } else {
            HistorySource::Delete
        };
        let scope = session.scope.clone();
        let (changes, before) = cx
            .background_spawn(async move {
                let mut changes = Vec::new();
                let mut before = Vec::new();
                let mut total = 0;
                for (old_path, new_path) in paths {
                    let name = storage::relative(&scope.root, &old_path).ok()?;
                    let Ok(Some((text, identity))) = scope.source(&name) else {
                        continue;
                    };
                    total += text.len();
                    if total > storage::GROUP_LIMIT {
                        return None;
                    }
                    let after = if new_path.is_some() {
                        text.clone()
                    } else {
                        String::new()
                    };
                    changes.push(HistoryChange {
                        old_path: Some(old_path),
                        new_path,
                        before: text,
                        after,
                    });
                    before.push(Some(identity));
                }
                (!changes.is_empty()).then_some((changes, before))
            })
            .await?;
        Some(Capture {
            owner: self.owner.clone(),
            session,
            action,
            changes,
            before,
        })
    }
}

impl Access {
    fn start(
        &self,
        project: &Project,
        target: &ProjectPath,
        cx: &mut gpui::Context<Project>,
    ) -> Option<Session> {
        if project.fs().is_fake()
            || !project.is_local()
            || project.is_shared()
            || target.path.is_empty()
        {
            return None;
        }
        let tree = target.worktree_id;
        let current = TrustedWorktrees::try_get_global(cx)?
            .read(cx)
            .worktree_trust_version(&project.worktree_store(), tree, cx)?;
        if current != self.trust {
            return None;
        }
        let session = Session::new(project, tree, cx).ok()?;
        (session.scope.epoch == self.generation).then_some(session)
    }
}

impl Session {
    fn checked_path(&self, project: &Project, location: &ProjectPath, cx: &App) -> Option<PathBuf> {
        if location.worktree_id != self.tree || location.path.is_empty() {
            return None;
        }
        let path = self.scope.root.join(location.path.as_std_path());
        self.permits(project, &path, cx).then_some(path)
    }

    fn permits(&self, project: &Project, path: &Path, cx: &App) -> bool {
        self.path(project, path, cx)
            .is_ok_and(|location| project.can_modify_entry(&location, cx))
    }
}

impl Capture {
    fn current(&self, changes: &[HistoryChange], cx: &mut AsyncApp) -> Result<()> {
        self.owner.update(cx, |project, cx| {
            self.session.check(project, cx)?;
            for change in changes {
                if let Some(path) = &change.old_path {
                    ensure!(self.session.permits(project, path, cx), BLOCKED);
                }
                if let Some(path) = &change.new_path {
                    let location = self.session.path(project, path, cx)?;
                    ensure!(
                        project.can_modify_entry(&location, cx)
                            && project
                                .entry_for_path(&location, cx)
                                .is_some_and(|entry| entry.is_file()),
                        BLOCKED
                    );
                }
            }
            Ok(())
        })?
    }

    async fn publish(mut self, cx: &mut AsyncApp) -> Result<()> {
        self.current(&self.changes, cx)?;
        let scope = self.session.scope.clone();
        let before = std::mem::take(&mut self.before);
        let changes = std::mem::take(&mut self.changes);
        let action = self.action;
        let paths = changes
            .iter()
            .flat_map(|change| change.new_path.iter().chain(change.old_path.iter()))
            .cloned()
            .collect::<Vec<_>>();
        if let ([change], [Some(previous)]) = (changes.as_slice(), before.as_slice())
            && action == HistorySource::Save
            && change.before == change.after
        {
            // Re-publishing a touched record copies the whole original group.
            // Every member must still be eligible, even when saving just one.
            let name = storage::relative(&scope.root, change.new_path.as_deref().context(STALE)?)?;
            let previous = previous.clone();
            let candidate = cx
                .background_spawn({
                    let scope = scope.clone();
                    let previous = previous.clone();
                    let name = name.clone();
                    async move { scope.record_to_refresh(&name, &previous) }
                })
                .await?;
            let Some(record) = candidate else {
                return Ok(());
            };
            self.owner.update(cx, |project, cx| {
                self.session.check(project, cx)?;
                ensure!(self.session.record_allowed(project, &record, cx), BLOCKED);
                anyhow::Ok(())
            })??;
            cx.background_spawn(async move {
                let (_, actual) = scope.source(&name)?.context(STALE)?;
                scope.refresh_saved_checked(&name, &previous, &actual, &record)
            })
            .await?;
        } else {
            let prepared = cx
                .background_spawn(async move { scope.prepare_disk(action, changes, before) })
                .await?;
            self.owner.update(cx, |project, cx| {
                self.session.check(project, cx)?;
                ensure!(
                    paths
                        .iter()
                        .all(|path| self.session.permits(project, path, cx)),
                    BLOCKED
                );
                anyhow::Ok(())
            })??;
            let scope = self.session.scope.clone();
            cx.background_spawn(async move { scope.publish(prepared) })
                .await?;
        }
        self.owner.update(cx, |project, cx| {
            self.session.check(project, cx)?;
            cx.emit(Event::LocalHistoryChanged(self.session.tree));
            anyhow::Ok(())
        })?
    }

    pub(crate) async fn finish(self, cx: &mut AsyncApp) {
        let owner = self.owner.clone();
        if let Err(error) = self.publish(cx).await {
            if matches!(
                error.to_string().as_str(),
                BLOCKED | STALE | RESTRICTED | "Local history input changed"
            ) {
                return;
            }
            log::warn!("A file operation succeeded but its local history could not be stored");
            if let Some(project) = owner.upgrade() {
                project.update(cx, |_, cx| {
                    cx.emit(Event::Toast {
                        notification_id: "local-history-unavailable".into(),
                        message: i18n::t(
                            "The change was saved, but local history could not be updated.",
                        )
                        .to_owned(),
                        link: None,
                    })
                });
            }
        }
    }
}
