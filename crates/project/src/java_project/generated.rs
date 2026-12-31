use crate::{Project, WorktreeId};
use futures::StreamExt as _;
use gpui::{App, AppContext as _, Context, Task};
use lsp::{FileChangeType, FileEvent, LanguageServerId};
use settings::{Settings as _, SettingsLocation};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};
use util::{paths::SanitizedPath, rel_path::RelPath};
use worktree::WorktreeSettings;

#[derive(Clone)]
pub(crate) struct Access {
    root: std::sync::Arc<Path>,
    nested: Vec<PathBuf>,
    files: worktree::Snapshot,
    settings: WorktreeSettings,
}
impl Access {
    pub(crate) fn visibility(tree: WorktreeId, cx: &App) -> &WorktreeSettings {
        WorktreeSettings::get(
            Some(SettingsLocation {
                worktree_id: tree,
                path: RelPath::empty(),
            }),
            cx,
        )
    }

    pub(crate) fn settings(&self) -> &WorktreeSettings {
        &self.settings
    }

    pub(crate) fn new(project: &Project, tree: WorktreeId, cx: &App) -> Option<Self> {
        let handle = project.worktree_for_id(tree, cx)?;
        let worktree = handle.read(cx);
        let root = worktree.abs_path();
        let settings = Self::visibility(tree, cx).clone();
        let nested = crate::java_runtime::local_roots(&project.worktree_store, cx)
            .into_iter()
            .filter(|other| other != root.as_ref() && other.starts_with(&root))
            .collect();
        Some(Self {
            root,
            nested,
            settings,
            files: worktree.snapshot(),
        })
    }

    pub(crate) fn allows(&self, path: &Path) -> bool {
        let Ok(relative) = path.strip_prefix(&self.root) else {
            return false;
        };
        if relative.as_os_str().is_empty()
            || !relative
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_)))
            || self.nested.iter().any(|root| path.starts_with(root))
        {
            return false;
        }
        let Ok(relative) = RelPath::new(relative, self.files.path_style()) else {
            return false;
        };
        !self.settings.is_path_private(&relative)
            && !self.settings.is_path_excluded(&relative)
            && relative.ancestors().all(|ancestor| {
                self.files
                    .entry_for_path(ancestor)
                    .is_none_or(|e| !e.is_private && !e.is_external && e.canonical_path.is_none())
            })
    }

    pub(crate) fn files(
        &self,
        root: &Path,
        budget: &mut usize,
        mut visit: impl FnMut(&Path),
    ) -> (BTreeMap<PathBuf, (u64, SystemTime)>, bool) {
        let mut result = BTreeMap::new();
        let mut complete = true;
        let mut dirs = vec![root.to_owned()];
        while let Some(dir) = dirs.pop() {
            if *budget == 0 {
                return (result, false);
            }
            if !self.allows(&dir) {
                continue;
            }
            if dir
                .symlink_metadata()
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            {
                continue;
            }
            if !dir
                .canonicalize()
                .is_ok_and(|path| SanitizedPath::new(&path).as_path() == dir)
            {
                complete = false;
                continue;
            }
            visit(&dir);
            let Ok(entries) = std::fs::read_dir(&dir) else {
                complete = false;
                continue;
            };
            for entry in entries {
                if *budget == 0 {
                    return (result, false);
                }
                *budget -= 1;
                let Ok(entry) = entry else {
                    complete = false;
                    continue;
                };
                let Ok(kind) = entry.file_type() else {
                    complete = false;
                    continue;
                };
                let path = entry.path();
                if kind.is_dir() {
                    dirs.push(path);
                } else if kind.is_file()
                    && path.extension().is_some_and(|e| e == "java")
                    && self.allows(&path)
                {
                    if let Ok(info) = entry.metadata()
                        && let Ok(time) = info.modified()
                    {
                        result.insert(path, (info.len(), time));
                    } else {
                        complete = false;
                    }
                }
            }
        }
        (result, complete)
    }
}

const FILE_LIMIT: usize = 16_384;
type Files = BTreeMap<PathBuf, (u64, SystemTime)>;
pub(super) type Cache = BTreeMap<PathBuf, std::sync::Arc<Files>>;

/// If JDT accepted the first batches, their effects must survive until the
/// next scan. Otherwise a created-then-deleted file is absent from both scans.
pub(super) fn acknowledge(previous: &mut Cache, proposed: &Cache, delivered: &[FileEvent]) {
    for event in delivered {
        let Ok(path) = event.uri.to_file_path() else {
            continue;
        };
        let Some(folder) = path.ancestors().find(|dir| proposed.contains_key(*dir)) else {
            continue;
        };
        let Some(files) = previous.get_mut(folder) else {
            continue;
        };
        let files = std::sync::Arc::make_mut(files);
        if event.typ == FileChangeType::DELETED {
            files.remove(&path);
        } else if let Some(stamp) = proposed.get(folder).and_then(|files| files.get(&path)) {
            files.insert(path, *stamp);
        }
    }
}

// Missing entries in a bounded traversal may just be beyond the limit.
// Retain earlier records until a deletion is confirmed, including directory deletes.
fn merge_truncated(old: &Files, current: Files, deleted: &BTreeSet<PathBuf>) -> Files {
    let mut merged = old.clone();
    merged.retain(|path, _| !path.ancestors().any(|parent| deleted.contains(parent)));
    for (path, stamp) in current {
        if merged.len() < FILE_LIMIT || merged.contains_key(&path) {
            merged.insert(path, stamp);
        }
    }
    merged
}

fn changes(
    before: &Files,
    after: &Files,
    events: &BTreeSet<PathBuf>,
    complete: bool,
) -> Vec<FileEvent> {
    let mut result = Vec::new();
    for (path, stamp) in after {
        let typ = match before.get(path) {
            Some(old) if old == stamp && !events.contains(path) => continue,
            Some(_) => FileChangeType::CHANGED,
            None => FileChangeType::CREATED,
        };
        if let Ok(uri) = lsp::Uri::from_file_path(path) {
            result.push(FileEvent { uri, typ });
        }
    }
    if complete {
        for path in before.keys() {
            if !after.contains_key(path)
                && let Ok(uri) = lsp::Uri::from_file_path(path)
            {
                result.push(FileEvent {
                    uri,
                    typ: FileChangeType::DELETED,
                });
            }
        }
    }
    result
}

// Worktree scans intentionally skip descendants of ignored output folders.
// Subscribe to the existing FS backend and only enumerate affected output roots.
pub(super) fn watch(
    project: &Project,
    tree: WorktreeId,
    server: LanguageServerId,
    roots: BTreeSet<PathBuf>,
    mut previous: Cache,
    mut events: BTreeSet<PathBuf>,
    cx: &mut Context<Project>,
) -> Option<Task<()>> {
    if roots.is_empty() || project.fs().is_fake() || project.is_shared() {
        return None;
    }
    let fs = project.fs().clone();
    let root = project.worktree_for_id(tree, cx)?.read(cx).abs_path();
    Some(cx.spawn(async move |project, cx| {
        let (mut stream, registration) = fs.watch(&root, Duration::from_millis(180)).await;
        previous.retain(|path, _| roots.contains(path));
        let mut registered = BTreeMap::<PathBuf, BTreeSet<PathBuf>>::new();
        let mut touched = roots.clone();

        loop {
            let Ok(Some(access)) = project.read_with(cx, |project, cx| {
                if !project.is_local() || project.is_shared() {
                    return None;
                }
                Access::new(project, tree, cx).filter(|access| access.root == root)
            }) else {
                break;
            };
            let input = std::mem::take(&mut touched);
            let watcher = registration.clone();
            let (cache, delta, directories) = cx
                .background_spawn(async move {
                    use util::ResultExt as _;
                    let mut delta = Vec::new();
                    for folder in input {
                        let mut visited = BTreeSet::new();
                        if cfg!(target_os = "linux") {
                            // inotify doesn't recurse. Watch ancestors before a clean
                            // build removes the lowest existing directory.
                            for dir in folder
                                .ancestors()
                                .skip(1)
                                .take_while(|dir| dir.starts_with(&access.root))
                            {
                                if dir != access.root.as_ref()
                                    && access.allows(dir)
                                    && dir
                                        .canonicalize()
                                        .is_ok_and(|p| SanitizedPath::new(&p).as_path() == dir)
                                {
                                    watcher.add(dir).log_err();
                                }
                            }
                        }
                        let mut budget = FILE_LIMIT;
                        let (current, complete) = access.files(&folder, &mut budget, |dir| {
                            if cfg!(target_os = "linux") {
                                watcher.add(dir).log_err();
                                visited.insert(dir.to_owned());
                            }
                        });
                        if let Some(old) = registered.insert(folder.clone(), visited.clone()) {
                            for stale in old.difference(&visited) {
                                if !stale.exists() {
                                    watcher.remove(stale).log_err();
                                }
                            }
                        }
                        let updated = if let Some(old) = previous.get(&folder) {
                            let updated = if complete {
                                current
                            } else {
                                let observed = events.iter().filter(|event| {
                                    event.starts_with(&folder) && access.allows(event)
                                });
                                let mut deleted = BTreeSet::new();
                                for event in observed {
                                    if event
                                        .symlink_metadata()
                                        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                                    {
                                        deleted.insert(event.clone());
                                    } else if !current.contains_key(event)
                                        && event.extension().is_some_and(|ext| ext == "java")
                                        && crate::java_annotation_processing::regular_path(event)
                                        && let Ok(uri) = lsp::Uri::from_file_path(event)
                                    {
                                        delta.push(FileEvent {
                                            uri,
                                            typ: FileChangeType::CHANGED,
                                        });
                                    }
                                }
                                merge_truncated(old, current, &deleted)
                            };
                            delta.extend(changes(old, &updated, &events, true));
                            updated
                        } else {
                            current
                        };
                        previous.insert(folder, std::sync::Arc::new(updated));
                    }
                    (previous, delta, registered)
                })
                .await;
            previous = cache;
            registered = directories;
            let result = project.update(cx, |project, cx| {
                project.publish_generated_delta(tree, server, previous.clone(), delta, cx)
            });
            if !matches!(result, Ok(true)) {
                break;
            }
            events = BTreeSet::new();
            while touched.is_empty() {
                let Some(batch) = stream.next().await else {
                    return;
                };
                for event in batch {
                    if matches!(event.kind, Some(fs::PathEventKind::Rescan)) {
                        touched.extend(roots.iter().cloned());
                        continue;
                    }
                    if let Some(parent) = event
                        .path
                        .ancestors()
                        .find(|parent| roots.contains(*parent))
                    {
                        touched.insert(parent.to_owned());
                        events.insert(event.path);
                    } else if !matches!(event.kind, Some(fs::PathEventKind::Changed))
                        && event.path != root.as_ref()
                    {
                        touched.extend(
                            roots
                                .range(event.path.clone()..)
                                .take_while(|p| p.starts_with(&event.path))
                                .cloned(),
                        );
                    }
                }
            }
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn java_project_retry_reconciles_an_acknowledged_creation_deleted_before_rescan() {
        let root = std::env::temp_dir().join("apt");
        let new_file = root.join("Added.java");
        let old_file = root.join("Removed.java");
        let stamp = (7, SystemTime::UNIX_EPOCH);
        let before = Files::from([(old_file.clone(), stamp)]);
        let current = Files::from([(new_file.clone(), stamp)]);
        let delta = changes(&before, &current, &BTreeSet::new(), true);
        let mut cache = Cache::from([(root.clone(), before.clone().into())]);
        acknowledge(
            &mut cache,
            &Cache::from([(root.clone(), current.into())]),
            &delta,
        );
        let retry = changes(
            cache.get(&root).expect("baseline"),
            &before,
            &BTreeSet::new(),
            true,
        );
        assert!(
            retry
                .iter()
                .any(|event| event.typ == FileChangeType::DELETED
                    && event.uri.to_file_path().ok().as_ref() == Some(&new_file))
        );
        assert!(
            retry
                .iter()
                .any(|event| event.typ == FileChangeType::CREATED
                    && event.uri.to_file_path().ok().as_ref() == Some(&old_file))
        );
    }

    #[test]
    fn annotation_processing_retains_known_outputs_across_partial_scans() {
        let pkg = std::env::temp_dir().join("generated/sample");
        let known = pkg.join("CustomerMapperImpl.java");
        let stamp = (84, SystemTime::UNIX_EPOCH);
        let before = Files::from([(known.clone(), stamp)]);
        let many = (0..FILE_LIMIT + 12)
            .map(|n| (pkg.join(format!("Other{n}.java")), stamp))
            .collect();
        let retained = merge_truncated(&before, many, &BTreeSet::new());
        assert!(retained.contains_key(&known));
        assert_eq!(retained.len(), FILE_LIMIT);
        let cleaned = merge_truncated(&retained, Files::new(), &BTreeSet::from([pkg]));
        assert!(cleaned.is_empty());
    }

    #[test]
    fn annotation_processing_events_refresh_same_stamp_files_and_never_infer_truncated_deletions() {
        let root = std::env::temp_dir();
        let source = root.join("F.java");
        let other = root.join("G.java");
        let stamp = (4, SystemTime::UNIX_EPOCH);
        let before = Files::from([(source.clone(), stamp), (other, stamp)]);
        let after = Files::from([(source.clone(), stamp)]);
        let events = BTreeSet::from([source]);
        assert!(changes(&before, &after, &Default::default(), false).is_empty());
        let delta = changes(&before, &after, &events, true);
        assert_eq!(delta.len(), 2);
        assert!(delta.iter().any(|e| e.typ == FileChangeType::CHANGED));
        assert!(delta.iter().any(|e| e.typ == FileChangeType::DELETED));
        assert_eq!(
            changes(&Files::new(), &after, &events, true)
                .first()
                .map(|e| e.typ),
            Some(FileChangeType::CREATED)
        );
    }
}
