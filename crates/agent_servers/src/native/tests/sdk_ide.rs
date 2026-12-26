use super::*;
use anyhow::Context as _;
use project::trusted_worktrees::{self, PathTrust, TrustedWorktrees};
use std::{fs, path::PathBuf};

#[gpui::test]
#[ignore = "requires the isolated, pinned npm install in LUMA_TEST_CLAUDE_ROOT"]
async fn real_claude_reads_and_loses_the_project_index(cx: &mut gpui::TestAppContext) {
    exercise_sdk(cx, NativeProvider::Claude)
        .await
        .expect("Claude SDK and native permit");
}

#[gpui::test]
#[ignore = "requires an isolated OpenCode client and installed OpenCode 2 executable"]
async fn real_open_code_reads_and_loses_the_project_index(cx: &mut gpui::TestAppContext) {
    exercise_sdk(cx, NativeProvider::OpenCode)
        .await
        .expect("OpenCode and native permit");
}

async fn exercise_sdk(cx: &mut gpui::TestAppContext, provider: NativeProvider) -> Result<()> {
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
    fs.insert_tree(&cwd, json!({"a.rs":"","b.rs":"","c.rs":""}))
        .await;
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
            for submission in 1..=3 {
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
                            if submission == 2 {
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
                assert_eq!(
                    reply_text,
                    if submission == 1 {
                        "count received"
                    } else {
                        "withheld"
                    }
                );
            }
            if !open_code {
                assert_eq!(native_prompts, 3);
            }
            assert_eq!((ide_prompts, reads), (2, 1));
            facts.with(|snapshot| assert_eq!(snapshot.turns.len(), 3));
            assert!(
                journal
                    .snapshot()
                    .iter()
                    .all(|event| !event.payload.to_string().contains("indexedFiles"))
            );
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
