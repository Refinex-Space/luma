use super::*;
use db::kvp::KeyValueStore;
use itertools::Itertools as _;
use project::trusted_worktrees::TrustedWorktreesEvent;

pub(super) const NAMESPACE: &str = "run-toolbar-selection-v1";

#[derive(Default)]
pub(super) struct SelectionMemory {
    key: Option<String>,
    waiting: Option<String>,
    checked: Option<(EntityId, u64)>,
    write: Option<Task<()>>,
}

impl Drop for SelectionMemory {
    fn drop(&mut self) {
        if let Some(write) = self.write.take() {
            write.detach();
        }
    }
}

impl Pin {
    pub(super) fn file_based(&self) -> bool {
        matches!(
            self.source,
            TaskSourceKind::Worktree { .. } | TaskSourceKind::AbsPath { .. }
        ) && !matches!(self.identity, Identity::Debug(_, Some(_)))
    }

    // A label is only unique within one file and launch mode. Two definitions
    // at the same address cannot be disambiguated by a cached command.
    pub(super) fn same_entry(&self, other: &Self) -> bool {
        if !self.file_based() || !other.file_based() {
            return self == other;
        }
        self.tree == other.tree
            && self.root == other.root
            && self.source == other.source
            && match (&self.identity, &other.identity) {
                (Identity::Debug(left, _), Identity::Debug(right, _)) => left.label == right.label,
                (
                    Identity::Task { template: left, .. },
                    Identity::Task {
                        template: right, ..
                    },
                ) => left.label == right.label,
                _ => false,
            }
    }

    pub(super) fn matches(&self, other: &Self) -> bool {
        self.same_entry(other)
            && match (&self.identity, &other.identity) {
                // Task IDs and working directories include the current editor's substitutions.
                (
                    Identity::Task { template: left, .. },
                    Identity::Task {
                        template: right, ..
                    },
                ) => left == right,
                _ => self == other,
            }
    }

    fn local_definitions(
        inventory: &Inventory,
        tree: WorktreeId,
        root: Arc<Path>,
    ) -> impl Iterator<Item = Self> + '_ {
        let task_root = root.clone();
        inventory
            .worktree_templates_from_settings(tree)
            .map(move |(source, template)| Self {
                tree,
                root: task_root.clone(),
                source,
                title: template.label.clone().into(),
                identity: Identity::Task {
                    template: Arc::new(template),
                    execution: None,
                },
            })
            .chain(inventory.worktree_scenarios_from_settings(tree).map(
                move |(source, scenario)| Self {
                    tree,
                    root: root.clone(),
                    source,
                    title: scenario.label.clone(),
                    identity: Identity::Debug(Arc::new(scenario), None),
                },
            ))
    }

    pub(super) fn available(&self, workspace: &Workspace, cx: &App) -> bool {
        if !self.source.is_supported()
            || workspace
                .project()
                .read(cx)
                .worktree_for_id(self.tree, cx)
                .is_none_or(|tree| tree.read(cx).abs_path() != self.root)
        {
            return false;
        }
        if let Identity::Service(target) = &self.identity {
            return BootWorkspace::available(workspace, target, cx);
        }
        if matches!(&self.source, TaskSourceKind::AbsPath { .. })
            && let Identity::Debug(expected, None) = &self.identity
        {
            return inventory(workspace, cx).is_some_and(|inventory| {
                inventory
                    .read(cx)
                    .global_debug_scenarios_from_settings()
                    .filter(|(source, scenario)| {
                        *source == self.source && scenario.label == expected.label
                    })
                    .exactly_one()
                    .is_ok_and(|(_, scenario)| scenario == **expected)
            });
        }
        if !self.file_based() || !matches!(self.source, TaskSourceKind::Worktree { .. }) {
            return true;
        }
        // A duplicate can fail to expand in this editor. Check the unfiltered definitions.
        inventory(workspace, cx).is_some_and(|inventory| {
            Self::local_definitions(inventory.read(cx), self.tree, self.root.clone())
                .filter(|entry| self.same_entry(entry))
                .exactly_one()
                .is_ok_and(|entry| self.matches(&entry))
        })
    }

    fn fingerprint(&self) -> Option<String> {
        if let Identity::Service(target) = &self.identity {
            return target.storage_key();
        }
        let TaskSourceKind::Worktree {
            id,
            directory_in_worktree,
            ..
        } = &self.source
        else {
            return None;
        };
        if *id != self.tree || !self.source.is_supported() || !self.file_based() {
            return None;
        }
        // Only this digest leaves memory. Never persist titles, resolved variables,
        // session-local worktree IDs or the configuration itself.
        let mut definition = match &self.identity {
            Identity::Service(_) => return None,
            Identity::Debug(scenario, _) => serde_json::to_value(scenario.as_ref()),
            Identity::Task { template, .. } => serde_json::to_value(template.as_ref()),
        }
        .log_err()?;
        definition.sort_all_objects();
        task::configuration_fingerprint((
            self.root.as_os_str().as_encoded_bytes(),
            directory_in_worktree.as_unix_str(),
            self.debug(),
            definition,
        ))
        .log_err()
    }
}

impl SelectionMemory {
    fn workspace_key(workspace: &Workspace, cx: &App) -> Option<String> {
        let project = workspace.project().read(cx);
        if workspace.persistence_suspended()
            || !project.is_local()
            || project.is_shared()
            || project.is_read_only(cx)
        {
            return None;
        }
        Some(i64::from(workspace.database_id()?).to_string())
    }

    fn restore(&mut self, workspace: &Workspace, cx: &App) -> Option<Pin> {
        let key = Self::workspace_key(workspace, cx)?;
        if self.key.as_ref() != Some(&key) {
            self.waiting = KeyValueStore::global(cx)
                .scoped(NAMESPACE)
                .read(&key)
                .log_err()
                .flatten()
                .filter(|value| {
                    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
                });
            self.key = Some(key);
            self.checked = None;
        }
        let expected = self.waiting.as_ref()?;
        let inventory = inventory(workspace, cx)?;
        let revision = (
            inventory.entity_id(),
            inventory.read(cx).configuration_revision(),
        );
        if self.checked == Some(revision) {
            return None;
        }
        self.checked = Some(revision);
        let trust = TrustedWorktrees::try_get_global(cx)?;
        let store = workspace.project().read(cx).worktree_store();
        let inventory = inventory.read(cx);
        let pin = workspace
            .visible_worktrees(cx)
            .filter_map(|tree| {
                let tree = tree.read(cx);
                if !tree.is_local() || tree.is_single_file() {
                    return None;
                }
                trust
                    .read(cx)
                    .worktree_trust_version(&store, tree.id(), cx)?;
                Some((tree.id(), tree.abs_path()))
            })
            .flat_map(|(tree, root)| {
                Pin::local_definitions(inventory, tree, root).chain(
                    BootWorkspace::choices(workspace, tree, cx)
                        .into_iter()
                        .map(Pin::service),
                )
            })
            .filter(|entry| entry.fingerprint().as_ref() == Some(expected))
            .exactly_one()
            .ok()?;
        if !pin.available(workspace, cx) {
            return None;
        }
        self.waiting = None;
        Some(pin)
    }

    pub(super) fn save(&mut self, workspace: &Workspace, pin: Option<&Pin>, cx: &App) {
        self.waiting = None;
        let Some(key) = Self::workspace_key(workspace, cx) else {
            return;
        };
        self.key = Some(key.clone());
        let value = pin.and_then(Pin::fingerprint);
        let database = KeyValueStore::global(cx);
        // A rapid switch back to Current File must outlive any older pending write.
        let previous = self.write.take();
        self.write = Some(cx.background_spawn(async move {
            if let Some(previous) = previous {
                previous.await;
            }
            let selection = database.scoped(NAMESPACE);
            match value {
                Some(value) => selection.write(key, value).await,
                None => selection.delete(key).await,
            }
            .log_err();
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use util::{path, rel_path::rel_path};

    #[test]
    fn run_toolbar_remembers_only_the_exact_local_source_and_unexpanded_definition() {
        let pin = |tree, directory| {
            let tree = WorktreeId::from_usize(tree);
            Pin {
                tree,
                root: PathBuf::from(path!("/project")).into(),
                title: "Shop".into(),
                source: TaskSourceKind::Worktree {
                    id: tree,
                    directory_in_worktree: rel_path(directory).into(),
                    id_base: "tasks".into(),
                },
                identity: Identity::Task {
                    template: Arc::new(TaskTemplate {
                        label: "Shop $ZED_FILENAME".into(),
                        command: "fixture-command".into(),
                        args: vec!["$ZED_ROW".into()],
                        ..Default::default()
                    }),
                    execution: None,
                },
            }
        };
        let original = pin(1, ".zed").fingerprint().expect("local selection");
        let mut target = pin(8, ".zed");
        target.title = "Shop another.go".into();
        if let Identity::Task { execution, .. } = &mut target.identity {
            *execution = Some((TaskId("resolved 27".into()), None));
        }
        assert_eq!(target.fingerprint().as_ref(), Some(&original));
        assert_ne!(pin(1, "other/.zed").fingerprint().as_ref(), Some(&original));
        assert!(pin(1, ".vscode").fingerprint().is_none());
        target.root = PathBuf::from(path!("/other")).into();
        assert_ne!(target.fingerprint().as_ref(), Some(&original));
        for source in [
            TaskSourceKind::UserInput,
            TaskSourceKind::Language { name: "Go".into() },
            TaskSourceKind::AbsPath {
                abs_path: path!("/config/tasks.json").into(),
                id_base: "global".into(),
            },
        ] {
            target.source = source;
            assert!(target.fingerprint().is_none());
        }
    }
}

impl RunToolbar {
    pub(super) fn observe_selection(workspace: &Workspace, cx: &mut Context<Self>) {
        if let Some(inventory) = inventory(workspace, cx) {
            cx.observe(&inventory, |bar, _, cx| bar.restore_selection(cx))
                .detach();
        }
        if let Some(trust) = TrustedWorktrees::try_get_global(cx) {
            let store = workspace.project().read(cx).worktree_store().downgrade();
            cx.subscribe(&trust, move |bar, trust, event, cx| match event {
                TrustedWorktreesEvent::Trusted(owner, _) if *owner == store => {
                    bar.memory.checked = None;
                    bar.restore_selection(cx);
                }
                TrustedWorktreesEvent::Restricted(owner, _) if *owner == store => {
                    if let Some(pin) = &bar.selected
                        && store.upgrade().is_none_or(|store| {
                            trust
                                .read(cx)
                                .worktree_trust_version(&store, pin.tree, cx)
                                .is_none()
                        })
                    {
                        bar.selected = None;
                        bar.preparing_java = false;
                        bar.generation = bar.generation.wrapping_add(1);
                        bar.pending = None;
                        cx.notify();
                    }
                }
                _ => {}
            })
            .detach();
        }
    }

    pub(crate) fn services_changed(&mut self, cx: &mut Context<Self>) {
        if self.memory.waiting.is_some() {
            self.memory.checked = None;
            self.restore_selection(cx);
        }
        cx.notify();
    }

    pub(super) fn restore_selection(&mut self, cx: &mut Context<Self>) {
        if self.selected.is_none()
            && let Some(owner) = self.workspace.upgrade()
            && current_workspace(owner.read(cx), &self.workspace, cx)
            && let Some(pin) = self.memory.restore(owner.read(cx), cx)
        {
            self.selected = Some(pin);
            cx.notify();
        }
    }
}
