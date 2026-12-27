use super::*;
use agent_ui::AgentPanel;
use agent_ui::resources::{Group, Target};
use futures::FutureExt as _;
use gpui::{TestAppContext, VisualTestContext};
use serde_json::{Value, json};
use server_core::transfer::{Batch, Control, Options, Outcome, Plan};
use std::time::{Duration, Instant};

const HOME: &str = "/home/deploy";

type SshTask = Task<Result<Value>>;

pub(super) fn open_fixture_thread(
    panel: &mut AgentPanel,
    window: &mut Window,
    cx: &mut Context<AgentPanel>,
) {
    panel.open_external_thread_with_server(
        std::rc::Rc::new(agent_ui::test_support::StubAgentServer::default_response()),
        window,
        cx,
    );
}

pub(super) fn open_fixture_panel(
    workspace: &Entity<Workspace>,
    cx: &mut VisualTestContext,
) -> Entity<AgentPanel> {
    agent_ui::test_support::register_test_sidebar(false, cx);
    let agent = workspace.update_in(cx, |workspace, window, cx| {
        let agent = cx.new(|cx| AgentPanel::test_new(workspace, window, cx));
        workspace.add_panel(agent.clone(), window, cx);
        workspace.focus_panel::<AgentPanel>(window, cx);
        agent
    });
    agent.update_in(cx, open_fixture_thread);
    cx.run_until_parked();
    agent
}

pub(super) fn dispatch_fixture(target: &Target, mut request: Value, cx: &mut App) -> SshTask {
    let fields = request.as_object_mut().expect("SSH object");
    let action = fields.remove("action").expect("action");
    let reference = fields
        .remove("reference")
        .map(|id| serde_json::from_value(id).expect("SSH reference"))
        .unwrap_or_else(Uuid::nil);
    target.dispatch_test(
        Group::Ssh,
        reference,
        action.as_str().expect("SSH action"),
        request,
        cx,
    )
}

#[gpui::test]
#[ignore = "requires an isolated local Linux SSH server and LUMA_SSH_FIXTURE_DIR"]
async fn ssh_agent_reviews_changes_and_uploads_on_the_shared_connection(cx: &mut TestAppContext) {
    let Some(fixture) = std::env::var_os("LUMA_SSH_FIXTURE_DIR") else {
        return;
    };
    cx.executor().allow_parking();
    cx.update(gpui_tokio::init);
    // SSH runs outside the deterministic scheduler. A stalled prompt must not park the test forever.
    let timeout = Tokio::spawn(cx, async {
        tokio::time::sleep(Duration::from_secs(45)).await
    });
    futures::select! {
        result = exercise_server(Path::new(&fixture), cx).fuse() => result.expect("SSH Agent integration"),
        _ = timeout.fuse() => panic!("SSH Agent timed out"),
    }
}

pub(super) fn fixture_host(fixture: &Path, root: &Path) -> Result<Host> {
    ensure!(fixture.is_absolute(), "Use an absolute fixture path");
    let data = paths::set_custom_data_dir(root.join("data").to_str().context("data path")?);
    ensure!(
        data == &root.join("data"),
        "Run this test in its own process"
    );
    std::fs::create_dir(data.join("servers"))?;
    std::fs::copy(
        fixture.join("known_hosts"),
        data.join("servers/known_hosts"),
    )?;
    let host = Host {
        address: "127.0.0.1".into(),
        port: std::fs::read_to_string(fixture.join("port"))?
            .trim()
            .parse()?,
        user: "deploy".into(),
        auth: Auth::Key,
        key: fixture
            .join("client")
            .to_str()
            .context("fixture path")?
            .into(),
        ..Host::default()
    };
    host.validate()?;
    Ok(host)
}

pub(super) fn choose_server(
    workspace: &Entity<Workspace>,
    thread: gpui::EntityId,
    window: &mut Window,
    cx: &mut App,
) {
    let servers = ui::ContextMenu::build(window, cx, |menu, _, cx| {
        (cx.global::<agent_ui::SshContextMenu>().0)(menu, workspace, thread, cx)
    });
    servers.update(cx, |menu, cx| {
        menu.select_first(&menu::SelectFirst, window, cx);
        menu.confirm(&menu::Confirm, window, cx);
    });
}

async fn exercise_server(fixture: &Path, cx: &mut TestAppContext) -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    let host = fixture_host(fixture, &root)?;
    agent_ui::test_support::init_test(cx);
    let files = fs::FakeFs::new(cx.executor());
    cx.update(|cx| {
        agent_ui::test_support::init_resource_draft(cx);
        <dyn fs::Fs>::set_global(files.clone(), cx);
    });
    let project_root = root.join("site");
    let artifact = project_root.join("dist");
    let payload = format!(
        "first line\n{}last line {}",
        "sample\n".repeat(10),
        Uuid::new_v4()
    );
    std::fs::create_dir_all(&artifact)?;
    std::fs::write(artifact.join("index.html"), &payload)?;
    std::fs::write(artifact.join("settings.txt"), "password=synthetic")?;
    files
        .insert_tree_from_real_fs(&project_root, &project_root)
        .await;
    let project = project::Project::test(files, [project_root.as_path()], cx).await;
    let (multi, cx) =
        cx.add_window_view(|window, cx| workspace::MultiWorkspace::test_new(project, window, cx));
    let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.set_random_database_id();
        add_to_workspace(workspace, window, cx);
    });
    let agent = open_fixture_panel(&workspace, cx);
    let thread = cx.read(|cx| agent_ui::ssh_thread_id(&workspace, cx))?;
    let panel = workspace
        .read_with(cx, |workspace, cx| workspace.panel::<ServerPanel>(cx))
        .context("server panel")?;
    panel.update(cx, |panel, _| panel.temporary.push(host.clone()));

    let target = cx.read(|cx| agent_ui::resource_target(&workspace, cx))?;
    let submit = |input: Value, cx: &mut VisualTestContext| {
        cx.cx.update(|cx| dispatch_fixture(&target, input, cx))
    };
    #[cfg(unix)]
    terminal_first(&host, &panel, &workspace, thread, &submit, cx).await?;
    panel.update_in(cx, |panel, window, cx| {
        panel.connect(host.clone(), false, window, cx)
    });
    let deploy = connected_endpoint(&panel, &host, cx)?;
    let list = json!({"action":"list"});
    assert_eq!(submit(list.clone(), cx).await?["resources"], json!([]));
    cx.update(|window, cx| choose_server(&workspace, thread, window, cx));
    cx.run_until_parked();
    let servers = submit(list, cx).await?;
    let server = &servers["resources"][0];
    assert_eq!(server["alias"], "ssh-1");
    assert!(!servers.to_string().contains(&host.target()));
    assert!(!servers.to_string().contains(HOME));
    let id = server["reference"].as_str().context("missing grant")?;
    let draft = agent.read_with(cx, |panel, cx| {
        panel.editor_text(panel.active_thread_id(cx)?, cx)
    });
    assert!(draft.is_some_and(|text| text.contains(id) && !text.contains(&host.target())));

    let execute = |command: &str| json!({"action":"execute","reference":id,"command":command});
    let read = |path: &str| json!({"action":"read","reference":id,"path":path});
    let browse = |path: &str| json!({"action":"browse","reference":id,"path":path});
    let identity = approved(submit(execute("whoami"), cx), &workspace, cx)
        .await
        .context("whoami")?;
    assert_eq!(identity["untrusted_stdout"], "deploy\n");
    let log = submit(read("/home/deploy/logs/app.log"), cx).await?;
    assert!(
        log["untrusted_text"]
            .as_str()
            .is_some_and(|line| line.contains("[notice] Worker ready"))
    );
    assert!(cx.read(|cx| ops::review_text(&workspace, cx)).is_none());

    let name = format!("luma-agent-{}", Uuid::new_v4());
    let destination = format!("{HOME}/{name}");
    let command = format!("mkdir -m 700 {destination}");
    for approve in [false, true] {
        let operation = submit(execute(&command), cx);
        cx.run_until_parked();
        let preview = cx
            .read(|cx| ops::review_text(&workspace, cx))
            .context("approval required")?;
        assert_eq!(preview, format!("{}\n{HOME}\n\n{command}", host.target()));
        assert!(
            cx.cx
                .update(|cx| ops::answer_review(&workspace, approve, cx))
        );
        if approve {
            assert_eq!(operation.await?["exit_code"], 0);
        } else {
            assert!(operation.await.expect_err("refused command").to_string() == "denied");
        }
        let home = submit(browse(HOME), cx).await?;
        let entries = home["untrusted_entries"]
            .as_array()
            .context("home listing")?;
        assert_eq!(entries.iter().any(|entry| entry["name"] == name), approve);
    }

    let staging = format!("{destination}/staging");
    let create = submit(execute(&format!("mkdir {staging}")), cx);
    approved(create, &workspace, cx).await.context("mkdir")?;
    let upload = json!({
        "action":"upload", "reference":id, "local_path":"site/dist", "path":staging
    });
    let transfer = approved(submit(upload, cx), &workspace, cx).await?;
    assert_eq!(transfer["failed_or_unknown"], 0);
    assert_eq!(transfer["skipped_or_excluded"], 1);
    let dist = format!("{staging}/dist");
    let contents = submit(browse(&dist), cx).await?;
    let entries = contents["untrusted_entries"]
        .as_array()
        .context("uploaded files")?;
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["name"], "index.html");
    let remote_file = format!("{dist}/index.html");
    let uploaded = submit(read(&remote_file), cx).await?;
    assert_eq!(uploaded["untrusted_text"], payload);
    let stat = submit(execute(&format!("stat -c %s {remote_file}")), cx);
    let metadata = approved(stat, &workspace, cx).await.context("stat")?;
    assert_eq!(metadata["untrusted_stdout"], format!("{}\n", payload.len()));
    for (command, expected) in [
        ("head", payload.lines().take(10).collect::<Vec<_>>()),
        ("tail -n 10", payload.lines().skip(2).collect::<Vec<_>>()),
    ] {
        let operation = submit(execute(&format!("{command} {remote_file}")), cx);
        let result = approved(operation, &workspace, cx).await.context(command)?;
        let output = result["untrusted_stdout"].as_str().context("text output")?;
        assert_eq!(output.lines().collect::<Vec<_>>(), expected);
    }

    let archive = Host {
        address: host.address.clone(),
        port: host.port,
        user: "archive".into(),
        auth: Auth::Key,
        key: host.key.clone(),
        ..Host::default()
    };
    panel.update_in(cx, |panel, window, cx| {
        panel.temporary.push(archive.clone());
        panel.connect(archive.clone(), false, window, cx);
    });
    let source = connected_endpoint(&panel, &archive, cx)?;
    let shared = submit(json!({"action":"list"}), cx).await?;
    assert_eq!(shared, servers);
    Tokio::spawn_result(cx, copy_from_archive(source, deploy, staging.into())).await?;
    panel.update(cx, |panel, cx| panel.disconnect(archive.id, cx));

    let pending = submit(execute(&command), cx);
    cx.run_until_parked();
    assert!(cx.read(|cx| ops::review_text(&workspace, cx)).is_some());
    panel.update(cx, |panel, cx| panel.revoke_agent(host.id, cx));
    cx.executor().advance_clock(Duration::from_millis(100));
    let interrupted = pending.await.expect_err("revoked during approval");
    assert!(interrupted.to_string() == "revoked");
    cx.executor().advance_clock(Duration::from_millis(250));
    cx.run_until_parked();
    assert!(cx.read(|cx| ops::review_text(&workspace, cx)).is_none());
    let revoked = submit(execute("whoami"), cx)
        .await
        .expect_err("revoked grant");
    assert!(revoked.to_string() == "not_shared");
    panel.update(cx, |panel, cx| panel.disconnect(host.id, cx));
    Ok(())
}

#[cfg(unix)]
async fn terminal_first(
    host: &Host,
    panel: &Entity<ServerPanel>,
    workspace: &Entity<Workspace>,
    thread: gpui::EntityId,
    submit: &impl Fn(Value, &mut VisualTestContext) -> SshTask,
    cx: &mut VisualTestContext,
) -> Result<()> {
    panel.update_in(cx, |panel, window, cx| {
        panel.terminal(host.clone(), None, false, window, cx);
        panel.disconnect(host.id, cx);
    });
    cx.run_until_parked();
    ensure!(
        workspace.read_with(cx, |workspace, cx| workspace
            .items_of_type::<shell::ShellTab>(cx)
            .next()
            .is_none()),
        "A cancelled SSH terminal opened after disconnect"
    );
    panel.update_in(cx, |panel, window, cx| {
        panel.terminal(host.clone(), None, false, window, cx);
    });
    let tab = ready_terminal(panel, host, None, cx)?;
    let (generation, control) = tab.read_with(cx, |tab, _| {
        anyhow::Ok((
            tab.generation,
            tab.session
                .as_ref()
                .context("terminal session")?
                .control
                .clone(),
        ))
    })?;
    ensure!(panel.read_with(cx, |panel, _| panel.links.is_empty()));
    let list = json!({"action":"list"});
    ensure!(submit(list.clone(), cx).await?["resources"] == json!([]));
    cx.update(|window, cx| choose_server(workspace, thread, window, cx));
    cx.run_until_parked();
    let endpoint = connected_endpoint(panel, host, cx)?;
    cx.run_until_parked();
    ensure!(
        workspace.read_with(cx, |workspace, cx| workspace
            .items_of_type::<shell::ShellTab>(cx)
            .count())
            == 1,
        "A cancelled SSH terminal opened after a fresh connection started"
    );
    panel.read_with(cx, |panel, _| {
        let link = panel.links.get(&host.id).context("Missing terminal link")?;
        ensure!(link.generation == generation && link.session.control == control);
        anyhow::Ok(())
    })?;
    let servers = submit(list, cx).await?;
    let server = &servers["resources"][0];
    assert_eq!(server["alias"], "ssh-1");
    assert!(!servers.to_string().contains(&host.target()));
    let id = server["reference"]
        .as_str()
        .context("missing terminal grant")?;
    let command = json!({"action":"execute","reference":id,"command":"whoami"});
    let identity = approved(submit(command.clone(), cx), workspace, cx).await?;
    assert_eq!(identity["untrusted_stdout"], "deploy\n");
    let read = json!({"action":"read","reference":id,"path":"/home/deploy/logs/app.log"});
    let log = submit(read, cx).await?;
    assert!(
        log["untrusted_text"]
            .as_str()
            .is_some_and(|line| line.contains("[notice] Worker ready"))
    );
    let previous = tab.read_with(cx, |tab, cx| tab.displayed().read(cx).terminal().clone());
    previous.update(cx, |terminal, _| terminal.input(b"# old-terminal".to_vec()));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !previous.read_with(cx, |terminal, _| {
        terminal.get_content().contains("old-terminal")
    }) {
        cx.run_until_parked();
        ensure!(
            Instant::now() < deadline,
            "Input not echoed in test terminal"
        );
        std::thread::yield_now();
    }
    tab.update(cx, |tab, cx| tab.disconnect(cx));
    cx.run_until_parked();
    ensure!(!endpoint.active());
    ensure!(panel.read_with(cx, |panel, _| {
        !panel.links.contains_key(&host.id) && !panel.grants.contains_key(&(host.id, thread))
    }));
    let revoked = submit(command.clone(), cx)
        .await
        .expect_err("disconnected terminal");
    ensure!(revoked.to_string() == "not_shared");

    tab.update_in(cx, |tab, window, cx| {
        tab.new_tab(false, window, cx);
        tab.new_tab(false, window, cx);
    });
    panel.update(cx, |panel, cx| {
        assert_eq!(panel.terminal_starts.len(), 1);
        panel.disconnect(host.id, cx);
    });
    cx.run_until_parked();
    ensure!(tab.read_with(cx, |tab, _| !tab.live() && tab.generation == generation));
    tab.update_in(cx, |tab, window, cx| tab.new_tab(false, window, cx));
    let resumed = ready_terminal(panel, host, None, cx)?;
    ensure!(resumed == tab);
    ensure!(
        workspace.read_with(cx, |workspace, cx| workspace
            .items_of_type::<shell::ShellTab>(cx)
            .count())
            == 1
    );
    let current = tab.read_with(cx, |tab, cx| tab.displayed().read(cx).terminal().clone());
    ensure!(previous != current);
    previous.update(cx, |_, cx| cx.emit(terminal::Event::CloseTerminal));
    let next_generation = tab.read_with(cx, |tab, _| tab.generation);
    ensure!(next_generation != generation);
    tab.update_in(cx, |tab, window, cx| tab.toggle_history(window, cx));
    cx.run_until_parked();
    ensure!(
        tab.read_with(cx, |tab, cx| tab.displayed().read(cx).terminal()
            == &previous)
    );
    ensure!(
        previous.read_with(cx, |terminal, _| !terminal.has_active_pty_resources()
            && terminal.get_content().contains("old-terminal"))
    );
    tab.update_in(cx, |tab, window, cx| tab.toggle_history(window, cx));
    cx.run_until_parked();
    ensure!(tab.read_with(cx, |tab, cx| tab.ready_for_agent(cx)
        && tab.displayed().read(cx).terminal() == &current));
    ensure!(current.read_with(cx, |terminal, _| {
        !terminal.get_content().contains("old-terminal")
    }));
    ensure!(panel.read_with(cx, |panel, _| panel.links.is_empty()
        && panel.grants.is_empty()));
    ensure!(
        submit(command, cx)
            .await
            .expect_err("old grant")
            .to_string()
            == "not_shared"
    );

    tab.update_in(cx, |tab, window, cx| tab.new_tab(true, window, cx));
    let split = ready_terminal(panel, host, Some(next_generation), cx)?;
    ensure!(split != tab);
    ensure!(workspace.read_with(
        cx,
        |workspace, _| workspace.pane_for_item_id(tab.entity_id())
            != workspace.pane_for_item_id(split.entity_id())
    ));
    panel.update(cx, |panel, _| {
        panel.temporary.first_mut().expect("fixture").user = "archive".into();
    });
    tab.update_in(cx, |tab, window, cx| {
        tab.new_tab(true, window, cx);
        tab.open_files(window, cx);
        tab.disconnect(cx);
        tab.new_tab(false, window, cx);
    });
    panel.update(cx, |panel, cx| {
        assert!(!panel.terminal_pending(host.id));
        assert!(!panel.pending.contains_key(&host.id));
        panel.refresh_catalog(cx);
        *panel.temporary.first_mut().expect("fixture") = host.clone();
    });
    ensure!(!split.read_with(cx, |tab, _| tab.live()));
    let pane = workspace
        .read_with(cx, |workspace, _| {
            workspace.pane_for_item_id(split.entity_id())
        })
        .context("split pane")?;
    cx.update(|window, cx| {
        split.update(cx, |tab, cx| tab.new_tab(false, window, cx));
        assert!(panel.read(cx).terminal_pending(host.id));
        pane.update(cx, |pane, cx| {
            pane.remove_item(split.entity_id(), false, true, window, cx)
        });
    });
    cx.run_until_parked();
    ensure!(!panel.read_with(cx, |panel, _| panel.terminal_pending(host.id)));
    ensure!(!split.read_with(cx, |tab, _| tab.live()));
    ensure!(
        workspace.read_with(cx, |workspace, cx| workspace
            .items_of_type::<shell::ShellTab>(cx)
            .count())
            == 1
    );
    Ok(())
}

#[cfg(unix)]
fn ready_terminal(
    panel: &Entity<ServerPanel>,
    host: &Host,
    exclude: Option<Uuid>,
    cx: &mut VisualTestContext,
) -> Result<Entity<shell::ShellTab>> {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        cx.run_until_parked();
        ensure!(!cx.has_pending_prompt(), "Unexpected SSH prompt");
        if let Some(tab) = panel.read_with(cx, |panel, cx| {
            panel
                .terminals
                .iter()
                .filter(|(id, _)| *id == host.id)
                .filter_map(|(_, tab)| tab.upgrade())
                .find(|tab| {
                    Some(tab.read(cx).generation) != exclude && tab.read(cx).ready_for_agent(cx)
                })
        }) {
            return Ok(tab);
        }
        ensure!(
            Instant::now() < deadline,
            "SSH terminal did not become ready"
        );
        std::thread::yield_now();
    }
}

fn connected_endpoint(
    panel: &Entity<ServerPanel>,
    host: &Host,
    cx: &mut VisualTestContext,
) -> Result<Endpoint> {
    let deadline = Instant::now() + Duration::from_secs(15);
    while panel.read_with(cx, |panel, _| panel.pending.contains_key(&host.id)) {
        cx.run_until_parked();
        ensure!(!cx.has_pending_prompt(), "Unexpected SSH host prompt");
        ensure!(Instant::now() < deadline, "SSH connection timed out");
        std::thread::yield_now();
    }
    panel.read_with(cx, |panel, _| {
        let link = panel
            .links
            .get(&host.id)
            .context("SSH fixture connection failed")?;
        ensure!(link.endpoint.active());
        ensure!(link.endpoint.home() == Path::new("/home").join(&host.user));
        Ok(link.endpoint.clone())
    })
}

async fn copy_from_archive(source: Endpoint, deploy: Endpoint, folder: PathBuf) -> Result<()> {
    let entries = source.list(source.home()).await?;
    ensure!(
        entries
            .iter()
            .any(|entry| entry.path == source.home().join("部署说明.txt"))
    );
    let readme = entries
        .into_iter()
        .find(|entry| entry.path == source.home().join("readme.md"))
        .context("Missing archive readme")?;
    let expected = server_core::read_range(&source, &readme.path, 0, 32 * 1024).await?;
    ensure!(!expected.is_empty() && expected.len() as u64 == readme.size);
    let denied = source
        .home()
        .join(format!("luma-readonly-{}", Uuid::new_v4()));
    let error = source
        .mkdir(&denied)
        .await
        .expect_err("archive must be read-only");
    assert_eq!(error.to_string(), "Permission denied.");
    ensure!(source.active() && source.stat(&denied).await?.is_none());

    let target = folder.join("readme.md");
    let control = Control::default();
    let plan = Plan::scan(
        &source,
        vec![readme],
        &deploy,
        folder,
        Options::default(),
        &control,
    )
    .await?;
    let mut batch = Batch::new(plan.into());
    batch.run(&source, &deploy, None, &control).await?;
    let result = batch.results.first().context("Missing transfer outcome")?;
    assert_eq!(result.outcome, Outcome::Verified);
    assert_eq!(result.confirmed, expected.len() as u64);
    let copied = server_core::read_range(&deploy, &target, 0, 32 * 1024).await?;
    ensure!(copied == expected, "Archive copy differs from the source");
    Ok(())
}

async fn approved(
    task: SshTask,
    workspace: &Entity<Workspace>,
    cx: &mut VisualTestContext,
) -> Result<Value> {
    wait_for_review(workspace, cx)?;
    ensure!(cx.cx.update(|cx| ops::answer_review(workspace, true, cx)));
    let result = task.await?;
    ensure!(cx.read(|cx| ops::review_text(workspace, cx)).is_none());
    if let Some(code) = result.get("exit_code") {
        assert_eq!(code, 0);
    }
    Ok(result)
}

pub(super) fn wait_for_review(
    workspace: &Entity<Workspace>,
    cx: &mut VisualTestContext,
) -> Result<String> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        cx.run_until_parked();
        if let Some(body) = cx.read(|cx| ops::review_text(workspace, cx)) {
            return Ok(body);
        }
        ensure!(Instant::now() < deadline, "SSH review did not open");
        std::thread::yield_now();
    }
}
