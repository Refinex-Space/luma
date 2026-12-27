use gpui::{App, Entity};
use project::{Project, ProjectPath, Worktree, WorktreeId, trusted_worktrees::TrustedWorktrees};
use prompt_store::PROJECT_MEMORY_PATH;
use util::rel_path::RelPath;

pub(crate) fn trusted_worktree(
    project: &Entity<Project>,
    id: WorktreeId,
    cx: &mut App,
) -> Option<Entity<Worktree>> {
    let tree = project.read(cx).worktree_for_id(id, cx)?;
    if !tree.read(cx).is_visible() || tree.read(cx).is_single_file() {
        return None;
    }
    let store = project.read(cx).worktree_store();
    if let Some(trusted) = TrustedWorktrees::try_get_global(cx)
        && !trusted.update(cx, |trusted, cx| trusted.can_trust(&store, id, cx))
    {
        return None;
    }
    Some(tree)
}

pub(crate) fn allowed_path(
    project: &Project,
    tree: &Worktree,
    path: &RelPath,
    allow_missing: bool,
    cx: &App,
) -> bool {
    // A nested worktree may have its own trust decision. Never cross into
    // one through a parent checkout, a link, or a private directory.
    let absolute = tree.absolutize(path);
    if project.visible_worktrees(cx).any(|other| {
        let other = other.read(cx);
        other.id() != tree.id()
            && other.abs_path().starts_with(tree.abs_path())
            && absolute.starts_with(other.abs_path())
    }) {
        return false;
    }
    path.ancestors().all(|ancestor| {
        let Some(entry) = tree.entry_for_path(ancestor) else {
            return allow_missing && !ancestor.is_empty();
        };
        !entry.is_external
            && entry.canonical_path.is_none()
            && !entry.is_fifo
            && !entry.is_private
            && (ancestor == path || entry.is_dir())
    })
}

pub fn project_memory_path(project: &Entity<Project>, cx: &mut App) -> Option<ProjectPath> {
    let current = project.read(cx);
    let worktree_id = if let Some(id) = current.active_entry() {
        current.path_for_entry(id, cx)?.worktree_id
    } else {
        // Multiple roots with no active file have no unambiguous owner.
        let mut visible = current.visible_worktrees(cx);
        let tree = visible.next()?;
        if visible.next().is_some() {
            return None;
        }
        tree.read(cx).id()
    };
    let worktree = trusted_worktree(project, worktree_id, cx)?;
    let tree = worktree.read(cx);
    let path = RelPath::from_unix_str(PROJECT_MEMORY_PATH).ok()?;
    if !allowed_path(project.read(cx), tree, path, true, cx)
        || tree
            .entry_for_path(path)
            .is_some_and(|entry| !entry.is_file())
        || tree
            .as_local()
            .is_some_and(|local| local.is_path_private(path))
    {
        return None;
    }
    Some(ProjectPath {
        worktree_id,
        path: path.into_arc(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use collections::HashSet;
    use fs::FakeFs;
    use gpui::TestAppContext;
    use project::trusted_worktrees::{self, PathTrust};
    use serde_json::json;
    use settings::SettingsStore;
    use std::path::Path;
    use util::path;

    #[gpui::test]
    async fn memory_and_skill_index_require_current_trust(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
            trusted_worktrees::init(Default::default(), cx);
        });
        let fs = FakeFs::new(cx.executor());
        let root = Path::new(path!("/project"));
        fs.insert_tree(root, json!({
            ".luma": {"memory.md":"project context"},
            ".agents":{"skills":{"review":{"SKILL.md":"---\nname: review\ndescription: review changes\n---\nprivate body"}}}
        })).await;
        let project = Project::test_with_worktree_trust(fs, [root], cx).await;
        let (store, worktree_id) = project.read_with(cx, |project, cx| {
            (
                project.worktree_store(),
                project
                    .visible_worktrees(cx)
                    .next()
                    .expect("worktree")
                    .read(cx)
                    .id(),
            )
        });
        let trust = cx.update(|cx| {
            crate::observe_skills(&project, cx);
            TrustedWorktrees::try_get_global(cx).expect("trust store")
        });
        cx.run_until_parked();
        assert!(cx.update(|cx| project_memory_path(&project, cx)).is_none());
        cx.read(|cx| {
            assert!(
                cx.global::<agent_skills::SkillIndex>()
                    .project_skills
                    .is_empty()
            )
        });

        let paths = HashSet::from_iter([PathTrust::Worktree(worktree_id)]);
        trust.update(cx, |trusted, cx| trusted.trust(&store, paths.clone(), cx));
        cx.run_until_parked();
        let memory = cx
            .update(|cx| project_memory_path(&project, cx))
            .expect("trusted memory");
        assert_eq!(memory.worktree_id, worktree_id);
        assert_eq!(memory.path.as_unix_str(), PROJECT_MEMORY_PATH);
        cx.read(|cx| {
            let groups = &cx.global::<agent_skills::SkillIndex>().project_skills;
            let [group] = groups.as_slice() else {
                panic!("expected one trusted worktree")
            };
            let [skill] = group.skills.as_slice() else {
                panic!("expected one skill")
            };
            assert_eq!(skill.name, "review");
            assert!(skill.embedded_body.is_none());
        });

        cx.update(|cx| crate::refresh_skills(&project, cx));
        trust.update(cx, |trusted, cx| {
            trusted.restrict(store.downgrade(), paths, cx)
        });
        assert!(cx.update(|cx| project_memory_path(&project, cx)).is_none());
        cx.run_until_parked();
        cx.read(|cx| {
            assert!(
                cx.global::<agent_skills::SkillIndex>()
                    .project_skills
                    .is_empty()
            )
        });
    }

    #[gpui::test]
    async fn memory_never_guesses_a_root_or_opens_a_link(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
        });
        let fs = FakeFs::new(cx.executor());
        let first = Path::new(path!("/first"));
        let second = Path::new(path!("/second"));
        fs.insert_tree(first, json!({"file":"one"})).await;
        fs.insert_tree(second, json!({"file":"two"})).await;
        fs.insert_symlink(second.join(".luma"), first.to_path_buf())
            .await;
        let project = Project::test(fs, [first, second], cx).await;
        cx.run_until_parked();
        assert!(cx.update(|cx| project_memory_path(&project, cx)).is_none());
        for (name, allowed) in [("first/file", true), ("second/file", false)] {
            let active = project.update(cx, |project, cx| {
                let path = project.find_project_path(name, cx).expect("active file");
                project.set_active_path(Some(path.clone()), cx);
                path.worktree_id
            });
            let memory = cx.update(|cx| project_memory_path(&project, cx));
            assert_eq!(
                memory.map(|path| path.worktree_id),
                allowed.then_some(active)
            );
        }
    }
}
