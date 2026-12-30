use crate::{Project, ProjectPath, WorktreeId, WorktreeSettings};
use anyhow::{Context as _, Result, ensure};
use gpui::App;
use settings::{Settings as _, SettingsLocation, SettingsStore};
use std::path::{Path, PathBuf};
use util::rel_path::RelPath;

pub(crate) fn read_only(tree: WorktreeId, path: &RelPath, cx: &App) -> bool {
    // The directory's parent governs the directory itself. A nested override
    // may replace an inherited file glob, but cannot unlock its enclosing folder.
    let Some(parent) = path.parent() else {
        return false;
    };
    WorktreeSettings::get(
        Some(SettingsLocation {
            worktree_id: tree,
            path: parent,
        }),
        cx,
    )
    .is_path_read_only(path)
}

fn within(path: &Path, directory: &Path, case_sensitive: bool) -> bool {
    if case_sensitive {
        return path.starts_with(directory);
    }
    let mut components = path.components();
    directory.components().all(|part| {
        components
            .next()
            .is_some_and(|item| item.as_os_str().eq_ignore_ascii_case(part.as_os_str()))
    })
}

impl Project {
    fn affects_generated_root(
        &self,
        tree: WorktreeId,
        cx: &App,
        affected: impl Fn(&Path) -> bool,
    ) -> bool {
        self.generated_java_directories().any(&affected)
            || super::jvm::current_maven_generated(self, tree, cx, affected)
    }

    /// Checks a single entry or prospective destination without scanning its children.
    /// Scan visibility and Git ignore rules do not grant or deny write access.
    pub fn can_modify_entry(&self, path: &ProjectPath, cx: &App) -> bool {
        if self.is_read_only(cx) {
            return false;
        }
        let Some(handle) = self.worktree_for_id(path.worktree_id, cx) else {
            return false;
        };
        let tree = handle.read(cx);
        let Some(local) = tree.as_local() else {
            return true;
        };
        if self
            .get_open_buffer(path, cx)
            .is_some_and(|buffer| buffer.read(cx).read_only())
        {
            return false;
        }
        if path.path.is_empty()
            && tree.is_single_file()
            && WorktreeSettings::get(Some(path.into()), cx)
                .is_std_path_read_only(tree.root_name().as_std_path())
        {
            return false;
        }
        if path.path.ancestors().any(|part| {
            read_only(path.worktree_id, part, cx)
                || tree.entry_for_path(part).is_some_and(|entry| {
                    entry.is_external || entry.canonical_path.is_some() || entry.is_fifo
                })
        }) {
            return false;
        }
        let absolute = tree.absolutize(&path.path);
        !self.affects_generated_root(path.worktree_id, cx, |root| {
            within(&absolute, root, local.fs_is_case_sensitive())
        })
    }

    /// A directory transfer writes the source subtree at its new location. A
    /// removal affects the same subtree in place. Creating a sibling does neither.
    pub(crate) fn check_entry_write(
        &self,
        target: &ProjectPath,
        contents_of: Option<&ProjectPath>,
        cx: &App,
    ) -> Result<()> {
        if !self.is_local() {
            return Ok(());
        }
        let target_tree = self
            .worktree_for_id(target.worktree_id, cx)
            .context("no such worktree")?;
        let denied = i18n::t("Read-only");
        ensure!(self.can_modify_entry(target, cx), "{denied}");
        let Some(source) = contents_of.filter(|source| {
            self.entry_for_path(source, cx)
                .is_some_and(|entry| entry.is_dir())
        }) else {
            return Ok(());
        };
        let tree = target_tree.read(cx);
        let absolute = tree.absolutize(&target.path);
        let case_sensitive = tree
            .as_local()
            .is_none_or(|local| local.fs_is_case_sensitive());
        ensure!(
            !self.affects_generated_root(target.worktree_id, cx, |root| within(
                root,
                &absolute,
                case_sensitive
            )),
            "{denied}"
        );
        ensure!(
            !self.buffer_store.read(cx).buffers().any(|buffer| {
                let buffer = buffer.read(cx);
                buffer.read_only()
                    && buffer.file().is_some_and(|file| {
                        ProjectPath::from_file(file.as_ref(), cx).starts_with(target)
                    })
            }),
            "{denied}"
        );

        // Most projects have no read-only patterns. Keep moving a large folder
        // independent of its entry count in that case.
        let has_rules =
            |settings: &WorktreeSettings| settings.read_only_files.sources().next().is_some();
        if !has_rules(WorktreeSettings::get_global(cx))
            && !cx
                .global::<SettingsStore>()
                .get_all_locals::<WorktreeSettings>()
                .into_iter()
                .any(|(id, _, settings)| id == target.worktree_id && has_rules(settings))
        {
            return Ok(());
        }
        let source_tree = self
            .worktree_for_id(source.worktree_id, cx)
            .context("no such worktree")?;
        for entry in source_tree
            .read(cx)
            .traverse_from_path(true, true, true, &source.path)
            .skip(1)
            .take_while(|entry| entry.path.starts_with(&source.path))
        {
            let projected;
            let path = if target == source {
                entry.path.as_ref()
            } else {
                let suffix = entry.path.strip_prefix(&source.path).ok().context(denied)?;
                projected = target.path.join(suffix);
                projected.as_ref()
            };
            ensure!(!read_only(target.worktree_id, path, cx), "{denied}");
        }
        Ok(())
    }

    pub(crate) fn checked_rename_target(
        &self,
        source: &ProjectPath,
        destination: &ProjectPath,
        cx: &App,
    ) -> Result<PathBuf> {
        self.check_entry_write(source, Some(source), cx)?;
        let target_id = destination.worktree_id;
        let handle = self
            .worktree_for_id(target_id, cx)
            .context("no such worktree")?;
        let tree = handle.read(cx);
        if source.path.is_empty() && target_id == source.worktree_id {
            // A root is renamed next to itself, never into a similarly named child.
            let root = tree.abs_path();
            let parent = root
                .parent()
                .with_context(|| format!("no parent for path {root:?}"))?;
            ensure!(
                !destination
                    .path
                    .ancestors()
                    .any(|path| read_only(target_id, path, cx)),
                "{}",
                i18n::t("Read-only")
            );
            return Ok(parent.join(destination.path.as_std_path()));
        }
        self.check_entry_write(destination, Some(source), cx)?;
        Ok(tree.absolutize(&destination.path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ProjectEntryId;
    use fs::{FakeFs, Fs as _};
    use futures::StreamExt as _;
    use gpui::{BorrowAppContext as _, Entity, TestAppContext};
    use language::FakeLspAdapter;
    use serde_json::{Value, json};
    use settings::{LocalSettingsKind, LocalSettingsPath};
    use std::{sync::Arc, time::Duration};
    use util::path;

    async fn setup(
        files: Value,
        cx: &mut TestAppContext,
    ) -> (Entity<Project>, WorktreeId, Arc<FakeFs>) {
        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
            release_channel::init(semver::Version::new(0, 0, 0), cx);
        });
        let root = Path::new(path!("/workspace"));
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(root, files).await;
        let project = Project::test(fs.clone(), [root], cx).await;
        let tree = project.read_with(cx, |project, cx| {
            project
                .worktrees(cx)
                .next()
                .expect("one worktree")
                .read(cx)
                .id()
        });
        (project, tree, fs)
    }

    fn location(tree: WorktreeId, path: &str) -> ProjectPath {
        (tree, RelPath::from_unix_str(path).expect("fixture path")).into()
    }

    fn entry(project: &Project, tree: WorktreeId, path: &str, cx: &App) -> ProjectEntryId {
        project
            .entry_for_path(&location(tree, path), cx)
            .expect("fixture entry")
            .id
    }

    fn read_only(globs: &[&str], cx: &mut TestAppContext) {
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store
                    .set_user_settings(&json!({"read_only_files":globs}).to_string(), cx)
                    .result()
                    .expect("global settings");
            });
        });
    }

    #[gpui::test]
    async fn denied_operations_leave_files_and_selection_events_unchanged(cx: &mut TestAppContext) {
        let (project,tree,fs) = setup(json!({
            "create.lock":"keep","delete.lock":"keep","trash.lock":"keep","rename.lock":"keep","source":"source"
        }), cx).await;
        read_only(&["**/*.lock"], cx);
        let before = fs.paths(true);
        let mut events = cx.events(&project);
        let created = project
            .update(cx, |project, cx| {
                project.create_entry(location(tree, "create.lock"), false, cx)
            })
            .await;
        let copied = project
            .update(cx, |project, cx| {
                project.copy_entry(
                    entry(project, tree, "source", cx),
                    location(tree, "copy.lock"),
                    cx,
                )
            })
            .await;
        let moved_in = project
            .update(cx, |project, cx| {
                project.rename_entry(
                    entry(project, tree, "source", cx),
                    location(tree, "moved.lock"),
                    cx,
                )
            })
            .await;
        let moved_out = project
            .update(cx, |project, cx| {
                project.rename_entry(
                    entry(project, tree, "rename.lock", cx),
                    location(tree, "outside"),
                    cx,
                )
            })
            .await;
        let trashed = project
            .update(cx, |project, cx| {
                project.trash_file(location(tree, "trash.lock"), cx)
            })
            .expect("existing entry")
            .await;
        let deleted = project
            .update(cx, |project, cx| {
                project.delete_file(location(tree, "delete.lock"), cx)
            })
            .expect("existing entry")
            .await;
        assert_eq!(
            [
                created.is_err(),
                copied.is_err(),
                moved_in.is_err(),
                moved_out.is_err(),
                trashed.is_err(),
                deleted.is_err()
            ],
            [true; 6]
        );
        assert_eq!(fs.paths(true), before);
        assert_eq!(
            fs.load(path!("/workspace/create.lock").as_ref())
                .await
                .expect("unchanged file"),
            "keep"
        );
        while let Ok(event) = events.try_recv() {
            assert!(!matches!(
                event,
                crate::Event::DeletedEntry(..) | crate::Event::EntryRenamed { .. }
            ));
        }
    }

    #[gpui::test]
    async fn scope_rules_cover_ancestors_new_names_and_loaded_descendants(cx: &mut TestAppContext) {
        let files = json!({
            "nested":{"fixed":{"inner":{}},"source":{"data.lock":"keep"},"copy":{"guarded.txt":"data"}},
            "plain":{"data.lock":"original"}
        });
        let (project, tree, fs) = setup(files, cx).await;
        read_only(&["**/*.lock", "**/fixed"], cx);
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store
                    .set_local_settings(
                        tree,
                        LocalSettingsPath::InWorktree(location(tree, "nested").path),
                        LocalSettingsKind::Settings,
                        Some(r#"{"read_only_files":["...","**/*.local","nested/target/guarded.txt"]}"#),
                        cx,
                    )
                    .expect("directory settings");
            });
        });
        project.read_with(cx, |project, cx| {
            for name in [
                "nested/fixed/inner/new",
                "nested/new.local",
                "nested/new.lock",
            ] {
                assert!(
                    !project.can_modify_entry(&location(tree, name), cx),
                    "{name}"
                );
            }
            for name in ["plain/new.local", "nested/new", "nested/.config/new.txt"] {
                assert!(
                    project.can_modify_entry(&location(tree, name), cx),
                    "{name}"
                );
            }
        });
        let before = fs.paths(true);
        let removed = project
            .update(cx, |project, cx| {
                project.delete_file(location(tree, "nested/source"), cx)
            })
            .expect("existing entry")
            .await;
        let copied = project
            .update(cx, |project, cx| {
                project.copy_entry(
                    entry(project, tree, "nested/copy", cx),
                    location(tree, "nested/target"),
                    cx,
                )
            })
            .await;
        assert!(removed.is_err() && copied.is_err());
        assert_eq!(fs.paths(true), before);
        project
            .update(cx, |project, cx| {
                project.copy_entry(
                    entry(project, tree, "plain/data.lock", cx),
                    location(tree, "plain/new.local"),
                    cx,
                )
            })
            .await
            .expect("copying a read-only source does not modify it");
        project
            .update(cx, |project, cx| {
                project.create_entry(location(tree, "nested/.config/new.txt"), false, cx)
            })
            .await
            .expect("ordinary nested dotfile");
        assert!(
            fs.is_file(path!("/workspace/nested/.config/new.txt").as_ref())
                .await
        );
    }

    #[gpui::test]
    async fn replacing_an_inherited_glob_does_not_unlock_an_enclosing_directory(
        cx: &mut TestAppContext,
    ) {
        let (project, tree, fs) = setup(json!({"open":{},"fixed":{"inner":{}}}), cx).await;
        read_only(&["**/*.lock", "**/fixed"], cx);
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                for path in ["open", "fixed/inner"] {
                    store
                        .set_local_settings(
                            tree,
                            LocalSettingsPath::InWorktree(location(tree, path).path),
                            LocalSettingsKind::Settings,
                            Some(r#"{"read_only_files":["**/*.local"]}"#),
                            cx,
                        )
                        .expect("replace inherited settings");
                }
            });
        });
        project
            .update(cx, |project, cx| {
                project.create_entry(location(tree, "open/new.lock"), false, cx)
            })
            .await
            .expect("overridden pattern");
        assert!(fs.is_file(path!("/workspace/open/new.lock").as_ref()).await);
        project.read_with(cx, |project, cx| {
            for path in [
                "open/new.local",
                "fixed/inner/new.lock",
                "fixed/inner/new.txt",
                "outer.lock",
            ] {
                assert!(
                    !project.can_modify_entry(&location(tree, path), cx),
                    "{path}"
                );
            }
        });
    }

    fn attach_jdt(
        project: &Entity<Project>,
        tree: WorktreeId,
        cx: &mut TestAppContext,
    ) -> (Arc<lsp::LanguageServer>, lsp::FakeLanguageServer) {
        let (client, server) = lsp::FakeLanguageServer::new(
            lsp::LanguageServerId(1),
            lsp::LanguageServerBinary {
                path: "jdtls".into(),
                arguments: Vec::new(),
                env: None,
            },
            "jdtls".to_owned(),
            Default::default(),
            &mut cx.to_async(),
        );
        let root = Path::new(path!("/workspace"));
        let directory = root.join("out/processor");
        server.set_request_handler::<lsp::request::ExecuteCommand,_,_>(move |request,_| {
            let response = match request.command.as_str() {
                "java.project.getAll" => json!([url::Url::from_directory_path(root).expect("workspace URL")]),
                "java.project.listSourcePaths" => json!({"status":true,"data":[{"path":directory,"projectName":"app"}]}),
                "java.project.getSettings" => json!({
                    "org.eclipse.jdt.ls.core.natureIds":["org.eclipse.jdt.core.javanature"],
                    "org.eclipse.jdt.ls.core.classpathEntries":[{"kind":3,"path":directory,"attributes":{"m2e-apt":"true"}}]
                }),
                unexpected => panic!("unexpected command {unexpected}"),
            };
            async move { Ok(Some(response)) }
        });
        let client = Arc::new(client);
        project.update(cx, |project, cx| {
            project.attach_java_project(tree, client.clone(), cx)
        });
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(500));
        cx.run_until_parked();
        (client, server)
    }

    #[gpui::test]
    async fn a_generated_root_is_protected_for_every_file_type_and_only_after_import(
        cx: &mut TestAppContext,
    ) {
        let (project, tree, fs) = setup(
            json!({
                "out":{"processor":{"asset.txt":"keep"}},"generated-sources":{}
            }),
            cx,
        )
        .await;
        let root = Path::new(path!("/workspace"));
        let output = location(tree, "out/processor");
        assert!(project.read_with(cx, |project, cx| project.can_modify_entry(&output, cx)));
        let (_client, _server) = attach_jdt(&project, tree, cx);
        project.read_with(cx, |project, cx| {
            assert!(
                project
                    .generated_java_directories()
                    .any(|path| path == root.join("out/processor"))
            );
            assert!(!project.can_modify_entry(&output, cx));
            assert!(!project.can_modify_entry(&location(tree, "out/processor/asset.txt"), cx));
            assert!(project.can_modify_entry(&location(tree, "out/ordinary"), cx));
        });
        let created = project
            .update(cx, |project, cx| {
                project.create_entry(location(tree, "out/processor/new"), true, cx)
            })
            .await;
        let deleted = project
            .update(cx, |project, cx| {
                project.delete_file(location(tree, "out"), cx)
            })
            .expect("existing directory")
            .await;
        assert!(created.is_err() && deleted.is_err());
        assert!(fs.is_file(&root.join("out/processor/asset.txt")).await);
        project
            .update(cx, |project, cx| {
                project.create_entry(location(tree, "generated-sources/ordinary"), false, cx)
            })
            .await
            .expect("a directory name cannot establish generation");
    }

    #[gpui::test]
    async fn current_maven_output_without_jdt_is_protected_but_stale_reports_are_not_authority(
        cx: &mut TestAppContext,
    ) {
        use crate::trusted_worktrees::{self, PathTrust, TrustedWorktrees};
        let (project, tree, fs) = setup(
            json!({
                "pom.xml":"", "src":{"main":{"java":{}}},"out":{"derived":{"keep.txt":"keep"}}
            }),
            cx,
        )
        .await;
        cx.update(|cx| {
            trusted_worktrees::init(Default::default(), cx);
            let store = project.read(cx).worktree_store();
            TrustedWorktrees::try_get_global(cx)
                .expect("trust")
                .update(cx, |trust, cx| {
                    trust.trust(
                        &store,
                        [PathTrust::Worktree(tree)].into_iter().collect(),
                        cx,
                    );
                });
        });
        let root = Path::new(path!("/workspace"));
        let target = location(tree, "out/derived/new");
        let maven = project.update(cx, |project, cx| project.maven(cx));
        let (client, _server) = attach_jdt(&project, tree, cx);
        let base = root.display();
        let effective = format!(
            r#"<project><groupId>example</groupId><artifactId>app</artifactId><version>1</version>
            <build><sourceDirectory>{base}/src/main/java</sourceDirectory>
            <plugins><plugin><artifactId>maven-compiler-plugin</artifactId><version>3.14.1</version>
            <configuration><generatedSourcesDirectory>{base}/out/derived</generatedSourcesDirectory></configuration>
            </plugin></plugins></build></project>"#
        );
        project.update(cx, |project, cx| {
            assert!(project.can_modify_entry(&target, cx));
            project
                .apply_processing_fixture(tree, &effective, cx)
                .expect("effective POM");
            project.java_projects.remove_server(client.server_id());
            project.sync_generated_java(cx);
        });
        cx.run_until_parked();
        project.read_with(cx, |project, cx| {
            assert!(project.java_project(tree).is_none());
            assert!(project.generated_java_directories().next().is_none());
            let imported = super::super::jvm::Imports::capture(project, tree, cx);
            assert!(imported.modules().iter().any(|module| {
                module
                    .roots
                    .iter()
                    .any(|source| source.generated && source.directory == root.join("out/derived"))
            }));
            assert!(!project.can_modify_entry(&target, cx));
            assert!(project.can_modify_entry(&location(tree, "out/ordinary"), cx));
        });
        assert!(
            project
                .update(cx, |project, cx| project.create_entry(
                    target.clone(),
                    false,
                    cx
                ))
                .await
                .is_err()
        );
        assert!(
            project
                .update(cx, |project, cx| project
                    .delete_file(location(tree, "out"), cx))
                .expect("folder")
                .await
                .is_err()
        );
        assert!(fs.is_file(&root.join("out/derived/keep.txt")).await);
        maven.update(cx, |store, cx| store.fail_processing_fixture(root, cx));
        cx.run_until_parked();
        assert!(project.read_with(cx, |project, cx| project.can_modify_entry(&target, cx)));
    }

    #[gpui::test]
    async fn rename_rechecks_the_target_after_a_pending_language_server_reply(
        cx: &mut TestAppContext,
    ) {
        let (project, tree, fs) =
            setup(json!({"before.rs":"original","usage.rs":"before","closed.rs":"before","other.txt":"untouched","taken.rs":"occupied"}), cx).await;
        let languages = project.read_with(cx, |project, _| project.languages().clone());
        languages.add(language::rust_lang());
        let mut servers = languages.register_fake_lsp(
            "Rust",
            FakeLspAdapter {
                capabilities: lsp::ServerCapabilities {
                    workspace: Some(lsp::WorkspaceServerCapabilities {
                        workspace_folders: None,
                        file_operations: Some(lsp::WorkspaceFileOperationsServerCapabilities {
                            will_rename: Some(lsp::FileOperationRegistrationOptions {
                                filters: vec![lsp::FileOperationFilter {
                                    scheme: Some("file".into()),
                                    pattern: lsp::FileOperationPattern {
                                        glob: "**/*.rs".into(),
                                        matches: Some(lsp::FileOperationPatternKind::File),
                                        options: None,
                                    },
                                }],
                            }),
                            ..Default::default()
                        }),
                    }),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let _buffer = project
            .update(cx, |project, cx| {
                project.open_local_buffer_with_lsp(path!("/workspace/before.rs"), cx)
            })
            .await
            .expect("Rust buffer");
        let server = servers.next().await.expect("fake language server");
        let usage = project
            .update(cx, |project, cx| {
                project.open_local_buffer(path!("/workspace/usage.rs"), cx)
            })
            .await
            .expect("usage buffer");
        usage.update(cx, |buffer, cx| {
            buffer.edit([(6..6, "!")], None, cx);
            buffer.undo(cx).expect("seed redo history");
        });
        let state = |cx: &mut TestAppContext| {
            usage.read_with(cx, |buffer, _| {
                (
                    buffer.text(),
                    buffer.is_dirty(),
                    buffer.version(),
                    buffer.peek_undo_stack().map(|step| step.transaction_id()),
                    buffer.peek_redo_stack().map(|step| step.transaction_id()),
                )
            })
        };
        let before = state(cx);
        assert!(!before.1 && before.4.is_some());
        cx.run_until_parked();
        let (requested, request) = async_channel::bounded(1);
        let (release, reply) = async_channel::bounded::<&'static str>(1);
        server.set_request_handler::<lsp::WillRenameFiles, _, _>(move |_, _| {
            let requested = requested.clone();
            let reply = reply.clone();
            async move {
                requested.send(()).await?;
                let name = reply.recv().await?;
                let usage = lsp::Uri::from_file_path(Path::new(path!("/workspace")).join(name))
                    .expect("usage URI");
                Ok(Some(lsp::WorkspaceEdit {
                    changes: Some(
                        [(
                            usage,
                            vec![lsp::TextEdit {
                                range: lsp::Range::new(
                                    lsp::Position::new(0, 0),
                                    lsp::Position::new(0, 6),
                                ),
                                new_text: "after".into(),
                            }],
                        )]
                        .into_iter()
                        .collect(),
                    ),
                    ..Default::default()
                }))
            }
        });
        let start = |target: &str, cx: &mut TestAppContext| {
            project.update(cx, |project, cx| {
                project.rename_entry(
                    entry(project, tree, "before.rs", cx),
                    location(tree, target),
                    cx,
                )
            })
        };
        let rename = start("after.rs", cx);
        request.recv().await.expect("pending rename");
        fs.insert_file(
            path!("/workspace/closed.rs"),
            b"different document".to_vec(),
        )
        .await;
        cx.run_until_parked();
        release
            .send("closed.rs")
            .await
            .expect("late unversioned edit");
        assert!(
            rename.await.is_err(),
            "must not edit a replacement that has never been opened"
        );
        assert!(project.read_with(cx, |project, cx| {
            project
                .get_open_buffer(&location(tree, "closed.rs"), cx)
                .is_none()
        }));
        assert_eq!(
            fs.load(path!("/workspace/closed.rs").as_ref())
                .await
                .expect("new file"),
            "different document"
        );
        assert!(fs.is_file(path!("/workspace/before.rs").as_ref()).await);

        for locked in ["**/after.rs", "**/usage.rs", "**/before.rs"] {
            let rename = start("after.rs", cx);
            request.recv().await.expect("pending rename");
            read_only(&[locked], cx);
            release
                .send("usage.rs")
                .await
                .expect("finish rename request");
            assert!(rename.await.is_err(), "{locked}");
            assert_eq!(state(cx), before, "{locked}");
            assert!(fs.is_file(path!("/workspace/before.rs").as_ref()).await);
            assert!(!fs.is_file(path!("/workspace/after.rs").as_ref()).await);
            read_only(&[], cx);
        }

        let rename = start("after.rs", cx);
        request.recv().await.expect("pending rename");
        usage.update(cx, |buffer, cx| buffer.edit([(0..6, "manual")], None, cx));
        let manual = state(cx);
        release
            .send("usage.rs")
            .await
            .expect("finish rename request");
        assert!(rename.await.is_err());
        assert_eq!(state(cx), manual);
        usage.update(cx, |buffer, cx| {
            buffer.undo(cx).expect("undo manual change")
        });

        let rename = start("taken.rs", cx);
        request.recv().await.expect("pending rename");
        release
            .send("usage.rs")
            .await
            .expect("finish rename request");
        assert!(rename.await.is_err());
        assert_eq!(state(cx).0, "before");
        assert!(!state(cx).1);

        let rename = start("after.rs", cx);
        request.recv().await.expect("pending rename");
        let other = project
            .update(cx, |project, cx| {
                project.open_local_buffer(path!("/workspace/other.txt"), cx)
            })
            .await
            .expect("unrelated buffer");
        other.update(cx, |buffer, cx| buffer.set_text("unrelated", cx));
        release
            .send("usage.rs")
            .await
            .expect("finish rename request");
        rename.await.expect("unrelated edits do not block a rename");
        assert_eq!(state(cx).0, "after");
        assert!(state(cx).1);
        assert_eq!(other.read_with(cx, |buffer, _| buffer.text()), "unrelated");
        assert!(fs.is_file(path!("/workspace/after.rs").as_ref()).await);

        let pending = project.update(cx, |project, cx| {
            project.rename_entry(
                entry(project, tree, "after.rs", cx),
                location(tree, "cancelled.rs"),
                cx,
            )
        });
        request.recv().await.expect("pending cancellation");
        let unchanged = state(cx);
        drop(pending);
        cx.run_until_parked();
        release.send("usage.rs").await.expect("late reply");
        cx.run_until_parked();
        assert_eq!(state(cx), unchanged);
        assert!(fs.is_file(path!("/workspace/after.rs").as_ref()).await);
        assert!(!fs.is_file(path!("/workspace/cancelled.rs").as_ref()).await);
    }
}
