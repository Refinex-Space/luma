//! Shared offline integration harness for JDT LS and Spring Tools.
use super::*;
use crate::java_project::JavaImportStatus;
use crate::trusted_worktrees::{self, PathTrust, TrustedWorktrees};
use gpui::TestAppContext;
use settings::SettingsStore;
use std::time::Instant;

enum Started {}
impl lsp::notification::Notification for Started {
    type Params = Value;
    const METHOD: &'static str = "language/status";
}

pub async fn isolated_project(
    folder: &Path,
    cx: &mut TestAppContext,
) -> Result<(Entity<Project>, WorktreeId, Arc<LanguageServer>)> {
    let root = folder.join("reactor");
    let spec: Value = serde_json::from_slice(&std::fs::read(folder.join("setup.json"))?)?;
    let maven = &spec["options"]["settings"]["java"]["configuration"]["maven"];
    let mut user = json!({
        "jdk":{"projects":{(root.to_str().context("root")?):{"sdk":spec["jdk"]}}},
        "maven":{
            "auto_import":false, "offline":true, "use_wrapper":true,
            "settings":maven["userSettings"],"global_settings":maven["globalSettings"],
            "local_repository":folder.join("home/.m2/repository"),
            "toolchains":folder.join("toolchains.xml"),
            "global_toolchains":folder.join("toolchains.xml"),
            "importer_java_home":spec["jdk"],"runner_java_home":spec["jdk"]
        }
    });
    if let Some(jar) = spec.get("spring") {
        user["lsp"] = json!({"spring-boot":{"settings":{"server_jar":jar}}});
        user["jdk"]["projects"][root.to_str().context("root")?]["spring"] =
            spec["springJdk"].clone();
    }
    cx.update(|cx| {
        let mut settings = SettingsStore::test(cx);
        settings
            .set_user_settings(&user.to_string(), cx)
            .result()
            .expect("fixture settings");
        cx.set_global(settings);
        trusted_worktrees::init(Default::default(), cx);
    });
    let project = Project::test_with_worktree_trust(
        fs::RealFs::new(None, cx.executor()),
        [root.as_path()],
        cx,
    )
    .await;
    let (tree, trees, id) = project.read_with(cx, |project, cx| {
        (
            project.worktrees(cx).next().expect("worktree"),
            project.worktree_store(),
            project.languages().next_language_server_id(),
        )
    });
    let tree_id = tree.read_with(cx, |tree, _| tree.id());
    cx.update(|cx| {
        TrustedWorktrees::try_get_global(cx)
            .expect("trust")
            .update(cx, |trusted, cx| {
                trusted.trust(
                    &trees,
                    collections::HashSet::from_iter([PathTrust::Worktree(tree_id)]),
                    cx,
                )
            })
    });
    let binary = lsp::LanguageServerBinary {
        path: "/usr/bin/sandbox-exec".into(),
        arguments: serde_json::from_value::<Vec<String>>(spec["args"].clone())?
            .into_iter()
            .map(Into::into)
            .collect(),
        env: Some(serde_json::from_value(spec["env"].clone())?),
    };
    let server = LanguageServer::new_isolated(
        id,
        java_runtime::JDTLS,
        binary,
        &root,
        &folder,
        &mut cx.to_async(),
    )?;
    let (ready, received) = async_channel::bounded(1);
    let startup = server.on_notification::<Started, _>(move |event, _| {
        if event["type"] == "Started" && ready.try_send(()).is_err() {
            log::debug!("Duplicate Java start event");
        }
    });
    let mut options = spec["options"].clone();
    let mut bundles = serde_json::from_value::<Vec<String>>(options["bundles"].take())?;
    let plugins = tools::jdt_plugins(Path::new("/opt/homebrew/bin/jdtls"), &[])
        .context("Missing JDT installation")?;
    tools::omit_provided_asm(&mut bundles, &plugins, std::slice::from_ref(&root));
    ensure!(
        bundles.len() == 28,
        "Expected JDT LS 1.62.0 with three matching ASM bundles"
    );
    println!(
        "JDT provides three verified ASM bundles, loading {} others",
        bundles.len()
    );
    options["bundles"] = json!(bundles);
    let settings = options["settings"].clone();
    server
        .on_request::<lsp::request::WorkspaceConfiguration, _, _>({
            let settings = settings.clone();
            move |params, _| {
                let values = params
                    .items
                    .iter()
                    .map(|item| {
                        item.section.as_deref().map_or_else(
                            || settings.clone(),
                            |section| {
                                settings
                                    .pointer(&format!("/{}", section.replace('.', "/")))
                                    .cloned()
                                    .unwrap_or_default()
                            },
                        )
                    })
                    .collect();
                async move { Ok(values) }
            }
        })
        .detach();
    server
        .on_request::<lsp::request::RegisterCapability, _, _>(|_, _| async { Ok(()) })
        .detach();
    server
        .on_request::<lsp::request::UnregisterCapability, _, _>(|_, _| async { Ok(()) })
        .detach();
    let server = cx
        .update(|cx| {
            let mut params = server.default_initialize_params(false, true, cx);
            // This test server runs outside LocalLspStore's registration handler.
            // Ask it to advertise these capabilities at initialization instead.
            if let Some(document) = params.capabilities.text_document.as_mut() {
                if let Some(definition) = document.definition.as_mut() {
                    definition.dynamic_registration = Some(false);
                }
                if let Some(symbols) = document.document_symbol.as_mut() {
                    symbols.dynamic_registration = Some(false);
                }
            }
            if let Some(symbols) = params
                .capabilities
                .workspace
                .as_mut()
                .and_then(|w| w.symbol.as_mut())
            {
                symbols.dynamic_registration = Some(false);
            }
            params.initialization_options = Some(options);
            server.initialize(
                params,
                Arc::new(lsp::DidChangeConfigurationParams {
                    settings: settings.clone(),
                }),
                Duration::from_secs(60),
                cx,
            )
        })
        .await?;
    server.notify::<lsp::notification::DidChangeConfiguration>(
        lsp::DidChangeConfigurationParams { settings },
    )?;
    let start = Instant::now();
    while received.try_recv().is_err() {
        ensure!(
            start.elapsed() < Duration::from_secs(70),
            "Timed out starting JDT LS"
        );
        cx.executor().timer(Duration::from_millis(50)).await;
    }
    drop(startup);
    project.update(cx, |project, cx| {
        project.lsp_store().update(cx, |store, cx| {
            store.register_supplementary_language_server_for_test(
                id,
                java_runtime::JDTLS,
                server.clone(),
                cx,
            );
            store.java_debug_tools_initialized(id);
        });
        project.attach_java_project(tree_id, server.clone(), cx);
    });
    loop {
        let status = project.read_with(cx, |project, _| {
            project
                .java_project(tree_id)
                .expect("import")
                .status()
                .clone()
        });
        if status == JavaImportStatus::Ready {
            break;
        }
        ensure!(
            status == JavaImportStatus::Loading && start.elapsed() < Duration::from_secs(90),
            "Java project import {status:?}"
        );
        cx.executor().timer(Duration::from_millis(50)).await;
    }
    Ok((project, tree_id, server))
}

pub fn stop_spring(project: &Entity<Project>, tree: WorktreeId, cx: &mut TestAppContext) {
    project.update(cx, |project, cx| project.stop_spring_tree(tree, cx));
}
