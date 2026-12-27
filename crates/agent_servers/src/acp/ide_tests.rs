use super::*;
use crate::{AcpIdeStatus, AcpIdeTools};
use acp_thread::{AgentThreadEntry, AssistantMessageChunk};
use futures::{AsyncBufReadExt as _, FutureExt as _, io::BufReader};
use project::trusted_worktrees::{self, PathTrust, TrustedWorktrees};
use serde_json::json;
use std::{fs, process::Stdio, time::Duration};
use util::path_list::PathList;

#[gpui::test]
#[ignore = "requires installed OpenCode and the built Luma executable, loopback model only"]
async fn real_acp_reads_project_index_and_revokes(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let timeout = cx.background_executor.timer(Duration::from_secs(65));
    smol::future::or(exercise(false, cx), async {
        timeout.await;
        anyhow::bail!("ACP interoperability timed out")
    })
    .await
    .expect("real ACP tool exchange");
}

#[gpui::test]
#[ignore = "installed OpenCode ACP and Luma, isolated local model only"]
async fn real_acp_reads_edits_and_revokes_editor_selection(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let timeout = cx.background_executor.timer(Duration::from_secs(90));
    smol::future::or(exercise(true, cx), async {
        timeout.await;
        anyhow::bail!("Editor call timed out")
    })
    .await
    .expect("real ACP editor exchange");
}

async fn exercise(code: bool, cx: &mut gpui::TestAppContext) -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let cwd = root.join("orders 示例");
    fs::create_dir(&cwd)?;
    let binary = PathBuf::from(
        std::env::var_os("LUMA_TEST_OPENCODE_EXECUTABLE").context("OpenCode required")?,
    )
    .canonicalize()?;
    let relay = PathBuf::from(std::env::var_os("LUMA_TEST_ACP_RELAY").context("Luma required")?)
        .canonicalize()?;
    let node = which::which("node")?.canonicalize()?;
    let policy = format!(
        r#"(version 1)
        (allow default)
        (deny network-outbound network-inbound)
        (allow network-outbound (remote ip "localhost:*"))
        (allow network-inbound (local ip "localhost:*"))
        (deny file-read* file-write* (subpath "/Users"))
        (allow file-read-metadata (subpath "/Users"))
        (allow file-read* (literal {}) (literal {}) (literal {}) (subpath {}))
        (deny file-write*)
        (allow file-write* (subpath {}) (literal "/dev/null"))"#,
        json!(node),
        json!(binary),
        json!(relay),
        json!(root),
        json!(root)
    );
    let model = root.join("model.mjs");
    fs::write(
        root.join("resource-contract.mjs"),
        include_str!("../native/fixtures/resource-contract.mjs"),
    )?;
    fs::write(
        root.join("code-contract.json"),
        include_str!("../native/fixtures/code-contract.json"),
    )?;
    fs::write(&model, include_str!("../native/fixtures/acp-chat.mjs"))?;
    let mut server = smol::process::Command::new("/usr/bin/sandbox-exec")
        .args(["-p", &policy])
        .arg(&node)
        .arg(model)
        .arg(if code { "code" } else { "overview" })
        .env_clear()
        .env("HOME", &root)
        .current_dir(&root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut port = String::new();
    BufReader::new(server.stdout.take().context("Missing endpoint")?)
        .read_line(&mut port)
        .await?;
    let port = port.trim().parse::<u16>()?;
    let config = json!({"enabled_providers":["fixture"],"model":"fixture/test","provider":{"fixture":{
        "npm":"@ai-sdk/openai-compatible","name":"Fixture","options":{"baseURL":format!("http://127.0.0.1:{port}/v1"),"apiKey":"fixture"},"models":{"test":{"name":"Test"}}}}});
    let command = AgentServerCommand {
        path: "/usr/bin/env".into(),
        env: None,
        args: vec![
            "-i".into(),
            format!("HOME={}", root.display()),
            format!("TMPDIR={}", root.display()),
            "PATH=/usr/bin:/bin:/usr/sbin:/sbin".into(),
            format!("OPENCODE_TEST_HOME={}", root.display()),
            "OPENCODE_DISABLE_AUTOUPDATE=1".into(),
            "OPENCODE_DISABLE_FILEWATCHER=1".into(),
            "OPENCODE_DISABLE_PROJECT_CONFIG=1".into(),
            "OPENCODE_DISABLE_MODELS_FETCH=1".into(),
            "OPENCODE_DISABLE_CLAUDE_CODE=1".into(),
            format!("OPENCODE_CONFIG_CONTENT={config}"),
            "/usr/bin/sandbox-exec".into(),
            "-p".into(),
            policy,
            binary.display().to_string(),
            "acp".into(),
        ],
    };
    let fs = crate::e2e_tests::init_test(cx).await;
    fs.insert_tree(&cwd, json!({"a.rs":"let disk = 1;","b.rs":"","c.rs":""}))
        .await;
    let project = Project::test(fs, [cwd.as_path()], cx).await;
    cx.run_until_parked();
    let store = cx.update(|cx| -> Result<_> {
        let store = project.read(cx).worktree_store();
        let id = project
            .read(cx)
            .visible_worktrees(cx)
            .next()
            .context("worktree")?
            .read(cx)
            .id();
        trusted_worktrees::init(Default::default(), cx);
        trusted_worktrees::track_worktree_trust(store.clone(), None, None, None, cx);
        TrustedWorktrees::try_get_global(cx)
            .context("trust")?
            .update(cx, |trust, cx| {
                trust.trust(&store, HashSet::from_iter([PathTrust::Worktree(id)]), cx)
            });
        Ok(project.read(cx).agent_server_store().downgrade())
    })?;
    cx.update(|cx| super::set_acp_beta(true, cx));
    let connection = connect(
        AgentId::new("acp-integration"),
        project.clone(),
        ResolvedAgentServerCommand::without_installation_lease(command),
        store,
        None,
        HashMap::default(),
        &mut cx.to_async(),
    )
    .await?;
    assert_eq!(
        connection.protocol_version(),
        Some(agent_client_protocol::schema::ProtocolVersion::V1)
    );
    eprintln!(
        "ACP selected v1 after v2 negotiation, installed agent {:?}",
        connection.agent_version()
    );
    let dirs = PathList::new(&[cwd.as_path()]);
    let thread = cx
        .update(|cx| {
            connection
                .clone()
                .new_session(project.clone(), dirs.clone(), cx)
        })
        .await?;
    let tools = |cx: &gpui::TestAppContext| {
        cx.read(|cx| AcpIdeTools::for_thread(&thread, cx))
            .context("missing bridge")
    };
    eprintln!("ACP session ready, discovery {:?}", tools(cx)?.status());
    let (sender, permissions) = async_channel::bounded(8);
    let _events = cx.update(|cx| {
        cx.subscribe(&thread, move |_, event, _| {
            if let acp_thread::AcpThreadEvent::ToolAuthorizationRequested(id) = event {
                sender.try_send(*id).expect("bounded permission requests");
            }
        })
    });
    let buffer = if code {
        let path = project
            .read_with(cx, |project, cx| {
                project.find_project_path(cwd.join("a.rs"), cx)
            })
            .context("file")?;
        let buffer = project
            .update(cx, |project, cx| project.open_buffer(path, cx))
            .await?;
        buffer.update(cx, |buffer, cx| {
            buffer.edit([(4..8, "draft")], None, cx);
        });
        cx.update(|cx| crate::code::share(&thread, &buffer, 4..9, true, cx))?;
        Some(buffer)
    } else {
        None
    };
    let resources = if code {
        let target = cx.read(|cx| {
            crate::resources::Target::new(
                &thread,
                project.entity_id(),
                "ACP".into(),
                |_| true,
                |_, _, _| true,
                cx,
            )
        });
        Some(cx.update(|cx| crate::resources::tests::Fixture::new(target, cx))?)
    } else {
        None
    };
    for round in 1..=if code { 5 } else { 3 } {
        let mut result = thread.update(cx, |thread, cx| thread.send_raw("project overview", cx));
        let mut prompts = 0usize;
        loop {
            futures::select_biased! {
                request=permissions.recv().fuse()=>{
                    let id=request?;
                    let access=tools(cx)?;
                    if cx.read(|cx|crate::resources::is_approval(&thread,id,cx)){
                        anyhow::ensure!(round==3 && (1..=9).contains(&prompts),"unexpected resource approval");
                        let deny=prompts.is_multiple_of(3);
                        thread.update(cx,|thread,cx|thread.select_permission_option(id,if deny{"deny"}else{"allow"}.into(),cx));
                        if deny {resources.as_ref().context("fixture")?.revoke((prompts-1)/3);}
                        prompts+=1;
                        continue;
                    }
                    if code {
                        assert!(cx.read(|cx|crate::code::is_approval(&thread,id,cx)));
                        let report=cx.read(|cx|crate::code::report(&thread,cx)).context("preview")?;
                        assert!(report.preview.contains("a.rs"));
                        if round==3 {assert!(report.preview.contains("- draft\n+ fixed"));}
                    }else{
                        assert_eq!(access.status(),AcpIdeStatus::AwaitingApproval);
                    }
                    prompts+=1;
                    assert!(round<if code {5}else{3} && prompts==1);
                    if round==if code {4}else{2} {
                        cx.update(|cx|access.toggle(cx))?;
                        assert_eq!(tools(cx)?.status(),AcpIdeStatus::Revoked);
                        assert!(cx.update(|cx|access.toggle(cx)).is_err());
                    }
                    thread.update(cx,|thread,cx|thread.select_permission_option(id,if code && round==2 {"deny"}else{"allow"}.into(),cx));
                }
                done=result.as_mut().fuse()=>{
                    assert!(done?.is_some());
                    break;
                }
            }
        }
        let text = thread
            .read_with(cx, |thread, cx| {
                thread.entries().iter().rev().find_map(|entry| {
                    let AgentThreadEntry::AssistantMessage(message) = entry else {
                        return None;
                    };
                    message.chunks.iter().rev().find_map(|chunk| {
                        let AssistantMessageChunk::Message { block, .. } = chunk else {
                            return None;
                        };
                        Some(block.to_markdown(cx))
                    })
                })
            })
            .context("missing completion")?;
        eprintln!(
            "round {round}, permissions {prompts}, discovery {:?}, response {text}",
            tools(cx)?.status()
        );
        if let Some(buffer) = &buffer {
            if round == 3 {
                resources.as_ref().context("fixture")?.verify();
            }
            assert_eq!(
                prompts,
                if round == 3 {
                    10
                } else {
                    usize::from(round < 5)
                }
            );
            assert_eq!(
                text.trim(),
                match round {
                    1 => "selection received",
                    3 => "edit received, 20 stale actions and 2 restricted tasks rejected",
                    _ => "withheld",
                }
            );
            assert_eq!(
                buffer.read_with(cx, |buffer, _| buffer.text()),
                if round < 3 {
                    "let draft = 1;"
                } else {
                    "let fixed = 1;"
                }
            );
            continue;
        }
        assert_eq!(prompts, usize::from(round != 3));
        assert_eq!(
            text.trim(),
            if round == 1 {
                "count received"
            } else {
                "withheld"
            }
        );
        assert!(tools(cx)?.last_read().is_some());
    }
    let id = thread.read_with(cx, |thread, _| thread.session_id().clone());
    let previous = tools(cx)?;
    cx.update(|cx| connection.clone().close_session(&id, cx))
        .await?;
    assert_eq!(previous.status(), AcpIdeStatus::Disconnected);
    let restored = cx
        .update(|cx| connection.clone().load_session(id, project, dirs, None, cx))
        .await?;
    let fresh = cx
        .read(|cx| AcpIdeTools::for_thread(&restored, cx))
        .context("restored bridge")?;
    assert_eq!(fresh.last_read(), None);
    assert!(!cx.read(|cx| crate::code::shared(&restored, cx)));
    assert!(cx.update(|cx| previous.toggle(cx)).is_err());
    assert_ne!(fresh.status(), AcpIdeStatus::Revoked);
    eprintln!("reopened from history without a prior grant");
    Ok(())
}
