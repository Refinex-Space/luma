use super::{FormattableBuffer, LspStore};
use crate::{ProjectPath, WorktreeId, buffer_store::BufferStore, worktree_store::WorktreeStore};
use anyhow::{Context as _, Result, ensure};
use collections::HashMap;
use gpui::{App, AsyncApp, Context, Entity, Task, TaskExt as _};
use language::{Buffer, Capability, File as _};
use settings::Settings as _;
use std::{
    collections::BTreeSet,
    path::{Component, Path, PathBuf},
    sync::Arc,
};
use text::BufferId;
use util::paths::{PathStyle, SanitizedPath, UrlExt as _};
use util::rel_path::RelPath;
use worktree::{File, Worktree, WorktreeSettings};

const READ_ONLY: &str = "Generated Java sources are read-only";

#[derive(PartialEq)]
struct Roots {
    directory: Arc<Path>,
    paths: BTreeSet<PathBuf>,
    case_sensitive: bool,
}

impl Roots {
    // Resolving a linked worktree can change its absolute prefix but cannot
    // remove the relative source directory from a target below that root.
    fn could_contain_alias(&self, target: &Path) -> bool {
        self.paths.iter().any(|root| {
            let Ok(relative) = root.strip_prefix(&self.directory) else {
                return true;
            };
            target.ancestors().any(|ancestor| {
                if self.case_sensitive {
                    return ancestor.ends_with(relative);
                }
                let mut parts = ancestor.components().rev();
                relative.components().rev().all(|part| {
                    parts.next().is_some_and(|actual| {
                        actual.as_os_str().eq_ignore_ascii_case(part.as_os_str())
                    })
                })
            })
        })
    }

    fn contains(&self, path: &Path, directory: bool) -> bool {
        self.paths.iter().any(|root| {
            if self.case_sensitive {
                path.starts_with(root) || (directory && root.starts_with(path))
            } else {
                let mut components = path.components();
                for part in root.components() {
                    let Some(component) = components.next() else {
                        return directory;
                    };
                    if !component.as_os_str().eq_ignore_ascii_case(part.as_os_str()) {
                        return false;
                    }
                }
                true
            }
        })
    }
}

#[derive(Default)]
pub(crate) struct GeneratedJava {
    roots: HashMap<WorktreeId, Roots>,
    revision: u64,
    aliases: HashMap<BufferId, (PathBuf, PathBuf)>,
    // Only undo restrictions installed here. A filesystem, user or refactoring
    // lock may already have been present or may have superseded this one.
    locked: HashMap<BufferId, Capability>,
}

pub(crate) struct JavaWriteGuard {
    store: Entity<BufferStore>,
    revision: u64,
    pub(crate) active: bool,
}

// The scanner may have excluded a link or not received its event yet. Missing
// descendants are safe to append only after an existing ancestor resolves.
async fn resolve_write_target(fs: &dyn fs::Fs, path: &Path) -> Result<(PathBuf, bool)> {
    ensure!(
        path.is_absolute() && !path.components().any(|part| part == Component::ParentDir),
        "Invalid workspace edit path"
    );
    for ancestor in path.ancestors() {
        if let Some(metadata) = fs.metadata(ancestor).await? {
            let canonical = fs
                .canonicalize(ancestor)
                .await
                .context("Cannot resolve file or symbolic link")?;
            let canonical = SanitizedPath::new(&canonical).as_path();
            let suffix = path.strip_prefix(ancestor)?;
            let resolved = if suffix.as_os_str().is_empty() {
                canonical.to_owned()
            } else {
                ensure!(metadata.is_dir, "Invalid destination directory");
                canonical.join(suffix)
            };
            return Ok((resolved, ancestor == path && metadata.is_dir));
        }
        // RealFs returns link metadata for dangling links. FakeFs treats them
        // as missing and can distinguish the two cases only via is_symlink.
        if fs.is_fake() && matches!(fs.is_symlink(ancestor).await, Ok(true)) {
            anyhow::bail!("Cannot resolve symbolic link");
        }
    }
    anyhow::bail!("Missing destination directory")
}

impl JavaWriteGuard {
    // A worktree may itself be opened through a symlink, for example /tmp on
    // macOS. A canonical target must be compared in the imported root's path.
    async fn check_root_aliases(
        &self,
        fs: &dyn fs::Fs,
        target: &Path,
        directory: bool,
        cx: &AsyncApp,
    ) -> Result<()> {
        if !directory
            && !target
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("java"))
        {
            return Ok(());
        }
        let directories = self.store.read_with(cx, |store, _| {
            store
                .generated_java
                .roots
                .values()
                .filter(|roots| directory || roots.could_contain_alias(target))
                .map(|roots| roots.directory.clone())
                .collect::<Vec<_>>()
        });
        for imported in directories {
            // A removed worktree may still be in the most recent import. Its
            // nearest existing parent can still resolve a linked prefix.
            let (physical, _) = resolve_write_target(fs, &imported)
                .await
                .context("Cannot verify Java worktree path")?;
            self.check(cx)?;
            if physical != imported.as_ref() {
                ensure!(!directory || !physical.starts_with(target), READ_ONLY);
                if let Ok(suffix) = target.strip_prefix(&physical) {
                    let protected = self.store.read_with(cx, |store, _| {
                        store
                            .generated_java
                            .protects(&imported.join(suffix), directory)
                    });
                    ensure!(!protected, READ_ONLY);
                }
            }
        }
        Ok(())
    }

    pub(super) fn check(&self, cx: &AsyncApp) -> Result<()> {
        let current = self
            .store
            .read_with(cx, |store, _| store.generated_java.revision);
        ensure!(
            self.revision == current,
            "Generated Java roots changed. Request the edit again"
        );
        Ok(())
    }

    pub(crate) async fn check_path(
        &self,
        fs: &dyn fs::Fs,
        path: &Path,
        directory: bool,
        cx: &AsyncApp,
    ) -> Result<bool> {
        if !self.active {
            self.check(cx)?;
            return Ok(directory);
        }
        let (canonical, is_directory) = resolve_write_target(fs, path).await?;
        let directory = directory || is_directory;
        self.check(cx)?;
        let protected = self.store.read_with(cx, |store, _| {
            store.generated_java.protects(path, directory)
                || store.generated_java.protects(&canonical, directory)
        });
        ensure!(!protected, READ_ONLY);
        self.check_root_aliases(fs, &canonical, directory, cx)
            .await?;
        Ok(directory)
    }

    pub(super) async fn check_operation(
        &self,
        fs: &dyn fs::Fs,
        operation: &lsp::DocumentChangeOperation,
        cx: &AsyncApp,
    ) -> Result<()> {
        if !self.active {
            return self.check(cx);
        }
        use lsp::{DocumentChangeOperation::*, ResourceOp::*};
        let (source, destination) = match operation {
            Edit(edit) => (&edit.text_document.uri, None),
            Op(Create(create)) => (&create.uri, None),
            Op(Delete(delete)) => (&delete.uri, None),
            Op(Rename(rename)) => (&rename.old_uri, Some(&rename.new_uri)),
        };
        let mut directory = source.as_str().ends_with('/');
        for uri in std::iter::once(source).chain(destination) {
            let path = uri
                .to_file_path_ext(PathStyle::local())
                .ok()
                .context("Invalid workspace edit path")?;
            directory = self.check_path(fs, &path, directory, cx).await?;
        }
        Ok(())
    }
}

impl GeneratedJava {
    pub(crate) fn write_guard(&self, store: Entity<BufferStore>) -> JavaWriteGuard {
        JavaWriteGuard {
            store,
            revision: self.revision,
            active: !self.roots.is_empty(),
        }
    }

    fn protects(&self, path: &Path, directory: bool) -> bool {
        self.roots.values().any(|roots| {
            (directory
                || path.extension().is_some_and(|extension| {
                    extension == "java"
                        || !roots.case_sensitive && extension.eq_ignore_ascii_case("java")
                }))
                && roots.contains(path, directory)
        })
    }

    fn protects_file(&self, tree: &Worktree, path: &RelPath) -> bool {
        self.protects(&tree.absolutize(path), false)
            || path.ancestors().any(|ancestor| {
                let Some(target) = tree
                    .entry_for_path(ancestor)
                    .and_then(|entry| entry.canonical_path.as_ref())
                else {
                    return false;
                };
                path.strip_prefix(ancestor)
                    .is_ok_and(|suffix| self.protects(&target.join(suffix.as_std_path()), false))
            })
    }

    pub(crate) fn check_destination(
        &self,
        path: &ProjectPath,
        worktrees: &WorktreeStore,
        cx: &App,
    ) -> Result<()> {
        if !self.roots.is_empty()
            && let Some(tree) = worktrees.worktree_for_id(path.worktree_id, cx)
        {
            ensure!(!self.protects_file(tree.read(cx), &path.path), READ_ONLY);
        }
        Ok(())
    }

    fn protects_buffer(&self, buffer: &Buffer, cx: &App) -> bool {
        !self.roots.is_empty()
            && File::from_dyn(buffer.file()).is_some_and(|file| {
                file.is_local
                    && (self.protects_file(file.worktree.read(cx), &file.path)
                        || self
                            .aliases
                            .get(&buffer.remote_id())
                            .is_some_and(|(path, target)| {
                                file.worktree.read(cx).absolutize(&file.path) == *path
                                    && self.protects(target, false)
                            }))
            })
    }

    pub(crate) fn resolve_unindexed(
        &self,
        buffer: &Entity<Buffer>,
        cx: &Context<BufferStore>,
    ) -> Option<Task<Result<()>>> {
        if self.roots.is_empty() {
            return None;
        }
        let file = File::from_dyn(buffer.read(cx).file())?;
        if !file.is_local
            || !file
                .path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("java"))
        {
            return None;
        }
        let tree = file.worktree.read(cx);
        if self.protects_file(tree, &file.path)
            || file
                .path
                .ancestors()
                .all(|ancestor| tree.entry_for_path(ancestor).is_some())
        {
            return None;
        }
        let fs = tree.as_local()?.fs().clone();
        let path = tree.absolutize(&file.path);
        let revision = self.revision;
        let buffer = buffer.downgrade();
        Some(cx.spawn(async move |store, cx| {
            let (target, _) = resolve_write_target(fs.as_ref(), &path).await?;
            let Some(buffer) = buffer.upgrade() else {
                return Ok(());
            };
            store.update(cx, |store, cx| {
                let generated = &mut store.generated_java;
                if generated.revision != revision
                    || !File::from_dyn(buffer.read(cx).file())
                        .is_some_and(|file| file.worktree.read(cx).absolutize(&file.path) == path)
                {
                    return;
                }
                let id = buffer.read(cx).remote_id();
                if target == path {
                    generated.aliases.remove(&id);
                } else {
                    generated.aliases.insert(id, (path, target));
                }
                generated.refresh(&buffer, cx);
            })?;
            Ok(())
        }))
    }

    pub(crate) fn check_buffer(&self, buffer: &Buffer, cx: &App) -> Result<()> {
        ensure!(!self.protects_buffer(buffer, cx), READ_ONLY);
        Ok(())
    }

    pub(crate) fn forget(&mut self, id: BufferId) {
        self.locked.remove(&id);
        self.aliases.remove(&id);
    }

    pub(crate) fn refresh(&mut self, handle: &Entity<Buffer>, cx: &mut App) {
        if self.roots.is_empty() && self.locked.is_empty() {
            return;
        }
        let buffer = handle.read(cx);
        let id = buffer.remote_id();
        let capability = buffer.capability();
        let owned = self.locked.get(&id) == Some(&capability);
        if !owned {
            self.locked.remove(&id);
        }
        let next = if self.protects_buffer(buffer, cx) {
            if !capability.editable() {
                return;
            }
            // ReadOnly suppresses dirty state and allows a rebuild to silently
            // reload over edits made before the source root was discovered.
            let lock = if buffer.is_dirty() {
                Capability::Read
            } else {
                Capability::ReadOnly
            };
            self.locked.insert(id, lock);
            lock
        } else if owned {
            self.locked.remove(&id);
            let Some(file) = File::from_dyn(buffer.file()).filter(|file| file.is_local) else {
                return;
            };
            let location = ProjectPath {
                worktree_id: file.worktree_id(cx),
                path: file.path.clone(),
            };
            let settings = WorktreeSettings::get(Some((&location).into()), cx);
            let read_only = if file.path.is_empty() {
                settings.is_std_path_read_only(&file.full_path(cx))
            } else {
                settings.is_path_read_only(&file.path)
            };
            if read_only {
                Capability::Read
            } else {
                Capability::ReadWrite
            }
        } else {
            return;
        };
        handle.update(cx, |buffer, cx| buffer.set_capability(next, cx));
    }
}

impl LspStore {
    pub(crate) fn set_generated_java_roots(
        &mut self,
        tree: WorktreeId,
        mut roots: BTreeSet<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        if self.as_local().is_none() {
            return;
        }
        let next = self
            .worktree_store
            .read(cx)
            .worktree_for_id(tree, cx)
            .and_then(|tree| {
                let tree = tree.read(cx);
                let directory = tree.abs_path();
                roots.retain(|path| {
                    path.is_absolute()
                        && path != directory.as_ref()
                        && path.starts_with(&directory)
                        && !path.components().any(|part| part == Component::ParentDir)
                });
                let case_sensitive = tree.as_local()?.fs_is_case_sensitive();
                (!roots.is_empty()).then_some(Roots {
                    directory,
                    paths: roots,
                    case_sensitive,
                })
            });
        self.buffer_store.update(cx, |store, cx| {
            if store.generated_java.roots.get(&tree) == next.as_ref() {
                return;
            }
            store.generated_java.revision += 1;
            if let Some(roots) = next {
                store.generated_java.roots.insert(tree, roots);
            } else {
                store.generated_java.roots.remove(&tree);
            }
            if store.generated_java.roots.is_empty() {
                store.generated_java.aliases.clear();
            }
            for buffer in store.buffers().collect::<Vec<_>>() {
                store.generated_java.refresh(&buffer, cx);
                if let Some(check) = store.generated_java.resolve_unindexed(&buffer, cx) {
                    check.detach_and_log_err(cx);
                }
            }
        });
    }

    pub(super) fn check_generated_java_buffer(
        &self,
        buffer: &Entity<Buffer>,
        cx: &App,
    ) -> Result<()> {
        self.buffer_store
            .read(cx)
            .generated_java
            .check_buffer(buffer.read(cx), cx)
    }

    pub(super) async fn check_generated_java_workspace_edit(
        this: &Entity<Self>,
        operations: &[lsp::DocumentChangeOperation],
        fs: &dyn fs::Fs,
        cx: &AsyncApp,
    ) -> Result<JavaWriteGuard> {
        let guard = this.read_with(cx, |store, cx| {
            store
                .buffer_store
                .read(cx)
                .generated_java
                .write_guard(store.buffer_store.clone())
        });
        if !guard.active {
            return Ok(guard);
        }

        // Resource operations run sequentially, so looking only at the next
        // target would leave an earlier edit applied when the batch is denied.
        for operation in operations {
            guard.check_operation(fs, operation, cx).await?;
        }
        Ok(guard)
    }
}

impl FormattableBuffer {
    pub(super) fn check_generated_java(&self, cx: &AsyncApp) -> Result<()> {
        self.buffer_store.read_with(cx, |store, cx| {
            store.generated_java.check_buffer(self.handle.read(cx), cx)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Project, ProjectItem as _,
        lsp_store::{FormatTrigger, LspFormatTarget},
    };
    use fs::{FakeFs, Fs as _};
    use futures::StreamExt as _;
    use gpui::TestAppContext;
    use language::{FakeLspAdapter, Language, LanguageConfig, LanguageMatcher};
    use serde_json::json;
    use settings::SettingsStore;
    use std::time::Duration;
    use util::path;

    const CONTENT: &str = "class MapperImpl {}   ";

    async fn fixture(cx: &mut TestAppContext) -> (Arc<FakeFs>, Entity<Project>, WorktreeId) {
        cx.update(|cx| {
            let mut store = SettingsStore::test(cx);
            store
                .set_user_settings(r#"{"file_scan_exclusions":["**/unindexed"]}"#, cx)
                .result()
                .expect("excluded directory");
            cx.set_global(store);
            release_channel::init(semver::Version::new(0, 0, 0), cx);
        });
        let fs = FakeFs::new(cx.executor());
        let root = Path::new(path!("/app"));
        fs.insert_tree(root, json!({
            "apt": {"MapperImpl.java": CONTENT, "notes.txt": "notes", "pkg": {"Model.java": CONTENT}},
            "apt-extra": {"Mapper.java": CONTENT},
            "src": {"generated": {"Manual.java": CONTENT}, "Mapper.java": CONTENT}
        })).await;
        let project = Project::test(fs.clone(), [root], cx).await;
        let tree = project.read_with(cx, |project, cx| {
            project
                .worktrees(cx)
                .next()
                .expect("worktree")
                .read(cx)
                .id()
        });
        (fs, project, tree)
    }

    fn set_roots(
        project: &Entity<Project>,
        tree: WorktreeId,
        roots: &[&str],
        cx: &mut TestAppContext,
    ) {
        let store = project.read_with(cx, |project, _| project.lsp_store());
        store.update(cx, |store, cx| {
            let paths = roots
                .iter()
                .map(|root| Path::new(path!("/app")).join(root))
                .collect();
            store.set_generated_java_roots(tree, paths, cx);
        });
    }

    async fn open(
        project: &Entity<Project>,
        file: &str,
        cx: &mut TestAppContext,
    ) -> Entity<Buffer> {
        project
            .update(cx, |project, cx| {
                project.open_local_buffer(Path::new(path!("/app")).join(file), cx)
            })
            .await
            .expect("file")
    }

    #[gpui::test]
    async fn generated_java_tracks_open_buffers_roots_and_prior_permissions(
        cx: &mut TestAppContext,
    ) {
        let (fs, project, tree) = fixture(cx).await;
        let generated = open(&project, "apt/MapperImpl.java", cx).await;
        let restricted = open(&project, "apt/Restricted.java", cx).await;
        restricted.update(cx, |buffer, cx| buffer.set_capability(Capability::Read, cx));
        let dirty = open(&project, "apt/Dirty.java", cx).await;
        dirty.update(cx, |buffer, cx| buffer.edit([(0..0, CONTENT)], None, cx));

        let store = project.read_with(cx, |project, _| project.lsp_store());
        let guard =
            LspStore::check_generated_java_workspace_edit(&store, &[], fs.as_ref(), &cx.to_async())
                .await
                .expect("initial edit");
        set_roots(&project, tree, &["apt"], cx);
        assert!(guard.check(&cx.to_async()).is_err());
        let opened_later = open(&project, "apt/pkg/Model.java", cx).await;
        for file in [
            "apt/notes.txt",
            "apt-extra/Mapper.java",
            "src/generated/Manual.java",
        ] {
            let manual = open(&project, file, cx).await;
            assert!(
                !manual.read_with(cx, |buffer, _| buffer.read_only()),
                "{file}"
            );
        }
        for buffer in [&generated, &opened_later, &restricted, &dirty] {
            assert!(buffer.read_with(cx, |buffer, _| buffer.read_only()));
        }
        assert!(dirty.read_with(cx, |buffer, _| buffer.is_dirty()));
        generated.update(cx, |buffer, cx| {
            buffer.set_capability(Capability::ReadWrite, cx)
        });
        assert!(generated.read_with(cx, |buffer, _| buffer.read_only()));
        set_roots(&project, tree, &["apt/pkg"], cx);
        assert!(!generated.read_with(cx, |buffer, _| buffer.read_only()));
        assert!(opened_later.read_with(cx, |buffer, _| buffer.read_only()));
        assert_eq!(
            restricted.read_with(cx, |buffer, _| buffer.capability()),
            Capability::Read
        );
        assert!(dirty.read_with(cx, |buffer, _| buffer.is_dirty() && !buffer.read_only()));
        project.update(cx, |project, cx| project.remove_worktree(tree, cx));
        assert!(!opened_later.read_with(cx, |buffer, _| buffer.read_only()));
    }

    #[gpui::test]
    async fn generated_java_protects_paths_after_file_moves_and_through_aliases(
        cx: &mut TestAppContext,
    ) {
        let (fs, project, tree) = fixture(cx).await;
        let buffer = open(&project, "src/Mapper.java", cx).await;
        set_roots(&project, tree, &["", "../app", "../app/src"], cx);
        assert!(!buffer.read_with(cx, |buffer, _| buffer.read_only()));
        set_roots(&project, tree, &["apt"], cx);
        let move_file = |path: &str, cx: &mut TestAppContext| {
            buffer.update(cx, |buffer, cx| {
                let mut file = File::from_dyn(buffer.file())
                    .expect("worktree file")
                    .clone();
                file.path = RelPath::from_unix_str(path)
                    .expect("relative path")
                    .into_arc();
                buffer.file_updated(Arc::new(file), cx);
            });
        };
        move_file("apt/Mapper.java", cx);
        assert!(buffer.read_with(cx, |buffer, _| buffer.read_only()));
        move_file("src/Mapper.java", cx);
        assert!(!buffer.read_with(cx, |buffer, _| buffer.read_only()));

        fs.insert_symlink(path!("/app/alias"), PathBuf::from(path!("/app/apt")))
            .await;
        cx.run_until_parked();
        let alias = open(&project, "alias/MapperImpl.java", cx).await;
        assert!(alias.read_with(cx, |buffer, _| buffer.read_only()));
        let target = ProjectPath {
            worktree_id: tree,
            path: RelPath::from_unix_str("alias/New.java")
                .expect("relative path")
                .into_arc(),
        };
        assert!(
            project
                .update(cx, |project, cx| project.save_buffer_as(buffer, target, cx))
                .await
                .is_err()
        );
    }

    #[gpui::test]
    async fn generated_java_locks_excluded_java_aliases_before_and_after_import(
        cx: &mut TestAppContext,
    ) {
        let (fs, project, tree) = fixture(cx).await;
        fs.insert_symlink(path!("/app/unindexed"), PathBuf::from(path!("/app/apt")))
            .await;
        cx.run_until_parked();
        let earlier = open(&project, "unindexed/MapperImpl.java", cx).await;
        assert!(earlier.read_with(cx, |buffer, cx| buffer.entry_id(cx).is_none()));
        assert!(!earlier.read_with(cx, |buffer, _| buffer.read_only()));
        set_roots(&project, tree, &["apt"], cx);
        cx.run_until_parked();
        assert!(earlier.read_with(cx, |buffer, _| buffer.read_only()));
        let later = open(&project, "unindexed/pkg/Model.java", cx).await;
        assert!(later.read_with(cx, |buffer, _| buffer.read_only()));
        let other = open(&project, "unindexed/notes.txt", cx).await;
        assert!(!other.read_with(cx, |buffer, _| buffer.read_only()));
        set_roots(&project, tree, &[], cx);
        assert!(!earlier.read_with(cx, |buffer, _| buffer.read_only()));
        assert!(!later.read_with(cx, |buffer, _| buffer.read_only()));
    }

    #[gpui::test]
    async fn generated_java_compares_roots_and_targets_in_the_same_namespace(
        cx: &mut TestAppContext,
    ) {
        let (fs, project, _) = fixture(cx).await;
        let root = Path::new(path!("/workspace-link"));
        let actual = Path::new(path!("/app"));
        fs.insert_symlink(root, actual.to_owned()).await;
        let (tree, _) = project
            .update(cx, |project, cx| {
                project.find_or_create_worktree(root, true, cx)
            })
            .await
            .expect("symlinked workspace");
        let store = project.read_with(cx, |project, _| project.lsp_store());
        store.update(cx, |store, cx| {
            assert_eq!(tree.read(cx).abs_path().as_ref(), root);
            store.set_generated_java_roots(
                tree.read(cx).id(),
                BTreeSet::from([root.join("apt")]),
                cx,
            );
        });
        fs.insert_symlink(actual.join("shortcut"), actual.join("apt"))
            .await;
        for directory in [root.join("shortcut"), actual.join("apt")] {
            let uri = lsp::Uri::from_file_path(directory.join("MapperImpl.java")).expect("URI");
            let create =
                serde_json::from_value(json!({"kind":"create", "uri":uri})).expect("create");
            assert!(
                LspStore::check_generated_java_workspace_edit(
                    &store,
                    &[create],
                    fs.as_ref(),
                    &cx.to_async()
                )
                .await
                .is_err(),
                "accepted {}",
                directory.display()
            );
        }
    }

    #[gpui::test]
    async fn generated_java_unavailable_worktree_does_not_block_unrelated_saves(
        cx: &mut TestAppContext,
    ) {
        let (fs, project, tree) = fixture(cx).await;
        let offline = Path::new(path!("/offline"));
        fs.insert_tree(offline, json!({"derived":{"Other.java":CONTENT}}))
            .await;
        let (other, _) = project
            .update(cx, |project, cx| {
                project.find_or_create_worktree(offline, true, cx)
            })
            .await
            .expect("second worktree");
        let store = project.read_with(cx, |project, _| project.lsp_store());
        store.update(cx, |store, cx| {
            store.set_generated_java_roots(
                other.read(cx).id(),
                BTreeSet::from([offline.join("derived")]),
                cx,
            );
        });
        set_roots(&project, tree, &["apt"], cx);
        let notes = open(&project, "apt/notes.txt", cx).await;
        let manual = open(&project, "src/Mapper.java", cx).await;
        cx.run_until_parked();
        fs.pause_events();
        fs.rename(offline, Path::new(path!("/moved")), Default::default())
            .await
            .expect("move worktree externally");
        assert!(fs.canonicalize(offline).await.is_err());
        assert_eq!(
            other.read_with(cx, |tree, _| tree.abs_path()).as_ref(),
            offline
        );
        for buffer in [&notes, &manual] {
            buffer.update(cx, |buffer, cx| buffer.edit([(0..0, "changed ")], None, cx));
            project
                .update(cx, |project, cx| project.save_buffer(buffer.clone(), cx))
                .await
                .expect("unrelated save");
            assert!(!buffer.read_with(cx, |buffer, _| buffer.is_dirty()));
        }
        let root = Path::new(path!("/app"));
        assert_eq!(
            fs.load(&root.join("apt/notes.txt"))
                .await
                .expect("ordinary text"),
            "changed notes"
        );
        assert_eq!(
            fs.load(&root.join("src/Mapper.java"))
                .await
                .expect("handwritten Java"),
            format!("changed {CONTENT}")
        );
        fs.insert_symlink(root.join("alias.txt"), root.join("apt/MapperImpl.java"))
            .await;
        let target = ProjectPath {
            worktree_id: tree,
            path: RelPath::from_unix_str("alias.txt")
                .expect("relative path")
                .into_arc(),
        };
        let error = project
            .update(cx, |project, cx| project.save_buffer_as(notes, target, cx))
            .await
            .expect_err("generated target");
        assert_eq!(error.to_string(), READ_ONLY);
        assert_eq!(
            fs.load(&root.join("apt/MapperImpl.java"))
                .await
                .expect("generated file"),
            CONTENT
        );
        fs.unpause_events_and_flush();
    }

    #[gpui::test]
    async fn generated_java_checks_unscanned_links_before_saving(cx: &mut TestAppContext) {
        let (fs, project, tree) = fixture(cx).await;
        let buffer = open(&project, "src/Mapper.java", cx).await;
        set_roots(&project, tree, &["apt"], cx);
        buffer.update(cx, |buffer, cx| buffer.edit([(0..0, "changed ")], None, cx));
        fs.pause_events();
        let root = Path::new(path!("/app"));
        for (alias, target) in [
            ("unscanned", "apt"),
            ("direct.txt", "apt/MapperImpl.java"),
            ("broken.java", "apt/Missing.java"),
            ("dangling", "apt/MissingDirectory"),
        ] {
            fs.insert_symlink(root.join(alias), root.join(target)).await;
        }
        let store = project.read_with(cx, |project, _| project.lsp_store());
        project.read_with(cx, |project, cx| {
            let worktree = project.worktree_for_id(tree, cx).expect("worktree");
            let alias = RelPath::from_unix_str("unscanned").expect("relative path");
            assert!(worktree.read(cx).entry_for_path(alias).is_none());
        });
        for file in [
            "unscanned/MapperImpl.java",
            "unscanned/new/pkg/Mapper.java",
            "direct.txt",
            "broken.java",
            "dangling/New.java",
        ] {
            let target = ProjectPath {
                worktree_id: tree,
                path: RelPath::from_unix_str(file)
                    .expect("relative path")
                    .into_arc(),
            };
            let result = project
                .update(cx, |project, cx| {
                    project.save_buffer_as(buffer.clone(), target, cx)
                })
                .await;
            assert!(result.is_err(), "wrote through {file}");
            assert_eq!(fs.write_count_for_path(root.join(file)), 0, "{file}");
            assert!(buffer.read_with(cx, |buffer, _| buffer.is_dirty()));
            let uri = lsp::Uri::from_file_path(root.join(file)).expect("alias URI");
            let create =
                serde_json::from_value(json!({"kind":"create", "uri": uri})).expect("create");
            assert!(
                LspStore::check_generated_java_workspace_edit(
                    &store,
                    &[create],
                    fs.as_ref(),
                    &cx.to_async()
                )
                .await
                .is_err(),
                "accepted LSP create through {file}"
            );
        }
        assert_eq!(
            fs.load(&root.join("apt/MapperImpl.java"))
                .await
                .expect("file"),
            CONTENT
        );
        assert!(!fs.is_dir(&root.join("apt/new")).await);
        fs.unpause_events_and_flush();
        project
            .update(cx, |project, cx| project.save_buffer(buffer, cx))
            .await
            .expect("ordinary save");
        assert_eq!(
            fs.load(&root.join("src/Mapper.java")).await.expect("file"),
            format!("changed {CONTENT}")
        );
    }

    #[cfg(unix)]
    #[gpui::test]
    async fn generated_java_resolves_real_links_and_missing_descendants(cx: &mut TestAppContext) {
        use std::os::unix::fs::symlink;
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().expect("isolated workspace");
        let root = directory.path().canonicalize().expect("workspace");
        let output = root.join("apt");
        std::fs::create_dir(&output).expect("create output");
        let file = output.join("Mapper.java");
        std::fs::write(&file, CONTENT).expect("generated source");
        symlink("apt", root.join("alias")).expect("directory link");
        symlink("alias/Mapper.java", root.join("direct.txt")).expect("direct link");
        symlink("alias/New.java", root.join("dangling.java")).expect("dangling link");
        let fs = fs::RealFs::new(None, cx.executor());
        for (alias, expected) in [
            ("alias/Mapper.java", file.clone()),
            ("alias/new/pkg/New.java", output.join("new/pkg/New.java")),
            ("direct.txt", file),
        ] {
            let (resolved, directory) = resolve_write_target(fs.as_ref(), &root.join(alias))
                .await
                .expect("resolve");
            assert_eq!(resolved, expected);
            assert!(!directory);
        }
        assert!(
            resolve_write_target(fs.as_ref(), &root.join("dangling.java"))
                .await
                .is_err()
        );
    }

    #[gpui::test]
    async fn generated_java_rejects_remote_line_ending_edits_on_host(cx: &mut TestAppContext) {
        let (_, project, tree) = fixture(cx).await;
        set_roots(&project, tree, &["apt"], cx);
        let buffer = open(&project, "apt/MapperImpl.java", cx).await;
        let store = project.read_with(cx, |project, _| project.buffer_store().clone());
        let operation = language::Operation::UpdateLineEnding {
            line_ending: language::LineEnding::Windows,
            lamport_timestamp: clock::Lamport::new(clock::ReplicaId::FIRST_COLLAB_ID),
        };
        let envelope = rpc::TypedEnvelope {
            sender_id: Default::default(),
            original_sender_id: None,
            message_id: 1,
            received_at: std::time::Instant::now(),
            payload: rpc::proto::UpdateBuffer {
                project_id: 1,
                buffer_id: buffer.read_with(cx, |buffer, _| buffer.remote_id().to_proto()),
                operations: vec![language::proto::serialize_operation(&operation)],
            },
        };
        let result = BufferStore::handle_update_buffer(store, envelope, cx.to_async()).await;
        assert_eq!(
            result.expect_err("remote edit denied").to_string(),
            READ_ONLY
        );
        assert_eq!(
            buffer.read_with(cx, |buffer, _| buffer.line_ending()),
            language::LineEnding::Unix
        );
    }

    #[gpui::test]
    async fn generated_java_rejects_the_entire_workspace_edit_before_the_first_write(
        cx: &mut TestAppContext,
    ) {
        let (fs, project, tree) = fixture(cx).await;
        let languages = project.read_with(cx, |project, _| project.languages().clone());
        languages.add(Arc::new(Language::new(
            LanguageConfig {
                name: "Java".into(),
                matcher: Arc::new(LanguageMatcher {
                    path_suffixes: vec!["java".into()],
                    ..Default::default()
                }),
                ..Default::default()
            },
            None,
        )));
        let mut servers = languages.register_fake_lsp(
            "Java",
            FakeLspAdapter {
                name: "java-test",
                capabilities: lsp::ServerCapabilities {
                    text_document_sync: Some(lsp::TextDocumentSyncCapability::Kind(
                        lsp::TextDocumentSyncKind::INCREMENTAL,
                    )),
                    document_on_type_formatting_provider: Some(
                        lsp::DocumentOnTypeFormattingOptions {
                            first_trigger_character: ";".into(),
                            more_trigger_character: None,
                        },
                    ),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let (manual, _handle) = project
            .update(cx, |project, cx| {
                project.open_local_buffer_with_lsp(path!("/app/src/Mapper.java"), cx)
            })
            .await
            .expect("manual buffer");
        let mut server = servers.next().await.expect("language server");
        server
            .receive_notification::<lsp::notification::DidOpenTextDocument>()
            .await;
        let (generated, _generated_handle) = project
            .update(cx, |project, cx| {
                project.open_local_buffer_with_lsp(path!("/app/apt/MapperImpl.java"), cx)
            })
            .await
            .expect("generated buffer");
        server
            .receive_notification::<lsp::notification::DidOpenTextDocument>()
            .await;
        let store = project.read_with(cx, |project, _| project.lsp_store());
        let on_type = |cx: &mut TestAppContext| {
            store.update(cx, |store, cx| {
                store.on_type_format(generated.clone(), 1usize, ";".into(), true, cx)
            })
        };
        assert!(on_type(cx).is_some());
        set_roots(&project, tree, &["apt"], cx);
        assert!(on_type(cx).is_none());
        fs.insert_symlink(path!("/app/alias"), PathBuf::from(path!("/app/apt")))
            .await;
        let uri = |file: &str| {
            lsp::Uri::from_file_path(Path::new(path!("/app")).join(file)).expect("URI")
        };
        let edit = json!({"newText":"changed", "range":{"start":{"line":0, "character":0}, "end":{"line":0, "character":1}}});
        let change =
            |file: &str| json!({"textDocument":{"uri":uri(file), "version":null}, "edits":[edit]});
        let first = change("src/Mapper.java");
        let generated_file = "apt/MapperImpl.java";
        let mut cases = vec![json!({"changes":{(uri(generated_file).as_str()): [edit]}})];
        for operation in [
            change(generated_file),
            json!({"kind":"create", "uri":uri("apt/New.java")}),
            json!({"kind":"create", "uri":uri("alias/new/pkg/New.java")}),
            json!({"kind":"rename", "oldUri":uri(generated_file), "newUri":uri("src/Impl.java")}),
            json!({"kind":"rename", "oldUri":uri("src/Mapper.java"), "newUri":uri("apt/Moved.java")}),
            json!({"kind":"rename", "oldUri":uri("src"), "newUri":uri("apt/moved")}),
            json!({"kind":"delete", "uri":uri(generated_file)}),
            json!({"kind":"delete", "uri":uri("apt/pkg"), "options":{"recursive":true}}),
            json!({"kind":"delete", "uri":uri(""), "options":{"recursive":true}}),
        ] {
            cases.push(json!({"documentChanges":[first, operation]}));
        }
        for edit in cases {
            let params = serde_json::from_value(json!({"edit":edit})).expect("request");
            let response = server
                .request::<lsp::request::ApplyWorkspaceEdit>(params, Duration::from_secs(10))
                .await
                .into_response()
                .expect("reply");
            assert!(!response.applied, "{edit}");
            assert_eq!(
                response.failure_reason.as_deref(),
                Some(READ_ONLY),
                "{edit}"
            );
            for buffer in [&manual, &generated] {
                assert_eq!(buffer.read_with(cx, |buffer, _| buffer.text()), CONTENT);
            }
        }
        assert!(!fs.is_file(Path::new(path!("/app/apt/New.java"))).await);
        assert!(
            fs.is_file(Path::new(path!("/app/apt/pkg/Model.java")))
                .await
        );
        let params = serde_json::from_value(json!({"edit":{"documentChanges":[first]}}))
            .expect("ordinary edit");
        let response = server
            .request::<lsp::request::ApplyWorkspaceEdit>(params, Duration::from_secs(10))
            .await
            .into_response()
            .expect("reply");
        assert!(response.applied, "{:?}", response.failure_reason);
        assert!(manual.read_with(cx, |buffer, _| buffer.text().starts_with("changed")));
    }

    #[gpui::test]
    async fn generated_java_blocks_whitespace_format_save_and_overwrite(cx: &mut TestAppContext) {
        let (fs, project, tree) = fixture(cx).await;
        set_roots(&project, tree, &["apt"], cx);
        let generated = open(&project, "apt/MapperImpl.java", cx).await;
        let manual = open(&project, "src/Mapper.java", cx).await;
        let store = project.read_with(cx, |project, _| project.lsp_store());
        for trigger in [FormatTrigger::Manual, FormatTrigger::Save] {
            let result = store
                .update(cx, |store, cx| {
                    store.format(
                        [generated.clone(), manual.clone()].into_iter().collect(),
                        LspFormatTarget::Buffers,
                        true,
                        trigger,
                        cx,
                    )
                })
                .await;
            assert!(result.is_err());
            for buffer in [&generated, &manual] {
                assert_eq!(buffer.read_with(cx, |buffer, _| buffer.text()), CONTENT);
            }
        }
        assert!(
            project
                .update(cx, |project, cx| project.save_buffer(generated.clone(), cx))
                .await
                .is_err()
        );
        let destination = generated
            .read_with(cx, |buffer, cx| buffer.project_path(cx))
            .expect("target");
        assert!(
            project
                .update(cx, |project, cx| project.save_buffer_as(
                    manual,
                    destination,
                    cx
                ))
                .await
                .is_err()
        );
        assert_eq!(
            fs.load(Path::new(path!("/app/apt/MapperImpl.java")))
                .await
                .expect("file"),
            CONTENT
        );
    }
}
