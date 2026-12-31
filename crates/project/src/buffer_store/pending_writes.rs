use crate::ProjectPath;
use anyhow::{Context as _, Result};
use async_channel::{Receiver, Sender};
use futures::channel::oneshot;
use gpui::{AsyncApp, Task};
use std::{
    cell::{Cell, RefCell},
    rc::{Rc, Weak},
};
use text::BufferId;

#[derive(Default)]
pub(super) struct PendingWrites(RefCell<Vec<Weak<Pending>>>);

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Save(BufferId),
    Preparing,
    Moving,
    Changed,
}

struct Pending {
    state: Cell<State>,
    paths: Vec<ProjectPath>,
    released: Sender<()>,
}

impl Pending {
    fn overlaps(&self, path: &ProjectPath) -> bool {
        self.paths.iter().any(|item| {
            item.worktree_id == path.worktree_id
                && (item.path.starts_with(&path.path) || path.path.starts_with(&item.path))
        })
    }
}

pub(crate) struct WriteLease {
    pending: Rc<Pending>,
    _release: Receiver<()>,
    earlier: Vec<Rc<Pending>>,
}

impl PendingWrites {
    pub(super) fn busy(&self, path: &ProjectPath) -> bool {
        self.0
            .borrow()
            .iter()
            .filter_map(Weak::upgrade)
            .any(|pending| !pending.released.is_closed() && pending.overlaps(path))
    }

    pub(super) fn blocks_edit(&self, path: &ProjectPath) -> bool {
        self.0
            .borrow()
            .iter()
            .filter_map(Weak::upgrade)
            .any(|pending| {
                !pending.released.is_closed()
                    && pending.state.get() != State::Preparing
                    && pending.overlaps(path)
            })
    }

    pub(super) fn acquire(&self, buffer: Option<BufferId>, paths: Vec<ProjectPath>) -> WriteLease {
        // Register before spawning: two save tasks can start in reverse order.
        // Waiting on a notification must not keep a cancelled writer alive.
        let mut earlier = Vec::new();
        let mut pending = self.0.borrow_mut();
        pending.retain(|entry| {
            let Some(entry) = entry.upgrade() else {
                return false;
            };
            if entry.released.is_closed() {
                return false;
            }
            if buffer.is_some_and(|id| entry.state.get() == State::Save(id))
                || paths.iter().any(|path| entry.overlaps(path))
            {
                earlier.push(entry);
            }
            true
        });
        let (released, release) = async_channel::bounded(1);
        let record = Rc::new(Pending {
            state: Cell::new(buffer.map_or(State::Preparing, State::Save)),
            paths,
            released,
        });
        pending.push(Rc::downgrade(&record));
        WriteLease {
            pending: record,
            _release: release,
            earlier,
        }
    }
}

impl WriteLease {
    pub(crate) async fn wait(&self) -> Result<()> {
        for previous in &self.earlier {
            previous.released.closed().await;
            anyhow::ensure!(
                previous.state.get() != State::Changed,
                "{}",
                i18n::t("The file moved or was removed while waiting to save. Save again.")
            );
        }
        Ok(())
    }

    pub(crate) fn activate(&self, store: &super::BufferStore) -> Result<()> {
        store.check_file_change(&self.pending.paths)?;
        self.pending.state.set(State::Moving);
        Ok(())
    }

    pub(crate) fn queued(&self) -> bool {
        !self.earlier.is_empty()
    }

    pub(crate) async fn complete_file_change<T: 'static>(
        self,
        change: Task<Result<T>>,
        history: Option<crate::local_history::capture::Capture>,
        cx: &mut AsyncApp,
    ) -> Result<T> {
        let pending = self.pending.clone();
        let work = cx.spawn(async move |cx| {
            let entry = change.await?;
            pending.state.set(State::Changed);
            if let Some(history) = history {
                history.finish(cx).await;
            }
            Ok(entry)
        });
        self.complete(work, cx).await
    }

    /// A background write can outlive its original tab. Hold the paths through
    /// publication of the saved version even when the caller stops listening.
    pub(crate) async fn complete<T: 'static>(
        self,
        work: Task<Result<T>>,
        cx: &mut AsyncApp,
    ) -> Result<T> {
        let (done, result) = oneshot::channel();
        cx.spawn(async move |_| {
            let outcome = work.await;
            drop(self);
            if let Err(Err(_error)) = done.send(outcome) {
                log::warn!("A pending file operation failed after its caller closed");
            }
        })
        .detach();
        result.await.context(i18n::t(
            "The file operation ended before publishing its result.",
        ))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::WorktreeId;
    use futures::FutureExt as _;
    use util::rel_path::RelPath;

    fn item(tree: u64, name: &str) -> ProjectPath {
        ProjectPath {
            worktree_id: WorktreeId::from_proto(tree),
            path: RelPath::from_unix_str(name).expect("path").into(),
        }
    }

    #[test]
    fn pending_writes_order_overlapping_paths_and_release_waiters_on_cancel() {
        let pending = PendingWrites::default();
        let source = item(1, "src/order");
        let target = item(1, "out/order");
        let first = pending.acquire(None, vec![source.clone()]);
        let cancelled = pending.acquire(None, vec![source.clone()]);
        let moving = pending.acquire(None, vec![target.clone(), source.clone()]);
        let directory = pending.acquire(None, vec![item(1, "src")]);
        let later = pending.acquire(None, vec![target.clone()]);
        for unrelated in [
            item(1, "other"),
            item(1, "src2/order"),
            item(2, "src/order"),
        ] {
            let free = pending.acquire(None, vec![unrelated]);
            assert!(free.wait().now_or_never().is_some());
        }
        assert!(pending.busy(&source));
        assert!(pending.busy(&target));
        assert!(first.wait().now_or_never().is_some());
        assert!(cancelled.wait().now_or_never().is_none());
        drop(cancelled);
        assert!(moving.wait().now_or_never().is_none());
        drop(first);
        assert!(moving.wait().now_or_never().is_some());
        assert!(directory.wait().now_or_never().is_none());
        assert!(later.wait().now_or_never().is_none());
        drop(moving);
        assert!(directory.wait().now_or_never().is_some());
        assert!(later.wait().now_or_never().is_some());
        drop(directory);
        drop(later);
        assert!(!pending.busy(&source));
        assert!(!pending.busy(&target));
    }

    #[gpui::test]
    async fn pending_writes_hold_a_started_operation_when_the_caller_closes(
        cx: &mut gpui::TestAppContext,
    ) {
        let pending = PendingWrites::default();
        let path = item(2, "src/file");
        let first = pending.acquire(None, vec![path.clone()]);
        let later = pending.acquire(None, vec![path.clone()]);
        let (allow, resume) = oneshot::channel();
        let (published, observed) = oneshot::channel();
        let work = cx.spawn(async move |_| {
            resume.await.context("resume")?;
            published.send(()).expect("observer");
            anyhow::Ok(())
        });
        let caller = cx.spawn(async move |mut cx| first.complete(work, &mut cx).await);
        cx.run_until_parked();
        drop(caller);
        cx.run_until_parked();
        assert!(later.queued() && later.wait().now_or_never().is_none());
        allow.send(()).expect("complete first write");
        later.wait().await.expect("released");
        observed
            .await
            .expect("the original write reached publication");
        drop(later);
        assert!(!pending.busy(&path));
    }
}
