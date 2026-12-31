use crate::{
    Project, ProjectPath, WorktreeId, WorktreeSettings,
    refactoring::disk,
    trusted_worktrees::{TrustedWorktrees, WorktreeTrustVersion},
};
use anyhow::{Context as _, Result, anyhow, ensure};
use fs::{FileSnapshot, Fs};
use gpui::{App, AppContext as _, Context, EntityId, Task, WeakEntity};
use itertools::Itertools as _;
use serde_json::Value;
use settings::Settings as _;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
use task::DebugScenario;
use util::rel_path::RelPath;

const ACCESS: &str = "Select a trusted local project with writable run configurations.";
const CHANGED: &str = "The project or debug configuration changed. Reload the configurations.";
const BUSY: &str = "Finish editing or saving your run configurations before making this change.";
const INVALID: &str =
    "Fix invalid or duplicate fields in the run configurations file before saving.";
const DUPLICATE: &str = "A configuration already uses this name.";
const INVALID_APPLICATION: &str = "Check the Java application name and launch settings.";

#[derive(Clone)]
pub struct ApplicationFile {
    project: WeakEntity<Project>,
    access: Access,
    directories: Directories,
    present: bool,
    applications: Arc<[DebugScenario]>,
}

#[derive(Clone, PartialEq, Eq)]
struct Access {
    tree: WorktreeId,
    root: Arc<Path>,
    trust: EntityId,
    owners: Vec<(ProjectPath, EntityId, WorktreeTrustVersion)>,
}

impl Access {
    fn capture(project: &Project, tree: WorktreeId, cx: &App) -> Result<Self> {
        ensure!(
            project.is_local() && !project.is_shared() && !project.is_read_only(cx),
            "{ACCESS}"
        );
        let root = project
            .worktree_for_id(tree, cx)
            .context(ACCESS)?
            .read(cx)
            .abs_path();
        let path = root.join(paths::local_debug_file_relative_path().as_std_path());
        let trust = TrustedWorktrees::try_get_global(cx).context(ACCESS)?;
        let mut owners = Vec::new();
        // A nested module may also be visible through its enclosing project.
        // Both aliases must be writable, trusted and free of unsaved changes.
        for handle in project.worktrees(cx) {
            let worktree = handle.read(cx);
            let style = worktree.path_style();
            let Ok(relative) = style.strip_prefix(&path, worktree.abs_path().as_ref()) else {
                continue;
            };
            let location = ProjectPath {
                worktree_id: worktree.id(),
                path: RelPath::new(relative, style)
                    .map_err(|_| anyhow!(ACCESS))?
                    .into_arc(),
            };
            let grant = trust
                .read(cx)
                .worktree_trust_version(&project.worktree_store(), worktree.id(), cx)
                .context(ACCESS)?;
            let settings = WorktreeSettings::get(Some((&location).into()), cx);
            ensure!(
                worktree.is_local()
                    && worktree.is_visible()
                    && !worktree.is_single_file()
                    && project.can_modify_entry(&location, cx)
                    && !settings.is_path_excluded(&location.path)
                    && !settings.is_path_private(&location.path)
                    && !settings.is_std_path_read_only(&path)
                    && location.path.ancestors().all(|part| worktree
                        .entry_for_path(part)
                        .is_none_or(|entry| !entry.is_private)),
                "{ACCESS}"
            );
            if let Some(buffer) = project.get_open_buffer(&location, cx) {
                let buffer = buffer.read(cx);
                ensure!(!buffer.is_dirty() && !buffer.has_conflict(), "{BUSY}");
            }
            owners.push((location, handle.entity_id(), grant));
        }
        ensure!(
            owners
                .iter()
                .any(|(location, _, _)| location.worktree_id == tree
                    && location.path.as_ref() == paths::local_debug_file_relative_path()),
            "{ACCESS}"
        );
        owners.sort_unstable_by_key(|(location, _, _)| location.worktree_id);
        Ok(Self {
            tree,
            root,
            trust: trust.entity_id(),
            owners,
        })
    }

    fn paths(&self) -> impl Iterator<Item = &ProjectPath> {
        self.owners.iter().map(|(location, _, _)| location)
    }

    fn current(&self, project: &Project, cx: &App) -> Result<()> {
        ensure!(*self == Self::capture(project, self.tree, cx)?, "{CHANGED}");
        Ok(())
    }

    fn idle(&self, project: &Project, cx: &App) -> Result<()> {
        let buffers = project.buffer_store().read(cx);
        ensure!(!self.paths().any(|path| buffers.is_saving(path)), "{BUSY}");
        Ok(())
    }
}

#[derive(Clone, PartialEq, Eq)]
struct Directories {
    root: PathBuf,
    root_inode: u64,
    settings_inode: Option<u64>,
}

impl Directories {
    async fn inspect(fs: &dyn Fs, root: &Path) -> Result<Self> {
        let metadata = fs.metadata(root).await?.context(ACCESS)?;
        ensure!(
            metadata.is_dir && metadata.is_writable && !metadata.is_symlink,
            "{ACCESS}"
        );
        let canonical = fs.canonicalize(root).await?;
        let settings = root.join(paths::local_settings_folder_name());
        let settings_inode = if let Some(parent) = fs.metadata(&settings).await? {
            ensure!(
                parent.is_dir
                    && parent.is_writable
                    && !parent.is_symlink
                    && fs.canonicalize(&settings).await?
                        == canonical.join(paths::local_settings_folder_name()),
                "{ACCESS}"
            );
            Some(parent.inode)
        } else {
            // FakeFs metadata reports a dangling link as a missing directory.
            ensure!(!fs.path_exists(&settings), "{ACCESS}");
            None
        };
        Ok(Self {
            root: canonical,
            root_inode: metadata.inode,
            settings_inode,
        })
    }

    async fn read(&self, fs: &dyn Fs, root: &Path) -> Result<Option<(String, disk::Identity)>> {
        if self.settings_inode.is_none() {
            return Ok(None);
        }
        let path = root.join(paths::local_debug_file_relative_path().as_std_path());
        let contents = disk::read(fs, root, &path)
            .await
            .map_err(|_| anyhow!(ACCESS))?;
        ensure!(*self == Self::inspect(fs, root).await?, "{CHANGED}");
        Ok(contents)
    }
}

impl Project {
    pub fn load_java_applications(
        &self,
        tree: WorktreeId,
        cx: &mut Context<Self>,
    ) -> Task<Result<ApplicationFile>> {
        let access = Access::capture(self, tree, cx).and_then(|access| {
            access.idle(self, cx)?;
            Ok(access)
        });
        let fs = self.fs().clone();
        cx.spawn(async move |project, cx| {
            let access = access?;
            let root = access.root.clone();
            let (directories, present, applications) = cx
                .background_spawn(async move {
                    let directories = Directories::inspect(fs.as_ref(), &root).await?;
                    let contents = directories.read(fs.as_ref(), &root).await?;
                    let entries = parse(contents.as_ref().map_or("[]", |(text, _)| text.as_str()))?;
                    let labels = entries.iter().filter_map(label).counts();
                    let applications = entries
                        .iter()
                        .filter(|entry| {
                            label(entry).is_some_and(|name| labels.get(name) == Some(&1))
                        })
                        .filter_map(|entry| {
                            serde_json::from_value::<DebugScenario>(entry.clone()).ok()
                        })
                        .filter(valid_application)
                        .collect::<Vec<_>>();
                    anyhow::Ok((directories, contents.is_some(), applications))
                })
                .await?;
            project.read_with(cx, |project, cx| {
                access.current(project, cx)?;
                access.idle(project, cx)
            })??;
            Ok(ApplicationFile {
                project,
                access,
                directories,
                present,
                applications: applications.into(),
            })
        })
    }
}

impl ApplicationFile {
    pub fn applications(&self) -> &[DebugScenario] {
        &self.applications
    }

    pub fn save(
        &self,
        original: Option<&DebugScenario>,
        edited: DebugScenario,
        cx: &mut App,
    ) -> Task<Result<()>> {
        if !valid_application(&edited) {
            return Task::ready(Err(anyhow!(INVALID_APPLICATION)));
        }
        if original.is_some_and(|original| !self.applications.contains(original)) {
            return Task::ready(Err(anyhow!(CHANGED)));
        }
        let original = original.cloned();
        let file = self.clone();
        cx.spawn(async move |cx| {
            let (fs, lease) = file.project.read_with(cx, |project, cx| {
                file.access.current(project, cx)?;
                let lease = project
                    .buffer_store()
                    .read(cx)
                    .begin_file_change(file.access.paths().cloned().collect())?;
                ensure!(!lease.queued(), "{BUSY}");
                anyhow::Ok((project.fs().clone(), lease))
            })??;
            let root = file.access.root.clone();
            let path = root.join(paths::local_debug_file_relative_path().as_std_path());
            let (current, replacement) = cx
                .background_spawn({
                    let fs = fs.clone();
                    let root = root.clone();
                    let directories = file.directories.clone();
                    let present = file.present;
                    async move {
                        ensure!(
                            directories == Directories::inspect(fs.as_ref(), &root).await?,
                            "{CHANGED}"
                        );
                        let current = directories.read(fs.as_ref(), &root).await?;
                        ensure!(current.is_some() == present, "{CHANGED}");
                        let source = current.as_ref().map(|(text, _)| text.as_str());
                        let replacement = merge(source, original.as_ref(), &edited)?;
                        anyhow::Ok((current, replacement))
                    }
                })
                .await?;
            file.project.read_with(cx, |project, cx| {
                file.access.current(project, cx)?;
                lease.activate(project.buffer_store().read(cx))
            })??;
            if current
                .as_ref()
                .is_some_and(|(text, _)| *text == replacement)
            {
                return Ok(());
            }
            let mut directories = file.directories;
            if directories.settings_inode.is_none() {
                fs.create_dir_exclusive(&root.join(paths::local_settings_folder_name()))
                    .await?;
                directories.settings_inode = Directories::inspect(fs.as_ref(), &root)
                    .await?
                    .settings_inode;
                ensure!(directories.settings_inode.is_some(), "{CHANGED}");
            }
            // Re-read both the file identity and the parent after the asynchronous
            // JSONC edit. The checked publication below also verifies the exact bytes.
            disk::check(
                fs.as_ref(),
                &root,
                &path,
                current
                    .as_ref()
                    .map(|(text, identity)| (text.as_str(), identity)),
            )
            .await
            .map_err(|_| anyhow!(CHANGED))?;
            ensure!(
                directories == Directories::inspect(fs.as_ref(), &root).await?,
                "{CHANGED}"
            );
            file.project
                .read_with(cx, |project, cx| file.access.current(project, cx))??;
            let expected = match current {
                Some((text, _)) => FileSnapshot::Present(text.into_bytes()),
                None => FileSnapshot::Missing,
            };
            let publish = cx.background_spawn(async move {
                fs.atomic_write_checked(path, expected, replacement.into_bytes())
                    .await
                    .map_err(|_| anyhow!(CHANGED))
            });
            lease.complete_file_change(publish, None, cx).await
        })
    }
}

fn label(entry: &Value) -> Option<&str> {
    entry.get("label")?.as_str().map(str::trim)
}

fn valid_application(entry: &DebugScenario) -> bool {
    !entry.label.trim().is_empty()
        && entry.label.trim() == entry.label.as_ref()
        && !entry.label.chars().any(char::is_control)
        && super::is_application(entry)
        && super::validate_scenario(entry).is_ok()
}

fn parse(text: &str) -> Result<Vec<Value>> {
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    let rows: Vec<Value> =
        settings::parse_json_with_comments(text).map_err(|_| anyhow!(INVALID))?;
    ensure!(rows.iter().all(Value::is_object), "{INVALID}");
    Ok(rows)
}

fn apply_edit(
    text: &mut String,
    (range, replacement): (std::ops::Range<usize>, String),
) -> Result<()> {
    let replaced = text.get(range.clone()).context(INVALID)?;
    let mut content = String::new();
    // An argument list or environment map can itself contain comments. The
    // shared editor replaces such a value as a unit. Keep its notes with it,
    // skipping quoted strings such as URLs that only look like comments.
    if replaced.contains("//") || replaced.contains("/*") {
        let tokens = regex::Regex::new(r#""(?:[^"\\]|\\.)*"|//[^\r\n]*|(?s:/\*.*?\*/)"#)?;
        for token in tokens.find_iter(replaced).map(|token| token.as_str()) {
            if token.starts_with('/') {
                content.push_str(token);
                content.push('\n');
            }
        }
    }
    content.push_str(&replacement);
    if text.contains("\r\n") {
        content = content.replace("\r\n", "\n").replace('\n', "\r\n");
    }
    text.replace_range(range, &content);
    Ok(())
}

fn merge(
    source: Option<&str>,
    original: Option<&DebugScenario>,
    edited: &DebugScenario,
) -> Result<String> {
    let mut text = match source {
        Some(text) if !text.trim().is_empty() => text.to_owned(),
        _ => settings::initial_local_debug_tasks_content().into_owned(),
    };
    let mut entries = parse(&text)?;
    let index = if let Some(original) = original {
        let (index, row) = entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| label(entry) == Some(original.label.as_ref()))
            .exactly_one()
            .map_err(|_| anyhow!(CHANGED))?;
        ensure!(
            serde_json::from_value::<DebugScenario>(row.clone())
                .ok()
                .as_ref()
                == Some(original),
            "{CHANGED}"
        );
        Some(index)
    } else {
        None
    };
    ensure!(
        !entries.iter().enumerate().any(|(position, entry)| {
            Some(position) != index && label(entry) == Some(edited.label.as_ref())
        }),
        "{DUPLICATE}"
    );

    let indent = settings::infer_json_indent_size(&text);
    let edited = serde_json::to_value(edited).map_err(|_| anyhow!(INVALID_APPLICATION))?;
    if let (Some(index), Some(original)) = (index, original) {
        let entry = entries
            .get_mut(index)
            .and_then(Value::as_object_mut)
            .context(CHANGED)?;
        let before = serde_json::to_value(original).map_err(|_| anyhow!(INVALID))?;
        let before = before.as_object().context(INVALID)?;
        let after = edited.as_object().context(INVALID_APPLICATION)?;
        let removals = before.keys().filter(|key| !after.contains_key(*key));
        for key in after.keys().chain(removals) {
            let value = after.get(key);
            if before.get(key) == value {
                continue;
            }
            let change = settings::replace_top_level_array_value_in_json_text(
                &text,
                &[key],
                value,
                None,
                index,
                indent,
            );
            apply_edit(&mut text, change)?;
            match value {
                Some(value) => entry.insert(key.clone(), value.clone()),
                None => entry.remove(key),
            };
        }
    } else {
        let change = settings::append_top_level_array_value_in_json_text(&text, &edited, indent);
        apply_edit(&mut text, change)?;
        entries.push(edited);
    }
    // Check the entire result, including unrelated rows and fields the
    // application editor does not understand, before allowing publication.
    ensure!(
        text.len() as u64 <= disk::LIMIT && parse(&text)? == entries,
        "{INVALID}"
    );
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trusted_worktrees::{self, PathTrust};
    use fs::FakeFs;
    use gpui::{BorrowAppContext as _, Entity, TestAppContext};
    use serde_json::json;
    use settings::SettingsStore;
    use util::path;

    const SOURCE: &str = r#"// native
[
  // application
  {
    "adapter": "Java (JDT)",
    "label": "Shop", // display name
    "request": "launch",
    "mainClass": "shop.Main",
    "projectName": "app",
    "args": ["first"],
    "stopOnEntry": true,
  },
  /* unrelated */ {"adapter":"other","label":"Tools","request":"launch","extra":{"count":1}},
  {"adapter":"Java (JDT)","label":"Future","request":"launch","mainClass":"app.Future","future":true},
  {"adapter":"Java (JDT)","label":"Attach","request":"attach","port":5050,"projectName":"app"},
]
"#;

    fn app(name: &str) -> DebugScenario {
        super::super::scenario(
            name.to_string(),
            json!({"request":"launch","projectName":"app","mainClass":"shop.Main"}),
        )
    }

    fn path() -> PathBuf {
        Path::new(path!("/app")).join(paths::local_debug_file_relative_path().as_std_path())
    }

    struct Fixture {
        project: Entity<Project>,
        tree: WorktreeId,
        fs: Arc<FakeFs>,
    }

    impl Fixture {
        async fn new(contents: Option<&str>, cx: &mut TestAppContext) -> Self {
            cx.update(|cx| {
                let settings = SettingsStore::test(cx);
                cx.set_global(settings);
                trusted_worktrees::init(Default::default(), cx);
            });
            let fs = FakeFs::new(cx.executor());
            let root = Path::new(path!("/app"));
            fs.insert_tree(root, json!({"Main.java": ""})).await;
            if let Some(contents) = contents {
                fs.insert_tree(root, json!({".zed":{"debug.json":contents}}))
                    .await;
            }
            let project = Project::test_with_worktree_trust(fs.clone(), [root], cx).await;
            let tree = project.read_with(cx, |project, cx| {
                project
                    .visible_worktrees(cx)
                    .next()
                    .expect("tree")
                    .read(cx)
                    .id()
            });
            let fixture = Self { project, tree, fs };
            fixture.trust(true, cx);
            cx.run_until_parked();
            fixture
        }

        fn trust(&self, granted: bool, cx: &mut TestAppContext) {
            let store = self
                .project
                .read_with(cx, |project, _| project.worktree_store());
            cx.update(|cx| {
                TrustedWorktrees::try_get_global(cx)
                    .expect("trust policy")
                    .update(cx, |trust, cx| {
                        let roots = [PathTrust::Worktree(self.tree)].into_iter().collect();
                        if granted {
                            trust.trust(&store, roots, cx);
                        } else {
                            trust.restrict(store.downgrade(), roots, cx);
                        }
                    })
            });
        }

        async fn load(&self, cx: &mut TestAppContext) -> Result<ApplicationFile> {
            self.project
                .update(cx, |project, cx| {
                    project.load_java_applications(self.tree, cx)
                })
                .await
        }
    }

    #[gpui::test]
    async fn java_application_file_creates_then_reopens_only_native_settings(
        cx: &mut TestAppContext,
    ) {
        let fixture = Fixture::new(None, cx).await;
        let file = fixture.load(cx).await.expect("empty file");
        assert!(file.applications().is_empty());
        assert!(!fixture.fs.is_dir(Path::new(path!("/app/.zed"))).await);
        cx.update(|cx| file.save(None, app("One"), cx))
            .await
            .expect("first save");
        let file = fixture.load(cx).await.expect("reopen");
        assert_eq!(file.applications(), &[app("One")]);
        cx.update(|cx| file.save(None, app("Two"), cx))
            .await
            .expect("append");
        let reopened = fixture.load(cx).await.expect("reopen again");
        assert_eq!(reopened.applications(), &[app("One"), app("Two")]);
        assert!(!fixture.fs.is_dir(Path::new(path!("/app/.vscode"))).await);
    }

    #[test]
    fn java_application_file_preserves_nested_comments_and_crlf_without_copying_old_arguments() {
        let source = SOURCE
            .replace(
                r#""args": ["first"]"#,
                r#""args": [
      "demo://old", // list note
      "/* old value */"
    ],
    "env": { /* map note */ "MODE": "local" }"#,
            )
            .replace('\n', "\r\n");
        let original = parse(&source)
            .expect("JSONC")
            .into_iter()
            .next()
            .expect("application");
        let original = serde_json::from_value::<DebugScenario>(original).expect("scenario");
        let mut edited = original.clone();
        edited.config["args"] = json!(["two  words", "new"]);
        edited.config["env"] = json!({"MODE":"test"});
        let result = merge(Some(&source), Some(&original), &edited).expect("merge");
        assert_eq!(result.matches("// list note").count(), 1);
        assert_eq!(result.matches("/* map note */").count(), 1);
        assert!(!result.contains("old value"));
        assert!(!result.contains("//old"));
        assert!(!result.replace("\r\n", "").contains(['\r', '\n']));
        assert_eq!(
            parse(&result).expect("JSONC").first(),
            Some(&serde_json::to_value(edited).expect("updated"))
        );
    }

    #[gpui::test]
    async fn java_application_file_merges_external_rows_and_preserves_jsonc(
        cx: &mut TestAppContext,
    ) {
        let fixture = Fixture::new(Some(SOURCE), cx).await;
        let file = fixture.load(cx).await.expect("applications");
        assert_eq!(file.applications().len(), 1);
        let original = file.applications().first().expect("original");
        let mut edited = original.clone();
        edited.label = "Store".into();
        edited.config["mainClass"] = json!("shop.Store");
        edited.config["vmArgs"] = json!(["-ea"]);
        edited
            .config
            .as_object_mut()
            .expect("fields")
            .remove("args");
        let disk = SOURCE.replace("\"count\":1", "\"count\":2");
        fixture.fs.insert_file(path(), disk.into_bytes()).await;
        cx.update(|cx| file.save(Some(original), edited.clone(), cx))
            .await
            .expect("merge");
        let text = fixture.fs.load(&path()).await.expect("written file");
        for retained in [
            "// native",
            "// application",
            "// display name",
            "/* unrelated */",
            r#""extra":{"count":2}"#,
            r#""future":true"#,
            r#""label":"Attach""#,
        ] {
            assert!(text.contains(retained), "{retained}");
        }
        let reopened = fixture.load(cx).await.expect("reopen");
        assert_eq!(reopened.applications(), &[edited]);
    }

    #[gpui::test]
    async fn java_application_file_rejects_duplicates_forged_original_and_external_replacement(
        cx: &mut TestAppContext,
    ) {
        let fixture = Fixture::new(Some(SOURCE), cx).await;
        let file = fixture.load(cx).await.expect("load");
        let original = file.applications().first().expect("original");
        for label in ["Tools", "Future", "Shop", "Attach"] {
            assert!(
                cx.update(|cx| file.save(None, app(label), cx))
                    .await
                    .is_err()
            );
        }
        assert!(
            cx.update(|cx| file.save(Some(original), app("Tools"), cx))
                .await
                .is_err()
        );
        assert!(
            cx.update(|cx| file.save(Some(&app("Shop")), app("Other"), cx))
                .await
                .is_err()
        );
        assert_eq!(fixture.fs.load(&path()).await.expect("original"), SOURCE);
        for changed in [
            SOURCE.replace("shop.Main", "shop.Replaced"),
            SOURCE.replace("Tools", "Shop"),
            "[]".to_owned(),
        ] {
            fixture
                .fs
                .insert_file(path(), changed.as_bytes().to_vec())
                .await;
            assert!(
                cx.update(|cx| file.save(Some(original), app("New"), cx))
                    .await
                    .is_err()
            );
            assert_eq!(
                fixture.fs.load(&path()).await.expect("preserve changes"),
                changed
            );
        }
    }

    #[gpui::test]
    async fn java_application_file_rechecks_trust_after_async_reads(cx: &mut TestAppContext) {
        let fixture = Fixture::new(Some(SOURCE), cx).await;
        let file = fixture.load(cx).await.expect("load");
        let (reading, started) = futures::channel::oneshot::channel();
        let (resume, paused) = futures::channel::oneshot::channel();
        fixture.fs.before_load_bytes(
            path(),
            Box::pin(async move {
                reading.send(()).expect("notify");
                paused.await.expect("resume");
            }),
        );
        let pending = cx.update(|cx| file.save(None, app("New"), cx));
        started.await.expect("saving");
        fixture.trust(false, cx);
        assert!(fixture.load(cx).await.is_err());
        fixture.trust(true, cx);
        resume.send(()).expect("resume");
        assert!(pending.await.is_err());
        assert_eq!(fixture.fs.load(&path()).await.expect("original"), SOURCE);
    }

    #[gpui::test]
    async fn java_application_file_rejects_dirty_buffer_and_reopened_root(cx: &mut TestAppContext) {
        let mut fixture = Fixture::new(Some(SOURCE), cx).await;
        let file = fixture.load(cx).await.expect("load");
        let buffer = fixture
            .project
            .update(cx, |project, cx| {
                project.open_buffer((fixture.tree, paths::local_debug_file_relative_path()), cx)
            })
            .await
            .expect("configuration buffer");
        buffer.update(cx, |buffer, cx| {
            buffer.edit([(0..0, "// editor\n")], None, cx);
        });
        assert!(fixture.load(cx).await.is_err());
        assert!(
            cx.update(|cx| file.save(None, app("New"), cx))
                .await
                .is_err()
        );
        drop(buffer);
        let old = fixture.tree;
        let reopened = fixture
            .project
            .update(cx, |project, cx| {
                project.remove_worktree(old, cx);
                project.create_worktree(path!("/app"), true, cx)
            })
            .await
            .expect("reopened worktree");
        fixture.tree = reopened.read_with(cx, |tree, _| tree.id());
        assert_ne!(fixture.tree, old);
        fixture.trust(true, cx);
        assert!(fixture.load(cx).await.is_ok());
        assert!(
            cx.update(|cx| file.save(None, app("Other"), cx))
                .await
                .is_err()
        );
        assert_eq!(fixture.fs.load(&path()).await.expect("original"), SOURCE);
    }

    #[gpui::test]
    async fn java_application_file_rejects_linked_or_private_configuration(
        cx: &mut TestAppContext,
    ) {
        let fixture = Fixture::new(None, cx).await;
        let file = fixture.load(cx).await.expect("empty");
        let external = Path::new(path!("/outside"));
        fixture
            .fs
            .insert_tree(external, json!({"debug.json":"[]"}))
            .await;
        fixture
            .fs
            .insert_symlink(path!("/app/.zed"), external.to_owned())
            .await;
        assert!(fixture.load(cx).await.is_err());
        assert!(
            cx.update(|cx| file.save(None, app("New"), cx))
                .await
                .is_err()
        );
        assert_eq!(
            fixture
                .fs
                .load(&external.join("debug.json"))
                .await
                .expect("external"),
            "[]"
        );
    }

    #[gpui::test]
    async fn java_application_file_denies_newly_private_and_read_only_paths(
        cx: &mut TestAppContext,
    ) {
        let fixture = Fixture::new(Some(SOURCE), cx).await;
        let file = fixture.load(cx).await.expect("load");
        for restriction in ["private_files", "read_only_files"] {
            cx.update(|cx| {
                cx.update_global::<SettingsStore, _>(|settings, cx| {
                    settings
                        .set_user_settings(
                            &json!({(restriction):["**/debug.json"]}).to_string(),
                            cx,
                        )
                        .result()
                        .expect("restriction");
                })
            });
            cx.run_until_parked();
            assert!(fixture.load(cx).await.is_err(), "{restriction}");
            assert!(
                cx.update(|cx| file.save(None, app("New"), cx))
                    .await
                    .is_err()
            );
        }
        assert_eq!(fixture.fs.load(&path()).await.expect("original"), SOURCE);
    }

    #[gpui::test]
    async fn java_application_file_errors_omit_untrusted_contents(cx: &mut TestAppContext) {
        let fixture = Fixture::new(Some("[]"), cx).await;
        let file = fixture.load(cx).await.expect("empty");
        let mut invalid = app("New");
        invalid.config["args"] = json!("fixture-marker");
        let error = cx
            .update(|cx| file.save(None, invalid, cx))
            .await
            .expect_err("invalid configuration");
        assert!(!format!("{error:#}").contains("fixture-marker"));
        fixture
            .fs
            .insert_file(path(), b"[{\"label\":\"fixture-marker\"".to_vec())
            .await;
        let error = fixture.load(cx).await.err().expect("malformed file");
        assert!(!format!("{error:#}").contains("fixture-marker"));
        assert!(
            cx.update(|cx| file.save(None, app("New"), cx))
                .await
                .is_err()
        );
    }
}
