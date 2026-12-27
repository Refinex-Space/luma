use super::*;
use crate::native::{
    Config, Input, auth,
    launch::Launch,
    runtime::{Driver, Update},
    v1,
};
use std::{
    process::Command as Process,
    sync::{Arc, LazyLock},
    time::Duration,
};

const SESSION: &str = "session-1";
const PROJECT: &str = "/trusted";
static EXECUTOR: LazyLock<gpui::BackgroundExecutor> =
    LazyLock::new(|| gpui::BackgroundExecutor::new(Arc::new(gpui::ThreadedDispatcher::new())));

fn owner() -> Value {
    json!({
        "account":{"type":"chatgpt","planType":"plus"},
        "userId":"person","workspaceRouting":{"chatgptAccountId":"workspace-1"}
    })
}

fn thread(id: &str) -> Value {
    json!({
        "id":id,"cwd":PROJECT,"historyMode":"paginated","modelProvider":"openai",
        "name":"Title","preview":"First message","status":{"type":"idle"}
    })
}

fn query(archived: bool) -> Value {
    json!({
        "currentAccountOnly":true, "cwd":PROJECT, "modelProviders":["openai"], "archived":archived,
        "limit":12, "sortKey":"updated_at", "sortDirection":"desc"
    })
}

fn lookup_frame(id: &str, archived: bool, rows: Value) -> Value {
    let mut params = query(archived);
    params["includedThreadIds"] = json!([id]);
    json!(["thread/list",params,{"data":rows,"nextCursor":null}])
}

fn latest(id: &str, turn: &str) -> Value {
    json!([
        "thread/turns/list",{"threadId":id,"sortDirection":"desc","limit":1,"itemsView":"summary","deferImages":true},
        {"data":[{"id":turn,"status":"completed","items":[
            {"type":"userMessage","content":[{"type":"text","text":"visible input"}]},
            {"type":"reasoning","content":["internal"]},
            {"type":"commandExecution","command":"never execute"},
            {"type":"agentMessage","text":"visible output"}
        ]}]}
    ])
}

struct Fixture {
    wire: Wire,
    account: Account,
}

impl Fixture {
    fn new(frames: Vec<Value>) -> Result<Self> {
        // The mock rejects extra requests and checks all remaining frames,
        // including after a negative test, so a failed assertion in the
        // subprocess cannot masquerade as an expected rejection.
        let mut command = Process::new(which::which("node")?);
        command.env_clear().arg("-e").arg(r#"
            const { isDeepStrictEqual } = require('node:util');
            const { frames, owner } = JSON.parse(process.argv[1]);
            let valid = true;
            require('node:readline').createInterface({input: process.stdin}).on('line', line => {
                const { id, method, params } = JSON.parse(line);
                let result;
                if (method === 'fixture/verify') {
                    result = valid && frames.length === 0;
                } else if (method === 'account/read' && frames[0]?.[0] !== method) {
                    valid &&= isDeepStrictEqual(params, {refreshToken:false});
                    result = owner;
                } else {
                    const expected = frames.shift();
                    valid &&= expected && expected[0] === method && isDeepStrictEqual(expected[1], params);
                    result = expected?.[2];
                }
                console.log(JSON.stringify(valid ? {id,result} : {id,error:{code:-32602}}));
            });
        "#).arg(json!({"frames":frames,"owner":owner()}).to_string());
        let wire = Wire::spawn(Launch {
            executor: EXECUTOR.clone(),
            command,
            cwd: PROJECT.into(),
            executable: None,
            module: None,
        })?;
        let account = auth::parse_account(&owner(), wire.instance_id())?;
        Ok(Self { wire, account })
    }

    async fn request(&mut self, request: Request) -> Result<Outcome> {
        execute(
            &mut self.wire,
            SESSION,
            Path::new(PROJECT),
            request,
            &self.account,
        )
        .await
    }

    async fn finish(mut self) -> Result<()> {
        assert_eq!(self.wire.call("fixture/verify", json!({})).await?, true);
        self.wire.shutdown().await;
        Ok(())
    }
}

#[test]
fn archived_preview_is_read_only_and_active_threads_reject_changes() -> Result<()> {
    smol::block_on(async {
        let mut active = thread("other");
        active["status"] = json!({"type":"active"});
        let mut fixture = Fixture::new(vec![
            lookup_frame("other", true, json!([thread("other")])),
            json!(["thread/read", {"threadId":"other","includeTurns":false}, {"thread":thread("other")}]),
            lookup_frame("other", false, json!([active])),
            lookup_frame("other", false, json!([active])),
        ])?;
        let archived = entry(&thread("other"), Path::new(PROJECT), SESSION, true)?;
        let Outcome::Preview {
            messages, rollback, ..
        } = fixture.request(Request::Preview(archived)).await?
        else {
            anyhow::bail!("Missing archived preview");
        };
        assert!(messages.is_empty() && rollback.is_none());
        let other = entry(&thread("other"), Path::new(PROJECT), SESSION, false)?;
        assert!(
            fixture
                .request(Request::ToggleArchive(other.clone()))
                .await
                .is_err()
        );
        assert!(
            fixture
                .request(Request::Rename {
                    entry: other,
                    name: "Changed".into()
                })
                .await
                .is_err()
        );
        let cursor = page(&json!({"nextCursor":"same"}), None)?;
        assert!(page(&json!({"nextCursor":"same"}), cursor.as_ref()).is_err());
        fixture.finish().await
    })
}

#[test]
fn inline_review_uses_a_native_turn_even_with_a_review_skill() -> Result<()> {
    smol::block_on(smol::future::or(
        async {
            let mut command = Process::new(which::which("node")?);
            command.env_clear().arg("-e").arg(r#"
            const assert = require('node:assert/strict');
            const threadId = 'session-1', cwd = '/trusted', turn = {id:'review-1'};
            const send = message => console.log(JSON.stringify(message));
            require('node:readline').createInterface({input:process.stdin}).on('line', line => {
                const {id, method, params} = JSON.parse(line);
                const reply = result => send({id, result});
                switch (method) {
                    case 'initialize': return reply({userAgent:'luma/0.179.0 fixture'});
                    case 'initialized': return;
                    case 'account/read': return reply({account:{type:'chatgpt'},userId:'tester'});
                    case 'model/list': return reply({data:[]});
                    case 'skills/list': return reply({data:[{cwd,skills:[{
                        name:'review',description:'Skill',enabled:true,path:cwd+'/SKILL.md'
                    }]}]});
                    case 'configRequirements/read': return reply({requirements:null});
                    case 'permissionProfile/list':
                    case 'experimentalFeature/list': return reply({data:[]});
                    case 'account/rateLimits/read': return reply({});
                    case 'thread/start':
                        assert.equal(params.sandbox,'read-only');
                        return reply({thread:{id:threadId,cwd,modelProvider:'openai'},cwd,model:'fixture',
                            modelProvider:'openai',approvalPolicy:'on-request',approvalsReviewer:'user',
                            sandbox:{type:'readOnly',networkAccess:false}});
                    case 'review/start':
                        assert.deepEqual(params,{threadId,target:{type:'uncommittedChanges'},delivery:'inline'});
                        send({method:'turn/started',params:{threadId,turn}});
                        reply({reviewThreadId:threadId,turn});
                        return send({method:'turn/completed',params:{threadId,turn:{...turn,status:'completed'}}});
                    default: assert.fail('Unexpected method ' + method);
                }
            });
        "#);
            let launch = Launch {
                executor: EXECUTOR.clone(),
                command,
                cwd: PROJECT.into(),
                executable: None,
                module: None,
            };
            let (driver, info) = Driver::open(
                NativeProvider::Codex,
                launch,
                None,
                false,
                "test".into(),
                false,
            )
            .await?;
            let reader = driver.reader().context("Missing session reader")?;
            let config = Config::new(NativeProvider::Codex, info);
            assert!(config.supports("session-operations") && config.supports("account-history"));
            let input = Input::from_blocks(&["/review".into()], &config)?;
            let (commands, receiver) = async_channel::bounded(4);
            let (updates, incoming) = async_channel::bounded(8);
            let worker = smol::spawn(driver.run(receiver, updates, std::future::pending()));
            let (reply, _receipt) = oneshot::channel();
            commands
                .send(Command::Prompt {
                    submission: 17,
                    input,
                    reply,
                })
                .await?;
            loop {
                match incoming.recv().await? {
                    Update::Settled(_, result) => {
                        assert_eq!(result?, v1::StopReason::EndTurn);
                        break;
                    }
                    Update::Rejected(_, error) => return Err(error),
                    _ => {}
                }
            }
            reader.with(|state| {
            assert!(matches!(state.turns.as_slice(),[turn] if turn.id == "review-1"
                && turn.submission == Some(17) && turn.state == crate::session::Execution::Succeeded));
        });
            drop(commands);
            worker.await
        },
        async {
            EXECUTOR.timer(Duration::from_secs(8)).await;
            Err(anyhow!("Review did not settle"))
        },
    ))
}

#[test]
fn history_and_preview_never_resume_or_start_a_turn() -> Result<()> {
    smol::block_on(async {
        let mut params = query(false);
        params["cursor"] = Value::Null;
        let first = json!(["thread/list",params,{"data":[],"nextCursor":"opaque"}]);
        params["cursor"] = json!("opaque");
        let mut fixture = Fixture::new(vec![
            first,
            json!(["thread/list",params,{"data":[thread(SESSION)],"nextCursor":null}]),
            lookup_frame(SESSION, false, json!([thread(SESSION)])),
            json!(["thread/read",{"threadId":SESSION,"includeTurns":false},{"thread":thread(SESSION)}]),
            latest(SESSION, "last"),
        ])?;
        let Outcome::History {
            next: Some(cursor), ..
        } = fixture
            .request(Request::History {
                archived: false,
                cursor: None,
            })
            .await?
        else {
            anyhow::bail!("Missing next page");
        };
        let Outcome::History {
            mut entries,
            next: None,
            ..
        } = fixture
            .request(Request::History {
                archived: false,
                cursor: Some(cursor),
            })
            .await?
        else {
            anyhow::bail!("Missing page");
        };
        let entry = entries.pop().context("Missing thread")?;
        assert!(entry.current);
        let Outcome::Preview {
            messages,
            rollback: Some(target),
            ..
        } = fixture.request(Request::Preview(entry)).await?
        else {
            anyhow::bail!("Missing preview");
        };
        assert_eq!(target.turn, "last");
        assert_eq!(
            messages,
            [
                (true, "visible input".to_owned()),
                (false, "visible output".to_owned())
            ]
        );
        fixture.finish().await
    })
}

#[test]
fn direct_operations_reject_foreign_and_unattributed_history() -> Result<()> {
    smol::block_on(async {
        let mut foreign = thread(SESSION);
        foreign["cwd"] = json!("/another-root");
        let mut provider = thread(SESSION);
        provider["modelProvider"] = json!("another");
        let mut changed = owner();
        changed["workspaceRouting"]["chatgptAccountId"] = json!("workspace-2");
        let mut fixture = Fixture::new(vec![
            lookup_frame(SESSION, false, json!([])),
            lookup_frame(SESSION, false, json!([foreign])),
            lookup_frame(SESSION, false, json!([provider])),
            lookup_frame(SESSION, false, json!([thread("other")])),
            lookup_frame(SESSION, false, json!([thread(SESSION)])),
            json!(["account/read", {"refreshToken":false}, changed]),
        ])?;
        let entry = entry(&thread(SESSION), Path::new(PROJECT), SESSION, false)?;
        for _ in 0..5 {
            assert!(
                fixture
                    .request(Request::ToggleArchive(entry.clone()))
                    .await
                    .is_err()
            );
        }
        fixture.account = auth::parse_account(
            &json!({"account":{"type":"apiKey"}}),
            fixture.wire.instance_id(),
        )?;
        assert!(
            fixture
                .request(Request::History {
                    archived: false,
                    cursor: None
                })
                .await
                .is_err()
        );
        assert!(
            verify_owner(
                &mut fixture.wire,
                SESSION,
                Path::new(PROJECT),
                &fixture.account
            )
            .await
            .is_err()
        );
        fixture.finish().await
    })
}

#[test]
fn rename_archive_and_restore_use_scoped_ids_and_check_receipts() -> Result<()> {
    smol::block_on(async {
        let mut renamed = thread("other");
        renamed["name"] = json!("Renamed");
        let mut fixture = Fixture::new(vec![
            lookup_frame("other", false, json!([thread("other")])),
            json!(["thread/name/set",{"threadId":"other","name":"Renamed"},{}]),
            lookup_frame("other", false, json!([renamed])),
            json!(["thread/archive",{"threadId":"other"},{}]),
            lookup_frame("other", true, json!([renamed])),
            json!(["thread/unarchive",{"threadId":"other"},{"thread":renamed}]),
            lookup_frame("other", false, json!([renamed])),
            json!(["thread/archive",{"threadId":"other"},null]),
        ])?;
        let entry = entry(&thread("other"), Path::new(PROJECT), SESSION, false)?;
        let Outcome::Renamed(entry) = fixture
            .request(Request::Rename {
                entry,
                name: " Renamed ".into(),
            })
            .await?
        else {
            anyhow::bail!("Missing rename receipt");
        };
        assert_eq!(entry.name.as_deref(), Some("Renamed"));
        let Outcome::ArchiveChanged(entry) = fixture.request(Request::ToggleArchive(entry)).await?
        else {
            anyhow::bail!("Missing archive receipt");
        };
        assert!(entry.archived);
        let Outcome::ArchiveChanged(entry) = fixture.request(Request::ToggleArchive(entry)).await?
        else {
            anyhow::bail!("Missing restore receipt");
        };
        assert!(!entry.archived);
        let outcome = fixture.request(Request::ToggleArchive(entry)).await?;
        assert!(matches!(outcome, Outcome::Unconfirmed) && outcome.requires_reload());
        fixture.finish().await
    })
}

#[test]
fn rollback_requires_current_paginated_unchanged_last_turn() -> Result<()> {
    smol::block_on(async {
        let mut legacy = thread(SESSION);
        legacy["historyMode"] = json!("legacy");
        let mut fixture = Fixture::new(vec![
            lookup_frame(SESSION, false, json!([legacy])),
            lookup_frame(SESSION, false, json!([thread(SESSION)])),
            latest(SESSION, "new"),
            lookup_frame(SESSION, false, json!([thread(SESSION)])),
            latest(SESSION, "last"),
            json!(["thread/revert",{"threadId":SESSION,"beforeTurnId":"last"},{"thread":thread(SESSION)}]),
        ])?;
        let rollback = |id: &str| {
            Request::RevertLast(Rollback {
                thread: id.into(),
                turn: "last".into(),
            })
        };
        assert!(fixture.request(rollback("other")).await.is_err());
        assert!(fixture.request(rollback(SESSION)).await.is_err());
        assert!(fixture.request(rollback(SESSION)).await.is_err());
        let outcome = fixture.request(rollback(SESSION)).await?;
        assert!(matches!(outcome, Outcome::Reverted) && outcome.requires_reload());
        fixture.finish().await
    })
}

#[test]
fn goals_stay_paused_and_stale_clears_are_rejected() -> Result<()> {
    smol::block_on(async {
        let goal = json!({"threadId":SESSION,"objective":"next step","status":"paused",
            "updatedAt":1,"tokensUsed":12,"tokenBudget":100});
        let mut fixture = Fixture::new(vec![
            json!(["thread/goal/get",{"threadId":SESSION},{"goal":null}]),
            json!(["thread/goal/set",{"threadId":SESSION,"objective":"next step","origin":"user","status":"paused"},{"goal":goal}]),
            json!(["thread/goal/get",{"threadId":SESSION},{"goal":null}]),
            json!(["thread/goal/get",{"threadId":SESSION},{"goal":goal}]),
            json!(["thread/goal/clear",{"threadId":SESSION,"origin":"user"},{"cleared":true}]),
        ])?;
        let Outcome::Goal(Some(goal)) = fixture
            .request(Request::SavePausedGoal {
                previous: None,
                objective: "next step".into(),
            })
            .await?
        else {
            anyhow::bail!("Missing goal receipt");
        };
        assert_eq!(goal.tokens_used, 12);
        assert!(
            fixture
                .request(Request::ClearGoal(goal.clone()))
                .await
                .is_err()
        );
        assert!(matches!(
            fixture.request(Request::ClearGoal(goal)).await?,
            Outcome::Goal(None)
        ));
        fixture.finish().await
    })
}

#[test]
fn inventory_uses_thread_mcp_and_project_plugins_without_invocation() -> Result<()> {
    smol::block_on(async {
        let mut fixture = Fixture::new(vec![
            json!(["mcpServerStatus/list",{"threadId":SESSION,"limit":12,"cursor":null,"detail":"full"},{
                "data":[{"name":"test","runtimeStatus":"connected","authStatus":"unknown",
                    "tools":{"list":{"description":"not a command"}},"toolsError":null}],
                "nextCursor":null
            }]),
            json!(["plugin/installed",{"cwds":[PROJECT]},{
                "marketplaces":[{"plugins":[{"name":"helper","installed":true,"enabled":false,"localVersion":"2.0"},
                    {"name":"suggestion","installed":false}]}],"marketplaceLoadErrors":[{}]
            }]),
        ])?;
        let Outcome::Servers { servers, .. } = fixture.request(Request::Servers(None)).await?
        else {
            anyhow::bail!("Missing MCP inventory");
        };
        assert_eq!(servers.first().context("Missing server")?.tools, ["list"]);
        let Outcome::Plugins {
            plugins,
            incomplete,
        } = fixture.request(Request::Plugins).await?
        else {
            anyhow::bail!("Missing plugin inventory");
        };
        assert!(incomplete);
        assert_eq!(plugins.len(), 1);
        assert_eq!(
            plugins
                .first()
                .context("Missing plugin")?
                .version
                .as_deref(),
            Some("2.0")
        );
        fixture.finish().await
    })
}
