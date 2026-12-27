use crate::project_memory::{allowed_path, trusted_worktree};
use agent_skills::{
    AGENTS_DIR_NAME, MAX_SKILL_FILE_SIZE, ProjectSkillGroup, SKILL_FILE_NAME, Skill, SkillIndex,
    SkillLoadError, SkillScopeId, SkillSource, global_skills_dir, load_skills_from_directory,
    parse_skill_frontmatter, project_skills_relative_path,
};
use anyhow::{Context as _, Result, anyhow};
use client::{AnyProtoClient, proto};
use collections::HashMap;
use gpui::{App, AppContext as _, AsyncApp, Entity, EntityId, Global, Subscription, Task};
use project::{
    Project, Worktree,
    trusted_worktrees::{TrustedWorktrees, TrustedWorktreesEvent},
};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, LazyLock},
};
use util::rel_path::RelPath;

/// In a remote project, global skills come from the remote machine's
/// `~/.agents/skills`, not the local one. The remote server loads and watches
/// them, and tells the project when they change.
pub fn global_skills_are_remote(project: &Project) -> bool {
    project.is_via_remote_server()
}

fn remote_server_client(project: &Entity<Project>, cx: &App) -> Result<AnyProtoClient> {
    let remote_client = project
        .read(cx)
        .remote_client()
        .context("project has no remote server")?;
    Ok(remote_client.read(cx).proto_client())
}

pub fn load_remote_global_skills(
    project: &Entity<Project>,
    cx: &App,
) -> Task<Vec<Result<Skill, SkillLoadError>>> {
    let request = match remote_server_client(project, cx) {
        Ok(client) => client.request(proto::GetGlobalSkills {
            project_id: proto::REMOTE_SERVER_PROJECT_ID,
        }),
        Err(error) => return Task::ready(vec![Err(remote_skills_load_error(error))]),
    };
    cx.background_spawn(async move {
        let response = match request.await {
            Ok(response) => response,
            Err(error) => return vec![Err(remote_skills_load_error(error))],
        };
        response
            .results
            .into_iter()
            .filter_map(|result| match result.variant? {
                proto::global_skill_load_result::Variant::Skill(skill) => {
                    Some(Ok(Skill::from_proto(skill)))
                }
                proto::global_skill_load_result::Variant::Error(error) => {
                    Some(Err(SkillLoadError::from_proto(error)))
                }
            })
            .collect()
    })
}

fn remote_skills_load_error(error: anyhow::Error) -> SkillLoadError {
    SkillLoadError {
        path: PathBuf::from(format!(
            "~/{}/{}",
            agent_skills::AGENTS_DIR_NAME,
            agent_skills::SKILLS_DIR_NAME
        )),
        message: format!("Failed to load global skills from the remote machine: {error:#}"),
    }
}

/// Writes a new skill to the remote's `~/.agents/skills`, creating the
/// directory if needed. Returns the new `SKILL.md` path.
pub fn create_remote_global_skill(
    project: &Entity<Project>,
    name: &str,
    description: &str,
    body: &str,
    disable_model_invocation: bool,
    cx: &App,
) -> Task<Result<PathBuf>> {
    let client = match remote_server_client(project, cx) {
        Ok(client) => client,
        Err(error) => return Task::ready(Err(error)),
    };
    let request = client.request(proto::CreateGlobalSkill {
        project_id: proto::REMOTE_SERVER_PROJECT_ID,
        name: name.to_string(),
        description: description.to_string(),
        body: body.to_string(),
        disable_model_invocation,
    });
    cx.background_spawn(async move {
        let response = request.await.map_err(without_rpc_request_name)?;
        Ok(PathBuf::from(response.skill_file_path))
    })
}

/// Moves a skill directory in the remote's `~/.agents/skills` to the trash.
pub fn trash_remote_global_skill(
    project: &Entity<Project>,
    directory_path: &Path,
    cx: &App,
) -> Task<Result<()>> {
    let path_style = project.read(cx).path_style(cx);
    let Some(directory_name) = path_style
        .file_name(directory_path)
        .map(|name| name.to_string_lossy().into_owned())
    else {
        return Task::ready(Err(anyhow!(
            "{} is not a skill directory",
            directory_path.display()
        )));
    };
    let client = match remote_server_client(project, cx) {
        Ok(client) => client,
        Err(error) => return Task::ready(Err(error)),
    };
    let request = client.request(proto::TrashGlobalSkill {
        project_id: proto::REMOTE_SERVER_PROJECT_ID,
        directory_name,
    });
    cx.background_spawn(async move {
        request.await.map_err(without_rpc_request_name)?;
        Ok(())
    })
}

/// The remote's own error message, which the UI shows, without the "RPC request
/// ... failed" wrapper around it.
fn without_rpc_request_name(error: anyhow::Error) -> anyhow::Error {
    match error
        .chain()
        .find_map(|cause| cause.downcast_ref::<proto::RpcError>())
    {
        Some(rpc_error) => anyhow!(rpc_error.raw_message().to_string()),
        None => error,
    }
}

static SKILLS_PREFIX: LazyLock<Option<Arc<RelPath>>> = LazyLock::new(|| {
    RelPath::from_unix_str(project_skills_relative_path())
        .ok()
        .map(|path| path.into_arc())
});

struct ProjectSkillFile {
    relative_path: Arc<RelPath>,
    display_path: PathBuf,
    size: u64,
}

async fn expand_worktree_directory(
    worktree: &Entity<Worktree>,
    path: &RelPath,
    cx: &mut AsyncApp,
) -> Result<()> {
    let expand_task = worktree.update(cx, |worktree, cx| {
        let entry_id = worktree
            .entry_for_path(path)
            .filter(|entry| entry.is_dir())
            .map(|entry| entry.id);
        entry_id.and_then(|entry_id| worktree.expand_entry(entry_id, cx))
    });

    if let Some(expand_task) = expand_task {
        expand_task.await?;
    }

    Ok(())
}

async fn expand_project_skills_directories(
    worktree: &Entity<Worktree>,
    cx: &mut AsyncApp,
) -> Result<()> {
    let agents_dir = RelPath::from_unix_str(AGENTS_DIR_NAME)?;
    let Some(skills_prefix) = SKILLS_PREFIX.as_ref() else {
        return Ok(());
    };

    expand_worktree_directory(worktree, agents_dir, cx).await?;
    expand_worktree_directory(worktree, skills_prefix, cx).await?;

    let skill_dirs = worktree.update(cx, |worktree, _cx| {
        worktree
            .child_entries(skills_prefix)
            .filter(|entry| entry.is_dir())
            .map(|entry| entry.path.clone())
            .collect::<Vec<_>>()
    });
    for skill_dir in skill_dirs {
        expand_worktree_directory(worktree, &skill_dir, cx).await?;
    }

    Ok(())
}

fn project_skill_files_from_worktree(worktree: &Worktree) -> Vec<ProjectSkillFile> {
    let Some(skills_prefix) = SKILLS_PREFIX.as_ref() else {
        return Vec::new();
    };
    let Ok(skill_file_name) = RelPath::from_unix_str(SKILL_FILE_NAME) else {
        return Vec::new();
    };

    let mut skill_files = Vec::new();
    for skill_dir in worktree.child_entries(skills_prefix) {
        if !skill_dir.is_dir() {
            continue;
        }

        let relative_path = skill_dir.path.join(skill_file_name);
        let Some(skill_file) = worktree.entry_for_path(&relative_path) else {
            continue;
        };
        if !skill_file.is_file() || skill_file.is_fifo {
            continue;
        }

        skill_files.push(ProjectSkillFile {
            display_path: worktree.absolutize(&relative_path),
            relative_path: relative_path.into(),
            size: skill_file.size,
        });
    }

    skill_files.sort_by(|a, b| {
        a.relative_path
            .as_unix_str()
            .cmp(b.relative_path.as_unix_str())
    });
    skill_files
}

#[derive(Default)]
struct SkillObservers(HashMap<EntityId, SkillObserver>);

impl Global for SkillObservers {}

struct SkillObserver {
    _subscriptions: Vec<Subscription>,
    scan: Option<Task<()>>,
    watch: Option<Task<()>>,
    worktrees: Vec<SkillScopeId>,
    errors: Vec<SkillLoadError>,
}

impl SkillObserver {
    fn clear_worktrees(&mut self, index: &mut SkillIndex) {
        index
            .project_skills
            .retain(|group| !self.worktrees.contains(&group.worktree_id));
        self.worktrees.clear();
    }
}

/// Settings can show discovery errors without submitting a request or starting a runtime.
pub fn skill_load_errors<'a>(project: &Entity<Project>, cx: &'a App) -> &'a [SkillLoadError] {
    cx.try_global::<SkillObservers>()
        .and_then(|observers| observers.0.get(&project.entity_id()))
        .map_or(&[], |observer| observer.errors.as_slice())
}

/// Publish IDE skill metadata only. Runtime catalogs, overrides and invocation
/// are owned by the selected provider.
pub fn observe_skills(project: &Entity<Project>, cx: &mut App) {
    let id = project.entity_id();
    if cx
        .try_global::<SkillObservers>()
        .is_some_and(|observers| observers.0.contains_key(&id))
    {
        return;
    }
    let mut subscriptions = vec![cx.subscribe(project, |project, event, cx| {
        let affected = match event {
            project::Event::WorktreePathsChanged { .. } | project::Event::GlobalSkillsChanged => {
                true
            }
            project::Event::WorktreeUpdatedEntries(_, items) => items.iter().any(|(path, _, _)| {
                path.as_unix_str() == AGENTS_DIR_NAME
                    || SKILLS_PREFIX
                        .as_ref()
                        .is_some_and(|prefix| path.starts_with(prefix))
            }),
            _ => false,
        };
        if affected {
            refresh_skills(&project, cx);
        }
    })];
    if let Some(trust) = TrustedWorktrees::try_get_global(cx) {
        let weak = project.downgrade();
        subscriptions.push(cx.subscribe(&trust, move |_, event, cx| {
            let (TrustedWorktreesEvent::Trusted(store, _)
            | TrustedWorktreesEvent::Restricted(store, _)) = event;
            if let Some(project) = weak.upgrade()
                && *store == project.read(cx).worktree_store().downgrade()
            {
                refresh_skills(&project, cx);
            }
        }));
    }
    // The observer must not retain the project. Closing a remote project
    // removes its index, including when the final RPC is still pending.
    cx.observe_release(project, move |_, cx| {
        if let Some(mut observer) = cx.default_global::<SkillObservers>().0.remove(&id) {
            let index = cx.default_global::<SkillIndex>();
            observer.clear_worktrees(index);
            index.remote_global_skills.remove(&id);
        }
    })
    .detach();
    cx.default_global::<SkillObservers>().0.insert(
        id,
        SkillObserver {
            _subscriptions: subscriptions,
            scan: None,
            watch: None,
            worktrees: Vec::new(),
            errors: Vec::new(),
        },
    );
    refresh_skills(project, cx);
}

pub fn refresh_skills(project: &Entity<Project>, cx: &mut App) {
    let id = project.entity_id();
    let Some(mut observer) = cx.default_global::<SkillObservers>().0.remove(&id) else {
        observe_skills(project, cx);
        return;
    };
    // Drop the previous scan and its visible project data immediately if
    // trust changed, before any asynchronous reads can republish it.
    observer.scan = None;
    observer.clear_worktrees(cx.default_global::<SkillIndex>());
    observer.errors.clear();

    let remote = global_skills_are_remote(project.read(cx));
    let global = if remote {
        load_remote_global_skills(project, cx)
    } else {
        let fs = project.read(cx).fs().clone();
        if observer.watch.is_none() {
            let project = project.downgrade();
            let fs = fs.clone();
            observer.watch = Some(cx.spawn(async move |cx| {
                let directory = global_skills_dir();
                if fs.is_dir(&directory).await {
                    agent_skills::watch_skills_dir(fs, directory, || {
                        let Some(project) = project.upgrade() else {
                            return false;
                        };
                        cx.update(|cx| refresh_skills(&project, cx));
                        true
                    })
                    .await;
                }
                cx.update(|cx| {
                    if let Some(observer) = cx.default_global::<SkillObservers>().0.get_mut(&id) {
                        observer.watch = None;
                    }
                });
            }));
        }
        cx.background_spawn(async move {
            load_skills_from_directory(&fs, &global_skills_dir(), SkillSource::Global).await
        })
    };
    let trees = project
        .read(cx)
        .visible_worktrees(cx)
        .map(|tree| tree.read(cx).id())
        .collect::<Vec<_>>();
    let project = project.downgrade();
    observer.scan = Some(cx.spawn(async move |cx| {
        let mut errors = Vec::new();
        let mut globals = Vec::new();
        for result in global.await {
            match result {
                Ok(skill) => globals.push(skill),
                Err(error) => errors.push(error),
            }
        }
        let mut groups = Vec::new();
        for tree_id in trees {
            let Some(owner) = project.upgrade() else {
                return;
            };
            let Some(tree) = cx.update(|cx| trusted_worktree(&owner, tree_id, cx)) else {
                continue;
            };
            if let Some(wait) = tree.read_with(cx, |tree, _| {
                tree.as_local().map(|local| local.scan_complete())
            }) {
                wait.await;
            }
            if let Err(error) = expand_project_skills_directories(&tree, cx).await {
                errors.push(SkillLoadError {
                    path: PathBuf::from(project_skills_relative_path()),
                    message: format!("Failed to scan project skills: {error}"),
                });
                continue;
            }
            let worktree_root_name: Arc<str> =
                tree.read_with(cx, |tree, _| tree.root_name_str().into());
            let worktree_id = SkillScopeId(tree_id.to_usize());
            let source = SkillSource::ProjectLocal {
                worktree_id,
                worktree_root_name: worktree_root_name.clone(),
            };
            let files = tree.read_with(cx, |tree, cx| {
                project_skill_files_from_worktree(tree)
                    .into_iter()
                    .filter(|file| {
                        allowed_path(owner.read(cx), tree, &file.relative_path, false, cx)
                    })
                    .collect::<Vec<_>>()
            });
            let mut skills = Vec::new();
            for file in files {
                match load_project_skill(&owner, tree_id, &file, &source, cx).await {
                    Ok(skill) => skills.push(skill),
                    Err(error) => errors.push(SkillLoadError {
                        path: file.display_path,
                        message: error.to_string(),
                    }),
                }
            }
            if !skills.is_empty() {
                groups.push(ProjectSkillGroup {
                    worktree_id,
                    worktree_root_name: worktree_root_name.into(),
                    skills,
                });
            }
        }
        cx.update(|cx| {
            if project.upgrade().is_none() {
                return;
            }
            let Some(observer) = cx.default_global::<SkillObservers>().0.get_mut(&id) else {
                return;
            };
            observer.worktrees = groups.iter().map(|group| group.worktree_id).collect();
            observer.errors = errors;
            let index = cx.default_global::<SkillIndex>();
            if remote {
                index.remote_global_skills.insert(id, globals);
            } else {
                index.global_skills = globals;
            }
            index.project_skills.extend(groups);
        });
    }));
    cx.default_global::<SkillObservers>().0.insert(id, observer);
}

async fn load_project_skill(
    project: &Entity<Project>,
    tree: project::WorktreeId,
    file: &ProjectSkillFile,
    source: &SkillSource,
    cx: &mut AsyncApp,
) -> Result<Skill> {
    let limit = MAX_SKILL_FILE_SIZE / 1024;
    anyhow::ensure!(
        file.size <= MAX_SKILL_FILE_SIZE as u64,
        "SKILL.md file exceeds maximum size of {limit}KB"
    );
    let buffer = project
        .update(cx, |project, cx| {
            project.open_buffer((tree, file.relative_path.clone()), cx)
        })
        .await?;
    buffer.read_with(cx, |buffer, _| {
        anyhow::ensure!(
            buffer.len() <= MAX_SKILL_FILE_SIZE,
            "SKILL.md file exceeds maximum size of {limit}KB"
        );
        parse_skill_frontmatter(&file.display_path, &buffer.text(), source.clone())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs::FakeFs;
    use gpui::TestAppContext;
    use serde_json::json;
    use settings::SettingsStore;
    use util::path;

    #[gpui::test]
    async fn index_keeps_scopes_distinct_and_rejects_invalid_skill_metadata(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
        });
        let fs = FakeFs::new(cx.executor());
        let root = Path::new(path!("/project"));
        fs.insert_tree(
            global_skills_dir().join("review"),
            json!({
                "SKILL.md": "---\nname: review\ndescription: global review\n---\nglobal body"
            }),
        )
        .await;
        fs.insert_tree(root, json!({
            ".agents": {"skills":{
                "review":{"SKILL.md": "---\nname: review\ndescription: project review\ndisable-model-invocation: true\n---\nproject body"},
                "invalid":{"SKILL.md": "missing metadata"},
                "oversized":{"SKILL.md": "a".repeat(MAX_SKILL_FILE_SIZE + 1)}
            }}
        })).await;
        let project = Project::test(fs, [root], cx).await;
        cx.update(|cx| {
            observe_skills(&project, cx);
            observe_skills(&project, cx);
        });
        cx.run_until_parked();
        cx.read(|cx| {
            let index = cx.global::<SkillIndex>();
            let [global] = index.global_skills.as_slice() else {
                panic!("expected one global skill")
            };
            let [group] = index.project_skills.as_slice() else {
                panic!("expected exactly one project")
            };
            let [local] = group.skills.as_slice() else {
                panic!("invalid and oversized files must be excluded")
            };
            assert_eq!(global.name, local.name);
            assert_eq!(global.description, "global review");
            assert_eq!(local.description, "project review");
            assert!(local.disable_model_invocation);
            assert!(!global.disable_model_invocation);
            assert!(local.embedded_body.is_none() && global.embedded_body.is_none());
            let errors = skill_load_errors(&project, cx);
            assert_eq!(errors.len(), 2);
            assert!(
                errors
                    .iter()
                    .any(|error| error.path.ends_with("invalid/SKILL.md"))
            );
            assert!(
                errors
                    .iter()
                    .any(|error| error.path.ends_with("oversized/SKILL.md")
                        && error.message.contains("maximum size"))
            );
        });
    }
}
