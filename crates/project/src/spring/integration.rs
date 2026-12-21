use super::{
    BeanIndex, SpringStatus,
    beans::Location,
    fixture::{APPLICATION, PROPERTIES, SERVICE, recorded_jdt, selected_path},
};
use crate::{
    CompletionSource, DEFAULT_COMPLETION_CONTEXT, Project,
    java_project::JavaImportStatus,
    trusted_worktrees::{self, PathTrust, TrustedWorktrees},
};
use anyhow::{Context as _, Result, ensure};
use gpui::{Entity, TestAppContext};
use language::{Buffer, PointUtf16};
use lsp::LanguageServer;
use serde_json::json;
use settings::{SettingsStore, WorktreeId};
use std::{
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};
use util::paths::SanitizedPath;

async fn indexed(
    project: &Entity<Project>,
    tree: WorktreeId,
    cx: &mut TestAppContext,
) -> Result<(Arc<LanguageServer>, Arc<BeanIndex>)> {
    let start = Instant::now();
    loop {
        let ready = project.read_with(cx, |project, _| {
            let java = project.java_project(tree).context("Missing Java import")?;
            ensure!(
                matches!(
                    java.status(),
                    JavaImportStatus::Loading | JavaImportStatus::Ready
                ),
                "JDT import failed: {:?}",
                java.status()
            );
            let slot = project.spring_project(tree);
            ensure!(
                start.elapsed() < Duration::from_secs(65),
                "Spring index timeout: {:?}",
                slot.map(|slot| (&slot.status, &slot.pending_modules))
            );
            let Some(slot) = slot else { return Ok(None) };
            match &slot.status {
                SpringStatus::Starting | SpringStatus::Importing | SpringStatus::Indexing => {
                    return Ok(None);
                }
                SpringStatus::Incomplete if !slot.pending_modules.is_empty() => return Ok(None),
                SpringStatus::Ready => {}
                other => anyhow::bail!(
                    "Spring import {other:?}, issues {:?}, omitted {:?}",
                    slot.issues,
                    slot.index.as_ref().map(|index| index.omitted)
                ),
            }
            let server = slot
                .connection
                .as_ref()
                .context("Spring connection")?
                .server
                .clone();
            let index = slot.index.clone().context("Spring bean index")?;
            assert_eq!(
                index.revision,
                java.snapshot().context("JDT snapshot")?.revision
            );
            assert_eq!(slot.modules.len(), 2);
            for module in slot.modules.values() {
                assert_eq!(module.boot_version.as_deref(), Some("2.7.1"));
                assert_eq!(module.framework_version.as_deref(), Some("5.3.21"));
            }
            let [main] = slot.main_classes.as_slice() else {
                anyhow::bail!("Expected one confirmed Boot main")
            };
            assert_eq!(
                main.ty,
                "com.example.multimodule.application.DemoApplication"
            );
            assert_eq!(main.location.range.start, lsp::Position::new(23, 20));
            Ok(Some((server, index)))
        })?;
        if let Some(ready) = ready {
            return Ok(ready);
        }
        cx.executor().timer(Duration::from_millis(100)).await;
    }
}

async fn check_navigation(
    project: &Entity<Project>,
    tree: WorktreeId,
    root: &Path,
    index: &Arc<BeanIndex>,
    cx: &mut TestAppContext,
) -> Result<Location> {
    let application = root.join(APPLICATION);
    let injections = index.injections_at(&application, lsp::Position::new(14, 35));
    let [(owner, injection)] = injections.as_slice() else {
        anyhow::bail!("Expected one DemoApplication injection")
    };
    assert_eq!(owner.name, "demoApplication");
    assert!(owner.boot);
    let candidates = index.candidates(injection);
    let [service] = candidates.as_slice() else {
        anyhow::bail!("Expected one MyService candidate")
    };
    assert_eq!(service.name, "myService");
    assert_eq!(service.location.path, root.join(SERVICE));
    assert_eq!(service.location.range.start, lsp::Position::new(7, 13));
    assert_ne!(owner.module, service.module);
    let [configuration] = service.injections.as_slice() else {
        anyhow::bail!("Expected one MyService constructor injection")
    };
    let properties = index.candidates(configuration);
    let [properties] = properties.as_slice() else {
        anyhow::bail!("Expected one ServiceProperties candidate")
    };
    assert_eq!(properties.name, "serviceProperties");
    assert_eq!(properties.module, service.module);
    assert!(index.properties_for(&owner.module).iter().any(|property| {
        property.name == "service.message" && property.ty == "java.lang.String"
    }));
    let usages = index.usages(service);
    let [(_, usage)] = usages.as_slice() else {
        anyhow::bail!("Expected one MyService usage")
    };
    assert_eq!(usage.location, injection.location);
    let source = project
        .update(cx, |project, cx| {
            project.open_spring_location(tree, index.revision, index, usage.location.clone(), cx)
        })
        .await?;
    source.buffer.read_with(cx, |buffer, _| {
        assert_eq!(
            buffer
                .text_for_range(source.range.clone())
                .collect::<String>(),
            "myService"
        );
    });
    let links = project
        .update(cx, |project, cx| {
            project.definitions(&source.buffer, PointUtf16::new(14, 35), cx)
        })
        .await?
        .context("Spring definition links")?;
    let [link] = links.as_slice() else {
        anyhow::bail!("Expected one cross-module definition")
    };
    link.target.buffer.read_with(cx, |buffer, cx| {
        let path = buffer
            .file()
            .and_then(|file| file.as_local())
            .map(|file| file.abs_path(cx));
        assert_eq!(path.as_ref(), Some(&service.location.path));
        assert_eq!(
            buffer
                .text_for_range(link.target.range.clone())
                .collect::<String>(),
            "MyService"
        );
    });
    Ok(service.location.clone())
}

async fn check_completion(
    project: &Entity<Project>,
    buffer: &Entity<Buffer>,
    cx: &mut TestAppContext,
) -> Result<()> {
    buffer.update(cx, |buffer, cx| buffer.set_text("server.po", cx));
    let responses = project
        .update(cx, |project, cx| {
            project.completions(buffer, "server.po".len(), DEFAULT_COMPLETION_CONTEXT, cx)
        })
        .await?;
    let completion = responses
        .iter()
        .flat_map(|response| &response.completions)
        .find(|item| item.label.text == "server.port")
        .context("No server.port in the editor's completion response")?;
    assert!(matches!(completion.source, CompletionSource::Custom));
    assert!(completion.confirm.is_none());
    assert_eq!(completion.new_text, "server.port=");
    let docs = completion
        .documentation
        .as_ref()
        .context("Resolved port metadata")?
        .text();
    assert!(docs.contains("int") && docs.contains("8080"));
    buffer.update(cx, |buffer, cx| {
        assert_eq!(
            buffer
                .text_for_range(completion.replace_range.clone())
                .collect::<String>(),
            "server.po"
        );
        buffer.edit(
            [(
                completion.replace_range.clone(),
                completion.new_text.clone(),
            )],
            None,
            cx,
        );
        assert_eq!(buffer.text(), "server.port=");
    });
    Ok(())
}

async fn check_shutdown(server: &LanguageServer, cx: &mut TestAppContext) -> Result<()> {
    let start = Instant::now();
    while server.process_id().is_some() {
        ensure!(
            start.elapsed() < Duration::from_secs(10),
            "Spring process still attached"
        );
        cx.executor().timer(Duration::from_millis(100)).await;
    }
    assert!(!server.is_connected());
    Ok(())
}

async fn run(cx: &mut TestAppContext) -> Result<()> {
    cx.executor().allow_parking();
    let fixture = selected_path("LUMA_TEST_SPRING_ROOT")?;
    let jar = selected_path("LUMA_TEST_SPRING_JAR")?;
    let launcher = selected_path("LUMA_TEST_SPRING_JDK")?;
    let sdk = selected_path("JAVA_8_HOME")?;
    let temp = tempfile::tempdir()?;
    let root = SanitizedPath::new(&temp.path().canonicalize()?)
        .as_path()
        .join("complete");
    let fs = fs::RealFs::new(None, cx.executor());
    fs::copy_recursive(fs.as_ref(), &fixture, &root, Default::default()).await?;
    let yaml_path = root.join(PROPERTIES).with_file_name("application-dev.yml");
    let yaml_text = "server:\n  po";
    std::fs::write(&yaml_path, yaml_text)?;
    let user = json!({
        "lsp":{"spring-boot":{"settings":{"server_jar":jar}}},
        "jdk":{"projects":{(root.to_str().context("UTF-8 worktree")?):{"sdk":sdk,"spring":launcher}}},
        "maven":{"auto_import":false, "offline":true}
    });
    cx.update(|cx| {
        let mut settings = SettingsStore::test(cx);
        settings
            .set_user_settings(&user.to_string(), cx)
            .result()
            .expect("test settings");
        cx.set_global(settings);
        trusted_worktrees::init(Default::default(), cx);
    });
    let project = Project::test_with_worktree_trust(fs, [root.as_path()], cx).await;
    let (tree, store, trust) = project.read_with(cx, |project, cx| {
        (
            project
                .worktrees(cx)
                .next()
                .expect("worktree")
                .read(cx)
                .id(),
            project.worktree_store(),
            TrustedWorktrees::try_get_global(cx).expect("trust store"),
        )
    });
    let paths = collections::HashSet::from_iter([PathTrust::Worktree(tree)]);
    trust.update(cx, |trust, cx| trust.trust(&store, paths.clone(), cx));
    let _jdt = cx.update(|cx| recorded_jdt(&root, &fixture, &sdk, &project, tree, cx))?;
    let properties = project
        .update(cx, |project, cx| {
            project.open_local_buffer(root.join(PROPERTIES), cx)
        })
        .await?;
    let original = std::fs::read(root.join(PROPERTIES))?;
    let (server, index) = indexed(&project, tree, cx).await?;
    ensure!(
        server.process_id().is_some(),
        "Expected a Spring Tools child process"
    );
    assert_eq!(
        server.binary().path.parent().and_then(Path::parent),
        Some(launcher.as_path())
    );
    assert_eq!(
        server
            .binary()
            .arguments
            .last()
            .map(|argument| argument.as_os_str()),
        Some(jar.as_os_str())
    );
    let service = check_navigation(&project, tree, &root, &index, cx).await?;
    check_completion(&project, &properties, cx).await?;
    let yaml = project
        .update(cx, |project, cx| {
            project.open_local_buffer(yaml_path.clone(), cx)
        })
        .await?;
    let suggestions = project
        .update(cx, |project, cx| {
            project.completions(&yaml, yaml_text.len(), DEFAULT_COMPLETION_CONTEXT, cx)
        })
        .await?;
    let port = suggestions
        .iter()
        .flat_map(|response| &response.completions)
        .find(|item| item.label.text == "port")
        .context("Missing profile YAML completion")?;
    assert_eq!(port.new_text, "port: ");
    assert!(matches!(port.source, CompletionSource::Custom));
    yaml.read_with(cx, |buffer, _| {
        assert_eq!(
            buffer
                .text_for_range(port.replace_range.clone())
                .collect::<String>(),
            "po"
        );
    });
    assert_eq!(std::fs::read_to_string(yaml_path)?, yaml_text);
    properties.update(cx, |buffer, cx| buffer.set_text("service.mess", cx));
    let suggestions = project
        .update(cx, |project, cx| {
            project.completions(
                &properties,
                "service.mess".len(),
                DEFAULT_COMPLETION_CONTEXT,
                cx,
            )
        })
        .await?;
    assert!(
        suggestions
            .iter()
            .flat_map(|response| &response.completions)
            .any(|item| item.label.text == "service.message"),
        "Missing configuration property from the referenced module"
    );
    project.update(cx, |project, cx| project.restart_spring_tools(tree, cx));
    check_shutdown(&server, cx).await?;
    let (restarted, fresh) = indexed(&project, tree, cx).await?;
    assert_ne!(restarted.server_id(), server.server_id());
    assert!(restarted.process_id().is_some());
    assert_eq!(fresh.revision, index.revision);
    assert!(!Arc::ptr_eq(&index, &fresh));
    let stale = project.update(cx, |project, cx| {
        project.open_spring_location(tree, index.revision, &index, service, cx)
    });
    assert!(
        stale.await.is_err(),
        "Navigation retained the previous Spring index"
    );
    check_navigation(&project, tree, &root, &fresh, cx).await?;
    check_completion(&project, &properties, cx).await?;
    trust.update(cx, |trust, cx| trust.restrict(store.downgrade(), paths, cx));
    check_shutdown(&restarted, cx).await?;
    project.read_with(cx, |project, cx| {
        assert!(project.spring_project(tree).is_none());
        assert!(
            project
                .lsp_store()
                .read(cx)
                .language_server_for_id(restarted.server_id())
                .is_none()
        );
    });
    assert_eq!(std::fs::read(root.join(PROPERTIES))?, original);
    Ok(())
}

#[gpui::test]
#[ignore = "requires the isolated Spring Guides reactor, offline Maven JARs, JDKs and Spring Tools"]
async fn spring_tools_multi_module(cx: &mut TestAppContext) {
    run(cx).await.expect("Spring Tools end-to-end test");
}
