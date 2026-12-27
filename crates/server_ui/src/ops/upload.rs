use super::*;
use project::{Project, WorktreeId, WorktreeSettings};
use server_core::{
    Entry,
    transfer::{Batch, Conflict, Control, Options, Outcome, Plan},
};
use settings::Settings;
use sha2::{Digest as _, Sha256};
use std::{collections::HashMap, fmt::Write as _, path::Component};
use tempfile::TempDir;

const SOURCE: &str = "Choose a non-private file or directory in the current local project. Include the exact project root name.";
const CHANGED: &str = "Project or transfer manifest changed. Request a new upload.";
const LIMIT: &str = "Upload too large. Select a smaller build artifact.";
const MAX_ENTRIES: usize = 8192;
const MAX_BYTES: u64 = 1024 * 1024 * 1024;

pub(super) struct Source {
    tree: WorktreeId,
    pub(super) root: PathBuf,
    pub(super) path: PathBuf,
}

fn allowed_component(path: &Path) -> bool {
    !policy::private_path(path)
        && path
            .to_str()
            .is_some_and(|text| !policy::contains_credential(text))
        && path.components().all(|component| match component {
            Component::Normal(name) => name
                .to_str()
                .is_some_and(|name| !name.contains([':', '\\']) && !name.ends_with([' ', '.'])),
            Component::RootDir | Component::Prefix(_) => true,
            _ => false,
        })
}

impl Source {
    pub(super) fn resolve(project: &Project, request: &str, cx: &App) -> Result<Self> {
        let requested = Path::new(request);
        ensure!(
            !requested.has_root() && allowed_component(requested),
            SOURCE
        );
        let mut candidates = project.visible_worktrees(cx).filter_map(|tree| {
            let tree = tree.read(cx);
            let relative = requested
                .strip_prefix(tree.root_name().as_std_path())
                .ok()?;
            if tree.is_single_file() {
                return None;
            }
            let root = tree.abs_path().to_path_buf();
            Some(Self {
                tree: tree.id(),
                path: root.join(relative),
                root,
            })
        });
        let source = candidates.next().context(SOURCE)?;
        ensure!(
            candidates.next().is_none() && source.permits(project, &source.path, cx),
            SOURCE
        );
        Ok(source)
    }

    fn permits(&self, project: &Project, path: &Path, cx: &App) -> bool {
        let Some(location) = project.find_project_path(path, cx) else {
            return false;
        };
        if location.worktree_id != self.tree
            || !path.starts_with(&self.path)
            || !path.starts_with(&self.root)
            || !allowed_component(path)
            || project.absolute_path(&location, cx).as_deref() != Some(path)
        {
            return false;
        }
        let global = WorktreeSettings::get_global(cx);
        let scoped = WorktreeSettings::get(Some((&location).into()), cx);
        [global, scoped].into_iter().all(|settings| {
            !settings.is_path_private(&location.path) && !settings.is_path_excluded(&location.path)
        })
    }
}

async fn discover(
    source: &Source,
    access: &Access,
    cx: &mut AsyncApp,
) -> Result<(Vec<Entry>, usize)> {
    let local = Endpoint::local();
    let path = source.path.clone();
    let root = Tokio::spawn_result(cx, async move {
        let entry = local.stat(&path).await?.context(SOURCE)?;
        ensure!(matches!(entry.kind, Kind::File | Kind::Directory), SOURCE);
        let canonical = local.canonical(&path).await?;
        ensure!(canonical == path, SOURCE);
        Ok(entry)
    })
    .await
    .context(SOURCE)?;
    let mut files = vec![root];
    let mut skipped = 0;
    let mut cursor = 0;
    let mut size = 0u64;
    while let Some(entry) = files.get(cursor) {
        cursor += 1;
        if entry.kind == Kind::File {
            size = size.checked_add(entry.size).context(LIMIT)?;
            ensure!(size <= MAX_BYTES, LIMIT);
            continue;
        }
        let directory = entry.path.clone();
        let remaining = MAX_ENTRIES - files.len();
        let children = Tokio::spawn_result(cx, async move {
            let mut batch = Vec::new();
            Endpoint::local()
                .list_batches(&directory, |rows| {
                    batch.extend(rows);
                    batch.len() <= remaining
                })
                .await?;
            ensure!(batch.len() <= remaining, LIMIT);
            Ok(batch)
        })
        .await
        .context("Cannot inspect this project folder. Select a smaller artifact.")?;
        cx.update(|cx| {
            let workspace = access.valid(cx)?;
            let project = workspace.read(cx).project().read(cx);
            for child in children {
                let name = child.path.file_name().and_then(|name| name.to_str());
                if !matches!(child.kind, Kind::File | Kind::Directory)
                    || matches!(
                        name,
                        Some("target" | "node_modules" | ".cache" | ".idea" | ".vscode" | ".zed")
                    )
                    || !source.permits(project, &child.path, cx)
                {
                    skipped += 1;
                } else {
                    files.push(child);
                }
            }
            anyhow::Ok(())
        })?;
    }
    Ok((files, skipped))
}

struct Snapshot {
    temporary: TempDir,
    base: PathBuf,
    files: HashMap<PathBuf, (Entry, Option<String>)>,
    skipped: usize,
}

// Seal a filtered local copy before contacting the remote endpoint. In particular,
// Plan::scan may otherwise send excluded names to the server during conflict checks.
async fn snapshot(base: PathBuf, files: Vec<Entry>, mut skipped: usize) -> Result<Snapshot> {
    let temporary = tempfile::Builder::new().prefix("luma-deploy-").tempdir()?;
    let mut manifest = HashMap::new();
    let local = Endpoint::local();
    for entry in files {
        let relative = entry.path.strip_prefix(&base)?;
        let target = temporary.path().join(relative);
        if entry.kind == Kind::Directory {
            local.mkdir(&target).await?;
            manifest.insert(relative.to_path_buf(), (entry, None));
            continue;
        }
        let Some(hash) = digest(&entry, Some(&target)).await? else {
            skipped += 1;
            continue;
        };
        manifest.insert(relative.to_path_buf(), (entry, Some(hash)));
    }
    ensure!(manifest.values().any(|(_, hash)| hash.is_some()), SOURCE);
    Ok(Snapshot {
        temporary: temporary,
        base,
        files: manifest,
        skipped,
    })
}

async fn digest(entry: &Entry, copy: Option<&Path>) -> Result<Option<String>> {
    let local = Endpoint::local();
    ensure!(
        entry.kind == Kind::File && local.stat(&entry.path).await?.as_ref() == Some(entry),
        CHANGED
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if tokio::fs::symlink_metadata(&entry.path).await?.nlink() != 1 {
            return Ok(None);
        }
    }
    let input = local.open_read(&entry.path).await?;
    let output = if let Some(path) = copy {
        Some(local.open_write(path, false).await?)
    } else {
        None
    };
    let mut digest = Sha256::new();
    let mut offset = 0;
    let mut carry = Vec::new();
    let mut secret = false;
    while offset < entry.size {
        let bytes = input
            .read_at(offset, (entry.size - offset).min(32768) as usize)
            .await?;
        ensure!(!bytes.is_empty(), CHANGED);
        carry.extend_from_slice(&bytes);
        if policy::contains_credential(&String::from_utf8_lossy(&carry)) {
            secret = true;
            break;
        }
        carry.drain(..carry.len().saturating_sub(512));
        if let Some(output) = &output {
            output.write_at(offset, &bytes).await?
        }
        digest.update(&bytes);
        offset += bytes.len() as u64;
    }
    input.close().await?;
    if let Some(output) = output {
        output.close().await?;
        if secret && let Some(path) = copy {
            local.remove(path, false).await?
        }
    }
    ensure!(
        local.stat(&entry.path).await?.as_ref() == Some(entry),
        CHANGED
    );
    Ok((!secret).then(|| format!("{:x}", digest.finalize())))
}

pub(super) struct Upload {
    pub review: Review,
    pub preview: String,
    pub paths: Vec<String>,
    source: Source,
    snapshot: Arc<Snapshot>,
    plan: Arc<Plan>,
}

pub(super) async fn prepare(
    access: &Access,
    input: &SshInput,
    directory: &Path,
    cx: &mut AsyncApp,
) -> Result<Upload> {
    let request = input.local_path.as_deref().context(SOURCE)?;
    let source = cx.update(|cx| {
        let workspace = access.valid(cx)?;
        Source::resolve(workspace.read(cx).project().read(cx), request, cx)
    })?;
    let (entries, skipped) = discover(&source, access, cx).await?;
    let base = source.path.parent().context(SOURCE)?.to_path_buf();
    let name = source.path.file_name().context(SOURCE)?.to_owned();
    let snapshot = Arc::new(
        Tokio::spawn_result(cx, snapshot(base, entries, skipped))
            .await
            .context(SOURCE)?,
    );
    let destination = access.endpoint.clone();
    let folder = directory.to_path_buf();
    let replace = input.replace.unwrap_or(false);
    let staged = snapshot.temporary.path().join(name);
    let mut paths = vec![source.path.to_string_lossy().into_owned()];
    for path in snapshot.files.keys() {
        let original = snapshot.base.join(path);
        let target = directory.join(path);
        ensure!(allowed_component(&target), SOURCE);
        paths.push(original.to_string_lossy().into_owned());
        paths.push(target.to_string_lossy().into_owned());
    }
    cx.update(|cx| access.policy(&paths, None, cx))?;
    let control = Control::with_liveness(access.call.is_live());
    let plan = Tokio::spawn_result(cx, async move {
        let source = Endpoint::local();
        let root = source.stat(&staged).await?.context(CHANGED)?;
        let options = Options {
            conflict: if replace {
                Conflict::Replace
            } else {
                Conflict::Skip
            },
            ..Options::default()
        };
        ensure!(destination.canonical(&folder).await? == folder, CHANGED);
        Plan::scan(&source, vec![root], &destination, folder, options, &control).await
    })
    .await
    .context("Cannot prepare upload. Check the destination directory and connection.")?;
    let (preview, review) = preview(&snapshot, &plan, access.endpoint.home(), access.production)?;
    Ok(Upload {
        preview,
        review,
        paths,
        source,
        snapshot,
        plan: Arc::new(plan),
    })
}

fn preview(
    snapshot: &Snapshot,
    plan: &Plan,
    home: &Path,
    production: bool,
) -> Result<(String, Review)> {
    let mut review = Review::Routine;
    let mut preview = format!(
        "{} · {} B · {} {}\n",
        snapshot.base.display(),
        plan.bytes,
        snapshot.skipped,
        t("excluded")
    );
    for item in &plan.items {
        let relative = item.source.path.strip_prefix(snapshot.temporary.path())?;
        let (original, hash) = snapshot.files.get(relative).context(CHANGED)?;
        ensure!(item.target == plan.folder.join(relative), CHANGED);
        let replace = item.existing.is_some() && item.source.kind == Kind::File;
        if item.skip.is_none() {
            match policy::upload_review(home, &item.target, replace, production) {
                Review::Replace => review = Review::Replace,
                Review::Publish if review == Review::Routine => review = Review::Publish,
                _ => {}
            }
        }
        let action = if item.skip.is_some() {
            t("Skip")
        } else if replace {
            t("Replace")
        } else if item.existing.is_some() {
            t("Merge")
        } else {
            t("Add")
        };
        writeln!(
            &mut preview,
            "{action}  {} → {}  {}",
            original.path.display(),
            item.target.display(),
            hash.as_deref().unwrap_or("")
        )?;
        ensure!(preview.len() <= 2 * 1024 * 1024, LIMIT);
    }
    Ok((preview, review))
}

impl Snapshot {
    async fn verify(&self) -> Result<()> {
        let local = Endpoint::local();
        for (relative, (entry, hash)) in &self.files {
            ensure!(
                local.stat(&entry.path).await?.as_ref() == Some(entry),
                CHANGED
            );
            if hash.is_some() {
                let staged = local
                    .stat(&self.temporary.path().join(relative))
                    .await?
                    .context(CHANGED)?;
                ensure!(
                    digest(entry, None).await? == *hash && digest(&staged, None).await? == *hash,
                    CHANGED
                );
            }
        }
        Ok(())
    }
}

impl Upload {
    pub async fn recheck(&self, access: &Access, cx: &mut AsyncApp) -> Result<()> {
        let snapshot = self.snapshot.clone();
        Tokio::spawn_result(cx, async move { snapshot.verify().await })
            .await
            .context("stale")?;
        cx.update(|cx| {
            let workspace = access.valid(cx)?;
            let project = workspace.read(cx).project().read(cx);
            ensure!(
                self.snapshot
                    .files
                    .values()
                    .all(|(entry, _)| self.source.permits(project, &entry.path, cx)),
                CHANGED
            );
            Ok(())
        })
    }

    pub fn start(
        self,
        destination: Endpoint,
        live: Arc<dyn Fn() -> bool + Send + Sync>,
        cx: &App,
    ) -> Task<Result<String>> {
        let control = Arc::new(Control::with_liveness(live));
        struct Cancel(Arc<Control>);
        impl Drop for Cancel {
            fn drop(&mut self) {
                self.0.cancel();
            }
        }
        let cancel = Cancel(control.clone());
        // Keep the worker alive long enough to clean its own unpublished partials on cancellation.
        let (sender, receiver) = futures::channel::oneshot::channel();
        Tokio::spawn_result(cx, async move {
            let result = self.transfer(destination, &control).await;
            sender.send(result).ok();
            Ok(())
        })
        .detach_and_log_err(cx);
        cx.background_spawn(async move {
            let _cancel = cancel;
            receiver
                .await
                .context(INTERRUPTED)?
                .context("Upload interrupted. Verify remote state before retrying.")
        })
    }

    async fn transfer(self, destination: Endpoint, control: &Control) -> Result<String> {
        let mut batch = Batch::new(self.plan);
        batch
            .run(&Endpoint::local(), &destination, None, control)
            .await?;
        let mut written = 0;
        let mut skipped = self.snapshot.skipped;
        let mut failed = 0;
        let mut permissions_unconfirmed = 0;
        let mut temporary_files = 0;
        for result in batch.results {
            permissions_unconfirmed += usize::from(result.permissions_unconfirmed());
            temporary_files += result.temporary_count();
            match result.outcome {
                Outcome::Written | Outcome::Verified => written += 1,
                Outcome::Skipped(_) => skipped += 1,
                _ => failed += 1,
            }
        }
        Ok(json!({
            "written": written,
            "skipped_or_excluded": skipped,
            "failed_or_unknown": failed,
            "permissions_unconfirmed": permissions_unconfirmed,
            "temporary_files": temporary_files,
            "verify_before_retry": failed > 0 || permissions_unconfirmed > 0 || temporary_files > 0,
        })
        .to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, UpdateGlobal as _};
    use settings::SettingsStore;
    use util::path;

    #[gpui::test]
    async fn source_requires_exact_worktree_and_checks_global_and_local_privacy(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.project.worktree.private_files =
                        Some(vec!["**/personal.txt".to_owned()].into());
                });
            });
        });
        let files = fs::FakeFs::new(cx.executor());
        files
            .insert_tree(
                path!("/site"),
                json!({
                    ".zed":{"settings.json":r#"{"private_files":["**/internal.txt"]}"#},
                    "dist":{"index.html":"ok","internal.txt":"private","personal.txt":"personal"}
                }),
            )
            .await;
        let project = Project::test(files, [path!("/site").as_ref()], cx).await;
        project.read_with(cx, |project, cx| {
            for denied in [
                "/outside/file",
                "other",
                "site/../other",
                "site/.git/config",
                "site/.env.local",
                "site/.ssh/secret",
                "site/dist/internal.txt",
                "site/dist/personal.txt",
            ] {
                assert!(Source::resolve(project, denied, cx).is_err(), "{denied}");
            }
            let source = Source::resolve(project, "site/dist", cx).expect("worktree");
            assert!(source.permits(project, &source.path.join("index.html"), cx));
            assert!(!source.permits(project, &source.root.join("outside.txt"), cx));
        });
    }

    #[tokio::test]
    async fn project_upload_uses_sealed_manifest_skips_secrets_and_protects_replacements()
    -> Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let folder = root.join("dist");
        let destination = root.join("destination");
        std::fs::create_dir(&folder)?;
        std::fs::create_dir(&destination)?;
        let html = folder.join("index.html");
        std::fs::write(&html, b"release")?;
        std::fs::write(folder.join("settings.txt"), b"password=synthetic")?;
        let local = Endpoint::local();
        let mut entries = vec![local.stat(&folder).await?.context("test folder")?];
        entries.extend(local.list(&folder).await?);
        let snapshot = snapshot(root.clone(), entries, 0).await?;
        assert_eq!(snapshot.skipped, 1);
        let staged = snapshot.temporary.path().join("dist");
        assert!(!staged.join("settings.txt").exists());
        let entry = local.stat(&staged).await?.context("snapshot")?;
        let control = Control::default();
        let plan = Plan::scan(
            &local,
            vec![entry.clone()],
            &local,
            destination.clone(),
            Options::default(),
            &control,
        )
        .await?;
        let (text, review) = preview(&snapshot, &plan, &destination, false)?;
        assert_eq!(
            review,
            if destination.starts_with("/tmp") {
                Review::Routine
            } else {
                Review::Publish
            }
        );
        assert_eq!(
            preview(&snapshot, &plan, &destination, true)?.1,
            Review::Publish
        );
        assert!(text.contains("index.html") && !text.contains("settings.txt"));
        let mut batch = Batch::new(Arc::new(plan));
        batch.run(&local, &local, None, &control).await?;
        let published = destination.join("dist/index.html");
        assert_eq!(std::fs::read(&published)?, b"release");
        assert!(!destination.join("dist/settings.txt").exists());
        std::fs::write(&published, b"existing")?;
        let plan = Plan::scan(
            &local,
            vec![entry],
            &local,
            destination.clone(),
            Options {
                conflict: Conflict::Replace,
                ..Options::default()
            },
            &control,
        )
        .await?;
        assert_eq!(
            preview(&snapshot, &plan, &destination, false)?.1,
            Review::Replace
        );
        snapshot.verify().await?;
        std::fs::write(staged.join("index.html"), b"altered")?;
        assert!(snapshot.verify().await.is_err(), "changed staging file");
        std::fs::write(staged.join("index.html"), b"release")?;
        std::fs::write(&html, b"changed")?;
        assert!(snapshot.verify().await.is_err(), "changed project file");
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn source_links_are_never_followed() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let original = root.join("fake.txt");
        let link = root.join("link.txt");
        std::fs::write(&original, b"test")?;
        std::os::unix::fs::symlink(&original, &link)?;
        let local = Endpoint::local();
        let symlink = local.stat(&link).await?.context("link")?;
        assert!(digest(&symlink, None).await.is_err());
        std::fs::hard_link(&original, root.join("another.txt"))?;
        let file = local.stat(&original).await?.context("file")?;
        assert_eq!(digest(&file, None).await?, None);
        Ok(())
    }
}
