use super::*;
use anyhow::Context as _;
use gpui::TestAppContext;
use std::time::{Duration, Instant};
use url::Url;

#[gpui::test]
#[ignore = "Requires the pinned, isolated Spring AI Maven reactor and offline JDT LS"]
async fn spring_ai_cold_import(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    verify(cx).await.expect("cold Java import");
}

async fn verify(cx: &mut TestAppContext) -> Result<()> {
    let folder =
        PathBuf::from(std::env::var_os("LUMA_TEST_SPRING_AI").context("isolated project")?);
    ensure!(
        folder.parent() == Some(Path::new("/private/tmp"))
            && folder
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("luma-t25-spring-"))
            && folder.canonicalize()? == folder
            && std::env::current_dir()? == folder
            && paths::home_dir() == &folder.join("home")
            && std::env::temp_dir() == folder.join("tmp")
    );
    let (project, tree, server) =
        crate::debugger::java::fixture::import_project(&folder, false, cx).await?;
    let snapshot = project.read_with(cx, |project, _| {
        project
            .java_project(tree)
            .and_then(|state| state.snapshot().cloned())
    });
    let result = check_targets(
        &server,
        snapshot.as_deref().context("no imported modules")?,
        &folder.join("reactor"),
    )
    .await;
    if let Some(task) = server.shutdown() {
        task.await.context("JDT shutdown")?;
    }
    result?;
    ensure!(
        project.read_with(cx, |project, _| project.java_project(tree).is_some_and(
            |state| state.status() == &JavaImportStatus::Ready
                && state.snapshot().is_some_and(|model| snapshot
                    .as_ref()
                    .is_some_and(|initial| Arc::ptr_eq(initial, model)))
        ))
    );
    Ok(())
}

async fn check_targets(
    server: &lsp::LanguageServer,
    snapshot: &JavaProjectSnapshot,
    reactor: &Path,
) -> Result<()> {
    let java = snapshot
        .modules()
        .filter(|m| m.kind == JavaProjectKind::Maven)
        .count();
    let roots = snapshot.modules().map(|m| m.roots.len()).sum::<usize>();
    let tests = snapshot
        .modules()
        .flat_map(|m| &m.roots)
        .filter(|root| root.test)
        .count();
    let edges = snapshot
        .modules()
        .map(|m| m.dependencies.len())
        .sum::<usize>();
    let unresolved = snapshot
        .modules()
        .map(|m| snapshot.unresolved_dependencies(&m.directory).len())
        .sum::<usize>();
    println!(
        "import modules={} java={java} roots={roots} tests={tests} edges={edges} unresolved={unresolved}",
        snapshot.modules().len()
    );
    ensure!(snapshot.root.as_ref() == reactor && java == 168 && roots == 1008 && tests > 0);
    let module = reactor.join("auto-configurations/common/spring-ai-autoconfigure-retry");
    let other = reactor.join("spring-ai-retry");
    ensure!(
        snapshot
            .graph()
            .dependencies(&module)
            .is_some_and(|dependencies| dependencies.contains(&other))
    );
    let source = module.join(
        "src/main/java/org/springframework/ai/retry/autoconfigure/SpringAiRetryAutoConfiguration.java",
    );
    let (owner, Some(root)) = snapshot
        .source_ownership(&source)
        .context("missing source owner")?
    else {
        anyhow::bail!("missing source root")
    };
    ensure!(owner.directory == module && !root.test && owner.roots.iter().any(|root| root.test));
    let text = std::fs::read_to_string(&source)?;
    let uri = Url::from_file_path(&source)
        .map_err(|_| anyhow::anyhow!("source URI"))?
        .as_str()
        .parse::<lsp::Uri>()?;
    server.notify::<lsp::notification::DidOpenTextDocument>(lsp::DidOpenTextDocumentParams {
        text_document: lsp::TextDocumentItem {
            uri: uri.clone(),
            language_id: "java".into(),
            version: 1,
            text: text.clone(),
        },
    })?;
    for (expression, word, expected, directory) in [
        (
            "properties.getMaxAttempts()",
            "getMaxAttempts",
            source.with_file_name("SpringAiRetryProperties.java"),
            &module,
        ),
        (
            "import org.springframework.ai.retry.RetryUtils;",
            "RetryUtils",
            other.join("src/main/java/org/springframework/ai/retry/RetryUtils.java"),
            &other,
        ),
    ] {
        let offset =
            text.find(expression).context("use")? + expression.find(word).context("word")?;
        let prefix = text.get(..offset).context("offset")?;
        let line = u32::try_from(prefix.matches('\n').count())?;
        let column = u32::try_from(
            prefix
                .rsplit('\n')
                .next()
                .context("line")?
                .encode_utf16()
                .count(),
        )?;
        let mut times = Vec::new();
        for _ in 0..4 {
            let query = Instant::now();
            let response = server
                .request::<lsp::request::GotoDefinition>(
                    lsp::GotoDefinitionParams {
                        text_document_position_params: lsp::TextDocumentPositionParams {
                            text_document: lsp::TextDocumentIdentifier { uri: uri.clone() },
                            position: lsp::Position::new(line, column + 2),
                        },
                        work_done_progress_params: Default::default(),
                        partial_result_params: Default::default(),
                    },
                    Duration::from_secs(10),
                )
                .await
                .into_response()?
                .context("missing target")?;
            times.push(query.elapsed().as_micros());
            let (uri, range) = match response {
                lsp::GotoDefinitionResponse::Scalar(item) => (item.uri, item.range),
                lsp::GotoDefinitionResponse::Array(mut items) if items.len() == 1 => {
                    let item = items.pop().context("result")?;
                    (item.uri, item.range)
                }
                lsp::GotoDefinitionResponse::Link(mut links) if links.len() == 1 => {
                    let link = links.pop().context("link")?;
                    (link.target_uri, link.target_selection_range)
                }
                _ => anyhow::bail!("ambiguous definition"),
            };
            let path = parse_java_uri(uri.as_str())
                .and_then(|uri| uri.to_file_path().ok())
                .context("invalid location")?;
            ensure!(path == expected);
            let (owner, Some(root)) = snapshot.source_ownership(&path).context("module")? else {
                anyhow::bail!("not a source")
            };
            ensure!(owner.directory == *directory && !root.test);
            let content = std::fs::read_to_string(path)?;
            let row = content
                .lines()
                .nth(usize::try_from(range.start.line)?)
                .context("target row")?;
            let actual = String::from_utf16(
                &row.encode_utf16()
                    .skip(range.start.character as usize)
                    .take(word.len())
                    .collect::<Vec<_>>(),
            )?;
            ensure!(actual == word, "wrong declaration");
        }
        println!("target {word} latency_us={times:?}");
    }
    Ok(())
}
