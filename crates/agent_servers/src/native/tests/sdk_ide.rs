use super::*;
use anyhow::Context as _;
use project::trusted_worktrees::{self, PathTrust, TrustedWorktrees};
use std::{fs, path::PathBuf};

enum Scenario {
    Overview,
    Code,
}

#[gpui::test]
#[ignore = "requires the isolated, pinned npm install in LUMA_TEST_CLAUDE_ROOT"]
async fn real_claude_reads_and_loses_the_project_index(cx: &mut gpui::TestAppContext) {
    exercise_sdk(cx, NativeProvider::Claude, Scenario::Overview)
        .await
        .expect("Claude SDK and native permit");
}

#[gpui::test]
#[ignore = "requires an isolated OpenCode client and installed OpenCode 2 executable"]
async fn real_open_code_reads_and_loses_the_project_index(cx: &mut gpui::TestAppContext) {
    exercise_sdk(cx, NativeProvider::OpenCode, Scenario::Overview)
        .await
        .expect("OpenCode and native permit");
}

#[gpui::test]
#[ignore = "requires the isolated, pinned npm install in LUMA_TEST_CLAUDE_ROOT"]
async fn real_claude_code_selection_rejection_edit_and_revocation(cx: &mut gpui::TestAppContext) {
    exercise_sdk(cx, NativeProvider::Claude, Scenario::Code)
        .await
        .expect("Claude SDK and live editor");
}

#[gpui::test]
#[ignore = "requires an isolated OpenCode client and installed OpenCode 2 executable"]
async fn real_open_code_code_selection_rejection_edit_and_revocation(
    cx: &mut gpui::TestAppContext,
) {
    exercise_sdk(cx, NativeProvider::OpenCode, Scenario::Code)
        .await
        .expect("OpenCode and live editor");
}

struct Selection {
    session: crate::code::Session,
    buffer: Entity<language::Buffer>,
    last_result: Value,
}

impl Selection {
    async fn new(
        project: &Entity<Project>,
        path: &Path,
        cx: &mut gpui::TestAppContext,
    ) -> Result<Self> {
        let file = project
            .read_with(cx, |project, cx| project.find_project_path(path, cx))
            .context("Missing test file")?;
        let buffer = project
            .update(cx, |project, cx| project.open_buffer(file, cx))
            .await?;
        let start = "class ".len();
        buffer.update(cx, |buffer, cx| {
            buffer.edit([(start..start + "DiskOrder".len(), "DraftOrder")], None, cx);
            assert!(buffer.is_dirty());
        });
        let range = start..start + "DraftOrder".len();
        let session =
            cx.update(|cx| crate::code::Session::new(project, &buffer, range, true, cx))?;
        Ok(Self {
            session,
            buffer,
            last_result: Value::Null,
        })
    }

    async fn answer(
        &mut self,
        submission: u64,
        permit: &ide::Permit,
        authority: &ide::Authority,
        commands: &async_channel::Sender<Command>,
        cx: &mut gpui::TestAppContext,
    ) -> Result<Value> {
        assert!(permit.valid_for_code());
        let request = permit
            .code_request()
            .cloned()
            .context("Expected a code request")?;
        if submission == 3 && self.last_result["action"] == "replace" {
            let action = request.action.clone();
            let plan = cx.update(|cx| self.session.prepare(request, cx)).await;
            assert_eq!(
                plan.err().map(|error| error.to_string()).as_deref(),
                Some("stale"),
                "unexpected probe {action}"
            );
            return Ok(json!("stale"));
        }
        if submission == 1 {
            assert_eq!(request.action, "selection");
            assert_eq!(request.reference, None);
            assert_eq!(request.value, None);
        } else {
            assert_eq!(request.action, "replace");
            assert_eq!(
                request.reference.as_deref(),
                self.last_result["reference"].as_str()
            );
        }
        let plan = cx.update(|cx| self.session.prepare(request, cx)).await?;
        assert!(plan.detail.contains("Order.java"));
        let preview = match submission {
            1 => "DraftOrder",
            2 => "- DraftOrder\n+ DeniedOrder",
            3 => "- DraftOrder\n+ ApprovedOrder",
            4 => anyhow::bail!("Plan mode offered a write for approval"),
            5 => "- ApprovedOrder\n+ RevokedOrder",
            _ => anyhow::bail!("Revoked IDE tool reached the host"),
        };
        assert!(plan.detail.contains(preview));
        if submission == 2 {
            return Ok(json!(false));
        }
        if submission == 5 {
            authority.revoke();
            commands.send(Command::AccessChanged).await?;
            assert!(!permit.valid_for_code());
            // This previously approved response must not reach the revoked call.
            return Ok(self.last_result.clone());
        }
        self.last_result = cx
            .update(|cx| {
                assert!(permit.valid_for_code());
                plan.execute(cx)
            })
            .await?;
        assert!(permit.valid_for_code());
        let site = &self.last_result["locations"][0];
        assert_eq!(site["path"], "Order.java");
        assert_eq!(site["line"], 1);
        assert_eq!(site["byteColumn"], 7);
        assert!(self.last_result["reference"].is_string());
        if submission == 1 {
            assert_eq!(self.last_result["data"]["text"], "DraftOrder");
            assert_eq!(self.last_result["data"]["unsaved"], true);
        } else {
            assert_eq!(self.last_result["data"]["applied"], true);
            assert_eq!(self.last_result["data"]["saved"], false);
        }
        Ok(self.last_result.clone())
    }
}

async fn exercise_sdk(
    cx: &mut gpui::TestAppContext,
    provider: NativeProvider,
    scenario: Scenario,
) -> Result<()> {
    let open_code = provider == NativeProvider::OpenCode;
    let var = if open_code {
        "LUMA_TEST_OPENCODE_ROOT"
    } else {
        "LUMA_TEST_CLAUDE_ROOT"
    };
    let installed = PathBuf::from(std::env::var_os(var).context("Missing test installation")?)
        .canonicalize()?;
    let executable = if open_code {
        Some(
            PathBuf::from(
                std::env::var_os("LUMA_TEST_OPENCODE_EXECUTABLE")
                    .context("Missing OpenCode CLI")?,
            )
            .canonicalize()?,
        )
    } else {
        launch::verify_claude_package(&installed)?;
        None
    };
    let version = if open_code {
        serde_json::from_slice::<Value>(&fs::read(
            installed.join("node_modules/@opencode/client/package.json"),
        )?)?["version"]
            .as_str()
            .context("Missing client version")?
            .to_owned()
    } else {
        "2.1.358".to_owned()
    };
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let cwd = root.join("orders");
    let home = root.join("home");
    let config = root.join("config");
    for directory in [&home, &cwd, &config] {
        fs::create_dir(directory)?;
    }
    let fs = crate::e2e_tests::init_test(cx).await;
    let files = match scenario {
        Scenario::Overview => json!({"a.rs":"","b.rs":"","c.rs":""}),
        Scenario::Code => json!({"Order.java":"class DiskOrder {}"}),
    };
    fs.insert_tree(&cwd, files).await;
    let project = Project::test(fs, [cwd.as_path()], cx).await;
    cx.run_until_parked();
    let dirs = PathList::new(&[cwd.as_path()]);
    let trust = cx.update(|cx| -> Result<_> {
        let store = project.read(cx).worktree_store();
        let tree = project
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
                trust.trust(&store, HashSet::from_iter([PathTrust::Worktree(tree)]), cx)
            });
        launch::Trust::new(&project, &dirs, cx)
    })?;
    let source = cwd.join("Order.java");
    let mut resources = crate::resources::tests::Fixture::for_project(&project, cx)?;
    let mut selection = match scenario {
        Scenario::Overview => None,
        Scenario::Code => {
            fs::write(
                root.join("resource-contract.mjs"),
                include_str!("../fixtures/resource-contract.mjs"),
            )?;
            fs::write(
                root.join("code-contract.json"),
                include_str!("../fixtures/code-contract.json"),
            )?;
            fs::write(
                root.join("claude-opencode-code.mjs"),
                include_str!("../fixtures/claude-opencode-code.mjs"),
            )?;
            Some(Selection::new(&project, &source, cx).await?)
        }
    };
    if open_code {
        fs::write(
            root.join("opencode-chat.mjs"),
            include_str!("../fixtures/opencode-chat.mjs"),
        )?;
        fs::write(
            root.join("test.mjs"),
            concat!(
                "import './opencode-chat.mjs';\n",
                include_str!("../opencode_ide.mjs"),
                "\n",
                include_str!("../opencode.mjs"),
                "\n",
                include_str!("../host.mjs")
            ),
        )?;
    } else {
        fs::write(
            root.join("claude-messages.mjs"),
            include_str!("../fixtures/claude-messages.mjs"),
        )?;
        fs::write(root.join("claude.mjs"), include_str!("../claude.mjs"))?;
        fs::write(
            root.join("test.mjs"),
            concat!(
                include_str!("../fixtures/claude-ide.mjs"),
                "\n",
                include_str!("../host.mjs")
            ),
        )?;
    }
    std::os::unix::fs::symlink(installed.join("node_modules"), root.join("node_modules"))?;
    let node = which::which("node")?.canonicalize()?;
    let literal = |path: &Path| {
        serde_json::to_string(&path.to_str().context("Non-Unicode fixture directory")?)
            .map_err(anyhow::Error::from)
    };
    let policy = format!(
        r#"(version 1)
        (allow default)
        (deny network-outbound network-inbound)
        (allow network-outbound (remote ip "localhost:*"))
        (allow network-inbound (local ip "localhost:*"))
        (deny file-read* file-write* (subpath "/Users"))
        (allow file-read-metadata (subpath "/Users"))
        (allow file-read* (literal {}) (literal {}) (subpath {}) (subpath {}))
        (deny file-write*)
        (allow file-write* (subpath {}) (literal "/dev/null"))"#,
        literal(&node)?,
        literal(executable.as_deref().unwrap_or(&node))?,
        literal(&installed)?,
        literal(&root)?,
        literal(&root)?
    );
    let mut command = Process::new("/usr/bin/sandbox-exec");
    command
        .env_clear()
        .current_dir(&root)
        .args(["-p", &policy])
        .arg(node)
        .arg("test.mjs")
        .env("HOME", &home)
        .env("TMPDIR", &root)
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("USERPROFILE", &home);
    if selection.is_some() {
        command.env("LUMA_TEST_CODE", "1");
    }
    if open_code {
        command
            .env("LUMA_OPENCODE_CLIENT_VERSION", &version)
            .env("OPENCODE_TEST_HOME", &home)
            .env("OPENCODE_DISABLE_AUTOUPDATE", "1")
            .env("OPENCODE_DISABLE_FILEWATCHER", "1")
            .env("OPENCODE_DISABLE_PROJECT_CONFIG", "1")
            .env("OPENCODE_DISABLE_MODELS_FETCH", "1")
            .env("OPENCODE_DISABLE_CLAUDE_CODE", "1");
    } else {
        command
            .env("CLAUDE_CONFIG_DIR", config)
            .env("ANTHROPIC_API_KEY", "synthetic-fixture-value")
            .env("LUMA_CLAUDE_FIXTURE", "1");
    }
    let launch = launch::Launch {
        executor: executor(),
        command,
        cwd,
        executable,
        module: None,
    };
    smol::future::or(
        async {
            let (driver, info) =
                runtime::Driver::open(provider, launch, None, false, "fixture".into(), false)
                    .await?;
            assert_eq!(info.version, version);
            assert!(info.capabilities.iter().any(|cap| cap == "ide-read"));
            let journal = driver.journal.clone();
            let authority = driver.authority.clone();
            let facts = driver.reader().context("Missing shared session")?;
            let config = Config::new(provider, info);
            let (commands, receiver) = async_channel::bounded(16);
            let (updates, incoming) = async_channel::bounded(32);
            let worker = smol::spawn(driver.run(receiver, updates, std::future::pending()));
            let mut native_prompts = 0;
            let mut ide_prompts = 0;
            let mut reads = 0;
            let replies: &[&str] = match scenario {
                Scenario::Overview => &["count received", "withheld", "withheld"],
                Scenario::Code => &[
                    "unsaved selection received",
                    "withheld",
                    "edit received",
                    "withheld",
                    "withheld",
                    "withheld",
                ],
            };
            for (index, expected) in replies.iter().enumerate() {
                let submission = index as u64 + 1;
                if selection.is_some() && matches!(submission, 1 | 4 | 5) {
                    let (option, writable) = if open_code {
                        ("agent", "build")
                    } else {
                        ("claudeMode", "default")
                    };
                    let mode = if submission == 4 { "plan" } else { writable };
                    config.set(option, acp::SessionConfigOptionValue::id(mode))?;
                }
                let (reply, done) = oneshot::channel();
                commands
                    .send(Command::Prompt {
                        submission,
                        input: prompt(&config)?,
                        reply,
                    })
                    .await?;
                let mut reply_text = String::new();
                loop {
                    match incoming.recv().await? {
                        Update::Ask(ticket, _) => {
                            native_prompts += 1;
                            commands
                                .send(Command::Answer {
                                    ticket,
                                    answer: json!(true),
                                })
                                .await?;
                        }
                        Update::Ide(ticket, _, permit) => {
                            ide_prompts += 1;
                            if permit.code_request().is_some_and(|request|request.action.contains('.')){
                                let answer=resources.answer(&permit,cx).await?;
                                commands.send(Command::Answer{ticket,answer}).await?;
                            }else if let Some(selection) = &mut selection {
                                let answer = selection
                                    .answer(submission, &permit, &authority, &commands, cx)
                                    .await?;
                                commands.send(Command::Answer { ticket, answer }).await?;
                            } else if submission == 2 {
                                authority.revoke();
                                commands.send(Command::AccessChanged).await?;
                                assert!(cx.update(|cx| permit.read(&trust, cx)).is_err());
                                commands
                                    .send(Command::Answer {
                                        ticket,
                                        answer: json!(99),
                                    })
                                    .await?;
                            } else {
                                assert_eq!(submission, 1);
                                let indexed = cx.update(|cx| permit.read(&trust, cx))?;
                                assert_eq!(indexed, 3);
                                reads += 1;
                                commands
                                    .send(Command::Answer {
                                        ticket,
                                        answer: json!(indexed),
                                    })
                                    .await?;
                            }
                        }
                        Update::Event(Event::Text { text, .. }) => reply_text.push_str(&text),
                        Update::Settled(reply, result) => {
                            assert!(reply.send(result).is_ok());
                            break;
                        }
                        Update::Rejected(_, error) => return Err(error),
                        _ => {}
                    }
                }
                assert_eq!(done.await??, v1::StopReason::EndTurn);
                assert_eq!(&reply_text, expected, "submission {submission}");
                if let Some(selection) = &selection {
                    selection.buffer.read_with(cx, |buffer, _| {
                        assert!(buffer.is_dirty());
                        assert_eq!(
                            buffer.text(),
                            if submission < 3 {
                                "class DraftOrder {}"
                            } else {
                                "class ApprovedOrder {}"
                            }
                        );
                    });
                    let disk = project.read_with(cx, |project, _| project.fs().clone());
                    assert_eq!(disk.load(&source).await?, "class DiskOrder {}");
                }
            }
            if !open_code {
                assert_eq!(native_prompts, replies.len()+if selection.is_some(){22+crate::resources::tests::STEPS}else{0});
            }
            assert_eq!(
                (ide_prompts, reads),
                if selection.is_some() { resources.verify(); (24+crate::resources::tests::STEPS, 0) } else { (2, 1) }
            );
            if selection.is_some(){ eprintln!("{provider:?}: editor selection, decline and edit, 20 stale actions + 2 restricted tasks, plan mode, revoke and retry verified"); }
            facts.with(|snapshot| assert_eq!(snapshot.turns.len(), replies.len()));
            assert!(journal.snapshot().iter().all(|event| {
                let payload = event.payload.to_string();
                ![
                    "indexedFiles","approved-database","approved-ssh","approved-browser","local-target-only",
                    "DraftOrder",
                    "DeniedOrder",
                    "ApprovedOrder",
                    "PlanOrder",
                    "RevokedOrder",
                ]
                .iter()
                .any(|marker| payload.contains(marker))
            }));
            drop(commands);
            worker.await
        },
        async {
            executor().timer(Duration::from_secs(45)).await;
            anyhow::bail!("Native IDE integration timed out")
        },
    )
    .await
}
