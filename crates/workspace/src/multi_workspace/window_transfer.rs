use super::*;
use crate::{
    AppState, ItemHandle, NotificationId, Pane, Toast, WorkspaceDb,
    dock::PanelHandle,
    item::WindowItemTransfer,
    pane_group::{Member, PaneAxis, PaneGroup},
    persistence::WindowBinding,
    persistence::model::{DockStructure, SerializedPaneGroup, SerializedWorkspace},
};
use anyhow::{anyhow, ensure};
use futures::{FutureExt as _, channel::oneshot, future::join_all};
use gpui::{AsyncApp, Axis, WindowHandle, WindowOptions};
use std::sync::Arc;

const STALE: &str = "The project changed while moving. Try again.";
const NOT_READY: &str = "The new window could not restore every tab.";
const SAVE_FAILED: &str = "Could not save the workspace before moving it.";

struct Tab {
    source: Box<dyn ItemHandle>,
    transfer: Option<WindowItemTransfer>,
    dirty: bool,
    project_items: Vec<EntityId>,
    paths: Vec<project::ProjectPath>,
}

impl Tab {
    fn capture(item: &dyn ItemHandle, cx: &App) -> Self {
        Self {
            source: item.boxed_clone(),
            transfer: item.window_transfer(cx),
            dirty: item.is_dirty(cx),
            project_items: item.project_item_model_ids(cx).into_vec(),
            paths: item.project_paths(cx).into_vec(),
        }
    }

    fn matches(&self, view: &dyn ItemHandle, source: bool, cx: &App) -> bool {
        if (view.item_id() == self.source.item_id()) != source
            || view.is_dirty(cx) != self.dirty
            || view.project_paths(cx).as_slice() != self.paths
            || view.to_any_view().entity_type() != self.source.to_any_view().entity_type()
        {
            return false;
        }
        if let Some(transfer) = &self.transfer {
            return transfer.matches(view, cx)
                && view.project_item_model_ids(cx).as_slice() == self.project_items;
        }
        !self.dirty && (source || !self.paths.is_empty())
    }

    fn rebuild(
        &self,
        workspace: &Entity<Workspace>,
        pane: &Entity<Pane>,
        id: Option<WorkspaceId>,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<Task<Result<Box<dyn ItemHandle>>>> {
        ensure!(self.matches(&*self.source, true, cx), STALE);
        if let Some(transfer) = &self.transfer {
            return Ok(Task::ready(transfer.rebuild(workspace, window, cx)));
        }
        let item = self
            .source
            .to_serializable_item_handle(cx)
            .context(NOT_READY)?;
        let id = id.context(NOT_READY)?;
        let project = workspace.read(cx).project().clone();
        Ok(pane.update(cx, |_, cx| {
            crate::SerializableItemRegistry::deserialize(
                item.serialized_item_kind(),
                project,
                workspace.downgrade(),
                id,
                self.source.item_id().as_u64(),
                window,
                cx,
            )
        }))
    }
}

struct PanePlan {
    source: Entity<Pane>,
    tabs: Vec<Tab>,
    pinned: usize,
    active: usize,
    preview: Option<usize>,
}

impl PanePlan {
    fn capture(pane: &Entity<Pane>, cx: &App) -> Self {
        let state = pane.read(cx);
        Self {
            source: pane.clone(),
            tabs: state
                .items()
                .map(|item| Tab::capture(&**item, cx))
                .collect(),
            pinned: state.pinned_count(),
            active: state.active_item_index(),
            preview: state.preview_item_idx(),
        }
    }

    fn matches(&self, pane: &Entity<Pane>, source: bool, cx: &App) -> bool {
        let state = pane.read(cx);
        (pane == &self.source) == source
            && state.pinned_count() == self.pinned
            && state.preview_item_idx() == self.preview
            && state.active_item_index() == self.active
            && state.items_len() == self.tabs.len()
            && self
                .tabs
                .iter()
                .zip(state.items())
                .all(|(tab, view)| tab.matches(&**view, source, cx))
    }

    fn install(
        &self,
        pane: &mut Pane,
        tabs: Vec<Box<dyn ItemHandle>>,
        window: &mut Window,
        cx: &mut Context<Pane>,
    ) -> Result<()> {
        ensure!(
            pane.items_len() == 0 && self.tabs.len() == tabs.len(),
            NOT_READY
        );
        // Every original tab must survive, even if max_tabs was reduced since
        // the tabs were opened. No synthetic user actions or focus changes.
        pane.set_pinned_count(tabs.len());
        let preview = self
            .preview
            .and_then(|ix| tabs.get(ix))
            .map(|tab| tab.item_id());
        for (index, tab) in tabs.into_iter().enumerate() {
            pane.add_item_inner(tab, false, false, false, Some(index), window, cx);
        }
        ensure!(pane.items_len() == self.tabs.len(), NOT_READY);
        pane.set_pinned_count(self.pinned);
        if !self.tabs.is_empty() {
            pane.activate_item(self.active, false, false, window, cx);
        }
        pane.set_preview_item_id(preview, cx);
        Ok(())
    }
}

#[derive(PartialEq)]
enum Layout {
    Pane,
    Split(Axis, Vec<f32>, Vec<Layout>),
}

impl Layout {
    fn capture(root: &Member) -> Self {
        match root {
            Member::Pane(_) => Self::Pane,
            Member::Axis(axis) => Self::Split(
                axis.axis,
                axis.flexes.lock().clone(),
                axis.members.iter().map(Self::capture).collect(),
            ),
        }
    }

    fn build(&self, panes: &mut impl Iterator<Item = Entity<Pane>>) -> Result<Member> {
        match self {
            Self::Pane => Ok(Member::Pane(panes.next().context(NOT_READY)?)),
            Self::Split(axis, flexes, children) => {
                let members = children
                    .iter()
                    .map(|child| child.build(panes))
                    .collect::<Result<Vec<_>>>()?;
                Ok(Member::Axis(PaneAxis::load(
                    *axis,
                    members,
                    Some(flexes.clone()),
                )))
            }
        }
    }
}

fn panels(workspace: &Workspace, cx: &App) -> Vec<Arc<dyn PanelHandle>> {
    workspace
        .all_docks()
        .into_iter()
        .flat_map(|dock| dock.read(cx).panels().cloned())
        .collect()
}

struct WindowPanes {
    panel: Option<Arc<dyn PanelHandle>>,
    center: PaneGroup,
    active: Entity<Pane>,
}

impl WindowPanes {
    fn collect(workspace: &Workspace, cx: &App) -> Result<Vec<Self>> {
        let mut groups = vec![Self {
            panel: None,
            center: workspace.center.clone(),
            active: workspace.active_pane().clone(),
        }];
        for panel in panels(workspace, cx) {
            if let Some((center, active)) = panel.window_panes(cx)? {
                groups.push(Self {
                    panel: Some(panel),
                    center,
                    active,
                });
            }
        }
        Ok(groups)
    }

    fn items(&self, cx: &App) -> Vec<Box<dyn ItemHandle>> {
        self.center
            .panes()
            .into_iter()
            .flat_map(|pane| pane.read(cx).items().cloned())
            .collect()
    }
}

struct PaneGroupPlan {
    panel: Option<Arc<dyn PanelHandle>>,
    panes: Vec<PanePlan>,
    layout: Layout,
    active: usize,
}

impl PaneGroupPlan {
    fn capture(group: WindowPanes, cx: &App) -> Result<Self> {
        let panes = group.center.panes();
        let active = panes
            .iter()
            .position(|pane| *pane == &group.active)
            .context(STALE)?;
        Ok(Self {
            panel: group.panel,
            panes: panes
                .into_iter()
                .map(|pane| PanePlan::capture(pane, cx))
                .collect(),
            layout: Layout::capture(&group.center.root),
            active,
        })
    }

    fn belongs_to(&self, group: &WindowPanes, source: bool) -> bool {
        match (&self.panel, &group.panel) {
            (Some(left), Some(right)) => {
                left.persistent_name() == right.persistent_name()
                    && (left.panel_id() == right.panel_id()) == source
            }
            (None, None) => true,
            _ => false,
        }
    }

    fn matches(&self, group: &WindowPanes, source: bool, cx: &App) -> bool {
        let panes = group.center.panes();
        panes.get(self.active).copied() == Some(&group.active)
            && self.layout == Layout::capture(&group.center.root)
            && panes.len() == self.panes.len()
            && self
                .panes
                .iter()
                .zip(panes)
                .all(|(plan, pane)| plan.matches(pane, source, cx))
    }

    async fn restore(
        &self,
        group: &WindowPanes,
        workspace: &Entity<Workspace>,
        target: WindowHandle<MultiWorkspace>,
        database: Option<WorkspaceId>,
        cx: &mut AsyncApp,
    ) -> Result<()> {
        let panes = target.update(cx, |_, window, cx| {
            ensure!(
                group.center.panes().len() == 1 && group.active.read(cx).items_len() == 0,
                NOT_READY
            );
            let mut panes = vec![group.active.clone()];
            for _ in self.panes.iter().skip(1) {
                panes.push(if let Some(panel) = &group.panel {
                    panel.create_window_pane(window, cx)?
                } else {
                    workspace.update(cx, |workspace, cx| workspace.create_pane(window, cx))
                });
            }
            Ok::<_, anyhow::Error>(panes)
        })??;
        for (plan, pane) in self.panes.iter().zip(&panes) {
            let tasks = target.update(cx, |_, window, cx| {
                plan.tabs
                    .iter()
                    .map(|tab| tab.rebuild(workspace, pane, database, window, cx))
                    .collect::<Result<Vec<_>>>()
            })??;
            let views = join_all(tasks)
                .await
                .into_iter()
                .collect::<Result<Vec<_>>>()
                .map_err(|_| anyhow!(NOT_READY))?;
            target.update(cx, |_, window, cx| {
                pane.update(cx, |pane, cx| plan.install(pane, views, window, cx))
            })??;
        }
        let active = panes.get(self.active).context(NOT_READY)?.clone();
        let center = PaneGroup::with_root(self.layout.build(&mut panes.into_iter())?);
        target.update(cx, |_, window, cx| {
            if let Some(panel) = &group.panel {
                panel.set_window_panes(center, active, window, cx)
            } else {
                workspace.update(cx, |workspace, _| {
                    workspace.center = center;
                    workspace.last_active_center_pane = Some(active.downgrade());
                    workspace.active_pane = active;
                });
                Ok(())
            }
        })?
    }
}

struct PanelIdentity {
    id: EntityId,
    kind: std::any::TypeId,
    position: DockPosition,
    size: crate::dock::PanelSizeState,
}

fn panel_identities(workspace: &Workspace, cx: &App) -> Vec<PanelIdentity> {
    workspace
        .all_docks()
        .into_iter()
        .flat_map(|dock| {
            let dock = dock.read(cx);
            dock.panels().map(move |panel| PanelIdentity {
                id: panel.panel_id(),
                kind: panel.to_any().entity_type(),
                position: dock.position(),
                size: dock
                    .stored_panel_size_state(panel.as_ref())
                    .unwrap_or_default(),
            })
        })
        .collect()
}

struct WorkspacePlan {
    source: Entity<Workspace>,
    project: Entity<Project>,
    roots: Vec<(project::WorktreeId, Arc<std::path::Path>)>,
    database: Option<WorkspaceId>,
    session: Option<String>,
    groups: Vec<PaneGroupPlan>,
    panels: Vec<PanelIdentity>,
    docks: DockStructure,
    centered: bool,
}

fn roots(project: &Project, cx: &App) -> Vec<(project::WorktreeId, Arc<std::path::Path>)> {
    project
        .visible_worktrees(cx)
        .map(|tree| {
            let tree = tree.read(cx);
            (tree.id(), tree.abs_path())
        })
        .collect()
}

impl WorkspacePlan {
    fn capture(source: &Entity<Workspace>, window: &Window, cx: &App) -> Result<Self> {
        let workspace = source.read(cx);
        let project = workspace.project.read(cx);
        ensure!(
            project.is_local()
                && !project.is_shared()
                && !project.is_disconnected(cx)
                && !workspace.removing
                && !workspace.is_restoring()
                && !workspace.persistence_suspended(),
            STALE
        );
        let roots = roots(project, cx);
        ensure!(!roots.is_empty(), STALE);
        let groups = WindowPanes::collect(workspace, cx)?
            .into_iter()
            .map(|group| PaneGroupPlan::capture(group, cx))
            .collect::<Result<_>>()?;
        Ok(Self {
            source: source.clone(),
            project: workspace.project.clone(),
            roots,
            database: workspace.database_id(),
            session: workspace.session_id(),
            groups,
            panels: panel_identities(workspace, cx),
            docks: workspace.capture_dock_state(window, cx),
            centered: workspace.centered_layout,
        })
    }

    fn matches(&self, workspace: &Workspace, source: bool, cx: &App) -> bool {
        let project = self.project.read(cx);
        let Ok(groups) = WindowPanes::collect(workspace, cx) else {
            return false;
        };
        let panels = panel_identities(workspace, cx);
        workspace.project == self.project
            && (!source || panels.len() == self.panels.len())
            && self.panels.iter().all(|expected| {
                panels.iter().any(|panel| {
                    expected.kind == panel.kind
                        && expected.position == panel.position
                        && (!source || expected.size == panel.size)
                        && (expected.id == panel.id) == source
                })
            })
            && !workspace.removing
            && !workspace.is_restoring()
            && project.is_local()
            && !project.is_shared()
            && !project.is_disconnected(cx)
            && roots(project, cx) == self.roots
            && workspace.database_id() == if source { self.database } else { None }
            && (!source || workspace.session_id == self.session)
            && workspace.persistence_suspended() != source
            && self.groups.len() == groups.len()
            && self.groups.iter().all(|plan| {
                groups
                    .iter()
                    .any(|group| plan.belongs_to(group, source) && plan.matches(group, source, cx))
            })
    }

    fn tabs(&self) -> impl Iterator<Item = &Tab> {
        self.groups
            .iter()
            .flat_map(|group| &group.panes)
            .flat_map(|pane| &pane.tabs)
    }

    fn snapshot(&self, window: &mut Window, cx: &mut App) -> Result<Task<Result<()>>> {
        self.source.update(cx, |workspace, cx| {
            ensure!(self.matches(workspace, true, cx), STALE);
            let mut writes = Vec::new();
            for tab in self.tabs() {
                let write = tab
                    .source
                    .to_serializable_item_handle(cx)
                    .and_then(|item| item.serialize(workspace, false, cx));
                ensure!(
                    tab.transfer.is_some()
                        || (write.is_some()
                            && self.database.is_some()
                            && !tab.dirty
                            && !tab.paths.is_empty()),
                    NOT_READY
                );
                if let Some(write) = write {
                    writes.push(write);
                }
            }
            let snapshot = workspace.workspace_snapshot(window, cx);
            let suspended = workspace.window_persistence_suspended.clone();
            let db = WorkspaceDb::global(cx);
            Ok(cx.background_spawn(async move {
                let results = join_all(writes).await;
                ensure!(
                    results.into_iter().all(|result| result.is_ok()),
                    SAVE_FAILED
                );
                if let Some(snapshot) = snapshot {
                    db.persist_workspace(snapshot, suspended, true)
                        .await
                        .map_err(|_| anyhow!(SAVE_FAILED))?;
                }
                Ok(())
            }))
        })
    }

    async fn restore(
        &self,
        workspace: &Entity<Workspace>,
        target: WindowHandle<MultiWorkspace>,
        cx: &mut AsyncApp,
    ) -> Result<()> {
        let groups = workspace.read_with(cx, WindowPanes::collect)?;
        for plan in &self.groups {
            let group = groups
                .iter()
                .find(|group| plan.belongs_to(group, false))
                .context(NOT_READY)?;
            plan.restore(group, workspace, target, self.database, cx)
                .await?;
        }
        workspace.update(cx, |workspace, cx| {
            workspace.centered_layout = self.centered;
            workspace.persisted_recent_navigation_history = self
                .source
                .read(cx)
                .persisted_recent_navigation_history
                .clone();
            ensure!(self.matches(workspace, false, cx), NOT_READY);
            Ok(())
        })
    }
}

struct UnloadedProject {
    project: Entity<Project>,
    app_state: Arc<AppState>,
    saved: Option<SerializedWorkspace>,
}

impl UnloadedProject {
    async fn load(
        key: &ProjectGroupKey,
        app_state: Arc<AppState>,
        cx: &mut AsyncApp,
    ) -> Result<Self> {
        let paths = key.path_list();
        let saved = cx.update(|cx| WorkspaceDb::global(cx).workspace_for_transfer(paths))?;
        let ordered = saved.as_ref().map_or(paths, |saved| &saved.paths);
        ensure!(ordered == paths, STALE);
        let project = cx.update(|cx| {
            Project::local(
                app_state.client.clone(),
                app_state.managed_resources.clone(),
                app_state.user_store.clone(),
                app_state.languages.clone(),
                app_state.fs.clone(),
                None,
                Default::default(),
                cx,
            )
        });
        for path in ordered.ordered_paths() {
            let canonical = app_state
                .fs
                .canonicalize(path)
                .await
                .map_err(|_| anyhow!(NOT_READY))?;
            ensure!(
                canonical == *path && app_state.fs.is_dir(path).await,
                NOT_READY
            );
            let (_, entry) = cx
                .update(|cx| Workspace::project_path_for_path(project.clone(), path, true, cx))
                .await?;
            ensure!(entry.path.is_empty(), NOT_READY);
        }
        project
            .read_with(cx, |project, cx| project.wait_for_initial_scan(cx))
            .await;
        if let Some(saved) = &saved {
            Workspace::restore_local_toolchains(&project, &app_state, saved.id, Some(saved), cx)
                .await?;
        }
        Ok(Self {
            project,
            app_state,
            saved,
        })
    }

    async fn restore(
        &self,
        target: &Entity<Workspace>,
        destination: WindowHandle<MultiWorkspace>,
        cx: &mut AsyncApp,
    ) -> Result<()> {
        let Some(saved) = self.saved.as_ref() else {
            return Ok(());
        };
        destination
            .update(cx, |_, window, cx| {
                target.update(cx, |workspace, cx| {
                    workspace.centered_layout = saved.centered_layout;
                    Workspace::load_workspace(saved.clone(), Vec::new(), window, cx)
                })
            })?
            .await?;
        Ok(())
    }

    fn matches(
        &self,
        key: &ProjectGroupKey,
        target: &Workspace,
        claimed: Option<u64>,
        cx: &App,
    ) -> Result<bool> {
        fn saved_items(
            group: &SerializedPaneGroup,
            ids: &mut collections::HashSet<u64>,
        ) -> Result<()> {
            match group {
                SerializedPaneGroup::Group { children, .. } => {
                    for child in children {
                        saved_items(child, ids)?;
                    }
                }
                SerializedPaneGroup::Pane(pane) => {
                    for item in &pane.children {
                        ensure!(ids.insert(item.item_id), NOT_READY);
                    }
                }
            }
            Ok(())
        }
        let mut ids = collections::HashSet::default();
        if let Some(saved) = &self.saved {
            saved_items(&saved.center_group, &mut ids)?;
            for panel in panels(target, cx) {
                panel.validate_window_restore(saved.id, cx)?;
            }
        }
        let mut current = WorkspaceDb::global(cx).workspace_for_transfer(key.path_list())?;
        if let Some(to) = claimed
            && let Some(record) = current.as_mut()
        {
            ensure!(record.window_id == Some(to), STALE);
            record.window_id = self.saved.as_ref().and_then(|saved| saved.window_id);
        }
        Ok(target.project == self.project
            && target.database_id().is_none()
            && target.persistence_suspended()
            && target.project_group_key(cx) == *key
            && PathList::new(&target.root_paths(cx)) == *key.path_list()
            && target.items(cx).count() == ids.len()
            && target
                .items(cx)
                .all(|item| !ids.contains(&item.item_id().as_u64()))
            && current == self.saved)
    }
}

type RootBuilder = Box<dyn FnOnce(&mut Window, &mut App) -> Entity<MultiWorkspace>>;
type OpenWindow =
    fn(&AsyncApp, WindowOptions, RootBuilder) -> Task<Result<WindowHandle<MultiWorkspace>>>;

struct MoveRequest {
    result: oneshot::Sender<Result<()>>,
    closing: oneshot::Sender<()>,
}

struct SessionClaim {
    allocated: Option<WorkspaceId>,
    commit: oneshot::Sender<()>,
}

struct GroupMove {
    activate: bool,
    key: ProjectGroupKey,
    source: EntityId,
    selected: EntityId,
    members: Vec<WorkspacePlan>,
    expanded: Option<bool>,
}

impl GroupMove {
    fn capture(
        multi: &MultiWorkspace,
        key: &ProjectGroupKey,
        activate: bool,
        window: &Window,
        cx: &Context<MultiWorkspace>,
    ) -> Result<Self> {
        ensure!(
            key.host().is_none() && !key.path_list().is_empty() && !multi.preparing_window,
            STALE
        );
        let members = multi
            .workspaces()
            .filter(|workspace| workspace.read(cx).project_group_key(cx) == *key)
            .map(|workspace| WorkspacePlan::capture(workspace, window, cx))
            .collect::<Result<Vec<_>>>()?;
        ensure!(
            !members.is_empty() || multi.group_state_by_key(key).is_some(),
            STALE
        );
        let mut databases = collections::HashSet::default();
        let mut paths = collections::HashSet::default();
        for member in &members {
            let roots = PathList::new(&member.source.read(cx).root_paths(cx));
            ensure!(
                member.database.is_none_or(|id| databases.insert(id)) && paths.insert(roots),
                STALE
            );
        }
        Ok(Self {
            activate,
            key: key.clone(),
            source: cx.entity_id(),
            selected: multi.workspace().entity_id(),
            members,
            expanded: multi.group_state_by_key(key).map(|group| group.expanded),
        })
    }

    fn check_source(
        &self,
        multi: &MultiWorkspace,
        window: &Window,
        cx: &Context<MultiWorkspace>,
    ) -> Result<()> {
        ensure!(
            multi.moving_project.is_some()
                && self.source == cx.entity_id()
                && self.expanded
                    == multi
                        .group_state_by_key(&self.key)
                        .map(|group| group.expanded)
                && self.selected == multi.workspace().entity_id()
                && multi
                    .workspaces()
                    .filter(|workspace| workspace.read(cx).project_group_key(cx) == self.key)
                    .eq(self.members.iter().map(|plan| &plan.source)),
            STALE
        );
        for handle in cx.windows() {
            if handle.window_id() == multi.window_id {
                continue;
            }
            if let Some(handle) = handle.downcast::<MultiWorkspace>()
                && let Ok(other) = handle.read(cx)
                && !other.preparing_window
            {
                for candidate in other.workspaces() {
                    let workspace = candidate.read(cx);
                    if self.members.is_empty() {
                        ensure!(workspace.project_group_key(cx) != self.key, STALE);
                    }
                    for member in &self.members {
                        ensure!(
                            member.project != workspace.project
                                && member
                                    .database
                                    .is_none_or(|id| workspace.database_id() != Some(id)),
                            STALE
                        );
                    }
                }
            }
        }
        for member in &self.members {
            let source = member.source.read(cx);
            ensure!(
                member.matches(source, true, cx)
                    && member.docks == source.capture_dock_state(window, cx)
                    && member.centered == source.centered_layout,
                STALE
            );
        }
        Ok(())
    }

    async fn while_open<T>(
        request: &mut MoveRequest,
        source: WindowHandle<MultiWorkspace>,
        destination: Option<WindowHandle<MultiWorkspace>>,
        cx: AsyncApp,
        work: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        let (abort, registration) = futures::future::AbortHandle::new_pair();
        let _closed = cx.update(|cx| {
            cx.on_window_closed(move |_, id| {
                if source.window_id() == id
                    || destination.is_some_and(|window| window.window_id() == id)
                {
                    abort.abort();
                }
            })
        });
        futures::select_biased! {
            _ = request.closing.cancellation().fuse() => Err(anyhow!(STALE)),
            _ = request.result.cancellation().fuse() => Err(anyhow!(STALE)),
            result = futures::future::Abortable::new(work, registration).fuse() =>
                result.map_err(|_| anyhow!(STALE))?,
        }
    }

    fn verify_owners(&self, source: WindowHandle<MultiWorkspace>, cx: &App) -> Result<()> {
        let db = WorkspaceDb::global(cx);
        for plan in &self.members {
            if let Some(id) = plan.database {
                let paths = PathList::new(&plan.source.read(cx).root_paths(cx)).serialize();
                WorkspaceDb::verify_transfer_owner(
                    &db,
                    id,
                    &paths.paths,
                    plan.session.as_deref(),
                    Some(source.window_id().as_u64()),
                )?;
            }
        }
        Ok(())
    }

    async fn prepare(
        &self,
        source: WindowHandle<MultiWorkspace>,
        cx: &mut AsyncApp,
    ) -> Result<bool> {
        for member in &self.members {
            for tab in member.tabs().filter(|tab| tab.dirty) {
                let decision = source.update(cx, |multi, window, cx| {
                    self.check_source(multi, window, cx)?;
                    Ok::<_, anyhow::Error>(tab.source.confirm_close(window, cx))
                })??;
                if let Some(decision) = decision
                    && !decision.await
                {
                    return Ok(false);
                }
            }
        }
        let writes = source.update(cx, |multi, window, cx| {
            self.check_source(multi, window, cx)?;
            self.verify_owners(source, cx)?;
            self.members
                .iter()
                .map(|member| member.snapshot(window, cx))
                .collect::<Result<Vec<_>>>()
        })??;
        for result in join_all(writes).await {
            result?;
        }
        Ok(true)
    }

    async fn run(
        &self,
        source: WindowHandle<MultiWorkspace>,
        request: &mut MoveRequest,
        open: OpenWindow,
        cx: &mut AsyncApp,
    ) -> Result<()> {
        if !Self::while_open(request, source, None, cx.clone(), self.prepare(source, cx)).await? {
            return Ok(());
        }

        let unloaded = if self.members.is_empty() {
            let app_state =
                source.read_with(cx, |multi, cx| multi.workspace().read(cx).app_state.clone())?;
            Some(
                Self::while_open(
                    request,
                    source,
                    None,
                    cx.clone(),
                    UnloadedProject::load(&self.key, app_state, cx),
                )
                .await?,
            )
        } else {
            None
        };
        let (options, workspaces, active) = source.update(cx, |multi, window, cx| {
            self.check_source(multi, window, cx)?;
            let active = self
                .members
                .iter()
                .position(|member| member.source.entity_id() == self.selected)
                .or_else(|| {
                    multi
                        .last_active_workspace_for_group(&self.key, cx)
                        .and_then(|active| {
                            self.members.iter().position(|plan| plan.source == active)
                        })
                })
                .unwrap_or(0);
            let mut options = (multi.workspace().read(cx).app_state.build_window_options)(None, cx);
            options.focus = false;
            options.show = false;
            let workspaces = self
                .members
                .iter()
                .map(|plan| (plan.project.clone(), plan.source.read(cx).app_state.clone()))
                .chain(
                    unloaded
                        .iter()
                        .map(|input| (input.project.clone(), input.app_state.clone())),
                )
                .collect::<Vec<_>>();
            Ok::<_, anyhow::Error>((options, workspaces, active))
        })??;
        let mut inputs = workspaces.into_iter();
        let first = inputs.next().context(STALE)?;
        let owner = Rc::new(Cell::new(None));
        let created = owner.clone();
        let destination = open(
            cx,
            options,
            Box::new(move |window, cx| {
                let mut create = |(project, app_state), cx: &mut App| {
                    cx.new(|cx| {
                        Workspace::new_for_window(None, project, app_state, true, window, cx)
                    })
                };
                let first = create(first, cx);
                let rest = inputs.map(|input| create(input, cx)).collect::<Vec<_>>();
                cx.new(|cx| {
                    created.set(Some(cx.entity_id()));
                    let mut multi = MultiWorkspace::new(first, window, cx);
                    multi.preparing_window = true;
                    let key = multi.workspace().read(cx).project_group_key(cx);
                    multi.pin(0, key, cx);
                    for workspace in rest {
                        multi.add(workspace, window, cx);
                    }
                    if let Some(held) = multi.held.get_mut(active) {
                        held.activated_at = Some(1);
                        multi.active_workspace_id.set(held.workspace.entity_id());
                    }
                    multi
                })
            }),
        )
        .await
        .map_err(|_| anyhow!("Could not create the destination window"))?;
        // Do not cancel open_window itself: it may already own a native
        // window. Once we have its handle, cleanup can always reach it.
        let outcome = Self::while_open(
            request,
            source,
            Some(destination),
            cx.clone(),
            self.finish(source, destination, owner.get(), unloaded.as_ref(), cx),
        )
        .await;
        if outcome.is_err() {
            // A closed destination or a replacement root no longer belongs to us.
            if let Ok(root) = destination.entity(cx)
                && Some(root.entity_id()) == owner.get()
            {
                destination
                    .update(cx, |multi, window, _| {
                        if multi.preparing_window {
                            window.remove_window();
                        }
                    })
                    .log_err();
            }
        }
        outcome
    }

    async fn write_new_items(
        &self,
        targets: &[Entity<Workspace>],
        unloaded: Option<&UnloadedProject>,
        cx: &mut AsyncApp,
    ) -> Result<()> {
        let mut writes = Vec::new();
        for (index, target) in targets.iter().enumerate() {
            let database = self
                .members
                .get(index)
                .and_then(|plan| plan.database)
                .or_else(|| {
                    unloaded.and_then(|project| project.saved.as_ref().map(|saved| saved.id))
                });
            let Some(database) = database else {
                continue;
            };
            target.update(cx, |workspace, cx| {
                ensure!(
                    workspace.persistence_suspended() && workspace.database_id().is_none(),
                    NOT_READY
                );
                let groups = WindowPanes::collect(workspace, cx)?;
                // Each replacement item has its own fresh entity ID. Persist its
                // payload before publishing a layout that references it. No app
                // event can observe the ID used for this synchronous capture.
                workspace.database_id = Some(database);
                for group in groups {
                    for item in group.items(cx) {
                        if let Some(item) = item.to_serializable_item_handle(cx)
                            && let Some(write) = item.serialize(workspace, false, cx)
                        {
                            writes.push(write);
                        }
                    }
                }
                workspace.database_id = None;
                Ok::<_, anyhow::Error>(())
            })?;
        }
        for result in join_all(writes).await {
            result.map_err(|_| anyhow!(SAVE_FAILED))?;
        }
        Ok(())
    }

    async fn claim_sessions(
        &self,
        source: WindowHandle<MultiWorkspace>,
        destination: WindowHandle<MultiWorkspace>,
        unloaded: Option<&UnloadedProject>,
        cx: &mut AsyncApp,
    ) -> Result<Option<SessionClaim>> {
        let mut bindings = source.update(cx, |multi, window, cx| {
            self.check_source(multi, window, cx)?;
            Ok::<_, anyhow::Error>(
                self.members
                    .iter()
                    .filter_map(|member| {
                        Some(WindowBinding {
                            workspace: member.database?,
                            session: member.session.clone(),
                            paths: PathList::new(&member.source.read(cx).root_paths(cx)),
                        })
                    })
                    .collect::<Vec<_>>(),
            )
        })??;
        let from = if let Some(saved) = unloaded.and_then(|project| project.saved.as_ref()) {
            bindings.push(WindowBinding {
                workspace: saved.id,
                session: saved.session_id.clone(),
                paths: saved.paths.clone(),
            });
            saved.window_id
        } else {
            Some(source.window_id().as_u64())
        };
        if bindings.is_empty() && unloaded.is_none() {
            return Ok(None);
        }
        let db = cx.update(|cx| WorkspaceDb::global(cx));
        let to = destination.window_id().as_u64();
        let (ready, wait) = oneshot::channel();
        let (commit, confirmed) = oneshot::channel();
        // SQLite writes continue once enqueued, even when the caller is
        // cancelled. Keep a cleanup owner until the UI confirms the swap.
        cx.background_spawn(async move {
            let allocated = if bindings.is_empty() {
                let Some(id) = db.reserve_transfer_window(to).await.log_err() else {
                    return;
                };
                Some(id)
            } else {
                if let Err(error) = db
                    .move_window_bindings(bindings.clone(), from, Some(to), false)
                    .await
                {
                    log::warn!("Could not acquire project window bindings: {error}");
                    return;
                }
                None
            };
            if ready.send(SessionClaim { allocated, commit }).is_err() || confirmed.await.is_err() {
                if let Some(id) = allocated {
                    db.release_transfer_reservation(id, to).await.log_err();
                } else {
                    db.move_window_bindings(bindings, Some(to), from, true)
                        .await
                        .log_err();
                }
            }
        })
        .detach();
        Ok(Some(wait.await.context(SAVE_FAILED)?))
    }

    async fn finish(
        &self,
        source: WindowHandle<MultiWorkspace>,
        destination: WindowHandle<MultiWorkspace>,
        owner: Option<EntityId>,
        unloaded: Option<&UnloadedProject>,
        cx: &mut AsyncApp,
    ) -> Result<()> {
        ensure!(Some(destination.entity(cx)?.entity_id()) == owner, STALE);
        let targets = destination.read_with(cx, |multi, _| {
            multi.workspaces().cloned().collect::<Vec<_>>()
        })?;
        ensure!(
            targets.len() == self.members.len() + usize::from(unloaded.is_some()),
            NOT_READY
        );
        source.update(cx, |multi, window, cx| self.check_source(multi, window, cx))??;
        for target in &targets {
            if let Some(task) = target.update(cx, |workspace, _| workspace.take_panels_task()) {
                task.await.map_err(|_| anyhow!(NOT_READY))?;
            }
        }
        for (plan, target) in self.members.iter().zip(&targets) {
            plan.restore(target, destination, cx).await?;
        }
        if let Some(unloaded) = unloaded {
            unloaded
                .restore(targets.first().context(NOT_READY)?, destination, cx)
                .await?;
        }
        source.update(cx, |multi, window, cx| {
            self.check_source(multi, window, cx)?;
            self.verify_owners(source, cx)
        })??;
        if let Some(unloaded) = unloaded {
            let target = targets.first().context(NOT_READY)?;
            ensure!(
                target.read_with(cx, |target, cx| unloaded
                    .matches(&self.key, target, None, cx))?,
                NOT_READY
            );
        }
        self.write_new_items(&targets, unloaded, cx).await?;
        let claim = self
            .claim_sessions(source, destination, unloaded, cx)
            .await?;
        let restored_id = unloaded
            .and_then(|input| input.saved.as_ref().map(|saved| saved.id))
            .or_else(|| claim.as_ref().and_then(|claim| claim.allocated));
        // Both roots are leased within a single foreground update. No user
        // event can intervene between the last check and the ownership change.
        source.update(cx, |multi, window, cx| {
            self.check_source(multi, window, cx)?;
            destination.update(cx, |next, new_window, cx| {
                ensure!(
                    Some(cx.entity_id()) == owner
                        && next.preparing_window
                        && next.workspaces().eq(targets.iter()),
                    NOT_READY
                );
                for (plan, target) in self.members.iter().zip(&targets) {
                    ensure!(plan.matches(target.read(cx), false, cx), NOT_READY);
                }
                if let Some(unloaded) = unloaded {
                    ensure!(
                        unloaded.matches(
                            &self.key,
                            next.workspace().read(cx),
                            Some(destination.window_id().as_u64()),
                            cx
                        )?,
                        NOT_READY
                    );
                }
                let target_groups = targets
                    .iter()
                    .map(|target| WindowPanes::collect(target.read(cx), cx))
                    .collect::<Result<Vec<_>>>()?;
                if let Some(claim) = claim {
                    claim.commit.send(()).map_err(|_| anyhow!(SAVE_FAILED))?;
                }
                for (index, (target, groups)) in targets.iter().zip(target_groups).enumerate() {
                    let plan = self.members.get(index);
                    let database = plan.and_then(|plan| plan.database).or(restored_id);
                    let session = plan.map(|plan| {
                        plan.source.update(cx, |workspace, cx| {
                            workspace
                                .window_persistence_suspended
                                .store(true, std::sync::atomic::Ordering::Release);
                            workspace.database_id = None;
                            workspace._schedule_serialize_workspace.take();
                            workspace._serialize_workspace_task.take();
                            workspace.bounds_save_task_queued.take();
                            for tab in plan.tabs() {
                                tab.source.window_binding_changed(None, cx);
                            }
                            workspace.session_id.take()
                        })
                    });
                    target.update(cx, |workspace, cx| {
                        workspace.app_state.workspace_store.update(cx, |store, _| {
                            if let Some(plan) = plan {
                                store.workspaces.retain(|(_, weak)| {
                                    weak.entity_id() != plan.source.entity_id()
                                });
                            }
                            store
                                .workspaces
                                .insert((new_window.window_handle(), target.downgrade()));
                        });
                        workspace.database_id = database;
                        if let Some(session) = session {
                            workspace.session_id = session;
                        }
                        workspace
                            .window_persistence_suspended
                            .store(false, std::sync::atomic::Ordering::Release);
                        for group in &groups {
                            for item in group.items(cx) {
                                item.window_binding_changed(database, cx);
                            }
                        }
                    });
                    if let Some(plan) = plan {
                        for panel in panels(plan.source.read(cx), cx) {
                            panel.window_binding_changed(false, None, window, cx);
                        }
                    }
                    for panel in panels(target.read(cx), cx) {
                        panel.window_binding_changed(
                            true,
                            plan.map(|plan| &plan.source),
                            new_window,
                            cx,
                        );
                    }
                    target.update(cx, |workspace, cx| {
                        if let Some(plan) = plan {
                            for dock in workspace.all_docks() {
                                dock.update(cx, |dock, cx| {
                                    let panels = dock.panels().cloned().collect::<Vec<_>>();
                                    for panel in panels {
                                        if let Some(previous) =
                                            plan.panels.iter().find(|previous| {
                                                previous.position == dock.position()
                                                    && previous.kind == panel.to_any().entity_type()
                                            })
                                        {
                                            dock.set_panel_size_state(
                                                panel.as_ref(),
                                                previous.size,
                                                cx,
                                            );
                                        }
                                    }
                                });
                            }
                            workspace.set_dock_structure(plan.docks.clone(), new_window, cx);
                        }
                        workspace.finish_dock_restoration(cx);
                        workspace.active_item_path_changed(false, new_window, cx);
                        workspace.save_window_bounds(new_window, cx).detach();
                        workspace
                            .serialize_workspace_internal(new_window, cx)
                            .detach();
                        cx.notify();
                    });
                }
                next.preparing_window = false;
                if let Some(group) = next.group_state_by_key_mut(&self.key) {
                    group.expanded = self.expanded.unwrap_or(true);
                }
                next.workspace().update(cx, |workspace, cx| {
                    workspace.refresh_window_state(new_window, cx)
                });
                next.focus_active_workspace(new_window, cx);
                next.serialize(cx);
                cx.notify();
                if self.activate {
                    new_window.activate_window();
                }
                Ok::<(), anyhow::Error>(())
            })??;
            multi.release_moved_group(self, window, cx);
            Ok(())
        })?
    }
}

impl MultiWorkspace {
    fn release_moved_group(
        &mut self,
        plan: &GroupMove,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let moving = plan
            .members
            .iter()
            .map(|member| member.source.clone())
            .collect::<Vec<_>>();
        if moving.contains(self.workspace()) {
            let index = self
                .project_groups
                .iter()
                .position(|group| group.key == plan.key);
            let replacement = self
                .neighbor_group_keys(index)
                .iter()
                .find_map(|key| self.live_member_for_group(key, &moving, cx))
                .or_else(|| {
                    self.workspaces()
                        .find(|member| !moving.contains(member))
                        .cloned()
                })
                .unwrap_or_else(|| {
                    let app_state = self.workspace().read(cx).app_state.clone();
                    let project = Project::local(
                        app_state.client.clone(),
                        app_state.managed_resources.clone(),
                        app_state.user_store.clone(),
                        app_state.languages.clone(),
                        app_state.fs.clone(),
                        None,
                        project::LocalProjectFlags::default(),
                        cx,
                    );
                    cx.new(|cx| Workspace::new(None, project, app_state, window, cx))
                });
            self.retain_active_workspace(cx);
            self.activate(replacement, None, window, cx);
        }
        // detach_workspace normally clears the global session binding. It
        // now belongs to the destination and must not be cleared asynchronously.
        self.held.retain(|held| !moving.contains(&held.workspace));
        self.project_groups.retain(|group| group.key != plan.key);
        for member in moving {
            cx.emit(MultiWorkspaceEvent::WorkspaceRemoved(member.entity_id()));
        }
        cx.emit(MultiWorkspaceEvent::ProjectGroupsChanged);
        self.serialize(cx);
        cx.notify();
    }

    pub fn open_project_group_in_new_window(
        &mut self,
        key: &ProjectGroupKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.move_project_group_with(
            key,
            |cx, options, build| cx.open_window(options, build),
            true,
            window,
            cx,
        )
    }

    #[cfg(feature = "test-support")]
    pub fn test_move_project_in_background(
        &mut self,
        key: &ProjectGroupKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.move_project_group_with(
            key,
            |cx, options, build| cx.open_window(options, build),
            false,
            window,
            cx,
        )
    }

    pub(crate) fn cancel_project_move(&mut self) {
        if let Some(move_request) = &mut self.moving_project {
            move_request.close();
        }
    }

    pub(crate) fn move_project_group_with(
        &mut self,
        key: &ProjectGroupKey,
        open: OpenWindow,
        activate: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        if self.moving_project.is_some() {
            return Task::ready(Err(anyhow!("Another project move is in progress")));
        }
        let Some(source) = window.window_handle().downcast::<Self>() else {
            return Task::ready(Err(anyhow!(STALE)));
        };
        let plan = GroupMove::capture(self, key, activate, window, cx);
        let (result, receive) = oneshot::channel();
        let (closing, cancellation) = oneshot::channel();
        let mut request = MoveRequest { result, closing };
        self.moving_project = Some(cancellation);
        // Keep the cleanup owner alive even when the caller drops its task
        // while GPUI is asynchronously creating a hidden native window.
        cx.spawn(async move |this, cx| {
            let result = match plan {
                Ok(plan) => plan.run(source, &mut request, open, cx).await,
                Err(error) => Err(error),
            };
            if let Some(owner) = this.upgrade() {
                owner.update(cx, |multi, cx| {
                    multi.moving_project.take();
                    if result.is_err()
                        && !request.result.is_canceled()
                        && !request.closing.is_canceled()
                    {
                        multi.workspace().update(cx, |workspace, cx| {
                            workspace.show_toast(
                                Toast::new(
                                    NotificationId::unique::<MoveProjectToNewWindow>(),
                                    ui::t(
                                        "Could not move the project. The original window was kept.",
                                    ),
                                ),
                                cx,
                            );
                        });
                    }
                });
            }
            if let Err(Err(error)) = request.result.send(result) {
                log::debug!("Project move cancelled: {error}");
            }
        })
        .detach();
        cx.spawn(async move |_, _| receive.await.context("Project move interrupted")?)
    }
}
