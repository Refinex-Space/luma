pub(crate) mod disk;

use crate::{
    Project, WorktreeId,
    git_store::CheckoutStamp,
    trusted_worktrees::{TrustedWorktrees, WorktreeTrustVersion},
};
use anyhow::{Context as _, Result, ensure};
use fs::Fs;
use git::repository::GitRepository;
use gpui::{App, EntityId, SharedString};
use std::{
    hash::{Hash, Hasher},
    path::Path,
    sync::{Arc, Weak},
};

const CHECKOUT_CHANGED: &str = "The Git branch or commit changed. Request another preview.";
const CHECKOUT_UNAVAILABLE: &str = "Cannot verify the Git checkout. Request another preview.";

pub(crate) async fn move_exclusive(fs: &dyn Fs, from: &Path, to: &Path) -> Result<()> {
    // Fs::rename has a check-then-rename fallback on filesystems without
    // exclusive moves. Here an unsupported move must leave the target alone.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if !fs.is_fake() {
        use rustix::fs::{CWD, RenameFlags, renameat_with};
        let from = from.to_owned();
        let to = to.to_owned();
        smol::unblock(move || renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE)).await?;
        return Ok(());
    }
    fs.rename(from, to, Default::default()).await
}

#[derive(Clone, Debug)]
struct CheckoutBackend(Weak<dyn GitRepository>);

impl PartialEq for CheckoutBackend {
    fn eq(&self, other: &Self) -> bool {
        self.0.ptr_eq(&other.0)
    }
}

impl Eq for CheckoutBackend {}

impl Hash for CheckoutBackend {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.as_ptr().cast::<()>().hash(state);
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Checkout {
    id: EntityId,
    revision: u64,
    directory: Arc<Path>,
    stamp: Option<CheckoutStamp>,
    branch: Option<SharedString>,
    commit: Option<SharedString>,
    backend: Option<CheckoutBackend>,
}

impl Checkout {
    async fn verify(&self, fs: &dyn Fs, require_trust: bool) -> Result<()> {
        let backend = self
            .backend
            .as_ref()
            .and_then(|backend| backend.0.upgrade())
            .context(CHECKOUT_UNAVAILABLE)?;
        ensure!(
            !require_trust || backend.is_trusted(),
            "{CHECKOUT_UNAVAILABLE}"
        );
        let stamp = self.stamp.context(CHECKOUT_UNAVAILABLE)?;
        ensure!(
            !fs.is_symlink(&self.directory)
                .await
                .context(CHECKOUT_UNAVAILABLE)?,
            "{CHECKOUT_UNAVAILABLE}"
        );
        ensure!(
            CheckoutStamp::read(fs, &self.directory)
                .await
                .context(CHECKOUT_UNAVAILABLE)?
                == Some(stamp),
            "{CHECKOUT_CHANGED}"
        );
        let head = fs
            .load(&self.directory.join("HEAD"))
            .await
            .context(CHECKOUT_UNAVAILABLE)?;
        let head = head.trim_end();
        let matches = if let Some(reference) = head.strip_prefix("ref: ") {
            match &self.branch {
                Some(branch) => reference == branch.as_ref(),
                // An orphan branch may have no entry in for-each-ref yet.
                None => self.commit.is_none() && reference.starts_with("refs/heads/"),
            }
        } else {
            self.branch.is_none() && self.commit.as_deref() == Some(head)
        };
        ensure!(matches, "{CHECKOUT_CHANGED}");

        // Without a reflog a commit can advance a symbolic HEAD while the
        // HEAD file itself stays unchanged. Let Git resolve packed refs too.
        if stamp.reflog.is_none() && head.starts_with("ref: ") {
            ensure!(
                !require_trust || backend.is_trusted(),
                "{CHECKOUT_UNAVAILABLE}"
            );
            let commits = backend
                .revparse_batch(vec!["HEAD".into()])
                .await
                .context(CHECKOUT_UNAVAILABLE)?;
            ensure!(
                matches!(commits.as_slice(), [commit] if commit.as_deref() == self.commit.as_deref()),
                "{CHECKOUT_CHANGED}"
            );
        }
        ensure!(
            CheckoutStamp::read(fs, &self.directory)
                .await
                .context(CHECKOUT_UNAVAILABLE)?
                == Some(stamp),
            "{CHECKOUT_CHANGED}"
        );
        Ok(())
    }
}

/// The checkout and interval of access under which a refactoring was prepared.
/// Text versions are held separately so that publishing the edit itself does
/// not invalidate the remaining filesystem operations.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RefactoringRevision {
    tree: WorktreeId,
    owner: EntityId,
    root: Arc<Path>,
    trust: Option<WorktreeTrustVersion>,
    repositories: Vec<Checkout>,
}

impl Project {
    pub fn refactoring_revision(&self, tree: WorktreeId, cx: &App) -> Option<RefactoringRevision> {
        if !self.is_local() || self.is_shared() {
            return None;
        }
        let handle = self.worktree_for_id(tree, cx)?;
        let worktree = handle.read(cx);
        if !worktree.is_local() || !worktree.is_visible() {
            return None;
        }
        let trust = match TrustedWorktrees::try_get_global(cx) {
            Some(store) => Some(store.read(cx).worktree_trust_version(
                &self.worktree_store(),
                tree,
                cx,
            )?),
            None => None,
        };
        let root = worktree.abs_path();
        // A project can live below a repository root and also contain Git
        // submodules. Never infer the owning checkout from the active tab.
        let mut repositories = self
            .repositories(cx)
            .values()
            .filter_map(|repository| {
                let state = repository.read(cx);
                let directory = state.work_directory_abs_path.as_ref();
                (root.starts_with(directory) || directory.starts_with(root.as_ref())).then(|| {
                    Checkout {
                        id: repository.entity_id(),
                        revision: state.checkout_revision,
                        directory: state.repository_dir_abs_path.clone(),
                        stamp: state.checkout_stamp,
                        branch: state.branch.as_ref().map(|branch| branch.ref_name.clone()),
                        commit: state.head_commit.as_ref().map(|commit| commit.sha.clone()),
                        backend: state
                            .local_backend()
                            .map(|backend| CheckoutBackend(Arc::downgrade(&backend))),
                    }
                })
            })
            .collect::<Vec<_>>();
        repositories.sort_unstable_by_key(|checkout| checkout.id);
        Some(RefactoringRevision {
            tree,
            owner: handle.entity_id(),
            root,
            trust,
            repositories,
        })
    }
}

impl RefactoringRevision {
    /// Call between synchronous checks of project access and input versions.
    /// File events and the Git worker may both still be behind the filesystem.
    pub async fn verify_checkout(&self, fs: &dyn Fs) -> Result<()> {
        for checkout in &self.repositories {
            checkout.verify(fs, self.trust.is_some()).await?;
        }
        Ok(())
    }

    pub fn is_current(&self, project: &Project, cx: &App) -> bool {
        project.refactoring_revision(self.tree, cx).as_ref() == Some(self)
    }

    pub(crate) fn invalid_reason(&self, project: &Project, cx: &App) -> Option<&'static str> {
        let Some(current) = project.refactoring_revision(self.tree, cx) else {
            return Some("The project is closed, shared or no longer trusted.");
        };
        if current.owner != self.owner || current.root != self.root {
            Some("The project root changed. Request another preview.")
        } else if current.trust != self.trust {
            Some("Project access changed. Request another preview.")
        } else if current.repositories != self.repositories {
            Some(CHECKOUT_CHANGED)
        } else {
            None
        }
    }
}
