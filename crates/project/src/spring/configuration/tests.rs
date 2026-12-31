use super::*;
#[cfg(target_os = "macos")]
#[gpui::test]
#[ignore = "Requires the isolated Spring Guides reactor with real Spring Tools and JDT LS"]
async fn live_configuration(cx: &mut gpui::TestAppContext) {
    live(cx).await.expect("Spring configuration integration");
}

#[cfg(target_os = "macos")]
async fn live(cx: &mut gpui::TestAppContext) -> Result<()> {
    cx.executor().allow_parking();
    let folder =
        PathBuf::from(std::env::var_os("LUMA_T13_REAL").context("Isolated test required")?);
    ensure!(
        folder
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with("luma-t13-live-"))
            && paths::home_dir() == &folder.join("home"),
        "Test home is not isolated"
    );
    let (project, tree, server) =
        crate::debugger::java::integration::isolated_project(&folder, cx).await?;
    let result = verify_live(&folder, &project, tree, cx).await;
    project.update(cx, |project, cx| project.stop_spring_tree(tree, cx));
    if let Some(shutdown) = server.shutdown() {
        shutdown.await.context("JDT shutdown failed")?;
    }
    result
}

#[cfg(target_os = "macos")]
async fn wait_for_index(
    project: &gpui::Entity<Project>,
    tree: WorktreeId,
    cx: &mut gpui::TestAppContext,
) -> Result<()> {
    use super::super::SpringStatus;
    use std::time::{Duration, Instant};
    let start = Instant::now();
    loop {
        let status = project.read_with(cx, |project, _| {
            project.spring_project(tree).map(|slot| slot.status.clone())
        });
        if matches!(status, Some(SpringStatus::Ready | SpringStatus::Incomplete)) {
            return Ok(());
        }
        ensure!(
            start.elapsed() < Duration::from_secs(35)
                && !matches!(status, Some(SpringStatus::Failed(_))),
            "Spring index not ready"
        );
        let step = Duration::from_millis(100);
        smol::unblock(move || std::thread::sleep(step)).await;
        cx.executor().advance_clock(step);
    }
}

#[cfg(target_os = "macos")]
async fn verify_live(
    folder: &Path,
    project: &gpui::Entity<Project>,
    tree: WorktreeId,
    cx: &mut gpui::TestAppContext,
) -> Result<()> {
    use std::time::Instant;
    wait_for_index(project, tree, cx).await?;
    let start = Instant::now();
    let index = project
        .update(cx, |project, cx| project.spring_configuration(tree, cx))
        .await?;
    println!(
        "Loaded {} configuration modules in {:?} limited {} omitted {} profiles {:?}",
        index.modules.len(),
        start.elapsed(),
        index.limited,
        index.omitted,
        index.profiles
    );
    ensure!(!index.limited, "Missing compiler response");
    let module = "multi-module-application-complete";
    let rows = index.compare(module, "", "prod,dev", "")?;
    let mode = std::fs::read_to_string(folder.join("mode"))?;
    let issues = rows
        .iter()
        .flat_map(|row| row.problems.iter().map(|p| (&row.key, p.kind)))
        .collect::<Vec<_>>();
    println!("Configuration problems {issues:?}");
    let get = |name: &str| {
        rows.iter()
            .find(|row| row.key == name)
            .context("Expected configuration key")
    };
    let has_issue = |kind| issues.iter().any(|(_, issue)| *issue == kind);
    match mode.as_str() {
        "shadow" => {
            let banner = get("demo.client.banner")?;
            let library = index.compare("library-complete", "", "", "")?;
            let local = library
                .iter()
                .find(|s| s.key == "demo.client.banner")
                .context("Missing library binding")?;
            ensure!(
                local.before.len() == 1
                    && local.before[0].location.as_ref().is_some_and(|l| l
                        .path
                        .ends_with("library/src/main/resources/client-defaults.properties")),
                "Unique resource in declaring module missing"
            );
            ensure!(
                index.omitted > 0 && banner.before.is_empty() && banner.after.is_empty(),
                "Shared classpath name selected the wrong source"
            );
            println!("Library sees one file; ambiguous consumer scope withheld both candidates");
        }
        "duplicate" => {
            ensure!(has_issue(IssueKind::Duplicate), "Duplicate not found");
        }
        "invalid" => {
            let summary = project.read_with(cx, |project, cx| {
                let path = project
                    .find_project_path(
                        folder
                            .join("reactor/application/src/main/resources/application.properties"),
                        cx,
                    )
                    .context("Config path")?;
                anyhow::Ok(project.diagnostic_summary_for_path(&path, cx))
            })?;
            ensure!(
                summary.error_count >= 1,
                "Missing active editor type diagnostic"
            );
            println!("Editor diagnostic published at application.properties");
            ensure!(
                has_issue(IssueKind::Type) && has_issue(IssueKind::Unknown),
                "Invalid scalar or unknown key not reported"
            );
        }
        "unknown" => {
            ensure!(has_issue(IssueKind::Unknown), "Unknown key not reported");
        }
        "malformed" => {
            ensure!(
                has_issue(IssueKind::Parse) && !has_issue(IssueKind::Unknown),
                "Damaged input cascaded into unknown keys"
            );
        }
        "missing" => {
            ensure!(
                !has_issue(IssueKind::Unknown)
                    && !get("demo.client.transport.port")?.bindings.is_empty(),
                "Missing metadata should retain known bindings"
            );
        }
        "update" => return check_update(folder, project, tree, &index, cx).await,
        "access" => return check_access(project, tree, &index, cx).await,
        "base" => {
            let repeated = project
                .update(cx, |project, cx| project.spring_configuration(tree, cx))
                .await?;
            ensure!(Arc::ptr_eq(&index, &repeated), "Same snapshot rebuilt");
            assert!(
                index
                    .profiles
                    .iter()
                    .all(|profile| ["dev", "prod", "blue"].contains(&profile.as_str()))
            );
            assert_eq!(index.profiles.len(), 3);
            assert!(!has_issue(IssueKind::Unknown));
            assert!(!has_issue(IssueKind::Parse));
            assert_eq!(get("server.port")?.default_value.as_deref(), Some("8080"));
            assert_eq!(get("server.port")?.ty.as_deref(), Some("java.lang.Integer"));
            assert!(get("server.port")?.description.is_some());
            assert_eq!(
                get("server.use-forward-headers")?.replacement.as_deref(),
                Some("server.forward-headers-strategy")
            );
            assert_eq!(
                get("demo.client.legacy-name")?.replacement.as_deref(),
                Some("demo.client.display-name")
            );
            assert!(get("demo.client.legacy-name")?.deprecated);
            assert!(
                get("demo.client")?
                    .bindings
                    .iter()
                    .any(|b| b.kind == BindingKind::Enable)
            );
            assert!(
                get("demo.client.banner")?
                    .bindings
                    .iter()
                    .any(|b| b.kind == BindingKind::PropertySource)
            );
            let library = index.compare("library-complete", "", "dev", "")?;
            assert!(
                library
                    .iter()
                    .all(|row| row.before.is_empty() && row.after.is_empty())
            );
            println!(
                "Module boundaries verified. Official and project metadata agree on type, descriptions, defaults and replacement keys."
            );
            verify_binder(folder, &index, module)?;
            check_editor(project, tree, &index, &rows, cx).await?;
        }
        _ => anyhow::bail!("Unexpected test mode"),
    }
    println!("Passed {mode} without cascading diagnostics");
    Ok(())
}

#[cfg(target_os = "macos")]
fn verify_binder(folder: &Path, index: &ConfigurationIndex, module: &str) -> Result<()> {
    let oracle: serde_json::Value =
        serde_json::from_slice(&std::fs::read(folder.join("configuration-oracle.json"))?)?;
    let cases = oracle["cases"].as_array().context("Cases")?;
    assert_eq!(cases.len(), 9);
    for case in cases {
        let id = case["id"].as_str().context("Case id")?;
        let profiles = case["profiles"]
            .as_array()
            .context("profiles")?
            .iter()
            .filter_map(|p| p.as_str())
            .collect::<Vec<_>>()
            .join(",");
        let variables = case["variables"]
            .as_object()
            .context("variables")?
            .keys()
            .cloned()
            .collect::<Vec<_>>()
            .join(",");
        let system = if matches!(id, "system" | "command-line") {
            vec!["server.port"]
        } else {
            Vec::new()
        };
        let args = if id == "command-line" {
            vec!["server.port"]
        } else {
            Vec::new()
        };
        let result =
            index.compare_with_overrides(module, "", &profiles, &variables, &system, &args)?;
        let host_count = case["bound"]["demo.client.hosts"]
            .as_array()
            .context("hosts")?
            .len();
        let mut compared = 0;
        for (name, sources) in case["origins"].as_object().context("origins")? {
            let row = result
                .iter()
                .find(|row| row.key == *name)
                .with_context(|| format!("Missing {name}"))?;
            if name == "demo.client.hosts[1]" && host_count == 1 {
                assert!(row.after.is_empty(), "List replacement retained suffix");
                assert!(row.changed);
                continue;
            }
            let expected = sources.as_array().context("ordered sources")?;
            assert_eq!(row.after.len(), expected.len(), "{id} {name} source count");
            for (found, truth) in row.after.iter().zip(expected) {
                let actual = if found.location.is_none() && found.name == row.environment {
                    "systemEnvironment"
                } else {
                    &found.name
                };
                let file = truth["file"]
                    .as_str()
                    .or_else(|| truth["source"].as_str())
                    .context("source")?;
                let file = if file.contains("client-defaults.properties") {
                    "client-defaults.properties"
                } else {
                    file
                };
                assert_eq!(actual, file, "{id}: {name}");
                if let Some(line) = truth["line"].as_u64()
                    && let Some(site) = &found.location
                {
                    assert_eq!(u64::from(site.range.start.line) + 1, line, "{id}: {name}");
                }
                compared += 1;
            }
        }
        println!("Binder {id}: {compared} ordered sources and {host_count} bound list elements");
    }
    Ok(())
}

#[cfg(target_os = "macos")]
async fn check_access(
    project: &gpui::Entity<Project>,
    tree: WorktreeId,
    index: &Arc<ConfigurationIndex>,
    cx: &mut gpui::TestAppContext,
) -> Result<()> {
    let module = "multi-module-application-complete";
    let source = index
        .compare(module, "", "dev", "")?
        .into_iter()
        .find(|r| r.key == "server.port")
        .and_then(|r| r.after.first()?.location.clone())
        .context("Profile location")?;
    for hide in [true, false] {
        cx.update_global::<settings::SettingsStore, _>(|settings, cx| {
            settings.update_user_settings(cx, |user| {
                user.project.worktree.private_files = hide.then(|| {
                    serde_json::from_value(serde_json::json!([
                        "**/application-dev.yaml",
                        "**/application-blue.yml"
                    ]))
                    .expect("private glob")
                });
            });
        });
        let old = project.update(cx, |project, cx| {
            project.open_configuration_location(tree, index, source.clone(), cx)
        });
        ensure!(old.await.is_err(), "Obsolete profile opened");
        wait_for_index(project, tree, cx).await?;
        let fresh = project
            .update(cx, |project, cx| project.spring_configuration(tree, cx))
            .await?;
        ensure!(
            fresh.profiles.iter().any(|name| name == "dev")
                && fresh.profiles.iter().any(|name| name == "blue") != hide,
            "Private configuration profile returned"
        );
        let port = fresh
            .compare(module, "", "dev", "")?
            .into_iter()
            .find(|r| r.key == "server.port")
            .context("Server port")?;
        ensure!(
            port.after.iter().any(|s| s.name == "application-dev.yaml") != hide,
            "Private configuration source returned"
        );
        println!(
            "Private profile hide={hide} rejected the old location and recomputed the source list"
        );
    }
    let trust = cx
        .read(|cx| crate::trusted_worktrees::TrustedWorktrees::try_get_global(cx))
        .context("Worktree trust")?;
    let store = project.read_with(cx, |project, _| project.worktree_store());
    trust.update(cx, |trust, cx| {
        trust.restrict(
            store.downgrade(),
            collections::HashSet::from_iter([crate::trusted_worktrees::PathTrust::Worktree(tree)]),
            cx,
        )
    });
    ensure!(
        project
            .update(cx, |p, cx| p.spring_configuration(tree, cx))
            .await
            .is_err(),
        "Access after revocation"
    );
    println!("Revoked configuration access");
    Ok(())
}

#[cfg(target_os = "macos")]
async fn check_editor(
    project: &gpui::Entity<Project>,
    tree: WorktreeId,
    index: &Arc<ConfigurationIndex>,
    rows: &[Setting],
    cx: &mut gpui::TestAppContext,
) -> Result<()> {
    use text::PointUtf16;
    let get = |name: &str| rows.iter().find(|r| r.key == name).context("Missing row");
    let display = get("demo.client.display-name")?;
    let field = display
        .bindings
        .iter()
        .find(|b| b.kind == BindingKind::Field)
        .context("Field")?;
    let value = display
        .bindings
        .iter()
        .find(|b| b.kind == BindingKind::Value)
        .context("Value")?;
    let properties = display
        .before
        .first()
        .and_then(|s| s.location.as_ref())
        .context("Properties source")?;
    let yaml = display
        .before
        .get(1)
        .and_then(|s| s.location.as_ref())
        .context("YAML source")?;
    let custom = get("demo.client.banner")?
        .before
        .first()
        .and_then(|s| s.location.as_ref())
        .context("PropertySource")?;
    let mut opened = Vec::new();
    for (source, token, target) in [
        (properties, "demo.client.display-name", &field.location),
        (yaml, "displayName", &value.location),
        (&field.location, "displayName", properties),
        (&value.location, "@Value", yaml),
        (custom, "demo.client.banner", &value_for_banner(rows)?),
    ] {
        assert!(
            index
                .at(&source.path, source.range.start)
                .iter()
                .any(|key| key.starts_with("demo.client."))
        );
        let related = project
            .update(cx, |project, cx| {
                project.java_related_symbols(tree, source.clone(), cx)
            })
            .await?;
        let binding = related
            .items()
            .iter()
            .position(|item| item.location() == Some((target.path.as_path(), target.range)))
            .with_context(|| format!("Missing related configuration location for {token}"))?;
        let owner = if target.path.ends_with("sample/ClientProperties.java") {
            "library-complete"
        } else {
            "multi-module-application-complete"
        };
        ensure!(
            related
                .items()
                .get(binding)
                .is_some_and(|item| item.module == owner),
            "Incorrect module for related configuration target from {token}"
        );
        project
            .update(cx, |project, cx| {
                project.open_related_symbol(&related, binding, cx)
            })
            .await?;
        let link = project
            .update(cx, |project, cx| {
                project.open_configuration_location(tree, index, source.clone(), cx)
            })
            .await?;
        link.buffer.read_with(cx, |buffer, _| {
            assert!(
                buffer
                    .text_for_range(link.range.clone())
                    .collect::<String>()
                    .starts_with(token),
                "Wrong selected token: {token}"
            );
        });
        let point = PointUtf16::new(source.range.start.line, source.range.start.character);
        let links = project
            .update(cx, |project, cx| {
                project.definitions(&link.buffer, point, cx)
            })
            .await?
            .unwrap_or_default();
        ensure!(
            links.iter().any(
                |candidate| candidate.target.buffer.read_with(cx, |buffer, cx| {
                    use language::ToPointUtf16 as _;
                    buffer
                        .file()
                        .and_then(|f| f.as_local())
                        .is_some_and(|file| file.abs_path(cx) == target.path)
                        && language::point_to_lsp(
                            candidate
                                .target
                                .range
                                .start
                                .to_point_utf16(buffer.as_text_snapshot()),
                        ) == target.range.start
                })
            ),
            "Missing editor definition at {token}"
        );
        opened.push(link.buffer);
    }
    println!(
        "Go to Definition verified across YAML, properties, Java field, Value and PropertySource"
    );
    let port = get("server.port")?.before[0]
        .location
        .clone()
        .context("Port")?;
    let hover = project
        .update(cx, |p, cx| {
            p.hover(
                &opened[0],
                PointUtf16::new(port.range.start.line, port.range.start.character),
                cx,
            )
        })
        .await
        .context("Configuration hover")?;
    ensure!(
        hover
            .iter()
            .flat_map(|h| &h.contents)
            .any(|block| block.text.contains("8080") && block.text.contains("SERVER_PORT")),
        "Missing source metadata"
    );
    println!("Hover includes server.port default and environment name");
    for (buffer, typed, key) in [
        (&opened[0], "server.po", "server.port"),
        (&opened[1], "demo:\n  client:\n    trans", "transport.port"),
    ] {
        buffer.update(cx, |b, cx| b.set_text(typed, cx));
        let responses = project
            .update(cx, |p, cx| {
                p.completions(buffer, typed.len(), crate::DEFAULT_COMPLETION_CONTEXT, cx)
            })
            .await?;
        let found = responses
            .iter()
            .flat_map(|r| &r.completions)
            .find(|c| c.label.text == key)
            .with_context(|| format!("Missing editor suggestion {key}"))?;
        ensure!(
            found.confirm.is_none() && found.new_text.starts_with(key),
            "Unexpected edit"
        );
        println!("Completion {key} with bounded plain edit");
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn value_for_banner(rows: &[Setting]) -> Result<Location> {
    rows.iter()
        .find(|r| r.key == "demo.client.banner")
        .and_then(|r| r.bindings.iter().find(|b| b.kind == BindingKind::Value))
        .map(|b| b.location.clone())
        .context("Banner consumer")
}

#[test]
fn configuration_sensitive_keys_never_expose_defaults_or_documentation() {
    let mut model = Model::default();
    for key in [
        "app.passcode",
        "app.encryption-key",
        "app.pin",
        "db.user-password",
        "cloud.token",
    ] {
        let data=serde_json::to_vec(&serde_json::json!({"properties":[{"name":key,"type":"java.lang.String","defaultValue":"private-marker","description":"private-marker"}]})).expect("safe fixture");
        metadata::Catalog::parse(&data).apply(&mut model, "fixture");
        let row = &model.keys[&uniform(key)].setting;
        assert!(row.sensitive() && row.default_value.is_none() && row.description.is_none());
        assert!(!format!("{row:?}").contains("private-marker"));
    }
}

#[test]
fn shared_binding_never_selects_a_consumer_by_iteration_order() {
    let mut index = ConfigurationIndex::synthetic(1);
    let path = PathBuf::from("/sample/ClientProperties.java");
    Arc::get_mut(&mut index)
        .expect("fixture")
        .consumers
        .insert(path.clone(), vec!["inventory".into(), "orders".into()]);
    assert!(index.module_for(&path).is_none());
    assert_eq!(index.modules_for(&path), ["inventory", "orders"]);
    assert!(index.targets(&path, Position::default()).is_empty());
}

#[test]
fn list_scope_and_profiles_preserve_order_and_map_keys() {
    assert_eq!(
        uniform("demo.client.displayName"),
        uniform("demo.client.display-name")
    );
    assert_eq!(
        uniform("demo.client.retry_count"),
        uniform("demo.client.retry-count")
    );
    assert_ne!(uniform("labels[AB-C]"), uniform("labels[abc]"));
    assert_eq!(
        environment_name("demo.client.hosts[0]"),
        "DEMO_CLIENT_HOSTS_0_"
    );
    assert_eq!(
        environment_name("app.nodes[3].read-timeout"),
        "APP_NODES_3_READTIMEOUT"
    );
    assert_eq!(
        selections("north,release,north", false).expect("profile order"),
        ["north", "release"]
    );
    assert!(selections("SERVER_PORT=8111", true).is_err());
    assert!(selections("prod,../x", false).is_err());
    let set = BTreeSet::from(["dev".into(), "qa".into()]);
    assert_eq!(condition("prod,dev & !live", &set), Some(true));
    assert_eq!(condition("prod & qa | dev", &set), None);
}

#[test]
fn unresolved_metadata_only_warns_on_supported_evidence() {
    let mut model = Model::default();
    model.property("a.confirmed").setting.metadata = Some("test".into());
    for i in 0..80 {
        let path = PathBuf::from("/module/application.properties");
        let definition = Definition {
            source: Source {
                location: Some(Location {
                    path,
                    range: Default::default(),
                }),
                name: "application.properties".into(),
                path_label: "test".into(),
                profile: None,
                document: 1,
            },
            priority: 1,
            order: 0,
            condition: None,
            file_profile: None,
            shape: "string".into(),
            invalid_types: Vec::new(),
            cloud: None,
            control: None,
            value_id: 1,
        };
        model
            .property(&format!("a.unknown-{i}"))
            .definitions
            .push(definition);
    }
    model.validate();
    assert_eq!(
        model
            .keys
            .values()
            .map(|p| p.setting.problems.len())
            .sum::<usize>(),
        8
    );
    model.incomplete = true;
    for property in model.keys.values_mut() {
        property.setting.problems.clear();
    }
    model.validate();
    assert!(model.keys.values().all(|p| p.setting.problems.is_empty()));
}

#[test]
fn relaxed_secret_spellings_do_not_restore_description_or_default() {
    for names in [
        ["app.userPin", "app.user-pin"],
        ["app.user-pin", "app.userPin"],
        ["app.hmacKey", "app.hmac-key"],
    ] {
        let mut model = Model::default();
        for key in names {
            let bytes=serde_json::to_vec(&serde_json::json!({"properties":[{"name":key,"type":"java.lang.Integer","description":"private-marker","defaultValue":42}]})).expect("test metadata");
            metadata::Catalog::parse(&bytes).apply(&mut model, "fixture");
        }
        let row = &model.keys[&uniform(names[0])].setting;
        assert!(row.sensitive() && row.default_value.is_none() && row.description.is_none());
    }
}

#[cfg(target_os = "macos")]
async fn check_update(
    folder: &Path,
    project: &gpui::Entity<Project>,
    tree: WorktreeId,
    index: &Arc<ConfigurationIndex>,
    cx: &mut gpui::TestAppContext,
) -> Result<()> {
    let module = "multi-module-application-complete";
    let path = folder.join("reactor/application/src/main/resources/application-prod.properties");
    let original = include_str!(
        "../fixtures/configuration/application/src/main/resources/application-prod.properties"
    );
    ensure!(
        path.symlink_metadata()?.is_file()
            && path.canonicalize()?.starts_with(folder)
            && std::fs::read_to_string(&path)? == original,
        "Unrecognized disposable configuration fixture"
    );
    let old = index
        .compare(module, "", "prod", "")?
        .into_iter()
        .find(|s| s.key == "server.port")
        .and_then(|s| s.after.first()?.location.clone())
        .context("Current profile")?;
    assert_eq!(old.path, path);
    let replacement = original.replace("server.port", "test.marker");
    assert_eq!(replacement.len(), original.len());
    let updated = project
        .read_with(cx, |project, cx| project.find_project_path(&path, cx))
        .context("Changed file")?;
    let previous = path.metadata()?.modified()?;
    std::fs::write(&path, replacement)?;
    std::fs::File::options()
        .write(true)
        .open(&path)?
        .set_modified(previous)?;
    let changes: worktree::UpdatedEntriesSet = vec![(
        updated.path,
        worktree::ProjectEntryId::MIN,
        worktree::PathChange::Updated,
    )]
    .into();
    project.update(cx, |project, cx| {
        project.on_worktree_store_event(
            project.worktree_store(),
            &crate::WorktreeStoreEvent::WorktreeUpdatedEntries(tree, changes),
            cx,
        )
    });
    let stale = project.update(cx, |project, cx| {
        project.open_configuration_location(tree, index, old, cx)
    });
    ensure!(stale.await.is_err(), "Old configuration remained available");
    let current = project
        .update(cx, |project, cx| project.spring_configuration(tree, cx))
        .await?;
    ensure!(
        !Arc::ptr_eq(index, &current) && Arc::ptr_eq(&index.index, &current.index),
        "Config edit replaced Java index or retained its configuration"
    );
    let keys = current.compare(module, "", "prod", "")?;
    let port = keys
        .iter()
        .find(|s| s.key == "server.port")
        .context("Updated port")?;
    ensure!(
        port.after
            .first()
            .is_some_and(|s| s.name == "application.properties"),
        "Removed profile key survived refresh"
    );
    ensure!(
        keys.iter().any(|s| s.key == "test.marker"),
        "New configuration key not indexed"
    );
    println!(
        "Updated same-length, same-timestamp configuration, preserved BeanIndex and rejected stale navigation"
    );
    Ok(())
}
