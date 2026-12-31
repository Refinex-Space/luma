use super::{
    Recording,
    acp::{self, PRIMARY, Relay},
    gate,
};
use acp_thread::{AcpThread, ThreadStatus};
use agent_servers::{AcpIdeStatus, AcpIdeTools, code};
use anyhow::{Context as _, Result, bail, ensure};
use editor::{Editor, SelectionEffects, scroll::Autoscroll};
use git_ui::unstaged_diff::UnstagedDiff;
use gpui::{App, Entity, Focusable as _, Modifiers, VisualTestAppContext, point, px};
use language::{Buffer, FakeLspAdapter, Language, LanguageConfig, LanguageMatcher};
use project::{java_project::JavaImportStatus, spring::SpringStatus};
use serde_json::{Value, json};
use std::{
    env, fs,
    io::Write as _,
    ops::Range,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};
use workspace::{AppState, SaveIntent, Workspace};

pub(super) const SERVICE: &str = "shop/src/main/java/shop/OrderService.java";
pub(super) const CHECKOUT: &str = "ui/Checkout.tsx";
const POLICY: &str = "policy/src/main/java/policy/OrderService.java";
const TEST: &str = "shop/src/test/java/shop/OrderServiceTest.java";
const ORIGINAL: &str = "charge(Math.max(1, count), unitPrice)";
const UNSAVED: &str = "charge(count == 0 ? 1 : count, unitPrice)";
const REPAIRED: &str = "charge(count, unitPrice)";
const CONCURRENT: &str = "charge(count, unitPrice) + 5";
const COMPONENT: &str = "OrderTotal cents=\"1200\"";
const FIXED_COMPONENT: &str = "OrderTotal cents={1200}";
pub(super) const PROMPT: &str =
    "检查选区的定义和调用关系，修复空订单计费。保存后运行 OrderServiceTest 并审阅差异。";
pub(super) const FRONTEND: &str = "定位结账组件的类型错误，预览修复并复查诊断。";
const TOOL: &str = "luma_code_v1";
type Step = (&'static str, &'static str, Option<&'static str>);
const JAVA: &[Step] = &[
    ("selection", "selection", None),
    ("definition", "definition", None),
    ("references", "references", None),
    ("callers", "callers", None),
    ("diagnostics", "diagnostics", None),
    ("modules", "java", Some("modules")),
    ("unindexed", "spring", Some("beans")),
    ("failure", "test", Some("OrderServiceTest")),
    ("decline", "replace", Some("charge(unitPrice)")),
    ("preview", "replace", Some(REPAIRED)),
    ("test", "test", Some("OrderServiceTest")),
    ("spring", "spring", Some("beans")),
    ("recheck", "diagnostics", None),
    ("git", "git", None),
    ("diff", "diff", None),
    ("conflict", "replace", Some("charge(1, unitPrice)")),
];
const TSX: &[Step] = &[
    ("component", "selection", None),
    ("tsx-definition", "definition", None),
    ("tsx-references", "references", None),
    ("tsx-error", "diagnostics", None),
    ("tsx-preview", "replace", Some(FIXED_COMPONENT)),
    ("tsx-clean", "diagnostics", None),
    ("revoked", "selection", None),
];

pub(crate) fn configure(
    output: &Path,
    app: &AppState,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    let root = output.join("orders");
    ensure!(
        root.is_absolute() && root.canonicalize()? == root && root.join(".git/index").is_file()
    );
    let home = output.join("offline");
    let sdk = project::java_runtime::inspect_jdk(
        Path::new(&env::var("JAVA_HOME")?),
        std::slice::from_ref(&root),
    )?;
    // A fresh JDT workspace may omit the inferred VM until the first full
    // classpath refresh. Supply the same verified SDK to both test services.
    let runtimes = json!([{"name":format!("JavaSE-{}",sdk.major),"path":sdk.home,"default":true}]);
    let settings = json!({
        "theme":"Luma Dark",
        "maven":{"auto_import":false,"offline":true,"local_repository":home.join(".m2/repository")},
        "jdk":{"projects":{(root.to_str().context("project path")?):{
            "sdk":env::var("JAVA_HOME")?, "spring":env::var("JAVA_HOME")?
        }}},
        "lsp":{
            "spring-boot":{"settings":{"server_jar":env::var("LUMA_TEST_SPRING_JAR")?}},
            "jdtls":{
                "settings":{"java":{"configuration":{"runtimes":runtimes}}},
                "binary":{"path":env::var("LUMA_IDE_TEST_JDTLS")?,
                    "arguments":[format!("--jvm-arg=-Duser.home={}", home.display()),
                        "--jvm-arg=-Xms128m", "-data", home.join("jdt-workspace"),
                        "-configuration", home.join("jdt-config")],
                    "env":{"HOME": home, "JAVA_HOME":env::var("JAVA_HOME")?}},
                "initialization_options":{"settings":{"java":{
                    "import":{"maven":{"enabled":true}, "gradle":{"enabled":false}},
                    "configuration":{"updateBuildConfiguration":"automatic","runtimes":runtimes},
                    "maven":{"offline":{"enabled":true}}}}}
            },
            "vtsls":{"binary":{"path":env::var("LUMA_IDE_TEST_NODE")?,
                "arguments":[env::var("LUMA_IDE_TEST_VTSLS")?, "--stdio"]}}
        }
    });
    cx.update_global::<settings::SettingsStore, _>(|store, cx| {
        store.set_user_settings(&settings.to_string(), cx).result()
    })?;
    for (name, suffix, server) in [
        ("Java", "java", "jdtls"),
        ("TypeScriptReact", "tsx", "vtsls"),
    ] {
        app.languages.add(Arc::new(Language::new(
            LanguageConfig {
                name: name.into(),
                matcher: Arc::new(LanguageMatcher {
                    path_suffixes: vec![suffix.into()],
                    ..Default::default()
                }),
                ..Default::default()
            },
            None,
        )));
        // Supply adapter metadata only. The explicit binaries above run over
        // stdio through Project. No fake server or message handlers are registered.
        app.languages.register_lsp_adapter(
            name.into(),
            Arc::new(FakeLspAdapter {
                name: server,
                ..Default::default()
            }),
        );
    }
    Ok(())
}

fn checks(label: &str, result: &Value) -> Result<()> {
    let data = &result["data"];
    let sites = result["locations"]
        .as_array()
        .context("missing IDE locations")?;
    ensure!(
        sites
            .iter()
            .all(|site| site["worktree"].is_u64() && site["revision"].is_string())
    );
    let contains = |path: &str| sites.iter().any(|site| site["path"] == path);
    match label {
        "selection" => ensure!(data["unsaved"] == true && data["text"] == UNSAVED),
        "definition" => ensure!(data["status"] == "ok" && contains(POLICY)),
        "references" | "callers" => {
            ensure!(data["status"] == "ok" && contains(POLICY) && contains(SERVICE));
            if label == "references" {
                ensure!(
                    sites
                        .iter()
                        .any(|site| site["path"] == POLICY && site["line"] == 34)
                        && sites
                            .iter()
                            .any(|site| site["path"] == SERVICE && site["line"] == 29)
                        && !sites
                            .iter()
                            .any(|site| site["path"] == POLICY && site["line"] == 33),
                    "Reference search confused the single-argument overload with its call"
                );
            }
        }
        "modules" => {
            ensure!(data.to_string().contains("policy") && data.to_string().contains("shop"))
        }
        "unindexed" => ensure!(data["reason"] == "unsaved_document_not_indexed"),
        "spring" => ensure!(
            data["records"]
                .as_array()
                .is_some_and(
                    |records| records.iter().any(|bean| bean["source"] == "spring_tools"
                        && bean["module"] == "shop"
                        && bean["kind"] == "bean"
                        && bean["name"] == "orderService"
                        && bean["detail"]["type"] == "shop.OrderService")
                )
        ),
        "diagnostics" | "recheck" => ensure!(data["diagnostics"].is_array()),
        "failure" => ensure!(
            data["success"] == false
                && data["exitCode"] == 1
                && contains(TEST)
                && data["tests"] == "Tests run: 2, Failures: 1, Errors: 0, Skipped: 0"
        ),
        "test" => ensure!(
            data["success"] == true
                && data["exitCode"] == 0
                && data["tests"] == "Tests run: 2, Failures: 0, Errors: 0, Skipped: 0"
        ),
        "diff" => ensure!(
            data["unstaged"].to_string().contains(REPAIRED)
                && data["staged"].to_string().contains(ORIGINAL)
        ),
        "preview" | "tsx-preview" => ensure!(data["applied"] == true),
        "component" => ensure!(data["text"] == COMPONENT),
        "tsx-definition" => ensure!(contains("ui/OrderTotal.tsx")),
        "tsx-references" => ensure!(data["status"] == "ok" && sites.len() > 1),
        "tsx-error" => ensure!(data["diagnostics"].to_string().contains("2322") && sites.len() > 1),
        "tsx-clean" => ensure!(
            data["diagnostics"] == json!([])
                && data["removed"]
                    .as_array()
                    .is_some_and(|rows| !rows.is_empty())
        ),
        "git" => ensure!(data.to_string().contains("main")),
        _ => bail!("unexpected result {label}"),
    }
    Ok(())
}

pub(super) fn exercise(relay: &mut Relay, gates: &Path, frontend: bool) -> Result<()> {
    let (start, steps) = if frontend { (200, TSX) } else { (100, JAVA) };
    let list = relay.request(start - 1, "tools/list", json!({}))?;
    ensure!(
        list["tools"].as_array().is_some_and(|tools| tools
            .iter()
            .filter(|tool| tool["name"] == TOOL)
            .count()
            == 1)
    );
    let mut reference = Value::Null;
    for (index, &(label, action, value)) in steps.iter().enumerate() {
        let id = start + index as u64;
        let mut arguments = json!({"action":action});
        if action != "selection" {
            arguments["reference"] = reference.clone();
        }
        if let Some(value) = value {
            arguments["value"] = json!(value);
        }
        let response = relay.request(
            id,
            "tools/call",
            json!({"name":TOOL,"arguments":arguments,
            "_meta":{"ai.opencode/sessionID":PRIMARY}}),
        )?;
        let result = &response["structuredContent"];
        let rejected = response["isError"] == true;
        let record = if rejected {
            ensure!(result.is_null());
            if label == "conflict" {
                ensure!(response["content"][0]["text"] == "stale");
            }
            json!({"label":label,"action":action,"rejected":true,"reason":response["content"][0]["text"]})
        } else {
            ensure!(
                result["version"] == 1
                    && result["action"] == action
                    && result["reference"].is_string()
            );
            reference = result["reference"].clone();
            json!({"label":label,"action":action,"data":result["data"],"locations":result["locations"]})
        };
        fs::write(gates.join(format!("result-{id}")), record.to_string())?;
        ensure!(
            rejected == matches!(label, "decline" | "conflict" | "revoked"),
            "unexpected decision: {label}"
        );
        if !rejected {
            checks(label, result).with_context(|| format!("invalid {label} response"))?;
        }
        acp::fence(gates, id)?;
    }
    acp::message(
        PRIMARY,
        if frontend {
            "组件的类型错误已消失。撤权后再次读取选区被拒绝。"
        } else {
            "OrderServiceTest 已通过。第二次修改与编辑器中的新内容冲突，未覆盖用户输入。"
        },
    );
    Ok(())
}

fn pump(cx: &mut VisualTestAppContext, stage: &str, ready: impl Fn(&App) -> bool) -> Result<()> {
    let start = Instant::now();
    let mut elapsed = Duration::ZERO;
    loop {
        let delta = start.elapsed().saturating_sub(elapsed);
        if delta >= Duration::from_millis(16) {
            cx.advance_clock(delta);
            elapsed += delta;
        }
        cx.run_until_parked();
        if cx.read(&ready) {
            return Ok(());
        }
        ensure!(
            start.elapsed() < Duration::from_secs(55),
            "timed out at {stage}"
        );
        std::thread::yield_now();
    }
}

fn select(
    editor: &Entity<Editor>,
    needle: &str,
    recording: &Recording<'_>,
    cx: &mut VisualTestAppContext,
) -> Result<Range<usize>> {
    cx.update_window(recording.handle.into(), |_, window, cx| {
        let buffer = editor
            .read(cx)
            .active_buffer(cx)
            .context("missing editor buffer")?;
        let buffer = buffer.read(cx);
        let text = buffer.text();
        let start = text.find(needle).context("missing selection")?;
        let range = start..start + needle.len();
        let selection = buffer.offset_to_point(range.start)..buffer.offset_to_point(range.end);
        editor.update(cx, |editor, cx| {
            editor.change_selections(
                SelectionEffects::scroll(Autoscroll::center()),
                window,
                cx,
                |selections| selections.select_ranges([selection]),
            );
        });
        window.focus(&editor.focus_handle(cx), cx);
        window.refresh();
        Ok(range)
    })?
}

fn save(
    workspace: &Entity<Workspace>,
    recording: &Recording<'_>,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    let task = cx.update_window(recording.handle.into(), |_, window, cx| {
        workspace.update(cx, |workspace, cx| {
            workspace.save_active_item(SaveIntent::SaveWithoutFormat, window, cx)
        })
    })?;
    cx.background_executor.allow_parking();
    let result = cx.foreground_executor.block_test(task);
    cx.background_executor.forbid_parking();
    result
}

fn synced(workspace: &Workspace, buffer: &Entity<Buffer>, cx: &App) -> bool {
    let store = workspace.project().read(cx).lsp_store().read(cx);
    store
        .relevant_server_ids_for_capability_check(buffer, cx)
        .into_iter()
        .any(|id| {
            store
                .current_document_version(buffer.read(cx), id)
                .is_some()
                && store.language_server_for_id(id).is_some_and(|server| {
                    let capabilities = server.capabilities();
                    server.is_connected()
                        && !matches!(
                            capabilities.definition_provider,
                            None | Some(lsp::OneOf::Left(false))
                        )
                        && !matches!(
                            capabilities.references_provider,
                            None | Some(lsp::OneOf::Left(false))
                        )
                })
        })
}

fn has_type_error(buffer: &Entity<Buffer>, cx: &App) -> bool {
    let snapshot = buffer.read(cx).snapshot();
    snapshot
        .diagnostic_entries_in_range(0..snapshot.len(), false)
        .any(|entry| {
            entry
                .diagnostic
                .code
                .as_ref()
                .is_some_and(|code| format!("{code:?}").contains("2322"))
        })
}

fn details(recording: &Recording<'_>, cx: &mut VisualTestAppContext) -> Result<()> {
    cx.simulate_click(
        recording.handle.into(),
        point(px(1190.), px(56.)),
        Modifiers::none(),
    );
    cx.update_window(recording.handle.into(), |_, window, cx| {
        window.simulate_next_frame(cx)
    })?;
    cx.run_until_parked();
    Ok(())
}

fn open_tools(
    recording: &mut Recording<'_>,
    label: &str,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    details(recording, cx)?;
    ensure!(cx.read(|cx| {
        recording
            .panel
            .read(cx)
            .active_thread_view(cx)
            .is_some_and(|view| view.read(cx).details_visible())
    }));
    cx.simulate_click(
        recording.handle.into(),
        point(px(1068.), px(97.)),
        Modifiers::none(),
    );
    recording.frame(label, 350, cx)
}

fn visit_location(
    workspace: &Entity<Workspace>,
    editor: &Entity<Editor>,
    recording: &mut Recording<'_>,
    label: &str,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    let (path, line) = match label {
        "definition" => (POLICY, 23),
        "failure" => (TEST, 24),
        "tsx-error" => (CHECKOUT, 4),
        _ => bail!("unexpected location {label}"),
    };
    cx.simulate_click(
        recording.handle.into(),
        point(px(930.), px(552.)),
        Modifiers::none(),
    );
    recording.frame(&format!("{label}-source"), 350, cx)?;
    ensure!(
        cx.read(|cx| {
            let current = workspace.read(cx);
            current
                .active_item(cx)
                .and_then(|item| item.project_path(cx))
                .is_some_and(|site| {
                    site.path.as_unix_str() == path
                        && super::selected_line(current, cx) == Some(line)
                })
                && recording
                    .panel
                    .read(cx)
                    .active_thread_view(cx)
                    .is_some_and(|view| !view.read(cx).details_visible())
        }),
        "failed to open {path}:{line}"
    );
    ensure!(cx.update_window(recording.handle.into(), |_, window, cx| {
        workspace.update(cx, |workspace, cx| {
            workspace.activate_item(editor, true, true, window, cx)
        })
    })?);
    Ok(())
}

fn review(
    frame: &str,
    workspace: &Entity<Workspace>,
    editor: &Entity<Editor>,
    recording: &mut Recording<'_>,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    let repository = cx
        .read(|cx| workspace.read(cx).project().read(cx).active_repository(cx))
        .context("missing IDE repository")?;
    let path = cx
        .read(|cx| {
            repository
                .read(cx)
                .abs_path_to_repo_path(&recording.output.join("orders").join(SERVICE))
        })
        .context("service missing from Git repository")?;
    repository.update(cx, |repo, cx| repo.refresh_status(cx));
    pump(cx, "staged and unstaged Java changes", |cx| {
        repository
            .read(cx)
            .status_for_path(&path)
            .is_some_and(|entry| {
                let status = entry.status.staging();
                status.has_staged() && status.has_unstaged()
            })
    })?;
    cx.update_window(recording.handle.into(), |_, window, cx| {
        workspace.update(cx, |workspace, cx| {
            UnstagedDiff::deploy_at(workspace, None, window, cx)
        })
    })?;
    pump(cx, "working tree diff", |cx| {
        let active = workspace.read(cx);
        active.active_item_as::<UnstagedDiff>(cx).is_some()
            && active
                .active_item_as::<Editor>(cx)
                .is_some_and(|editor| editor.read(cx).text(cx).contains(REPAIRED))
    })?;
    recording.frame(frame, 500, cx)?;
    ensure!(cx.update_window(recording.handle.into(), |_, window, cx| {
        workspace.update(cx, |workspace, cx| {
            workspace.activate_item(editor, true, true, window, cx)
        })
    })?);
    Ok(())
}

fn manual_order_tests(directory: &Path, failing: bool) -> Result<()> {
    let executable = env::var_os("LUMA_IDE_TEST_MAVEN").context("No Maven fixture")?;
    let home = directory.join("offline");
    let project = directory.join("orders");
    ensure!(project.canonicalize()? == project && home.canonicalize()? == home);
    let result = std::process::Command::new(executable)
        .current_dir(&project)
        .env_clear()
        .env(
            "JAVA_HOME",
            env::var_os("JAVA_HOME").context("No JDK fixture")?,
        )
        .env("HOME", &home)
        .env("MAVEN_OPTS", format!("-Duser.home={}", home.display()))
        .env("MAVEN_SKIP_RC", "1")
        .env("PATH", "/usr/bin:/bin")
        .args([
            "-o",
            "-B",
            "-Dstyle.color=never",
            "-Dsurefire.failIfNoSpecifiedTests=false",
            "-Dtest=shop.OrderServiceTest",
            "test",
        ])
        .output()?;
    let output = String::from_utf8_lossy(&result.stdout);
    let summary = if failing {
        "Tests run: 2, Failures: 1, Errors: 0, Skipped: 0"
    } else {
        "Tests run: 2, Failures: 0, Errors: 0, Skipped: 0"
    };
    ensure!(
        result.status.success() != failing && output.contains(summary),
        "Unexpected manual Maven verdict"
    );
    if failing {
        ensure!(
            output.contains("OrderServiceTest.emptyOrder:24"),
            "Wrong failing test"
        );
    }
    println!("Editor verification · {summary}");
    Ok(())
}

fn manual_order(
    workspace: &Entity<Workspace>,
    editor: &Entity<Editor>,
    recording: &mut Recording<'_>,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    let selection = select(editor, ORIGINAL, recording, cx)?;
    cx.update_window(recording.handle.into(), |_, window, cx| {
        editor.update(cx, |editor, cx| {
            let point = editor::MultiBufferOffset(selection.start + 1);
            editor.change_selections(
                SelectionEffects::scroll(Autoscroll::center()),
                window,
                cx,
                |ranges| ranges.select_ranges([point..point]),
            );
        });
    })?;
    cx.dispatch_action(recording.handle.into(), editor::actions::TraceSymbolOrigins);
    pump(cx, "verified symbol origins", |cx| {
        workspace
            .read(cx)
            .active_modal::<lsp_locations::LspLocationsPicker>(cx)
            .is_some()
    })?;
    recording.frame("editor-origins", 400, cx)?;
    cx.dispatch_action(recording.handle.into(), menu::Cancel);
    pump(cx, "return from symbol origins", |cx| {
        workspace
            .read(cx)
            .active_modal::<lsp_locations::LspLocationsPicker>(cx)
            .is_none()
            && workspace.read(cx).active_item_as::<Editor>(cx).as_ref() == Some(editor)
    })?;
    cx.update_window(recording.handle.into(), |_, window, cx| {
        window.focus(&editor.focus_handle(cx), cx)
    })?;
    cx.dispatch_action(
        recording.handle.into(),
        editor::actions::GoToDefinition::default(),
    );
    pump(cx, "editor definition in policy", |cx| {
        let current = workspace.read(cx);
        current
            .active_project_path(cx)
            .is_some_and(|path| path.path.as_unix_str() == POLICY)
            && super::selected_line(current, cx) == Some(23)
    })?;
    recording.frame("editor-definition", 400, cx)?;
    let handle = recording.handle;
    let activate = |cx: &mut VisualTestAppContext| -> Result<()> {
        ensure!(cx.update_window(handle.into(), |_, window, cx| {
            workspace.update(cx, |workspace, cx| {
                workspace.activate_item(editor, true, true, window, cx)
            })
        })?);
        Ok(())
    };
    activate(cx)?;
    select(editor, ORIGINAL, recording, cx)?;
    cx.dispatch_action(
        recording.handle.into(),
        editor::actions::AnalyzeSymbolImpact,
    );
    pump(cx, "editor impact and both tests", |cx| {
        agent_ui::java_context::testing::ready(workspace.read(cx), cx)
            .ok()
            .flatten()
            .and_then(|snapshot| snapshot.page)
            .is_some_and(|page| {
                let methods = page
                    .records
                    .iter()
                    .filter(|row| row.kind == "related_test")
                    .map(|row| row.name.as_str())
                    .collect::<std::collections::BTreeSet<_>>();
                methods == std::collections::BTreeSet::from(["emptyOrder", "regularOrder"])
            })
    })?;
    recording.frame("editor-impact", 400, cx)?;
    activate(cx)?;
    manual_order_tests(recording.output, true)?;
    select(editor, ORIGINAL, recording, cx)?;
    cx.simulate_input(recording.handle.into(), REPAIRED);
    save(workspace, recording, cx)?;
    recording.frame("editor-saved", 400, cx)?;
    manual_order_tests(recording.output, false)?;
    review("editor-diff", workspace, editor, recording, cx)?;
    // Give the later approved Agent path the same original input and staged state.
    select(editor, REPAIRED, recording, cx)?;
    cx.simulate_input(recording.handle.into(), ORIGINAL);
    save(workspace, recording, cx)?;
    select(editor, ORIGINAL, recording, cx)?;
    println!("Editor order verified · definition 23 · two indirect tests · unstaged diff");
    Ok(())
}

pub(super) fn run(
    thread: &Entity<AcpThread>,
    workspace: &Entity<Workspace>,
    recording: &mut Recording<'_>,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    let directory = recording.output.join("orders");
    let mut report = fs::File::create_new(recording.output.join("calls.jsonl"))?;
    let tools = cx
        .read(|cx| AcpIdeTools::for_thread(thread, cx))
        .context("missing MCP bridge")?;
    ensure!(tools.status() == AcpIdeStatus::Discovered);
    let view = cx
        .read(|cx| recording.panel.read(cx).active_thread_view(cx))
        .context("missing agent view")?;
    for (path, prompt, steps, start, selection) in [
        (SERVICE, PROMPT, JAVA, 100, UNSAVED),
        (CHECKOUT, FRONTEND, TSX, 200, COMPONENT),
    ] {
        let absolute = directory.join(path);
        let before = fs::read_to_string(&absolute)?;
        let project = cx.read(|cx| workspace.read(cx).project().clone());
        let project_path = cx
            .read(|cx| project.read(cx).find_project_path(&absolute, cx))
            .context("missing IDE document")?;
        let tree = project_path.worktree_id;
        let task = cx.update_window(recording.handle.into(), |_, window, cx| {
            workspace.update(cx, |workspace, cx| {
                workspace.open_path(project_path, None, true, window, cx)
            })
        })?;
        cx.background_executor.allow_parking();
        let item = cx.foreground_executor.block_test(task);
        cx.background_executor.forbid_parking();
        let editor = item?.downcast::<Editor>().context("not an editor")?;
        let buffer = cx
            .read(|cx| editor.read(cx).active_buffer(cx))
            .context("missing buffer")?;
        if path == SERVICE {
            // Import and initial framework discovery can outlive the ACP peer's
            // response deadline. Finish them before starting a turn or editing.
            pump(cx, "JDT LS import", |cx| {
                project
                    .read(cx)
                    .java_project(tree)
                    .is_some_and(|java| java.status() == &JavaImportStatus::Ready)
                    && synced(workspace.read(cx), &buffer, cx)
            })?;
            let indexed = |cx: &App| {
                project.read(cx).spring_project(tree).is_some_and(|slot| {
                    matches!(slot.status, SpringStatus::Ready | SpringStatus::Incomplete)
                        && slot.pending_modules.is_empty()
                })
            };
            pump(cx, "initial Spring index", indexed)?;
            if cx.read(|cx| {
                project
                    .read(cx)
                    .spring_project(tree)
                    .is_some_and(|slot| slot.status == SpringStatus::Incomplete)
            }) {
                let report_index = |cx: &App| {
                    if let Some(slot) = project.read(cx).spring_project(tree) {
                        println!(
                            "Spring import revision={} modules={} pending={} issues={:?} omitted={:?}",
                            slot.revision,
                            slot.modules.len(),
                            slot.pending_modules.len(),
                            slot.issues.values().collect::<Vec<_>>(),
                            slot.index.as_ref().map(|index| index.omitted)
                        );
                    }
                };
                cx.read(report_index);
                println!("Incomplete initial Spring index. Reindexing after Java import.");
                project.update(cx, |project, cx| project.restart_spring_tools(tree, cx));
                pump(cx, "Spring index after import", |cx| {
                    project
                        .read(cx)
                        .spring_project(tree)
                        .is_some_and(|slot| slot.status == SpringStatus::Ready)
                })
                .inspect_err(|_| cx.read(report_index))?;
            }
            let selected = select(&editor, ORIGINAL, recording, cx)?;
            let request = project.update(cx, |project, cx| {
                let anchor = buffer.read(cx).anchor_after(selected.start);
                let symbol = project.java_symbol(buffer.clone(), anchor, cx)?;
                ensure!(symbol.spelling() == "charge");
                anyhow::Ok(project.java_usages(
                    &symbol,
                    project::java_project::JavaUsageKind::References,
                    cx,
                ))
            })?;
            cx.background_executor.allow_parking();
            let results = cx.foreground_executor.block_test(request);
            cx.background_executor.forbid_parking();
            let results = results?;
            let found = |path: &str, line: u32| {
                results.project.iter().any(|row| {
                    row.label == path
                        && row.range.start.line + 1 == line
                        && row.scope == project::java_project::JavaUsageScope::Production
                        && row.module.is_some()
                })
            };
            ensure!(
                found(POLICY, 34) && found(SERVICE, 29) && !found(POLICY, 33),
                "JDT LS did not resolve the production callers of the two-argument overload"
            );
            println!("Confirmed production callers of charge(int, int) in policy and shop");
            let session = project::java_context::Session::new(&project);
            let mut query = project::java_context::Query::new(
                project::java_context::Operation::SymbolImpact,
                format!("orders/{SERVICE}"),
            );
            let position = cx.read(|cx| buffer.read(cx).offset_to_point_utf16(selected.start));
            query.line = Some(position.row);
            query.column = Some(position.column);
            query.limit = Some(50);
            let request = cx.update(|cx| session.query(query, cx));
            cx.background_executor.allow_parking();
            let page = cx.foreground_executor.block_test(request);
            cx.background_executor.forbid_parking();
            let page = page?;
            let mut methods = page
                .records
                .iter()
                .filter(|record| record.kind == "related_test")
                .map(|record| {
                    ensure!(
                        record.site.path == format!("orders/{TEST}")
                            && record
                                .detail
                                .get("class")
                                .is_some_and(|name| name == "shop.OrderServiceTest")
                            && record.detail.get("depth").is_some_and(|depth| depth == "2")
                            && record
                                .detail
                                .get("call_path")
                                .is_some_and(|path| path.contains("OrderService.total")),
                        "Invalid indirect test identity"
                    );
                    anyhow::Ok(record.name.as_str())
                })
                .collect::<Result<Vec<_>>>()?;
            methods.sort_unstable();
            ensure!(
                methods == ["emptyOrder", "regularOrder"],
                "Unexpected related tests: {methods:?}, gaps: {:?}",
                page.reasons
            );
            println!("Confirmed both indirect tests through OrderService.total");
            manual_order(workspace, &editor, recording, cx)?;
            ensure!(
                fs::read_to_string(&absolute)? == before,
                "Editor verification did not restore its fixture"
            );
            cx.simulate_input(recording.handle.into(), UNSAVED);
        }
        let range = select(&editor, selection, recording, cx)?;
        recording.frame(
            if path == SERVICE {
                "unsaved"
            } else {
                "checkout"
            },
            450,
            cx,
        )?;
        let ready = pump(cx, path, |cx| {
            synced(workspace.read(cx), &buffer, cx)
                && if path == SERVICE {
                    project
                        .read(cx)
                        .java_project(tree)
                        .is_some_and(|java| java.status() == &JavaImportStatus::Ready)
                } else {
                    has_type_error(&buffer, cx)
                }
        });
        cx.read(|cx| {
            let project = project.read(cx);
            let store = project.lsp_store().read(cx);
            for id in store.relevant_server_ids_for_capability_check(&buffer, cx) {
                if let Some(server) = store.language_server_for_id(id) {
                    let capabilities = server.capabilities();
                    println!(
                        "IDE server {:?} version={:?} definition={:?} references={:?} callHierarchy={:?} encoding={:?} java={:?}",
                        server.name(),
                        store.current_document_version(buffer.read(cx), id),
                        capabilities.definition_provider,
                        capabilities.references_provider,
                        capabilities.call_hierarchy_provider,
                        capabilities.position_encoding,
                        project.java_project(tree).map(|java| java.status())
                    );
                }
            }
        });
        ready?;
        ensure!(fs::read_to_string(&absolute)? == before);
        if path == SERVICE {
            cx.update(|cx| code::register_test_task_owner(thread, cx));
            open_tools(recording, "tools", cx)?;
            ensure!(!cx.read(|cx| code::shared(thread, cx)));
            cx.simulate_click(
                recording.handle.into(),
                point(px(967.), px(477.)),
                Modifiers::none(),
            );
            recording.frame("share-edits", 350, cx)?;
            ensure!(
                cx.read(
                    |cx| code::report(thread, cx).is_some_and(|access| access.edits
                        && !access.tasks
                        && access
                            .locations
                            .first()
                            .is_some_and(|site| site.range == range
                                && site.path.path.as_unix_str() == SERVICE))
                ),
                "editor selection was not shared"
            );
            cx.simulate_click(
                recording.handle.into(),
                point(px(911.), px(500.)),
                Modifiers::none(),
            );
            recording.frame("shared", 350, cx)?;
            ensure!(
                cx.read(|cx| code::report(thread, cx).is_some_and(|access| access.tasks)),
                "task requests not enabled"
            );
            details(recording, cx)?;
        } else {
            cx.update(|cx| code::share(thread, &buffer, range, true, cx))?;
        }
        cx.update_window(recording.handle.into(), |_, window, cx| {
            view.update(cx, |view, cx| {
                view.message_editor
                    .update(cx, |editor, cx| editor.set_text(prompt, window, cx));
                view.send(window, cx);
            });
        })?;
        for (index, &(label, action, _)) in steps.iter().enumerate() {
            let number = start + index as u64;
            let advance = gate(number)?;
            let result = advance.with_file_name(format!("result-{number}"));
            pump(cx, label, |cx| {
                let current = thread.read(cx);
                current.pending_permission_requests().next().is_some()
                    || current.status() == ThreadStatus::Idle
                    || result.exists()
            })?;
            if label != "revoked" && !result.exists() {
                let (id, preview) = cx
                    .read(|cx| -> Result<_> {
                        let current = thread.read(cx);
                        let mut requests = current.pending_permission_requests();
                        let request = requests.next().context("missing approval")?;
                        ensure!(
                            requests.next().is_none() && code::is_approval(thread, request.id, cx)
                        );
                        Ok((
                            request.id,
                            code::report(thread, cx).context("missing preview")?.preview,
                        ))
                    })
                    .with_context(|| format!("missing {label} approval"))?;
                ensure!(preview.starts_with(action));
                if label == "preview" {
                    ensure!(preview.contains(UNSAVED) && preview.contains(REPAIRED));
                }
                if label == "test" {
                    ensure!(preview.contains("OrderServiceTest"));
                }
                recording.frame(label, 450, cx)?;
                if label == "conflict" {
                    select(&editor, REPAIRED, recording, cx)?;
                    cx.simulate_input(recording.handle.into(), CONCURRENT);
                    recording.frame("concurrent", 400, cx)?;
                }
                let right = cx.read(|cx| view.read(cx).list_state.viewport_bounds().right());
                let offset = if label == "decline" { 94. } else { 174. };
                cx.simulate_click(
                    recording.handle.into(),
                    point(right - px(offset), px(675.)),
                    Modifiers::none(),
                );
                cx.run_until_parked();
                ensure!(
                    cx.read(|cx| thread.read(cx).permission_request(id).is_none()),
                    "approval missed at {label}"
                );
            }
            pump(cx, label, |cx| {
                let current = thread.read(cx);
                current.token_usage().and_then(|usage| usage.used_tokens) == Some(1000 + number)
                    || matches!(current.status(), ThreadStatus::Idle)
            })?;
            let evidence =
                fs::read_to_string(&result).with_context(|| format!("no response to {label}"))?;
            writeln!(report, "{evidence}")?;
            ensure!(
                cx.read(|cx| thread
                    .read(cx)
                    .token_usage()
                    .and_then(|usage| usage.used_tokens))
                    == Some(1000 + number),
                "unexpected response to {label}"
            );
            match label {
                "definition" | "failure" | "test" | "tsx-error" => {
                    open_tools(recording, &format!("{label}-result"), cx)?;
                    if label == "test" {
                        details(recording, cx)?;
                    } else {
                        visit_location(workspace, &editor, recording, label, cx)?;
                    }
                }
                "decline" => ensure!(
                    cx.read(|cx| buffer.read(cx).text()) == before.replace(ORIGINAL, UNSAVED)
                ),
                "preview" | "tsx-preview" => {
                    let expected = if path == SERVICE {
                        before.replace(ORIGINAL, REPAIRED)
                    } else {
                        before.replace(COMPONENT, FIXED_COMPONENT)
                    };
                    ensure!(
                        cx.read(|cx| buffer.read(cx).text()) == expected
                            && fs::read_to_string(&absolute)? == before
                    );
                    recording.frame(
                        if path == SERVICE {
                            "applied"
                        } else {
                            "tsx-applied"
                        },
                        380,
                        cx,
                    )?;
                    save(workspace, recording, cx)?;
                    ensure!(fs::read_to_string(&absolute)? == expected);
                    pump(cx, "recheck", |cx| {
                        synced(workspace.read(cx), &buffer, cx) && !has_type_error(&buffer, cx)
                    })?;
                    if path == SERVICE {
                        pump(cx, "Spring Tools", |cx| {
                            project.read(cx).spring_project(tree).is_some_and(|spring| {
                                spring.status == SpringStatus::Ready
                                    && spring.pending_modules.is_empty()
                            })
                        })?;
                        println!(
                            "Spring status {:?}",
                            cx.read(|cx| project
                                .read(cx)
                                .spring_project(tree)
                                .map(|spring| spring.status.clone()))
                        );
                    }
                    recording.frame(
                        if path == SERVICE {
                            "saved"
                        } else {
                            "tsx-saved"
                        },
                        400,
                        cx,
                    )?;
                }
                "conflict" => {
                    ensure!(
                        cx.read(|cx| buffer.read(cx).text())
                            == before.replace(ORIGINAL, CONCURRENT)
                    );
                    ensure!(cx.read(|cx|code::report(thread,cx).is_some_and(|report|report.conflict)));
                    open_tools(recording, "preserved", cx)?;
                    details(recording, cx)?;
                }
                "diff" => review("unstaged", workspace, &editor, recording, cx)?,
                "tsx-clean" => {
                    cx.update(|cx| {
                        AcpIdeTools::for_thread(thread, cx)
                            .context("closed MCP connection")?
                            .toggle(cx)
                    })?;
                    ensure!(tools.status() == AcpIdeStatus::Revoked);
                    open_tools(recording, "ide-revoked", cx)?;
                    details(recording, cx)?;
                }
                "revoked" => recording.frame("revoked", 400, cx)?,
                _ => {}
            }
            fs::write(advance, [])?;
        }
        pump(cx, "completion", |cx| {
            thread.read(cx).status() == ThreadStatus::Idle
        })?;
        recording.frame(
            if path == SERVICE {
                "java-complete"
            } else {
                "complete"
            },
            500,
            cx,
        )?;
        if path == SERVICE && recording.output.join("sample.sqlite").is_file() {
            run_resources(thread, workspace, recording, cx)?;
        }
    }
    Ok(())
}

pub(super) const RESOURCES: &str = "查看已共享的数据库结构，核对仅元数据权限和停止共享后的状态。";
const RESOURCE_CHECKS: &[Step] = &[
    ("sources", "database.list", None),
    ("catalog", "database.catalog", None),
    (
        "describe",
        "database.describe",
        Some(r#"{"object":"invoices"}"#),
    ),
    (
        "denied",
        "database.describe",
        Some(r#"{"object":"invoices"}"#),
    ),
    (
        "metadata",
        "database.browse",
        Some(r#"{"object":"invoices"}"#),
    ),
    ("expired", "database.catalog", None),
];

pub(super) fn resource_requests(relay: &mut Relay, gates: &Path) -> Result<()> {
    let list = relay.request(299, "tools/list", json!({}))?;
    ensure!(list["tools"].as_array().is_some_and(|tools| {
        tools
            .iter()
            .filter(|tool| tool["name"] == "luma_resources_v1")
            .count()
            == 1
    }));
    let mut reference = Value::Null;
    for (index, &(label, action, value)) in RESOURCE_CHECKS.iter().enumerate() {
        let id = 300 + index as u64;
        let mut args = json!({"action":action});
        if index > 0 {
            args["reference"] = reference.clone();
        }
        if let Some(value) = value {
            args["value"] = json!(value);
        }
        let reply=relay.request(id,"tools/call",json!({"name":"luma_resources_v1","arguments":args,"_meta":{"ai.opencode/sessionID":PRIMARY}}))?;
        let rejected = reply["isError"] == true;
        let data = &reply["structuredContent"]["data"];
        let reason = if rejected {
            reply["content"][0]["text"].clone()
        } else {
            Value::Null
        };
        let valid = match label {
            "sources" => {
                reference = data["resources"][0]["reference"].clone();
                reference.is_string() && !data.to_string().contains("sample.sqlite")
            }
            "catalog" => data.to_string().contains("invoices"),
            "describe" => data.to_string().contains("cents"),
            "denied" => {
                rejected
                    && reason
                        .as_str()
                        .is_some_and(|reason| reason.contains("denied"))
            }
            "metadata" => rejected && data.is_null() && reason == "restricted",
            "expired" => rejected && reason == "not_shared",
            _ => false,
        };
        let entry = json!({"action":action,"label":label,"valid":valid,"rejected":rejected,"reason":reason});
        fs::write(gates.join(format!("resource-{id}")), entry.to_string())?;
        ensure!(valid, "invalid resource reply {label}");
        acp::fence(gates, id)?;
    }
    acp::message(
        PRIMARY,
        "invoices 表中有 cents 列。只读到了结构，撤销后访问已被拒绝。",
    );
    Ok(())
}

fn run_resources(
    thread: &Entity<AcpThread>,
    workspace: &Entity<Workspace>,
    recording: &mut Recording<'_>,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    use agent_servers::resources;
    let view = cx
        .read(|cx| recording.panel.read(cx).active_thread_view(cx))
        .context("closed view")?;
    cx.update(|cx| code::unshare(thread, cx));
    let mut report = fs::File::create_new(recording.output.join("resources.jsonl"))?;
    let (_panel, reference) = cx.update_window(recording.handle.into(), |_, window, cx| {
        let target = agent_ui::resource_target(workspace, cx)?;
        ensure!(target.thread_id() == thread.entity_id(), "incorrect target");
        database_ui::share_sqlite_fixture(
            workspace,
            &target,
            &recording.output.join("sample.sqlite"),
            window,
            cx,
        )
    })??;
    open_tools(recording, "resource-share", cx)?;
    details(recording, cx)?;
    cx.update_window(recording.handle.into(), |_, window, cx| {
        view.update(cx, |view, cx| {
            view.message_editor
                .update(cx, |editor, cx| editor.set_text(RESOURCES, window, cx));
            view.send(window, cx);
        });
    })?;
    for (index, &(label, _, _)) in RESOURCE_CHECKS.iter().enumerate() {
        let number = 300 + index as u64;
        let advance = gate(number)?;
        let result = advance.with_file_name(format!("resource-{number}"));
        pump(cx, label, |cx| {
            thread
                .read(cx)
                .pending_permission_requests()
                .next()
                .is_some()
                || result.exists()
                || thread.read(cx).status() == ThreadStatus::Idle
        })?;
        if matches!(label, "metadata" | "expired") {
            ensure!(
                cx.read(|cx| thread
                    .read(cx)
                    .pending_permission_requests()
                    .next()
                    .is_none()),
                "forbidden operation offered for approval"
            );
        } else {
            let id = cx
                .read(|cx| {
                    thread
                        .read(cx)
                        .pending_permission_requests()
                        .next()
                        .map(|request| request.id)
                })
                .with_context(|| format!("missing approval for {label}"))?;
            ensure!(
                cx.read(|cx| resources::is_approval(thread, id, cx)),
                "unbound approval"
            );
            recording.frame(&format!("resource-{label}"), 400, cx)?;
            let right = cx.read(|cx| view.read(cx).list_state.viewport_bounds().right());
            let offset = if label == "denied" { 94. } else { 174. };
            cx.simulate_click(
                recording.handle.into(),
                point(right - px(offset), px(675.)),
                Modifiers::none(),
            );
            cx.run_until_parked();
            ensure!(
                cx.read(|cx| thread.read(cx).permission_request(id).is_none()),
                "resource approval missed"
            );
        }
        pump(cx, label, |cx| {
            thread
                .read(cx)
                .token_usage()
                .and_then(|usage| usage.used_tokens)
                == Some(1000 + number)
                || thread.read(cx).status() == ThreadStatus::Idle
        })?;
        let record = fs::read_to_string(&result)?;
        writeln!(report, "{record}")?;
        ensure!(
            serde_json::from_str::<Value>(&record)?["valid"] == true,
            "wrong resource result for {label}"
        );
        if label == "metadata" {
            open_tools(recording, "resource-history", cx)?;
            ensure!(cx.read(|cx| {
                resources::status(thread, cx)
                    .entries
                    .iter()
                    .any(|row| row.0 == reference)
            }));
            let link = cx
                .read(|cx| {
                    resources::status(thread, cx)
                        .recent
                        .into_iter()
                        .find(|row| row.can_reveal())
                })
                .context("no active database result")?;
            let active = |cx: &App| {
                workspace
                    .read(cx)
                    .active_item(cx)
                    .map(|item| item.item_id())
            };
            let previous = cx.read(active);
            cx.simulate_click(
                recording.handle.into(),
                point(px(1220.), px(667.)),
                Modifiers::none(),
            );
            cx.run_until_parked();
            recording.frame("resource-grid", 400, cx)?;
            ensure!(
                cx.read(active)
                    .is_some_and(|current| Some(current) != previous),
                "database result did not open"
            );
            cx.simulate_click(
                recording.handle.into(),
                point(px(1220.), px(546.)),
                Modifiers::none(),
            );
            cx.run_until_parked();
            ensure!(
                cx.read(|cx| resources::status(thread, cx).entries.is_empty()),
                "Stop sharing click missed"
            );
            ensure!(!link.can_reveal(), "previous result remained actionable");
            recording.frame("resource-stop", 350, cx)?;
            details(recording, cx)?;
        }
        fs::write(advance, [])?;
    }
    pump(cx, "resource response", |cx| {
        thread.read(cx).status() == ThreadStatus::Idle
    })?;
    recording.frame("resource-complete", 400, cx)?;
    Ok(())
}
