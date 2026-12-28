use super::*;
use gpui::{EntityId, ScrollStrategy, UniformListScrollHandle};
use server_core::{
    Entry, Kind,
    transfer::{self, Batch, Conflict, Control, Options, Outcome, Plan, Selection, Skip},
};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};
use workspace::item::Item;

mod details;
use details::Filter;
#[cfg(test)]
use details::Pick;
#[cfg(test)]
mod tests;
mod view;

pub(crate) struct Locate {
    pub(crate) view: EntityId,
    pub(crate) id: String,
    pub(crate) folder: PathBuf,
}

impl EventEmitter<Locate> for Queue {}

pub(super) struct QueueStatus {
    queue: Entity<Queue>,
}

impl QueueStatus {
    pub(super) fn new(queue: Entity<Queue>, cx: &mut Context<Self>) -> Self {
        cx.observe(&queue, |_, _, cx| cx.notify()).detach();
        Self { queue }
    }
}

impl Render for QueueStatus {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.queue.read(cx).status_label()
    }
}

pub(crate) struct Queue {
    handle: WeakEntity<Self>,
    endpoints: HashMap<String, Endpoint>,
    jobs: Vec<Job>,
    directory: Option<PathBuf>,
    workers: Arc<tokio::sync::Semaphore>,
    revision: u64,
    expanded: bool,
    notice: Option<String>,
    ticking: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    Scanning,
    Preview,
    Running,
    Checking,
    Cancelling,
    Exporting,
    Stopped,
    ScanFailed,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Operation {
    Copy,
    RetryFailed,
    Check,
    Cancel,
}

impl Operation {
    fn copying(self) -> bool {
        matches!(self, Self::Copy | Self::RetryFailed)
    }
}

#[derive(Default)]
struct Summary {
    conflicts: usize,
    selected: usize,
    selected_bytes: u64,
    selected_sensitive: usize,
    differences: usize,
    resumed: u64,
    sensitive: usize,
    replaced: usize,
    skipped: usize,
    written: usize,
    verified: usize,
    cancelled: usize,
    failed: usize,
    check: usize,
    partials: usize,
    retained: usize,
    permission_warnings: usize,
    review_rows: usize,
    remaining: usize,
    bytes: u64,
}

fn needs_review(item: &transfer::Item, row: &transfer::ResultRow) -> bool {
    matches!(row.outcome, Outcome::Failed | Outcome::Check)
        || (row.outcome == Outcome::Cancelled && row.temporary(item).is_some())
        || row.error.is_some()
        || row.retained_temporaries(item).next().is_some()
}

impl Summary {
    fn collect(batch: &Batch, selection: Option<&Selection>) -> Self {
        let mut summary = Self::default();
        for (index, (item, row)) in batch.plan.items.iter().zip(&batch.results).enumerate() {
            summary.conflicts += usize::from(details::conflict(item));
            summary.sensitive += usize::from(item.sensitive);
            summary.differences += usize::from(details::difference(item));
            summary.resumed += row.resumed_at;
            let eligible = matches!(
                row.outcome,
                Outcome::Pending | Outcome::Partial | Outcome::Failed
            );
            if eligible && selection.is_none_or(|selection| selection.includes(index)) {
                summary.selected += 1;
                summary.selected_sensitive += usize::from(item.sensitive);
                summary.replaced += usize::from(details::replaces(item));
                if item.source.kind == Kind::File {
                    summary.selected_bytes += item.source.size;
                }
            } else if eligible {
                summary.skipped += 1;
            }
            summary.bytes += row.confirmed;
            summary.partials += usize::from(row.temporary(item).is_some());
            summary.retained += row.retained_temporaries(item).count();
            summary.permission_warnings += usize::from(row.permissions_unconfirmed());
            summary.review_rows += usize::from(needs_review(item, row));
            match row.outcome {
                Outcome::Pending | Outcome::Partial => summary.remaining += 1,
                Outcome::Skipped(_) => summary.skipped += 1,
                Outcome::Written => summary.written += 1,
                Outcome::Verified => summary.verified += 1,
                Outcome::Cancelled => summary.cancelled += 1,
                Outcome::Failed => summary.failed += 1,
                Outcome::Check => summary.check += 1,
            }
        }
        summary
    }
}

struct Job {
    id: Uuid,
    origin: String,
    destination: String,
    roots: Vec<Entry>,
    folder: PathBuf,
    options: Options,
    recovery: bool,
    stage: Stage,
    plan: Option<Arc<Plan>>,
    batch: Option<Batch>,
    control: Arc<Control>,
    summary: Summary,
    started: Instant,
    details: bool,
    filter: Filter,
    visible: Vec<usize>,
    scroll: UniformListScrollHandle,
    selection: Option<Selection>,
    selection_changed: bool,
    previous: Option<HashSet<PathBuf>>,
    revision: u64,
    error: Option<String>,
}

impl Job {
    fn new(origin: String, destination: String, roots: Vec<Entry>, folder: PathBuf) -> Self {
        Self {
            id: Uuid::new_v4(),
            origin,
            destination,
            roots,
            folder,
            options: Options::default(),
            stage: Stage::Scanning,
            recovery: true,
            plan: None,
            batch: None,
            control: Arc::default(),
            summary: Summary::default(),
            started: Instant::now(),
            details: false,
            filter: Filter::All,
            visible: Vec::new(),
            scroll: UniformListScrollHandle::new(),
            selection: None,
            selection_changed: false,
            previous: None,
            revision: 0,
            error: None,
        }
    }

    fn stopped(&mut self, batch: Batch) {
        self.summary = Summary::collect(&batch, None);
        self.plan = Some(batch.plan.clone());
        self.batch = Some(batch);
        self.stage = Stage::Stopped;
        self.selection = None;
        self.revision = self.revision.wrapping_add(1);
        self.filter = if self.summary.review_rows > 0 {
            self.details = true;
            Filter::Review
        } else {
            Filter::All
        };
        self.refilter(true);
    }

    fn recovered(batch: Batch) -> Self {
        let plan = &batch.plan;
        let mut job = Self::new(
            plan.origin.clone(),
            plan.destination.clone(),
            plan.roots.clone(),
            plan.folder.clone(),
        );
        job.options = plan.options;
        job.stopped(batch);
        job
    }

    fn busy(&self) -> bool {
        matches!(
            self.stage,
            Stage::Scanning
                | Stage::Running
                | Stage::Checking
                | Stage::Cancelling
                | Stage::Exporting
        )
    }

    fn needs_attention(&self) -> bool {
        self.stage == Stage::Preview
            || self.stage == Stage::ScanFailed
            || self.error.is_some()
            || self.summary.review_rows > 0
            || (!self.busy() && self.summary.remaining > 0)
    }
}

impl Queue {
    pub(crate) fn new(cx: &mut Context<Self>) -> Self {
        // An in-memory workspace must not read or write the user's local journal.
        // Its deterministic test scheduler also cannot be woken by a Tokio worker.
        if workspace::AppState::try_global(cx).is_some_and(|state| state.fs.is_fake()) {
            return Self::empty(None, cx);
        }
        Self::new_at(paths::data_dir().join("servers/transfers"), cx)
    }

    pub(crate) fn new_at(directory: PathBuf, cx: &mut Context<Self>) -> Self {
        let task = Tokio::spawn_result(cx, transfer::restore(directory.clone()));
        cx.spawn(async move |queue, cx| {
            let result = task.await;
            queue
                .update(cx, |queue, cx| {
                    match result {
                        Ok((batches, rejected)) => {
                            queue.jobs.extend(batches.into_iter().map(Job::recovered));
                            if rejected > 0 {
                                queue.notice = Some(format!(
                                    "{} · {rejected}",
                                    t("Invalid or locked recovery records")
                                ));
                            }
                        }
                        Err(_) => queue.notice = Some(t("Could not load transfer history").into()),
                    }
                    cx.notify();
                })
                .log_err();
        })
        .detach();
        Self::empty(Some(directory), cx)
    }

    fn empty(directory: Option<PathBuf>, cx: &mut Context<Self>) -> Self {
        let local = Endpoint::local();
        Self {
            handle: cx.weak_entity(),
            endpoints: HashMap::from([(local.id().into(), local)]),
            jobs: Vec::new(),
            directory,
            workers: Arc::new(tokio::sync::Semaphore::new(2)),
            revision: 0,
            expanded: false,
            notice: None,
            ticking: false,
        }
    }

    pub(crate) fn open(
        queue: Entity<Queue>,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut App,
    ) {
        window.defer(cx, move |window, cx| {
            let Some(workspace) = workspace.upgrade() else {
                return;
            };
            workspace.update(cx, |workspace, cx| {
                if let Some(item) = workspace.item_of_type::<Transfers>(cx) {
                    workspace.activate_item(&item, true, true, window, cx);
                    return;
                }
                let item = cx.new(|cx| {
                    cx.observe(&queue, |_: &mut Transfers, _, cx| cx.notify())
                        .detach();
                    Transfers {
                        queue,
                        focus: cx.focus_handle(),
                    }
                });
                workspace.add_item_to_active_pane(Box::new(item), None, true, window, cx);
            });
        });
    }

    pub(crate) fn active_for(&self, id: &str) -> bool {
        self.jobs.iter().any(|job| {
            (job.origin == id || job.destination == id) && (job.busy() || job.summary.remaining > 0)
        })
    }

    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    pub(crate) fn bind(&mut self, endpoint: Endpoint, cx: &mut Context<Self>) {
        self.endpoints.retain(|_, endpoint| endpoint.active());
        if endpoint.active() {
            self.endpoints.insert(endpoint.id().to_owned(), endpoint);
        }
        cx.notify();
    }

    pub(crate) fn submit(
        &mut self,
        source: Endpoint,
        items: Vec<Entry>,
        destination: Endpoint,
        folder: PathBuf,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.submit_with_options(source, items, destination, folder, Options::default(), cx)
    }

    pub(super) fn submit_with_options(
        &mut self,
        source: Endpoint,
        items: Vec<Entry>,
        destination: Endpoint,
        folder: PathBuf,
        options: Options,
        cx: &mut Context<Self>,
    ) {
        if items.is_empty() {
            return;
        }
        self.expanded = true;
        self.notice = None;
        if !source.active() || !destination.active() {
            self.notice = Some(t("Reconnect both transfer endpoints").into());
            cx.notify();
            return;
        }
        let job = Job::new(
            source.id().to_owned(),
            destination.id().to_owned(),
            items,
            folder,
        );
        let id = job.id;
        self.bind(source, cx);
        self.bind(destination, cx);
        self.jobs.insert(0, job);
        self.scan(id, options, cx);
    }

    fn tick(&mut self, cx: &mut Context<Self>) {
        if self.ticking {
            return;
        }
        self.ticking = true;
        cx.spawn(async move |queue, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(160))
                    .await;
                if queue
                    .update(cx, |queue, cx| {
                        queue.ticking = queue.jobs.iter().any(Job::busy);
                        cx.notify();
                        queue.ticking
                    })
                    .ok()
                    != Some(true)
                {
                    break;
                }
            }
        })
        .detach();
    }

    fn scan(&mut self, id: Uuid, options: Options, cx: &mut Context<Self>) {
        let Some(job) = self.jobs.iter_mut().find(|job| job.id == id) else {
            return;
        };
        if !matches!(
            job.stage,
            Stage::Scanning | Stage::Preview | Stage::ScanFailed
        ) {
            return;
        }
        let (Some(source), Some(destination)) = (
            self.endpoints.get(&job.origin),
            self.endpoints.get(&job.destination),
        ) else {
            job.stage = Stage::ScanFailed;
            job.error = Some(t("Reconnect both transfer endpoints").into());
            cx.notify();
            return;
        };
        if job.selection_changed
            && let (Some(selection), Some(plan)) = (&job.selection, &job.plan)
        {
            job.previous = Some(
                plan.items
                    .iter()
                    .enumerate()
                    .filter(|(index, _)| selection.includes(*index))
                    .map(|(_, item)| item.source.path.clone())
                    .collect(),
            );
        }
        job.stage = Stage::Scanning;
        job.options = options;
        job.visible.clear();
        job.selection = None;
        job.revision = job.revision.wrapping_add(1);
        job.error = None;
        job.plan = None;
        job.batch = None;
        job.control = Arc::default();
        job.summary = Summary::default();
        let control = job.control.clone();
        let revision = job.revision;
        let roots = job.roots.clone();
        let folder = job.folder.clone();
        let source = source.clone();
        let destination = destination.clone();
        let workers = self.workers.clone();
        let task = Tokio::spawn_result(cx, async move {
            let _permit = tokio::select! {
                permit = workers.acquire() => permit?,
                _ = control.interrupted() => return Err(anyhow!("Transfer interrupted")),
            };
            let plan = Plan::scan(&source, roots, &destination, folder, options, &control).await?;
            Ok(Batch::new(Arc::new(plan)))
        });
        cx.spawn(async move |queue, cx| {
            let result = task.await;
            queue
                .update(cx, |queue, cx| {
                    let Some(job) = queue.jobs.iter_mut().find(|job| job.id == id) else {
                        return;
                    };
                    if job.revision != revision {
                        return;
                    }
                    if job.control.cancelled() {
                        queue.jobs.retain(|job| job.id != id);
                    } else {
                        match result {
                            Ok(batch) => job.preview(batch),
                            Err(error) => {
                                job.stage = Stage::ScanFailed;
                                job.error = Some(t(&error.to_string()).into());
                            }
                        }
                    }
                    cx.notify();
                })
                .log_err();
        })
        .detach();
        self.tick(cx);
        cx.notify();
    }

    fn confirm(&mut self, id: Uuid, window: &mut Window, cx: &mut Context<Self>) {
        self.confirm_operation(id, Operation::Copy, window, cx);
    }

    fn confirm_operation(
        &mut self,
        id: Uuid,
        operation: Operation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(job) = self.jobs.iter().find(|job| job.id == id) else {
            return;
        };
        let Some(batch) = job.batch.as_ref() else {
            return;
        };
        if job.summary.selected == 0
            || (operation == Operation::RetryFailed && job.summary.failed == 0)
        {
            return;
        }
        if job.summary.replaced == 0 && !batch.restored && job.summary.selected_sensitive == 0 {
            self.run(id, operation, cx);
            return;
        }
        let revision = job.revision;
        let mut details = format!(
            "{}\n{}\n\n{} · {}\n{} · {}\n{}",
            self.route(job),
            self.paths(job),
            t("Files to replace"),
            job.summary.replaced,
            t("Sensitive"),
            job.summary.selected_sensitive,
            t(
                "Check the endpoints and paths. Replacing a file may change its permissions or links."
            )
        );
        for (index, (_, (item, _))) in batch
            .plan
            .items
            .iter()
            .zip(&batch.results)
            .enumerate()
            .filter(|(index, (item, row))| {
                job.selection
                    .as_ref()
                    .is_none_or(|selection| selection.includes(*index))
                    && (details::replaces(item) || item.sensitive)
                    && (row.outcome == Outcome::Failed
                        || operation == Operation::Copy
                            && matches!(row.outcome, Outcome::Pending | Outcome::Partial))
            })
            .take(9)
            .enumerate()
        {
            if index == 8 {
                details.push_str(&format!(
                    "\n{}",
                    t("More affected paths are listed in Details.")
                ));
                break;
            }
            details.push_str(&format!(
                "\n{}",
                view::path_at(&job.destination, &item.target)
            ));
        }
        let prompt = window.prompt(
            PromptLevel::Warning,
            t("Confirm file transfer?"),
            Some(&details),
            &[t("Cancel"), t("Transfer")],
            cx,
        );
        cx.spawn(async move |queue, cx| {
            if prompt.await == Ok(1) {
                queue
                    .update(cx, |queue, cx| {
                        if queue
                            .jobs
                            .iter()
                            .any(|job| job.id == id && job.revision == revision)
                        {
                            queue.run(id, operation, cx);
                        }
                    })
                    .log_err();
            }
        })
        .detach();
    }

    fn run(&mut self, id: Uuid, operation: Operation, cx: &mut Context<Self>) {
        let Some(job) = self.jobs.iter_mut().find(|job| job.id == id) else {
            return;
        };
        if !matches!(job.stage, Stage::Preview | Stage::Stopped) {
            return;
        }
        let source = self
            .endpoints
            .get(&job.origin)
            .filter(|endpoint| endpoint.active())
            .cloned();
        let destination = self
            .endpoints
            .get(&job.destination)
            .filter(|endpoint| endpoint.active())
            .cloned();
        if operation != Operation::Cancel
            && (destination.is_none() || operation.copying() && source.is_none())
        {
            job.error = Some(t("Reconnect both transfer endpoints").into());
            cx.notify();
            return;
        }
        if job.stage == Stage::Preview {
            let (Some(selection), Some(batch)) = (&job.selection, &mut job.batch) else {
                return;
            };
            job.plan = None;
            let result = batch.restrict(selection);
            job.plan = Some(batch.plan.clone());
            if let Err(error) = result {
                job.error = Some(t(&error.to_string()).into());
                cx.notify();
                return;
            }
            job.selection = None;
        }
        let Some(mut batch) = job.batch.take() else {
            return;
        };
        job.revision = job.revision.wrapping_add(1);
        job.stage = match operation {
            Operation::Cancel => Stage::Cancelling,
            Operation::Copy | Operation::RetryFailed => Stage::Running,
            Operation::Check => Stage::Checking,
        };
        job.control = Arc::default();
        job.error = None;
        job.started = Instant::now();
        let control = job.control.clone();
        control
            .confirmed
            .store(job.summary.bytes, Ordering::Relaxed);
        let workers = self.workers.clone();
        let directory = self.directory.as_ref().filter(|_| job.recovery).cloned();
        let task = Tokio::spawn(cx, async move {
            let result = async {
                let _permit = tokio::select! {
                    permit = workers.acquire() => permit?,
                    _ = control.interrupted() => {
                        if control.cancelled() && operation.copying() {
                            return batch.cancel(destination.as_ref()).await;
                        }
                        return Ok(());
                    }
                };
                if operation == Operation::Cancel || control.cancelled() && operation.copying() {
                    return batch.cancel(destination.as_ref()).await;
                }
                let destination = destination.as_ref().context("Missing destination")?;
                match operation {
                    Operation::Check => batch.reconcile(destination, &control).await,
                    Operation::Copy => {
                        batch
                            .run(
                                source.as_ref().context("Missing source")?,
                                destination,
                                directory.as_deref(),
                                &control,
                            )
                            .await
                    }
                    Operation::RetryFailed => {
                        batch
                            .retry_failed(
                                source.as_ref().context("Missing source")?,
                                destination,
                                directory.as_deref(),
                                &control,
                            )
                            .await
                    }
                    Operation::Cancel => Ok(()),
                }
            }
            .await;
            (batch, result)
        });
        cx.spawn(async move |queue, cx| {
            let result = task.await;
            queue
                .update(cx, |queue, cx| {
                    let Some(job) = queue.jobs.iter_mut().find(|job| job.id == id) else {
                        return;
                    };
                    match result {
                        Ok((batch, result)) => {
                            job.stopped(batch);
                            job.error = result.err().map(|error| t(&error.to_string()).to_owned());
                        }
                        Err(_) => {
                            job.stage = Stage::Stopped;
                            job.error = Some(
                                t("Transfer interrupted. Check the destination before retrying.")
                                    .into(),
                            );
                        }
                    }
                    queue.revision = queue.revision.wrapping_add(1);
                    cx.notify();
                })
                .log_err();
        })
        .detach();
        self.tick(cx);
        cx.notify();
    }

    fn clear_record(&mut self, id: Uuid, window: &mut Window, cx: &mut Context<Self>) {
        let Some(job) = self
            .jobs
            .iter()
            .find(|job| job.id == id && job.stage == Stage::Stopped)
        else {
            return;
        };
        if job.summary.check
            + job.summary.partials
            + job.summary.retained
            + job.summary.permission_warnings
            == 0
        {
            self.remove(id, cx);
            return;
        }
        let detail = format!(
            "{}\n{}\n\n{}",
            self.route(job),
            self.paths(job),
            t(
                "Clearing this record leaves all files in place. You will lose the recovery information."
            )
        );
        let prompt = window.prompt(
            PromptLevel::Warning,
            t("Clear transfer record?"),
            Some(&detail),
            &[t("Cancel"), t("Clear record")],
            cx,
        );
        cx.spawn(async move |queue, cx| {
            if prompt.await == Ok(1) {
                queue.update(cx, |queue, cx| queue.remove(id, cx)).log_err();
            }
        })
        .detach();
    }

    fn remove(&mut self, id: Uuid, cx: &mut Context<Self>) {
        let Some(index) = self.jobs.iter().position(|job| job.id == id && !job.busy()) else {
            return;
        };
        let job = self.jobs.remove(index);
        if let Some(batch) = job.batch {
            let task = Tokio::spawn_result(cx, batch.forget());
            cx.spawn(async move |queue, cx| {
                if task.await.is_err() {
                    queue
                        .update(cx, |queue, cx| {
                            queue.notice =
                                Some(t("Could not remove the transfer recovery record").into());
                            cx.notify();
                        })
                        .log_err();
                }
            })
            .detach();
        }
        cx.notify();
    }

    fn export(&mut self, id: Uuid, cx: &mut Context<Self>) {
        let Some(job) = self
            .jobs
            .iter_mut()
            .find(|job| job.id == id && job.stage == Stage::Stopped)
        else {
            return;
        };
        let Some(batch) = job.batch.take() else {
            return;
        };
        job.stage = Stage::Exporting;
        let prompt = cx.prompt_for_new_path(
            &std::env::home_dir().unwrap_or_default(),
            Some("transfer.json"),
        );
        cx.spawn(async move |queue, cx| {
            let (batch, result) = match prompt.await {
                Ok(Ok(Some(path))) => {
                    cx.background_spawn(async move {
                        let result = save_manifest(&batch, &path);
                        (batch, result)
                    })
                    .await
                }
                Ok(Ok(None)) => (batch, Ok(())),
                _ => (
                    batch,
                    Err(anyhow!("Could not export the transfer manifest")),
                ),
            };
            queue
                .update(cx, |queue, cx| {
                    let Some(job) = queue.jobs.iter_mut().find(|job| job.id == id) else {
                        return;
                    };
                    job.stopped(batch);
                    if result.is_err() {
                        job.error = Some(
                            t("Could not export the transfer manifest. Choose a new file.").into(),
                        );
                    }
                    cx.notify();
                })
                .log_err();
        })
        .detach();
        cx.notify();
    }
}

fn save_manifest(batch: &Batch, path: &Path) -> Result<()> {
    use std::io::Write as _;
    let parent = path.parent().context("Missing export folder")?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.write_all(&batch.manifest()?)?;
    temporary.as_file().sync_all()?;
    temporary.persist_noclobber(path)?;
    Ok(())
}

struct Transfers {
    queue: Entity<Queue>,
    focus: FocusHandle,
}

impl Focusable for Transfers {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl EventEmitter<()> for Transfers {}

impl Item for Transfers {
    type Event = ();
    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        t("Transfer queue").into()
    }
    fn tab_icon(&self, _: &Window, _: &App) -> Option<Icon> {
        Some(Icon::new(IconName::Download))
    }
    fn show_toolbar(&self) -> bool {
        false
    }
}

impl Render for Transfers {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .size_full()
            .track_focus(&self.focus)
            .child(
                self.queue
                    .read(cx)
                    .render_queue(cx.entity_id(), true, window, cx),
            )
    }
}

impl Render for Queue {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_bar(cx.entity_id(), window, cx)
    }
}
