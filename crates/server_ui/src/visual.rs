use super::*;
use assets::Assets;
use gpui::{AnyWindowHandle, HeadlessAppContext, UpdateGlobal as _, size};
use std::{
    env,
    sync::Arc,
    time::{Duration, Instant},
};

#[test]
#[ignore = "requires macOS Metal, LUMA_SSH_FIXTURE_DIR and VISUAL_TEST_OUTPUT_DIR"]
fn servers_visual() -> Result<()> {
    run_preview(false)
}

#[test]
#[ignore = "requires an isolated loopback SSH fixture accepting random UUIDs for Bearer and LUMA_SSH_ASKPASS_EXE"]
fn password_login_and_agent_access() -> Result<()> {
    run_preview(true)
}

fn run_preview(password_login: bool) -> Result<()> {
    let fixture = PathBuf::from(env::var("LUMA_SSH_FIXTURE_DIR")?);
    let output = PathBuf::from(env::var("VISUAL_TEST_OUTPUT_DIR")?);
    std::fs::create_dir_all(&output)?;
    let directory = tempfile::Builder::new()
        .prefix("luma-preview-")
        .tempdir_in("/tmp")?;
    let root = directory.path().canonicalize()?;
    let mut host = ops_integration::fixture_host(&fixture, &root)?;
    host.name = "Web API".into();
    host.directory = "/home/deploy/logs".into();
    host.group = "Staging".into();
    let local = root.join("release");
    std::fs::create_dir_all(local.join("assets"))?;
    std::fs::write(local.join("index.html"), "<main>Preview</main>")?;
    std::fs::write(local.join("manifest.json"), "{}")?;
    std::fs::write(local.join("README.md"), "# Staging")?;

    let english = env::var_os("LUMA_SSH_VISUAL_ENGLISH").is_some();
    let light = env::var_os("LUMA_SSH_VISUAL_LIGHT").is_some();
    let narrow = env::var_os("LUMA_SSH_VISUAL_NARROW").is_some();
    let prefix = format!(
        "{}-{}-{}",
        if english { "en" } else { "zh" },
        if light { "light" } else { "dark" },
        if narrow { "narrow" } else { "wide" }
    );
    ui::i18n::init(if english {
        ui::i18n::Locale::English
    } else {
        ui::i18n::Locale::SimplifiedChinese
    });
    let mut cx = HeadlessAppContext::with_platform(
        Arc::new(gpui_apple::AppleTextSystem::new()),
        Arc::new(Assets),
        || {
            Ok(Some(Box::new(
                gpui_apple::metal_renderer::MetalHeadlessRenderer::new()?,
            )))
        },
    );
    cx.allow_parking();
    let (app, project) = cx.update(|cx| {
        Assets.load_fonts(cx)?;
        cx.set_global(db::AppDatabase::test_new());
        let app = workspace::AppState::test(cx);
        gpui_tokio::init(cx);
        editor::init(cx);
        let registry = theme::ThemeRegistry::global(cx);
        theme_settings::load_user_theme(
            &registry,
            include_bytes!("../../../assets/themes/one/one.json"),
        )?;
        settings::SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                let selected = if light { "One Light" } else { "One Dark" };
                settings.theme.theme = Some(settings::ThemeSelection::Static(settings::ThemeName(
                    selected.into(),
                )));
            });
        });
        theme_settings::reload_theme(cx);
        let project = project::Project::local(
            app.client.clone(),
            app.managed_resources.clone(),
            app.user_store.clone(),
            app.languages.clone(),
            app.fs.clone(),
            None,
            project::LocalProjectFlags {
                init_worktree_trust: false,
                ..Default::default()
            },
            cx,
        );
        anyhow::Ok((app, project))
    })?;
    let files = app.fs.as_fake();
    cx.foreground_executor()
        .block_test(files.insert_tree_from_real_fs(&local, &local));
    let load = project.update(&mut cx, |project, cx| {
        project.find_or_create_worktree(&local, true, cx)
    });
    cx.foreground_executor().block_test(load)?;
    let viewport = if narrow {
        size(px(860.), px(620.))
    } else {
        size(px(1480.), px(900.))
    };
    let window = cx.open_window(viewport, |window, cx| {
        let workspace = cx.new(|cx| Workspace::new(None, project, app, window, cx));
        cx.new(|cx| workspace::MultiWorkspace::new(workspace, window, cx))
    })?;
    let workspace = window.update(&mut cx, |multi, window, cx| {
        let workspace = multi.workspace().clone();
        workspace.update(cx, |workspace, cx| {
            add_to_workspace(workspace, window, cx);
            workspace.focus_panel::<ServerPanel>(window, cx);
        });
        workspace
    })?;
    let handle = window.into();
    cx.simulate_window_scale_factor_change(handle, 1.);
    let screenshot = |cx: &mut HeadlessAppContext, name: &str| {
        capture(cx, handle, &output.join(format!("{prefix}-{name}.png")))
    };
    let panel = workspace
        .read_with(&cx, |workspace, cx| workspace.panel::<ServerPanel>(cx))
        .context("Server panel missing")?;
    let registry = panel.read_with(&cx, |panel, _| panel.registry.clone());
    pump(&mut cx, |cx| registry.read(cx).loaded)?;
    ensure!(cx.update(|cx| cx.theme().appearance.is_light()) == light);
    ensure!(panel.read_with(&cx, |panel, cx| panel.initial_local(cx)) == local);
    if password_login {
        return password_preview(&mut cx, handle, workspace, panel, host, screenshot);
    }
    screenshot(&mut cx, "empty")?;
    let mut logs = host.clone();
    logs.id = Uuid::new_v4();
    logs.revision = Uuid::new_v4();
    logs.group.clear();
    logs.name = "Service logs".into();
    registry.update(&mut cx, |registry, cx| {
        registry.change(
            |catalog| {
                catalog.groups.insert("Staging".into());
                catalog.groups.insert("Archive".into());
                catalog.hosts.push(host.clone());
                catalog.hosts.push(logs);
            },
            cx,
        )
    })?;
    pump(&mut cx, |cx| !registry.read(cx).saving)?;
    ensure!(registry.read_with(&cx, |registry, _| registry.catalog.hosts.len()) == 2);
    screenshot(&mut cx, "groups")?;
    panel.update(&mut cx, |panel, cx| {
        panel.folded.insert(host.group.clone());
        cx.notify();
    });
    screenshot(&mut cx, "group-collapsed")?;
    panel.update(&mut cx, |panel, cx| {
        panel.folded.remove(&host.group);
        cx.notify();
    });
    cx.update_window(handle, |_, window, cx| {
        groups::show(panel.clone(), None, window, cx)
    })?;
    screenshot(&mut cx, "new-group")?;
    cx.update_window(handle, |_, window, cx| {
        workspace.update(cx, |workspace, cx| workspace.hide_modal(window, cx));
        connection::in_group(panel.clone(), "Staging".into(), window, cx);
    })?;
    screenshot(&mut cx, "new-server")?;
    // Never submit these simulated challenges to the live SSH process.
    let trust = format!(
        "The authenticity of host '[127.0.0.1]:{0} ([127.0.0.1]:{0})' can't be established.\n\
         ED25519 key fingerprint is:\nSHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\n\
         This key is not known by any other names.\n\
         Are you sure you want to continue connecting (yes/no/[fingerprint])? ",
        host.port
    );
    for (name, prompt) in [
        ("trust", trust.as_str()),
        ("password", "deploy@127.0.0.1's password: "),
    ] {
        let (sender, receiver) = async_channel::bounded(1);
        cx.update_window(handle, |_, window, cx| {
            workspace.update(cx, |workspace, cx| workspace.hide_modal(window, cx));
            transport::present(
                prompt,
                None,
                &host,
                &workspace.downgrade(),
                sender,
                window,
                cx,
            );
        })?;
        screenshot(&mut cx, name)?;
        drop(receiver);
    }
    cx.update_window(handle, |_, window, cx| {
        workspace.update(cx, |workspace, cx| workspace.hide_modal(window, cx));
    })?;
    if let Some(binary) = env::var_os("LUMA_SSH_ASKPASS_EXE") {
        askpass::set_askpass_program(binary.into());
        let known = root.join("data/servers/known_hosts");
        let public = cx.foreground_executor().block_test(
            smol::process::Command::new("/usr/bin/ssh-keygen")
                .arg("-lf")
                .arg(fixture.join("server.pub"))
                .output(),
        )?;
        ensure!(public.status.success());
        let fingerprint = std::str::from_utf8(&public.stdout)?
            .split_whitespace()
            .nth(1)
            .context("Missing public fingerprint")?;
        std::fs::write(&known, "")?;
        for accept in [false, true] {
            cx.update_window(handle, |_, window, cx| {
                panel.update(cx, |panel, cx| {
                    panel.connect(host.clone(), false, window, cx)
                });
            })?;
            pump(&mut cx, |cx| {
                workspace
                    .read(cx)
                    .active_modal::<transport::Challenge>(cx)
                    .is_some()
            })?;
            screenshot(&mut cx, "first-use")?;
            cx.update_window(handle, |_, window, cx| {
                let challenge = workspace
                    .read(cx)
                    .active_modal::<transport::Challenge>(cx)
                    .context("Missing SSH challenge")?;
                challenge.update(cx, |challenge, cx| {
                    challenge.answer_fixture(fingerprint, accept, window, cx)
                })
            })??;
            pump(&mut cx, |cx| !panel.read(cx).pending.contains_key(&host.id))?;
            ensure!(panel.read_with(&cx, |panel, _| panel.links.contains_key(&host.id)) == accept);
            ensure!((std::fs::metadata(&known)?.len() > 0) == accept);
            panel.update(&mut cx, |panel, cx| panel.disconnect(host.id, cx));
        }
        let other_key = std::fs::read_to_string(fixture.join("client.pub"))?;
        let mismatch = format!("[127.0.0.1]:{} {}", host.port, other_key);
        std::fs::write(&known, &mismatch)?;
        cx.update_window(handle, |_, window, cx| {
            panel.update(cx, |panel, cx| {
                panel.connect(host.clone(), false, window, cx)
            });
        })?;
        pump(&mut cx, |cx| !panel.read(cx).pending.contains_key(&host.id))?;
        ensure!(!panel.read_with(&cx, |panel, _| panel.links.contains_key(&host.id)));
        ensure!(std::fs::read_to_string(&known)? == mismatch);
        screenshot(&mut cx, "identity-changed")?;
        std::fs::copy(fixture.join("known_hosts"), &known)?;
        let mut forwarded = host.clone();
        let listen = std::net::TcpListener::bind(("127.0.0.1", 0))?
            .local_addr()?
            .port();
        forwarded.tunnel = Some(server_core::host::Tunnel {
            direction: server_core::host::Direction::Local,
            listen,
            target: "127.0.0.1".into(),
            port: 2222,
        });
        cx.update_window(handle, |_, window, cx| {
            panel.update(cx, |panel, cx| panel.tunnel(forwarded.clone(), window, cx));
        })?;
        pump(&mut cx, |cx| {
            panel
                .read(cx)
                .tunnels
                .get(&host.id)
                .is_some_and(|tunnel| tunnel.ready)
        })?;
        let check = Tokio::spawn_result(&cx, async move {
            use tokio::io::AsyncReadExt;
            let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", listen)).await?;
            let mut prefix = [0; 4];
            tokio::time::timeout(Duration::from_secs(5), stream.read_exact(&mut prefix)).await??;
            ensure!(&prefix == b"SSH-");
            anyhow::Ok(())
        });
        cx.foreground_executor().block_test(check)?;
        screenshot(&mut cx, "forward")?;
        cx.update_window(handle, |_, window, cx| {
            panel.update(cx, |panel, cx| panel.tunnel(forwarded, window, cx));
        })?;
        ensure!(!panel.read_with(&cx, |panel, _| panel.tunnels.contains_key(&host.id)));
    }
    cx.update_window(handle, |_, window, cx| {
        panel.update(cx, |panel, cx| {
            panel.terminal(host.clone(), None, false, window, cx)
        });
    })?;
    pump(&mut cx, |cx| !panel.read(cx).terminal_pending(host.id))?;
    let tab = workspace
        .read_with(&cx, |workspace, cx| {
            workspace.active_item_as::<shell::ShellTab>(cx)
        })
        .context("Missing terminal tab")?;
    pump(&mut cx, |cx| tab.read(cx).ready_for_agent(cx))?;
    screenshot(&mut cx, "terminal")?;
    tab.update(&mut cx, |tab, cx| tab.test_input("pwd && ls -1\r", cx));
    pump(&mut cx, |cx| {
        tab.read(cx).test_output(cx).contains("readme.md")
    })
    .context("First session did not list its home folder")?;
    screenshot(&mut cx, "terminal")?;
    let initial = tab.read_with(&cx, |tab, _| tab.generation);
    tab.update(&mut cx, |tab, cx| tab.disconnect(cx));
    screenshot(&mut cx, "disconnected")?;
    cx.update_window(handle, |_, window, cx| {
        tab.update(cx, |tab, cx| tab.new_tab(false, window, cx));
    })?;
    pump(&mut cx, |cx| {
        tab.read(cx).generation != initial && tab.read(cx).ready_for_agent(cx)
    })?;
    ensure!(
        workspace.read_with(&cx, |workspace, cx| workspace
            .items_of_type::<shell::ShellTab>(cx)
            .count())
            == 1
    );
    screenshot(&mut cx, "reconnected")?;
    tab.update(&mut cx, |tab, cx| {
        tab.test_input("tail -n 1 logs/app.log\r", cx)
    });
    pump(&mut cx, |cx| {
        tab.read(cx).test_output(cx).contains("Worker ready")
    })
    .context("Second session did not show its log")?;
    ensure!(!tab.read_with(&cx, |tab, cx| tab.test_output(cx).contains("readme.md")));
    screenshot(&mut cx, "reconnected")?;
    cx.update_window(handle, |_, window, cx| {
        tab.update(cx, |tab, cx| tab.toggle_history(window, cx));
    })?;
    screenshot(&mut cx, "previous-output")?;
    ensure!(tab.read_with(&cx, |tab, cx| {
        let text = tab.test_output(cx);
        text.contains("readme.md") && !text.contains("Worker ready")
    }));
    tab.update(&mut cx, |tab, cx| tab.disconnect(cx));
    cx.update_window(handle, |_, window, cx| {
        panel.update(cx, |panel, cx| {
            panel.connect(host.clone(), true, window, cx)
        });
    })?;
    pump(&mut cx, |cx| !panel.read(cx).pending.contains_key(&host.id))?;
    let remote = panel
        .read_with(&cx, |panel, _| {
            panel.links.get(&host.id).map(|link| link.endpoint.clone())
        })
        .context("SSH fixture connection failed")?;
    ensure!(remote.active() && remote.home() == Path::new("/home/deploy"));
    pump(&mut cx, |cx| {
        workspace
            .read(cx)
            .active_item_as::<shell::ShellTab>(cx)
            .is_none()
            && workspace.read(cx).active_item(cx).is_some()
    })?;
    let logs = Tokio::spawn_result(&cx, {
        let remote = remote.clone();
        async move { remote.list(Path::new("/home/deploy/logs")).await }
    });
    let entries = cx.foreground_executor().block_test(logs)?;
    let log = entries
        .into_iter()
        .find(|entry| entry.path == Path::new("/home/deploy/logs/app.log"))
        .context("Missing fixture log")?;
    screenshot(&mut cx, "files")?;
    panel.update(&mut cx, |panel, cx| {
        panel.connected_only = true;
        cx.notify();
    });
    screenshot(&mut cx, "active")?;
    panel.update(&mut cx, |panel, cx| {
        panel.connected_only = false;
        cx.notify();
    });
    let first = workspace.read_with(&cx, |workspace, cx| {
        workspace.active_item(cx).map(|item| item.item_id())
    });
    cx.update_window(handle, |_, window, cx| {
        panel.update(cx, |panel, cx| {
            panel.connect(host.clone(), true, window, cx)
        });
    })?;
    cx.run_until_parked();
    let reopened = workspace.read_with(&cx, |workspace, cx| {
        workspace.active_item(cx).map(|item| item.item_id())
    });
    cx.update_window(handle, |_, window, cx| {
        let menu = ServerPanel::host_menu(panel.clone(), host.id, window, cx)
            .context("Missing files menu")?;
        menu.update(cx, |menu, cx| {
            menu.select_first(&menu::SelectFirst, window, cx);
            menu.select_next(&menu::SelectNext, window, cx);
            menu.confirm(&menu::Confirm, window, cx);
        });
        anyhow::Ok(())
    })??;
    cx.run_until_parked();
    let new_tab = workspace.read_with(&cx, |workspace, cx| {
        workspace.active_item(cx).map(|item| item.item_id())
    });
    ensure!(
        new_tab.is_some() && new_tab != reopened,
        "Explicit new tab was lost"
    );
    let queue = panel.read_with(&cx, |panel, _| panel.queue.clone());
    cx.update_window(handle, |_, window, cx| {
        queue.update(cx, |queue, cx| {
            queue.submit(remote, vec![log], Endpoint::local(), local, window, cx)
        });
        Queue::open(queue.clone(), workspace.downgrade(), window, cx);
    })?;
    let ready = std::rc::Rc::new(std::cell::Cell::new(false));
    let _subscription = cx.update(|cx| {
        let ready = ready.clone();
        cx.observe(&queue, move |_, _| ready.set(true))
    });
    pump(&mut cx, |_| ready.get())?;
    ensure!(queue.read_with(&cx, |queue, _| queue.active_for(&host.session_id())));
    screenshot(&mut cx, "queue")?;
    review_operation(
        &mut cx,
        handle,
        &workspace,
        &output.join(format!("{prefix}-review.png")),
    )?;
    cx.update_window(handle, |_, window, cx| {
        workspace.update(cx, |workspace, cx| {
            workspace.set_agent_mode(true, window, cx);
            workspace.focus_panel::<ServerPanel>(window, cx);
        });
    })?;
    ensure!(workspace.read_with(&cx, |workspace, _| workspace.is_agent_mode()));
    screenshot(&mut cx, "agent-workspace")?;
    cx.update_window(handle, |_, window, cx| {
        let menu = ServerPanel::host_menu(panel.clone(), host.id, window, cx)
            .context("Missing host menu")?;
        ensure!(panel.read(cx).grants.contains_key(&host.id));
        menu.update(cx, |menu, cx| {
            menu.select_first(&menu::SelectFirst, window, cx);
            for _ in 0..6 {
                menu.select_next(&menu::SelectNext, window, cx);
            }
        });
        panel.update(cx, |panel, cx| panel.revoke_agent(host.id, cx));
        menu.update(cx, |menu, cx| menu.confirm(&menu::Confirm, window, cx));
        anyhow::Ok(())
    })??;
    cx.run_until_parked();
    let revoked = panel.read_with(&cx, |panel, _| panel.grants.is_empty());
    ensure!(
        panel.read_with(&cx, |panel, _| panel.status.as_ref().is_some_and(
            |(text, _)| text == t("The SSH connection or conversation changed. Reopen the menu.")
        ))
    );
    ensure!(
        first.is_some() && first == reopened && revoked,
        "Reused existing file tab: {}. Stale revoke kept access revoked: {revoked}",
        first == reopened
    );
    panel.update(&mut cx, |panel, cx| panel.disconnect(host.id, cx));
    Ok(())
}

fn password_preview(
    cx: &mut HeadlessAppContext,
    handle: AnyWindowHandle,
    workspace: Entity<Workspace>,
    panel: Entity<ServerPanel>,
    mut host: Host,
    screenshot: impl Fn(&mut HeadlessAppContext, &str) -> Result<()>,
) -> Result<()> {
    let registry = panel.read_with(cx, |panel, _| panel.registry.clone());
    host.auth = Auth::Password;
    host.user = "Bearer".into();
    host.key.clear();
    host.remember = true;
    host.directory.clear();
    host.validate()?;
    registry.update(cx, |registry, cx| {
        registry.change(|catalog| catalog.hosts.push(host.clone()), cx)
    })?;
    pump(cx, |cx| !registry.read(cx).saving)?;
    askpass::set_askpass_program(env::var("LUMA_SSH_ASKPASS_EXE")?.into());
    let keychain = Arc::new(credentials_provider::test_support::FakeCredentialsProvider::default());
    cx.update(|cx| {
        cx.set_global(zed_credentials_provider::ZedCredentialsProvider(
            keychain.clone(),
        ))
    });
    cx.update_window(handle, |_, window, cx| {
        connection::show(panel.clone(), Some(host.clone()), false, window, cx);
    })?;
    screenshot(cx, "remember")?;
    cx.update_window(handle, |_, window, cx| {
        workspace.update(cx, |workspace, cx| workspace.hide_modal(window, cx));
        panel.update(cx, |panel, cx| {
            panel.terminal(host.clone(), None, false, window, cx)
        });
    })?;
    let respond = |cx: &mut HeadlessAppContext, value: &str| -> Result<()> {
        pump(cx, |cx| {
            workspace
                .read(cx)
                .active_modal::<transport::Challenge>(cx)
                .is_some()
        })?;
        cx.update_window(handle, |_, window, cx| {
            let modal = workspace
                .read(cx)
                .active_modal::<transport::Challenge>(cx)
                .context("Missing challenge")?;
            modal.update(cx, |modal, cx| modal.answer_password(value, window, cx))
        })?
    };
    let key = host.credential_key();
    let value = Uuid::new_v4().to_string();
    respond(cx, &value)?;
    pump(cx, |cx| {
        panel.read(cx).terminals.iter().any(|(id, tab)| {
            *id == host.id
                && tab
                    .upgrade()
                    .is_some_and(|tab| tab.read(cx).ready_for_agent(cx))
        })
    })?;
    let deadline = Instant::now() + Duration::from_secs(4);
    while !keychain.state.lock().keys.contains_key(&key) && Instant::now() < deadline {
        cx.advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
        std::thread::yield_now();
    }
    ensure!(
        keychain
            .state
            .lock()
            .keys
            .get(&key)
            .is_some_and(|saved| saved == value.as_bytes()),
        "Terminal login did not save the password"
    );
    panel.update(cx, |panel, cx| panel.disconnect(host.id, cx));
    cx.update_window(handle, |_, window, cx| {
        panel.update(cx, |panel, cx| {
            panel.connect(host.clone(), false, window, cx)
        });
    })?;
    pump(cx, |cx| !panel.read(cx).pending.contains_key(&host.id))?;
    ensure!(panel.read_with(cx, |panel, _| panel.links.contains_key(&host.id)));
    panel.update(cx, |panel, cx| panel.disconnect(host.id, cx));
    keychain.assert_reads(&[&key, &key]);
    keychain.state.lock().keys.insert(
        key.clone(),
        Uuid::new_v4().simple().to_string().into_bytes(),
    );
    cx.update_window(handle, |_, window, cx| {
        panel.update(cx, |panel, cx| {
            panel.connect(host.clone(), false, window, cx)
        });
    })?;
    respond(cx, &value)?;
    pump(cx, |cx| !panel.read(cx).pending.contains_key(&host.id))?;
    ensure!(
        keychain
            .state
            .lock()
            .keys
            .get(&key)
            .is_some_and(|saved| saved == value.as_bytes())
    );
    keychain.assert_reads(&[&key, &key, &key]);
    panel.update(cx, |panel, cx| panel.disconnect(host.id, cx));
    let agent = init_agent(cx, handle, &workspace)?;
    cx.update_window(handle, |_, window, cx| {
        workspace.update(cx, |workspace, cx| {
            workspace.close_panel::<ServerPanel>(window, cx);
            workspace.focus_panel::<agent_ui::AgentPanel>(window, cx);
        })
    })?;
    cx.run_until_parked();
    let thread = cx.update(|cx| agent_ui::ssh_thread_id(&workspace, cx))?;
    let dispatch = |cx: &mut HeadlessAppContext, action: Box<dyn Action>| -> Result<()> {
        cx.update_window(handle, |_, window, cx| window.dispatch_action(action, cx))?;
        for _ in 0..3 {
            cx.run_until_parked();
            cx.update_window(handle, |_, window, cx| {
                window.draw(cx).clear(cx);
                window.simulate_next_frame(cx);
            })?;
        }
        Ok(())
    };
    dispatch(cx, Box::new(agent_ui::OpenAddContextMenu))?;
    dispatch(cx, Box::new(menu::SelectFirst))?;
    for _ in 0..3 {
        dispatch(cx, Box::new(menu::SelectNext))?;
    }
    dispatch(cx, Box::new(menu::SelectChild))?;
    screenshot(cx, "saved-servers")?;
    ensure!(panel.read_with(cx, |panel, _| panel.links.is_empty()
        && panel.grants.is_empty()
        && panel.pending.is_empty()));
    let submit = |input, cx: &mut HeadlessAppContext| {
        cx.update(|cx| {
            let (events, _) = agent::ToolCallEventStream::test();
            let project = workspace.read(cx).project().entity_id();
            (cx.global::<agent::SshBridge>().0)(
                project,
                thread,
                serde_json::from_value(input).expect("SSH input"),
                events,
                cx,
            )
        })
    };
    let list = serde_json::json!({"action":"list"});
    let before = submit(list.clone(), cx);
    ensure!(cx.foreground_executor().block_test(before).is_err());
    dispatch(cx, Box::new(menu::Confirm))?;
    ensure!(
        panel.read_with(cx, |panel, _| panel.pending.contains_key(&host.id)
            || panel.links.contains_key(&host.id)),
        "Selecting a saved host did not initiate SSH"
    );
    pump(cx, |cx| !panel.read(cx).pending.contains_key(&host.id))?;
    cx.run_until_parked();
    ensure!(
        panel.read_with(cx, |panel, _| panel.grants.contains_key(&host.id)),
        "No access granted"
    );
    let after = submit(list.clone(), cx);
    let output = cx
        .foreground_executor()
        .block_test(after)
        .map_err(anyhow::Error::msg)?;
    let servers: serde_json::Value = serde_json::from_str(&output)?;
    let id = servers["untrusted_servers"][0]["server_id"]
        .as_str()
        .context("Missing grant")?;
    let draft = agent
        .read_with(cx, |panel, cx| {
            panel.editor_text(panel.active_thread_id(cx)?, cx)
        })
        .context("Missing draft")?;
    ensure!(draft.contains(id) && draft.contains(&host.target()) && !draft.contains(&value));
    let command = submit(
        serde_json::json!({"action":"execute","server_id":id,"command":"whoami"}),
        cx,
    );
    let output = cx
        .foreground_executor()
        .block_test(command)
        .map_err(anyhow::Error::msg)?;
    ensure!(serde_json::from_str::<serde_json::Value>(&output)?["untrusted_stdout"] == "Bearer\n");
    keychain.assert_reads(&[&key, &key, &key, &key]);
    screenshot(cx, "server-added")?;
    cx.update_window(handle, |_, window, cx| {
        ops_integration::choose_server(&workspace, thread, window, cx)
    })?;
    let revoked = submit(list, cx);
    ensure!(cx.foreground_executor().block_test(revoked).is_err());
    panel.update(cx, |panel, cx| panel.disconnect(host.id, cx));

    let waiting = keychain.defer_read(&key);
    cx.update_window(handle, |_, window, cx| {
        ops_integration::choose_server(&workspace, thread, window, cx)
    })?;
    pump(cx, |_| keychain.state.lock().reads.len() == 5)?;
    cx.update_window(handle, |_, window, cx| {
        agent.update(cx, |agent, cx| {
            agent.activate_new_thread(true, agent_ui::AgentThreadSource::AgentPanel, window, cx)
        })
    })?;
    cx.run_until_parked();
    ensure!(cx.update(|cx| agent_ui::ssh_thread_id(&workspace, cx))? != thread);
    ensure!(
        waiting.is_canceled(),
        "Previous conversation still reading credentials"
    );
    ensure!(panel.read_with(cx, |panel, _| panel.grants.is_empty()
        && panel.pending.is_empty()
        && panel.links.is_empty()));
    Ok(())
}

fn init_agent(
    cx: &mut HeadlessAppContext,
    handle: AnyWindowHandle,
    workspace: &Entity<Workspace>,
) -> Result<Entity<agent_ui::AgentPanel>> {
    use agent_ui::{AgentPanel, AgentThreadSource};
    let agent = cx.update_window(handle, |_, window, cx| {
        agent::ThreadStore::init_global(cx);
        agent_ui::thread_metadata_store::ThreadMetadataStore::init_global(cx);
        agent_ui::terminal_thread_metadata_store::TerminalThreadMetadataStore::init_global(cx);
        language_model::LanguageModelRegistry::test(cx);
        workspace.update(cx, |workspace, cx| {
            workspace.set_random_database_id();
            let agent = cx.new(|cx| AgentPanel::test_new(workspace, window, cx));
            workspace.add_panel(agent.clone(), window, cx);
            agent
        })
    })?;
    cx.update_window(handle, |_, window, cx| {
        agent.update(cx, |panel, cx| {
            panel.activate_draft(true, AgentThreadSource::AgentPanel, window, cx)
        });
    })?;
    cx.run_until_parked();
    Ok(agent)
}

fn review_operation(
    cx: &mut HeadlessAppContext,
    handle: AnyWindowHandle,
    workspace: &Entity<Workspace>,
    file: &Path,
) -> Result<()> {
    use agent_ui::AgentPanel;
    use serde_json::{Value, json};

    init_agent(cx, handle, workspace)?;
    let thread = cx.update(|cx| agent_ui::ssh_thread_id(workspace, cx))?;
    cx.update_window(handle, |_, window, cx| {
        ops_integration::choose_server(workspace, thread, window, cx)
    })?;
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| {
        workspace.update(cx, |workspace, cx| {
            workspace.close_panel::<AgentPanel>(window, cx);
        })
    })?;
    let submit = |input: Value, cx: &mut HeadlessAppContext| {
        let input = serde_json::from_value(input).expect("valid SSH input");
        cx.update(|cx| {
            let (events, _) = agent::ToolCallEventStream::test();
            let project = workspace.read(cx).project().entity_id();
            (cx.global::<agent::SshBridge>().0)(project, thread, input, events, cx)
        })
    };
    let list = submit(json!({"action":"list"}), cx);
    let response = cx
        .foreground_executor()
        .block_test(list)
        .map_err(anyhow::Error::msg)?;
    let servers: Value = serde_json::from_str(&response)?;
    let command = format!("mkdir -m 700 /home/deploy/preview-{}", Uuid::new_v4());
    let task = submit(
        json!({
            "action":"execute","server_id":servers["untrusted_servers"][0]["server_id"],"command":command
        }),
        cx,
    );
    cx.run_until_parked();
    ensure!(
        cx.update(|cx| ops::review_text(workspace, cx))
            .is_some_and(|text| text.contains(&command))
    );
    capture(cx, handle, file)?;
    ensure!(cx.update(|cx| ops::answer_review(workspace, false, cx)));
    ensure!(cx.foreground_executor().block_test(task).is_err());
    Ok(())
}

fn capture(cx: &mut HeadlessAppContext, handle: AnyWindowHandle, file: &Path) -> Result<()> {
    for _ in 0..3 {
        cx.run_until_parked();
        cx.update_window(handle, |_, window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
            window.simulate_next_frame(cx);
        })?;
    }
    cx.capture_screenshot(handle)?.save(file)?;
    Ok(())
}

fn pump(cx: &mut HeadlessAppContext, ready: impl Fn(&App) -> bool) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(55);
    loop {
        cx.run_until_parked();
        if cx.update(|cx| ready(cx)) {
            return Ok(());
        }
        ensure!(Instant::now() < deadline, "Server preview timed out");
        std::thread::yield_now();
    }
}
