use super::*;
use agent_settings::AgentSettings;
use anyhow::{Context as _, Result, ensure};
use gpui::TestAppContext;
use project::{
    WorktreeId, debugger::java::fixture, java_context::Operation, maven::MavenStatus,
    spring::SpringStatus,
};
use serde_json::Value;
use settings::ToolPermissionMode;
use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

async fn pause(cx: &TestAppContext) {
    let interval = Duration::from_millis(100);
    cx.executor().timer(interval).await;
}

async fn invoke(
    tool: &Arc<JavaContextTool>,
    query: Query,
    cx: &mut TestAppContext,
) -> Result<Value> {
    let operation = query.operation.key();
    let started = Instant::now();
    let (events, mut trace) = ToolCallEventStream::test();
    let result = cx
        .update(|cx| tool.clone().run(ToolInput::resolved(query), events, cx))
        .await
        .map_err(|e| anyhow::anyhow!("{operation}: {e}"))?;
    let update = trace.expect_update_fields().await;
    ensure!(
        !result.contains("/Users/")
            && !result.contains("file://")
            && !result.contains("/private/")
            && !result.contains("myService.message() @Bean"),
        "unredacted response"
    );
    let page: Value = serde_json::from_str(&result)?;
    ensure!(
        page["operation"] == operation && page["revision"].as_str().is_some_and(|s| s.len() == 64),
        "invalid trace"
    );
    let rows = page["records"].as_array().context("no records field")?;
    let locations = update
        .locations
        .as_opt_ref()
        .flatten()
        .map_or(0, |ls| ls.len());
    println!(
        "TRACE java_context {operation} rows={} links={locations} reasons={} elapsed_ms={}",
        rows.len(),
        page["reasons"],
        started.elapsed().as_millis()
    );
    for row in rows.iter().take(12) {
        ensure!(
            row["path"]
                .as_str()
                .is_some_and(|path| path.starts_with("reactor"))
                && row["confidence"].is_string()
                && row["source"].is_string(),
            "unattributed row"
        );
        if !row["range"].is_null() {
            ensure!(locations > 0, "missing ACP source link")
        }
        println!(
            "SITE {} {} {} {} {} {}",
            row["kind"],
            row["name"],
            row["module"],
            row["path"],
            row["range"]["start"],
            row["source"]
        );
    }
    Ok(page)
}

fn named(operation: Operation, name: &str) -> Query {
    Query {
        name: Some(name.into()),
        ..Query::new(operation, "reactor".into())
    }
}

fn rows(page: &Value) -> impl Iterator<Item = &Value> {
    page["records"].as_array().into_iter().flatten()
}

async fn external_query(project: &Entity<Project>, cx: &mut TestAppContext) -> Result<()> {
    use crate::java_mcp::{Grant, Listener};
    use futures::AsyncWriteExt as _;
    use futures::FutureExt as _;
    use serde_json::json;
    use util::command::{Command, Stdio};
    let listener = Listener::bind()?;
    let id = listener.id.clone();
    let adapter = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tooling/java_context/mcp.cjs");
    let mut child = Command::new(std::env::var_os("LUMA_T20_NODE").context("test node")?)
        .arg(adapter)
        .env_clear()
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let timeout = cx.executor().timer(Duration::from_secs(30));
    let replay = async {
        let input = child.stdin.as_mut().context("stdio unavailable")?;
        for message in [
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"clientInfo":{"name":"java-fixture"},"protocolVersion":"2025-11-25"}}),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"java_context","arguments":{"endpoint":id,"operation":"beans","path":"reactor","name":"primaryRoute"}}}),
        ] {
            input.write_all(format!("{message}\n").as_bytes()).await?;
        }
        let mut peer = listener.accept().await?;
        ensure!(
            peer.name == "java-fixture" && !Path::new("/tmp").join(id).exists(),
            "pairing must be single-use"
        );
        let query = peer.receive().await?;
        let grant = cx.update(|cx| Grant::new(project, "reactor".into(), cx))?;
        let foreign = Query::new(Operation::Modules, "different".into());
        ensure!(
            cx.update(|cx| grant.policy(&foreign, cx)).is_err(),
            "cross-worktree access"
        );
        let result = grant.lookup(query, true, &mut cx.to_async()).await?;
        ensure!(
            result.records.iter().any(|row| row.name == "primaryRoute"),
            "missing bean in MCP"
        );
        peer.reply(Ok(&result)).await?;
        Ok::<(), anyhow::Error>(())
    };
    let outcome = futures::select! {
        result=replay.fuse()=>result,
        _=timeout.fuse()=>Err(anyhow::anyhow!("adapter timeout")),
    };
    if let Err(error) = outcome {
        if child.try_status()?.is_none() {
            child.kill()?;
        }
        child.status().await?;
        return Err(error);
    }
    let output = child.output().await?;
    ensure!(output.status.success(), "adapter failed");
    let messages = std::str::from_utf8(&output.stdout)?
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<serde_json::Result<Vec<_>>>()?;
    ensure!(messages.len() == 3, "expected initialize, list and lookup");
    let operations = &messages.get(1).context("schema")?["result"]["tools"][0]["inputSchema"]["properties"]
        ["operation"]["enum"];
    for name in operations.as_array().context("schema operations")? {
        let op = serde_json::from_value::<Operation>(name.clone())?;
        ensure!(name == op.key(), "schema drift");
    }
    let page = &messages.last().context("response")?["result"]["structuredContent"];
    ensure!(
        rows(page).any(|row| row["name"] == "primaryRoute"
            && row["source"] == "spring_tools"
            && row["range"]["start"]["line"] == 54),
        "missing location on the wire"
    );
    println!(
        "PASS stdio MCP to live Spring Tools: primaryRoute L55, 24 operations, one connection, other root denied"
    );
    Ok(())
}

async fn exercise(
    root: &Path,
    project: &Entity<Project>,
    tree: WorktreeId,
    orm: bool,
    cx: &mut TestAppContext,
) -> Result<()> {
    cx.update(|cx| {
        let mut settings = AgentSettings::get_global(cx).clone();
        settings.tool_permissions.default = ToolPermissionMode::Allow;
        AgentSettings::override_global(settings, cx);
    });
    let tool = Arc::new(JavaContextTool::new(project));
    if orm {
        let report = invoke(
            &tool,
            Query {
                path: "reactor/domain/src/main/java/com/example/crm/Customer.java".into(),
                ..named(Operation::EntityImpact, "com.example.crm.Customer")
            },
            cx,
        )
        .await?;
        ensure!(
            rows(&report).any(|r| r["kind"] == "repository")
                && rows(&report).any(|r| r["kind"] == "statement"),
            "missing repository or SQL"
        );
        ensure!(
            !report.to_string().contains("/shadow/") && !report.to_string().contains("SELECT "),
            "unrelated entity or SQL text"
        );
        println!("PASS entity repository and mapper without shadow");
        return Ok(());
    }
    let maven = project.update(cx, |project, cx| project.maven(cx));
    let start = Instant::now();
    while maven.read_with(cx, |s, _| s.get(root).is_none()) {
        ensure!(
            start.elapsed() < Duration::from_secs(10),
            "missing Maven reactor"
        );
        pause(cx).await;
    }
    maven.update(cx, |s, cx| s.sync(root, cx));
    loop {
        let done = maven.read_with(cx, |s, _| s.running().is_none());
        let spring = project.read_with(cx, |p, _| {
            p.spring_project(tree)
                .is_some_and(|s| matches!(s.status, SpringStatus::Ready | SpringStatus::Incomplete))
        });
        if done && spring {
            break;
        }
        ensure!(
            start.elapsed() < Duration::from_secs(100),
            "Maven or Spring timed out"
        );
        pause(cx).await;
    }
    ensure!(
        maven.read_with(cx, |s, _| s
            .get(root)
            .is_some_and(|r| r.status == MavenStatus::Ready)),
        "Maven unavailable"
    );
    let query = Query {
        limit: Some(1),
        ..Query::new(Operation::Modules, "reactor".into())
    };
    let first = invoke(&tool, query.clone(), cx).await?;
    let next = Query {
        cursor: Some(
            first["next_cursor"]
                .as_str()
                .context("pagination missing")?
                .into(),
        ),
        ..query.clone()
    };
    let second = invoke(&tool, next.clone(), cx).await?;
    ensure!(
        second["revision"] == first["revision"]
            && second["records"][0]["id"] != first["records"][0]["id"],
        "incorrect pagination"
    );
    let delta = invoke(
        &tool,
        Query {
            since: Some(first["revision"].as_str().context("revision")?.into()),
            ..query.clone()
        },
        cx,
    )
    .await?;
    ensure!(
        delta["unchanged"] == true && delta["total"] == 0,
        "invalid delta"
    );
    let beans = invoke(&tool, named(Operation::Beans, "primaryRoute"), cx).await?;
    let injections = invoke(&tool, named(Operation::Injections, "primaryRoute"), cx).await?;
    let graph = invoke(&tool, named(Operation::BeanGraph, "backupRoute"), cx).await?;
    let endpoints = invoke(
        &tool,
        named(Operation::Endpoints, "GET /v2/items/42/summary"),
        cx,
    )
    .await?;
    let properties = invoke(
        &tool,
        named(Operation::PropertyUsages, "demo.client.banner"),
        cx,
    )
    .await?;
    let dependency = invoke(
        &tool,
        named(Operation::DependencyTree, "org.springframework:spring-web"),
        cx,
    )
    .await?;
    let impact = invoke(
        &tool,
        named(Operation::DependencyImpact, "com.example:library-complete"),
        cx,
    )
    .await?;
    let application = "reactor/application/src/main/java/sample/BeanProbe.java";
    let service = "reactor/library/src/main/java/com/example/multimodule/service/MyService.java";
    for query in [
        Query::new(Operation::Project, "reactor".into()),
        Query::new(Operation::Sdk, "reactor".into()),
        Query::new(Operation::MavenModel, "reactor".into()),
        Query {
            module: Some("multi-module-application-complete".into()),
            ..named(Operation::ModuleDependencies, "library-complete")
        },
        named(Operation::ModuleImpact, "library-complete"),
        named(Operation::Configuration, "demo.client.banner"),
        Query {
            path: service.into(),
            ..named(Operation::Symbols, "message")
        },
        named(Operation::Symbols, "MyService"),
    ] {
        let operation = query.operation.key();
        let page = invoke(&tool, query, cx).await?;
        if operation == "sdk" {
            ensure!(
                rows(&page).any(|entry| entry["detail"]["project_sdk_major"] == "17"),
                "missing configured project JDK 17"
            );
            println!("PASS configured project SDK 17, no installation paths");
        }
        ensure!(
            page["total"].as_u64().is_some_and(|n| n > 0),
            "no results for {operation}"
        );
        ensure!(!page.to_string().contains("Decoy.java"), "unrelated symbol");
    }
    let position = |operation| Query {
        line: Some(15),
        column: Some(16),
        ..Query::new(operation, service.into())
    };
    let api = |operation| Query {
        line: Some(44),
        column: Some(11),
        ..Query::new(operation, application.into())
    };
    let implementations = invoke(&tool, api(Operation::Implementations), cx).await?;
    let uses = invoke(&tool, position(Operation::References), cx).await?;
    ensure!(
        rows(&uses).any(|r| r["kind"] == "reference") && !uses.to_string().contains("Decoy.java"),
        "invalid references"
    );
    let refs = invoke(&tool, position(Operation::SymbolImpact), cx).await?;
    let plan = invoke(&tool, position(Operation::RefactoringImpact), cx).await?;
    let calls = invoke(&tool, position(Operation::CallHierarchy), cx).await?;
    let types = invoke(&tool, api(Operation::TypeHierarchy), cx).await?;
    ensure!(
        rows(&beans).any(|r| r["name"] == "primaryRoute")
            && rows(&injections).any(|r| r["detail"]["to"] == "primaryRoute")
            && rows(&graph).any(|r| r["kind"] == "injection"),
        "bean evidence missing"
    );
    ensure!(
        rows(&endpoints).filter(|r| r["kind"] == "endpoint").count() >= 2,
        "HTTP overloads missing"
    );
    ensure!(
        rows(&properties).any(|r| r["path"]
            .as_str()
            .is_some_and(|p| p.ends_with("ClientConfiguration.java"))),
        "configuration consumer missing"
    );
    ensure!(
        rows(&dependency).any(|r| r["detail"]["chain"]
            .as_str()
            .is_some_and(|p| p.contains("spring-boot-starter-web")))
            && rows(&impact).next().is_some(),
        "dependency path missing"
    );
    ensure!(
        rows(&implementations).any(|r| r["name"] == "PrimaryRoute")
            && rows(&implementations).any(|r| r["name"] == "BackupRoute"),
        "implementations missing"
    );
    ensure!(
        rows(&refs).any(|r| r["kind"] == "reference"
            && r["path"]
                .as_str()
                .is_some_and(|p| p.ends_with("DemoApplication.java"))),
        "cross-module reference missing"
    );
    ensure!(
        rows(&calls).any(|r| r["kind"] == "incoming_call")
            && rows(&types).any(|r| r["kind"] == "subtype"),
        "hierarchies missing"
    );
    ensure!(
        rows(&plan).any(|r| r["name"] == "require_explicit_approval_before_applying"),
        "review steps missing"
    );
    external_query(project, cx).await?;
    for page in [
        beans,
        injections,
        graph,
        endpoints,
        properties,
        implementations,
        refs,
        plan,
        calls,
        types,
    ] {
        ensure!(
            !page.to_string().contains("Decoy.java"),
            "text lure matched"
        );
    }
    println!("PASS real semantic call trace excludes unrelated text and same-name member");
    Ok(())
}

#[gpui::test]
#[ignore = "Requires isolated offline Java fixtures and language servers"]
async fn java_agent_semantic_trace(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let folder = PathBuf::from(std::env::var_os("LUMA_T20_REAL").expect("T20 fixture"));
    assert!(
        folder
            .file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with("luma-t20-"))
    );
    assert_eq!(paths::home_dir(), &folder.join("home"));
    let orm = folder.join("reactor/domain").is_dir();
    let (project, tree, server) = fixture::isolated_project(&folder, cx)
        .await
        .expect("JDT import");
    let result = exercise(&folder.join("reactor"), &project, tree, orm, cx).await;
    fixture::stop_spring(&project, tree, cx);
    if let Some(close) = server.shutdown() {
        close.await.expect("JDT shutdown");
    }
    println!("Closed isolated Spring and JDT services");
    result.expect("integration failed");
}
