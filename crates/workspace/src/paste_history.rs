use crate::Workspace;
use gpui::{App, ClipboardEntry, ClipboardItem, Context, Entity, EntityId, WeakEntity};
use language::Buffer;
use project::{
    Event, File, Project, ProjectEntryId, ProjectPath, WorktreeSettings,
    trusted_worktrees::{TrustedWorktrees, TrustedWorktreesEvent, WorktreeTrustVersion},
};
use settings::{Settings, SettingsLocation, SettingsStore};
use std::collections::{BTreeSet, VecDeque};

const MAX_ENTRIES: usize = 50;
const MAX_BYTES: usize = 1024 * 1024;
const MAX_ITEM_BYTES: usize = MAX_BYTES / 4;

#[derive(Clone, PartialEq, Eq)]
pub struct Source {
    project: EntityId,
    path: ProjectPath,
    root_name: std::sync::Arc<util::rel_path::RelPath>,
    entry: ProjectEntryId,
    trust: WorktreeTrustVersion,
}

impl Source {
    pub fn for_buffer(
        project: &Entity<Project>,
        buffer: &Entity<Buffer>,
        cx: &App,
    ) -> Option<Self> {
        let file = File::from_dyn(buffer.read(cx).file())?;
        if !file.is_local || file.is_private || file.disk_state.is_deleted() {
            return None;
        }
        let tree = file.worktree.read(cx).id();
        if project.read(cx).worktree_for_id(tree, cx).as_ref() != Some(&file.worktree) {
            return None;
        }
        let source = Self {
            project: project.entity_id(),
            path: ProjectPath {
                worktree_id: tree,
                path: file.path.clone(),
            },
            root_name: file.worktree.read(cx).root_name().to_owned().into_arc(),
            entry: file.entry_id?,
            trust: TrustedWorktrees::try_get_global(cx)?
                .read(cx)
                .worktree_trust_version(&project.read(cx).worktree_store(), tree, cx)?,
        };
        source.current(project, cx).then_some(source)
    }

    pub fn display_path(&self) -> &str {
        if self.path.path.is_empty() {
            self.root_name.as_unix_str()
        } else {
            self.path.path.as_unix_str()
        }
    }

    fn current(&self, owner: &Entity<Project>, cx: &App) -> bool {
        let project = owner.read(cx);
        if self.project != owner.entity_id() || !project.is_local() || project.is_shared() {
            return false;
        }
        let tree = self.path.worktree_id;
        let Some(folder) = project.worktree_for_id(tree, cx) else {
            return false;
        };
        let folder = folder.read(cx);
        if folder.root_name() != self.root_name.as_ref()
            || !folder.is_local()
            || !folder.is_visible()
            || TrustedWorktrees::try_get_global(cx).and_then(|trust| {
                trust
                    .read(cx)
                    .worktree_trust_version(&project.worktree_store(), tree, cx)
            }) != Some(self.trust)
        {
            return false;
        }
        let path = &self.path.path;
        let settings = WorktreeSettings::get(
            Some(SettingsLocation {
                worktree_id: tree,
                path,
            }),
            cx,
        );
        // A single-file worktree indexes its only entry under the empty path.
        let name = if path.is_empty() {
            folder.root_name()
        } else {
            path.as_ref()
        };
        !settings.is_path_private(name)
            && !settings.is_path_excluded(name)
            && folder
                .entry_for_path(path)
                .is_some_and(|entry| entry.id == self.entry && entry.is_file() && !entry.is_fifo)
            && path.ancestors().all(|ancestor| {
                folder.entry_for_path(ancestor).is_none_or(|entry| {
                    !entry.is_private && !entry.is_external && entry.canonical_path.is_none()
                })
            })
    }
}

pub struct Clip {
    pub id: usize,
    pub source: Source,
    item: ClipboardItem,
    bytes: usize,
}

impl Clip {
    pub fn text(&self) -> &str {
        match self.item.entries() {
            [ClipboardEntry::String(value)] => value.text(),
            _ => "",
        }
    }
}

pub struct PasteHistory {
    project: WeakEntity<Project>,
    entries: VecDeque<Clip>,
    next: usize,
}

impl Workspace {
    pub fn paste_history(&self) -> &Entity<PasteHistory> {
        &self.paste_history
    }
}

impl PasteHistory {
    pub(super) fn new(project: &Entity<Project>, cx: &mut Context<Self>) -> Self {
        cx.subscribe(project, |this, _, event, cx| match event {
            Event::Closed | Event::RemoteIdChanged(_) => this.clear(cx),
            Event::WorktreeRemoved(_) => this.prune(cx),
            Event::WorktreeUpdatedEntries(tree, _)
                if this
                    .entries
                    .iter()
                    .any(|entry| entry.source.path.worktree_id == *tree) =>
            {
                this.prune(cx)
            }
            _ => {}
        })
        .detach();
        if let Some(trust) = TrustedWorktrees::try_get_global(cx) {
            cx.subscribe(&trust, |this, _, event, cx| {
                if matches!(event, TrustedWorktreesEvent::Restricted(..)) {
                    this.prune(cx);
                }
            })
            .detach();
        }
        cx.observe_global::<SettingsStore>(|this, cx| this.prune(cx))
            .detach();
        Self {
            project: project.downgrade(),
            entries: VecDeque::new(),
            next: 0,
        }
    }

    fn prune(&mut self, cx: &mut Context<Self>) {
        if self.entries.is_empty() {
            return;
        }
        let Some(owner) = self.project.upgrade() else {
            return self.clear(cx);
        };
        let before = self.entries.len();
        self.entries
            .retain(|entry| entry.source.current(&owner, cx));
        if before != self.entries.len() {
            cx.notify();
        }
    }

    pub fn record(&mut self, source: Source, item: &ClipboardItem, cx: &mut Context<Self>) {
        let [ClipboardEntry::String(value)] = item.entries() else {
            return;
        };
        let text = value.text();
        let bytes = text
            .len()
            .saturating_add(item.metadata().map_or(0, String::len));
        if text.is_empty()
            || bytes > MAX_ITEM_BYTES
            || !self
                .project
                .upgrade()
                .is_some_and(|owner| source.current(&owner, cx))
        {
            return;
        }
        self.prune(cx);
        self.entries.retain(|entry| entry.text() != text);
        let clip = Clip {
            id: self.next,
            source,
            item: item.clone(),
            bytes,
        };
        self.next = self.next.wrapping_add(1);
        self.entries.push_front(clip);
        let mut remaining = MAX_BYTES;
        let count = self
            .entries
            .iter()
            .take(MAX_ENTRIES)
            .take_while(|item| {
                if let Some(rest) = remaining.checked_sub(item.bytes) {
                    remaining = rest;
                    true
                } else {
                    false
                }
            })
            .count();
        self.entries.truncate(count);
        cx.notify();
    }

    pub fn items<'a>(&'a self, cx: &'a App) -> impl Iterator<Item = &'a Clip> {
        let owner = self.project.upgrade();
        self.entries.iter().filter(move |entry| {
            owner
                .as_ref()
                .is_some_and(|project| entry.source.current(project, cx))
        })
    }

    pub fn clear(&mut self, cx: &mut Context<Self>) {
        if !self.entries.is_empty() {
            self.entries.clear();
            cx.notify();
        }
    }

    pub fn remove(&mut self, ids: &BTreeSet<usize>, cx: &mut Context<Self>) {
        self.entries.retain(|entry| !ids.contains(&entry.id));
        cx.notify();
    }

    pub fn take_selection(
        &mut self,
        ids: &BTreeSet<usize>,
        cx: &mut Context<Self>,
    ) -> Option<ClipboardItem> {
        self.prune(cx);
        if ids.is_empty() {
            return None;
        }
        if ids.len() == 1 {
            let index = self
                .entries
                .iter()
                .position(|entry| ids.contains(&entry.id))?;
            let entry = self.entries.remove(index)?;
            let item = entry.item.clone();
            self.entries.push_front(entry);
            cx.notify();
            return Some(item);
        }
        let selected = self
            .entries
            .iter()
            .filter(|entry| ids.contains(&entry.id))
            .map(Clip::text)
            .collect::<Vec<_>>();
        (selected.len() == ids.len()).then(|| ClipboardItem::new_string(selected.join("\n")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs::{FakeFs, Fs as _};
    use gpui::{AppContext as _, BorrowAppContext as _, TestAppContext};
    use project::trusted_worktrees::{self, PathTrust};
    use serde_json::json;
    use std::path::Path;

    #[gpui::test]
    async fn paste_history_single_file_rechecks_its_real_name(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
            release_channel::init("0.0.0".parse().expect("version"), cx);
            trusted_worktrees::init(Default::default(), cx);
        });
        let fs = FakeFs::new(cx.executor());
        let root = Path::new(util::path!("/example"));
        fs.insert_tree(root, json!({"only.rs":""})).await;
        let path = root.join("only.rs");
        let project = Project::test_with_worktree_trust(fs, [path.as_path()], cx).await;
        let (store, tree, trust) = project.read_with(cx, |project, cx| {
            (
                project.worktree_store(),
                project
                    .find_project_path(&path, cx)
                    .expect("tree")
                    .worktree_id,
                TrustedWorktrees::try_get_global(cx).expect("trust"),
            )
        });
        trust.update(cx, |trust, cx| {
            trust.trust(
                &store,
                collections::HashSet::from_iter([PathTrust::Worktree(tree)]),
                cx,
            )
        });
        let history = cx.new(|cx| PasteHistory::new(&project, cx));
        let buffer = project
            .update(cx, |project, cx| project.open_local_buffer(&path, cx))
            .await
            .expect("source");
        let source = cx
            .read(|cx| Source::for_buffer(&project, &buffer, cx))
            .expect("visible");
        history.update(cx, |history, cx| {
            history.record(source, &ClipboardItem::new_string("local".into()), cx)
        });
        history.read_with(cx, |history, cx| assert_eq!(history.items(cx).count(), 1));
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store
                    .set_user_settings(r#"{"private_files":["**/only.rs"]}"#, cx)
                    .result()
                    .expect("privacy");
            })
        });
        cx.run_until_parked();
        history.read_with(cx, |history, _| assert!(history.entries.is_empty()));
    }

    #[gpui::test]
    async fn paste_history_bounds_and_source_lifetime(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
            release_channel::init("0.0.0".parse().expect("version"), cx);
            trusted_worktrees::init(Default::default(), cx);
        });
        let fs = FakeFs::new(cx.executor());
        let root = Path::new(util::path!("/example"));
        fs.insert_tree(root, json!({"one.rs":"", "other.rs":""}))
            .await;
        let project = Project::test_with_worktree_trust(fs.clone(), [root], cx).await;
        let (store, tree, trust) = project.read_with(cx, |project, cx| {
            (
                project.worktree_store(),
                project
                    .find_project_path(root, cx)
                    .expect("tree")
                    .worktree_id,
                TrustedWorktrees::try_get_global(cx).expect("trust"),
            )
        });
        let scope = || collections::HashSet::from_iter([PathTrust::Worktree(tree)]);
        trust.update(cx, |trust, cx| trust.trust(&store, scope(), cx));
        let history = cx.new(|cx| PasteHistory::new(&project, cx));
        let other = cx.new(|cx| PasteHistory::new(&project, cx));
        let path = root.join("one.rs");
        let buffer = project
            .update(cx, |project, cx| project.open_local_buffer(&path, cx))
            .await
            .expect("source");
        let source = cx
            .read(|cx| Source::for_buffer(&project, &buffer, cx))
            .expect("visible");
        let push = |text: String, cx: &mut TestAppContext| {
            history.update(cx, |history, cx| {
                history.record(source.clone(), &ClipboardItem::new_string(text), cx)
            })
        };
        for index in 0..MAX_ENTRIES + 3 {
            push(index.to_string(), cx);
        }
        history.read_with(cx, |history, cx| {
            assert_eq!(history.items(cx).count(), MAX_ENTRIES)
        });
        other.read_with(cx, |history, cx| assert_eq!(history.items(cx).count(), 0));
        history.update(cx, |history, cx| history.clear(cx));
        push("one".into(), cx);
        push("二".into(), cx);
        push("one".into(), cx);
        push("x".repeat(MAX_ITEM_BYTES + 1), cx);
        history.update(cx, |history, cx| {
            let ids = history.items(cx).map(|clip| clip.id).collect();
            assert_eq!(history.items(cx).count(), 2);
            let item = history
                .take_selection(&ids, cx)
                .expect("ordered combination");
            assert_eq!(item.text().as_deref(), Some("one\n二"));
            history.remove(&ids, cx);
            assert_eq!(history.items(cx).count(), 0);
        });
        for letter in ["a", "b", "c", "d", "e"] {
            push(letter.repeat(MAX_ITEM_BYTES), cx);
        }
        history.read_with(cx, |history, cx| assert_eq!(history.items(cx).count(), 4));
        trust.update(cx, |trust, cx| {
            trust.restrict(store.downgrade(), scope(), cx);
            trust.trust(&store, scope(), cx);
        });
        cx.run_until_parked();
        push("stale".to_owned(), cx);
        history.read_with(cx, |history, _| assert!(history.entries.is_empty()));
        let fresh = cx
            .read(|cx| Source::for_buffer(&project, &buffer, cx))
            .expect("trusted");
        let copy = |cx: &mut TestAppContext| {
            history.update(cx, |history, cx| {
                history.record(fresh.clone(), &ClipboardItem::new_string("copy".into()), cx)
            })
        };
        copy(cx);
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store
                    .set_user_settings(r#"{"private_files":["**/one.rs"]}"#, cx)
                    .result()
                    .expect("privacy");
            })
        });
        cx.run_until_parked();
        history.read_with(cx, |history, _| assert!(history.entries.is_empty()));
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.set_user_settings("{}", cx).result().expect("public");
            })
        });
        cx.run_until_parked();
        copy(cx);
        history.read_with(cx, |history, cx| assert_eq!(history.items(cx).count(), 1));
        fs.remove_file(&path, Default::default())
            .await
            .expect("remove");
        cx.run_until_parked();
        history.read_with(cx, |history, _| assert!(history.entries.is_empty()));
    }
}
