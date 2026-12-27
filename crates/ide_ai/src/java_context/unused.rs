use super::{Grant, Query, ToolPermissionDecision, java_context_permission, targets};
use agent_settings::AgentSettings;
use fs::FakeFs;
use futures::StreamExt as _;
use gpui::TestAppContext;
use language::{FakeLspAdapter, Language, LanguageConfig, LanguageMatcher};
use lsp::{
    DidOpenTextDocumentParams, FakeLanguageServer, Position, Range,
    notification::{DidOpenTextDocument, PublishDiagnostics},
};
use project::Project;
use project::{
    java_context::Operation,
    java_project::JavaImportStatus,
    trusted_worktrees::{self, PathTrust, TrustedWorktrees},
};
use serde_json::{Value, json};
use settings::ToolPermissionMode;
use settings::{Settings as _, SettingsStore};
use std::sync::Arc;
use std::{path::Path, time::Duration};
use util::path;

const SOURCE: &str = include_str!("fixtures/Decoy.java");
const RELATIVE: &str = "reactor/src/sample/Decoy.java";

fn java_adapter() -> FakeLspAdapter {
    FakeLspAdapter {
        name: "jdtls",
        initializer: Some(Box::new(|server| {
            server.set_request_handler::<lsp::request::ExecuteCommand, _, _>(|params, _| {
                let output = match params.command.as_str() {
                    "java.project.getAll" => {
                        json!([lsp::Uri::from_file_path(path!("/reactor")).expect("fixture URI")])
                    }
                    "java.project.listSourcePaths" => json!({
                        "status":true,
                        "data":[{"projectName":"sample","path":path!("/reactor/src")}]
                    }),
                    "java.project.getSettings" => json!({
                        "org.eclipse.jdt.ls.core.natureIds":["org.eclipse.jdt.core.javanature"],
                        "org.eclipse.jdt.ls.core.classpathEntries":[{"kind":3,"path":path!("/reactor/src")}]
                    }),
                    unexpected => panic!("unexpected JDT command {unexpected}"),
                };
                async move { Ok(Some(output)) }
            });
        })),
        capabilities: lsp::ServerCapabilities {
            text_document_sync: Some(lsp::TextDocumentSyncCapability::Kind(
                lsp::TextDocumentSyncKind::INCREMENTAL,
            )),
            ..Default::default()
        },
        ..Default::default()
    }
}

fn method_range() -> Range {
    Range::new(Position::new(29, 26), Position::new(29, 40))
}

fn publish(
    server: &FakeLanguageServer,
    document: &DidOpenTextDocumentParams,
    version: Option<i32>,
    clear: bool,
    cx: &mut TestAppContext,
) {
    // JDT LS 1.62.0-SNAPSHOT published this IProblem for Decoy.java without
    // a version. The message is a sentinel because the original stays local.
    let diagnostics = if clear {
        Vec::new()
    } else {
        vec![lsp::Diagnostic {
            range: method_range(),
            code: Some(lsp::NumberOrString::String("603979894".into())),
            source: Some("Java".into()),
            severity: Some(lsp::DiagnosticSeverity::WARNING),
            tags: Some(vec![lsp::DiagnosticTag::UNNECESSARY]),
            message: "local report sentinel".into(),
            ..Default::default()
        }]
    };
    server.notify::<PublishDiagnostics>(lsp::PublishDiagnosticsParams {
        uri: document.text_document.uri.clone(),
        version,
        diagnostics,
    });
    cx.run_until_parked();
}

async fn invoke(
    grant: &Grant,
    query: Query,
    allow: bool,
    cx: &mut TestAppContext,
) -> Result<Value, String> {
    let operation = query.operation.key();
    assert_eq!(
        targets(&query, None),
        [format!("{operation} {}", query.path)]
    );
    assert_eq!(
        cx.update(|cx| grant.policy(&query, cx))
            .expect("shared root"),
        ToolPermissionDecision::Confirm
    );
    let page = grant
        .lookup(query, allow, &mut cx.to_async())
        .await
        .map_err(|error| error.to_string())?;
    let result = serde_json::to_string(&page).expect("response");
    let page: Value = serde_json::from_str(&result).expect("structured context");
    assert_eq!(page["operation"], operation);
    assert!(
        page["revision"]
            .as_str()
            .is_some_and(|revision| revision.len() == 64)
    );
    let records = page["records"].as_array().expect("records");
    for record in records {
        assert_eq!(record["path"], RELATIVE);
        assert_eq!(record["range"]["start"]["line"], 29);
    }
    for excluded in [
        "local report sentinel",
        "myService.message()",
        "primaryRoute",
        "ItemApi",
        "demo.client.banner",
        "file://",
        "/reactor/",
        "private static",
    ] {
        assert!(!result.contains(excluded));
    }
    Ok(page)
}

fn check_method(page: &Value, kind: &str) {
    let records = page["records"].as_array().expect("records");
    assert_eq!(records.len(), 1);
    let row = records.first().expect("published method");
    assert_eq!(row["kind"], kind);
    assert_eq!(row["name"], "unusedHelper");
    assert_eq!(row["module"], "sample");
    assert_eq!(row["path"], RELATIVE);
    assert_eq!(row["range"], json!(method_range()));
    assert_eq!(row["confidence"], "candidate");
    assert_eq!(row["source"], "jdtls");
    assert_eq!(row["detail"]["method"], "textDocument/publishDiagnostics");
    assert_eq!(row["detail"]["problem_id"], "603979894");
    assert_eq!(row["detail"]["severity"], "warning");
    assert_eq!(row["detail"]["symbol_kind"], "method");
    assert_eq!(page["complete"], false);
    let reasons = page["reasons"].as_array().expect("limitations");
    assert!(reasons.contains(&json!("implicit_usage_requires_review")));
    assert!(reasons.contains(&json!("jdt_published_diagnostics_only")));
}

#[gpui::test]
async fn java_unused_diagnostic_trace(cx: &mut TestAppContext) {
    cx.update(|cx| {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        trusted_worktrees::init(Default::default(), cx);
        let mut settings = AgentSettings::get_global(cx).clone();
        settings.tool_permissions.default = ToolPermissionMode::Confirm;
        AgentSettings::override_global(settings, cx);
    });
    let root = Path::new(path!("/reactor"));
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(root, json!({"src":{"sample":{"Decoy.java":SOURCE}}}))
        .await;
    let project = Project::test_with_worktree_trust(fs, [root], cx).await;
    let (tree, worktrees, mut servers) = project.read_with(cx, |project, cx| {
        let languages = project.languages();
        languages.add(Arc::new(Language::new(
            LanguageConfig {
                name: "Java".into(),
                matcher: Arc::new(LanguageMatcher {
                    path_suffixes: vec!["java".into()],
                    ..Default::default()
                }),
                ..Default::default()
            },
            None,
        )));
        (
            project.worktrees(cx).next().expect("tree").read(cx).id(),
            project.worktree_store(),
            languages.register_fake_lsp("Java", java_adapter()),
        )
    });
    cx.update(|cx| {
        TrustedWorktrees::try_get_global(cx)
            .expect("trust")
            .update(cx, |trust, cx| {
                trust.trust(
                    &worktrees,
                    [PathTrust::Worktree(tree)].into_iter().collect(),
                    cx,
                )
            })
    });
    let (buffer, _registration) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp(root.join("src/sample/Decoy.java"), cx)
        })
        .await
        .expect("open source");
    let mut server = servers.next().await.expect("registered JDT adapter");
    let opened = server.receive_notification::<DidOpenTextDocument>().await;
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    project.read_with(cx, |project, _| {
        assert_eq!(
            project.java_project(tree).expect("Java import").status(),
            &JavaImportStatus::Ready
        )
    });
    assert_eq!(opened.text_document.text, SOURCE);
    let grant = cx
        .update(|cx| Grant::new(&project, "reactor".into(), cx))
        .expect("trusted root");
    let foreign = Query::new(Operation::Modules, "another".into());
    assert!(cx.update(|cx| grant.policy(&foreign, cx)).is_err());
    let unused = Query::new(Operation::Unused, "reactor".into());
    let diagnostics = Query::new(Operation::Diagnostics, RELATIVE.into());
    let before = invoke(&grant, unused.clone(), true, cx)
        .await
        .expect("before publish");
    assert_eq!(before["records"], json!([]));

    publish(&server, &opened, None, false, cx);
    let denied = invoke(&grant, unused.clone(), false, cx).await;
    assert_eq!(
        denied.expect_err("declined"),
        "java_context_permission_denied"
    );
    let report = invoke(&grant, unused.clone(), true, cx)
        .await
        .expect("unused");
    check_method(&report, "unused");
    let full = invoke(&grant, diagnostics.clone(), true, cx)
        .await
        .expect("diagnostics");
    check_method(&full, "diagnostic");
    let other = Query {
        name: Some("message".into()),
        ..unused.clone()
    };
    let unrelated = invoke(&grant, other, true, cx)
        .await
        .expect("unrelated same name");
    assert_eq!(unrelated["records"], json!([]));

    // Advance the document version without changing the saved source or
    // relying on a second didOpen while the worktree still holds the buffer.
    buffer.update(cx, |buffer, cx| buffer.edit([(0..0, " ")], None, cx));
    cx.run_until_parked();
    assert!(buffer.update(cx, |buffer, cx| buffer.undo(cx)).is_some());
    cx.run_until_parked();
    assert_eq!(buffer.read_with(cx, |b, _| b.text()), SOURCE);
    assert!(!buffer.read_with(cx, |b, _| b.is_dirty()));
    let mut updated = opened.clone();
    updated.text_document.version = project
        .read_with(cx, |project, cx| {
            project
                .lsp_store()
                .read(cx)
                .current_document_version(buffer.read(cx), server.server.server_id())
        })
        .expect("updated JDT document");
    assert!(updated.text_document.version > opened.text_document.version);
    publish(
        &server,
        &opened,
        Some(opened.text_document.version),
        false,
        cx,
    );
    let stale = invoke(&grant, unused, true, cx)
        .await
        .expect("stale problem");
    assert_eq!(stale["records"], json!([]));
    publish(
        &server,
        &updated,
        Some(updated.text_document.version),
        false,
        cx,
    );
    publish(
        &server,
        &opened,
        Some(opened.text_document.version),
        true,
        cx,
    );
    let current = invoke(&grant, diagnostics.clone(), true, cx)
        .await
        .expect("current problem");
    check_method(&current, "diagnostic");
    let reviewed = cx
        .update(|cx| grant.session.query(diagnostics.clone(), cx))
        .await
        .expect("review");
    assert!(cx.update(|cx| grant.session.current(&reviewed, cx)));
    cx.update(|cx| {
        let mut settings = AgentSettings::get_global(cx).clone();
        settings
            .tool_permissions
            .tools
            .entry("java_context".into())
            .or_default()
            .always_deny
            .push(
                agent_settings::CompiledRegex::new("Decoy[.]java$", false)
                    .expect("fixture pattern"),
            );
        AgentSettings::override_global(settings, cx);
    });
    let denied = invoke(
        &grant,
        Query::new(Operation::Diagnostics, "reactor".into()),
        true,
        cx,
    )
    .await;
    cx.update(|cx| {
        let mut settings = AgentSettings::get_global(cx).clone();
        settings.tool_permissions.tools.remove("java_context");
        let original = settings.clone();
        let rules = settings
            .tool_permissions
            .tools
            .entry("java_context".into())
            .or_default();
        rules.default = Some(ToolPermissionMode::Deny);
        rules.always_confirm.push(
            agent_settings::CompiledRegex::new("^diagnostics reactor$", false)
                .expect("confirm query root"),
        );
        AgentSettings::override_global(settings, cx);
        let root = Query::new(Operation::Diagnostics, "reactor".into());
        assert_eq!(
            java_context_permission(&root, None, cx),
            ToolPermissionDecision::Confirm
        );
        assert!(
            matches!(
                java_context_permission(&root, Some(&reviewed), cx),
                ToolPermissionDecision::Deny(_)
            ),
            "an approved query cannot override a denied location"
        );
        let settings = original;
        AgentSettings::override_global(settings, cx);
    });
    publish(
        &server,
        &updated,
        Some(updated.text_document.version),
        true,
        cx,
    );
    assert!(
        !cx.update(|cx| grant.session.current(&reviewed, cx)),
        "same-version diagnostic clear must expire the preview"
    );
    assert!(
        denied.is_err(),
        "the returned site must respect its own deny rule"
    );
    let cleared = invoke(&grant, diagnostics, true, cx).await.expect("clear");
    assert_eq!(cleared["records"], json!([]));
    assert!(!buffer.read_with(cx, |buffer, _| buffer.is_dirty()));

    cx.update(|cx| {
        TrustedWorktrees::try_get_global(cx)
            .expect("trust")
            .update(cx, |trust, cx| {
                trust.restrict(
                    worktrees.downgrade(),
                    [PathTrust::Worktree(tree)].into_iter().collect(),
                    cx,
                )
            });
        assert!(!grant.current(cx));
    });
    let revoked = grant
        .lookup(
            Query::new(Operation::Diagnostics, RELATIVE.into()),
            true,
            &mut cx.to_async(),
        )
        .await;
    assert_eq!(
        revoked.expect_err("withdrawn trust").to_string(),
        "java_context_permission_denied"
    );
}
