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
    run_preview(Preview::Files)
}

#[test]
#[ignore = "requires an isolated loopback SSH fixture with a random password for Bearer and LUMA_SSH_ASKPASS_EXE"]
fn password_login_and_agent_access() -> Result<()> {
    run_preview(Preview::Password)
}

#[test]
#[ignore = "requires the password loopback fixture and LUMA_SSH_ASKPASS_EXE"]
fn auto_password_opt_in_sftp_and_terminal_reconnect() -> Result<()> {
    run_preview(Preview::AutoPassword)
}

#[test]
#[ignore = "requires macOS Metal and VISUAL_TEST_OUTPUT_DIR"]
fn isolated_ssh_resource_review() -> Result<()> {
    run_preview(Preview::Subsystem)
}

enum Preview {
    Files,
    Password,
    AutoPassword,
    Subsystem,
}

fn run_preview(preview: Preview) -> Result<()> {
    let output = PathBuf::from(env::var("VISUAL_TEST_OUTPUT_DIR")?);
    std::fs::create_dir_all(&output)?;
    let directory = tempfile::Builder::new()
        .prefix("luma-preview-")
        .tempdir_in("/tmp")?;
    let root = directory.path().canonicalize()?;
    let fixture = match preview {
        Preview::Subsystem => None,
        _ => Some(PathBuf::from(env::var("LUMA_SSH_FIXTURE_DIR")?)),
    };
    let mut host = if let Some(fixture) = &fixture {
        ops_integration::fixture_host(fixture, &root)?
    } else {
        let data = root.join("data");
        ensure!(paths::set_custom_data_dir(data.to_str().context("test data")?) == &data);
        Host::parse("deploy@isolated.example")?
    };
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
        size(px(1280.), px(800.))
    } else {
        size(px(1920.), px(1080.))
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
            workspace.left_dock().update(cx, |dock, cx| {
                dock.resize_panel_sizes(
                    Some(px(if narrow { 260. } else { 360. })),
                    None,
                    window,
                    cx,
                );
            });
        });
        workspace
    })?;
    let handle = window.into();
    let scale = if env::var_os("LUMA_SSH_VISUAL_HIDPI").is_some() {
        2.
    } else {
        1.
    };
    cx.simulate_window_scale_factor_change(handle, scale);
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
    if matches!(preview, Preview::Subsystem) {
        let directory = root.join("staging");
        std::fs::create_dir(&directory)?;
        let mut command = tokio::process::Command::new("/usr/libexec/sftp-server");
        command.current_dir(&directory).env_clear();
        let endpoint = cx.foreground_executor().block_test(Tokio::spawn_result(
            &cx,
            Endpoint::connect(command, host.session_id(), "fixture".into()),
        ))?;
        ensure!(endpoint.home() == directory);
        panel.update(&mut cx, |panel, cx| {
            panel.temporary.push(host.clone());
            panel.links.insert(
                host.id,
                Link {
                    host: host.clone(),
                    configuration: host.session_id(),
                    generation: Uuid::new_v4(),
                    session: transport::Session::subsystem_fixture()?,
                    endpoint,
                },
            );
            cx.notify();
            anyhow::Ok(())
        })?;
        let agent = init_agent(&mut cx, handle, &workspace)?;
        let target = cx.update(|cx| agent_ui::resource_target(&workspace, cx))?;
        screenshot(&mut cx, "before-share")?;
        cx.update_window(handle, |_, window, cx| {
            ops_integration::choose_server(&workspace, target.thread_id(), window, cx)
        })?;
        cx.run_until_parked();
        let list = cx.update(|cx| {
            ops_integration::dispatch_fixture(&target, serde_json::json!({"action":"list"}), cx)
        });
        let servers = cx.foreground_executor().block_test(list)?;
        let reference = servers["resources"][0]["reference"]
            .as_str()
            .context("missing reference")?;
        let draft = agent
            .read_with(&cx, |panel, cx| {
                panel.editor_text(panel.active_thread_id(cx)?, cx)
            })
            .context("missing draft")?;
        ensure!(draft.contains(reference) && !draft.contains(&host.target()));
        screenshot(&mut cx, "shared")?;
        for (name, request) in [
            (
                "command",
                serde_json::json!({"action":"execute","command":"uptime","reference":reference}),
            ),
            (
                "upload",
                serde_json::json!({"action":"upload","local_path":"release","reference":reference}),
            ),
        ] {
            let task = cx.update(|cx| ops_integration::dispatch_fixture(&target, request, cx));
            pump(&mut cx, |cx| ops::review_text(&workspace, cx).is_some())?;
            screenshot(&mut cx, name)?;
            ensure!(cx.update(|cx| ops::answer_review(&workspace, false, cx)));
            ensure!(
                cx.foreground_executor()
                    .block_test(task)
                    .expect_err("declined")
                    .to_string()
                    == "denied"
            );
        }
        ensure!(!directory.join("release").exists());
        cx.update_window(handle, |_, window, cx| {
            share_selection(
                workspace.downgrade(),
                ops::SelectionSource::File {
                    server: host.target(),
                    path: "/srv/web-api/logs/events.log".into(),
                },
                "worker ready\npassword=synthetic\nrequest complete".into(),
                window,
                cx,
            );
        })?;
        cx.run_until_parked();
        let body = cx
            .update(|cx| ops::review_text(&workspace, cx))
            .context("selection review")?;
        ensure!(
            body.contains("worker ready")
                && !body.contains(&host.target())
                && !body.contains("synthetic")
                && !body.contains("/srv/")
        );
        screenshot(&mut cx, "selection")?;
        ensure!(cx.update(|cx| ops::answer_review(&workspace, true, cx)));
        cx.run_until_parked();
        let attached = agent
            .read_with(&cx, |agent, cx| {
                agent.editor_text(agent.active_thread_id(cx)?, cx)
            })
            .context("approved selection")?;
        ensure!(
            attached.contains(&body)
                && !attached.contains(&host.target())
                && !attached.contains("/srv/")
        );
        panel.update(&mut cx, |panel, cx| panel.disconnect(host.id, cx));
        return Ok(());
    }
    let fixture = fixture.context("missing fixture")?;
    if matches!(preview, Preview::Password | Preview::AutoPassword) {
        host.auth = if matches!(preview, Preview::AutoPassword) {
            Auth::Automatic
        } else {
            Auth::Password
        };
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
    if env::var_os("LUMA_SSH_VISUAL_SCALE").is_some() {
        registry.update(&mut cx, |state, cx| {
            state.catalog.hosts.extend((0..1000).map(|number| Host {
                name: format!("knowledge-{number:04}"),
                address: format!("service-{number}.invalid"),
                group: "Staging".into(),
                user: "deploy".into(),
                production: number % 5 == 0,
                ..Host::default()
            }));
            cx.notify();
        });
        screenshot(&mut cx, "thousand")?;
        cx.update_window(handle, |_, window, cx| {
            panel.read(cx).search.clone().update(cx, |editor, cx| {
                editor.set_text("knowledge-0950", window, cx)
            });
        })?;
        screenshot(&mut cx, "search")?;
        return Ok(());
    }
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
                (None, false),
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
    tab.update(&mut cx, |tab, cx| tab.toggle_overview(cx));
    let begin = Instant::now();
    pump(&mut cx, |_| begin.elapsed() >= Duration::from_millis(1800))?;
    screenshot(&mut cx, "overview")?;
    tab.update(&mut cx, |tab, cx| tab.toggle_overview(cx));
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
    if env::var_os("LUMA_SSH_VISUAL_TRANSFERS").is_some() {
        let preview_id = Queue::visual_submit(&queue, &root, &mut cx)?;
        pump(&mut cx, |cx| queue.read(cx).visual_scanned(preview_id))?;
        screenshot(&mut cx, "queue-conflicts")?;
        queue.update(&mut cx, |queue, cx| {
            queue.visual_select_differences(preview_id, cx)
        })?;
        screenshot(&mut cx, "queue-differences")?;
        let recovered_id = Queue::visual_restore(&queue, preview_id, &root, &mut cx)?;
        screenshot(&mut cx, "queue-recovery")?;
        queue.update(&mut cx, |queue, cx| queue.visual_clear(recovered_id, cx));
    }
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
        ensure!(panel.read(cx).grants.keys().any(|(id, _)| *id == host.id));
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
    if env::var_os("LUMA_SSH_VISUAL_WORKSPACE").is_some() {
        cx.update_window(handle, |_, window, cx| {
            panel.update(cx, |panel, cx| {
                panel.configure_diagnostics(host.id, window, cx)
            });
        })?;
        cx.run_until_parked();
        ensure!(
            cx.update_window(handle, |_, window, cx| workspace
                .update(cx, |workspace, cx| workspace.has_active_modal(window, cx)))?,
            "project access dialog missing"
        );
        screenshot(&mut cx, "diagnostics")?;
        cx.update_window(handle, |_, window, cx| {
            workspace.update(cx, |workspace, cx| workspace.hide_modal(window, cx));
            ops::permissions::show_verified(panel.clone(), window, cx);
        })?;
        screenshot(&mut cx, "verified")?;
        cx.update_window(handle, |_, window, cx| {
            workspace.update(cx, |workspace, cx| {
                workspace.hide_modal(window, cx);
                workspace.set_agent_mode(false, window, cx);
            });
            panel.update(cx, |panel, cx| {
                panel.terminal(host.clone(), None, false, window, cx)
            });
        })?;
        pump(&mut cx, |cx| !panel.read(cx).terminal_pending(host.id))?;
        let first_shell = panel
            .read_with(&cx, |state, cx| {
                state.live_terminals(host.id, cx).into_iter().next()
            })
            .context("first live shell")?;
        cx.update_window(handle, |_, window, cx| {
            first_shell.update(cx, |tab, cx| tab.new_tab(true, window, cx));
        })?;
        pump(&mut cx, |cx| !panel.read(cx).terminal_pending(host.id))?;
        let second_shell = panel
            .read_with(&cx, |state, cx| {
                state
                    .live_terminals(host.id, cx)
                    .into_iter()
                    .find(|other| other != &first_shell)
            })
            .context("second live shell")?;
        ensure!(
            workspace.read_with(&cx, |state, _| state
                .pane_for_item_id(first_shell.entity_id())
                != state.pane_for_item_id(second_shell.entity_id())),
            "shells must be in separate panes"
        );
        first_shell.update(&mut cx, |tab, cx| {
            tab.test_input("printf 'first-session\\n'\r", cx)
        });
        second_shell.update(&mut cx, |tab, cx| {
            tab.test_input("printf 'second-session\\n'\r", cx)
        });
        pump(&mut cx, |cx| {
            first_shell
                .read(cx)
                .test_output(cx)
                .contains("first-session")
                && second_shell
                    .read(cx)
                    .test_output(cx)
                    .contains("second-session")
        })?;
        ensure!(first_shell.read_with(&cx, |tab, cx| {
            !tab.test_output(cx).contains("second-session")
        }));
        screenshot(&mut cx, "split")?;
        cx.update_window(handle, |_, window, cx| {
            panel.update(cx, |panel, cx| {
                panel.connect(host.clone(), true, window, cx)
            });
        })?;
        screenshot(&mut cx, "terminal-files")?;
    }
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
    host.user = "Bearer".into();
    host.key.clear();
    host.remember = host.auth == Auth::Password;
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
        if !host.remember {
            screenshot(cx, "password-opt-in")?;
        }
        cx.update_window(handle, |_, window, cx| {
            let modal = workspace
                .read(cx)
                .active_modal::<transport::Challenge>(cx)
                .context("Missing challenge")?;
            modal.update(cx, |modal, cx| {
                modal.answer_password(value, !host.remember, window, cx)
            })
        })?
    };
    let key = host.credential_key();
    let value = zeroize::Zeroizing::new(std::fs::read_to_string(
        PathBuf::from(env::var_os("LUMA_SSH_FIXTURE_DIR").context("fixture")?).join("password"),
    )?);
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
    if !host.remember {
        keychain.assert_reads(&[&key]);
        let saved = panel
            .read_with(cx, |panel, cx| panel.host(host.id, cx))
            .context("missing profile")?;
        ensure!(saved.remember && saved.credential_key() == key);
        cx.update_window(handle, |_, window, cx| {
            panel.update(cx, |panel, cx| {
                panel.terminal(saved, None, false, window, cx)
            });
        })?;
        pump(cx, |cx| {
            panel.read(cx).terminals.iter().any(|(id, tab)| {
                *id == host.id
                    && tab
                        .upgrade()
                        .is_some_and(|tab| tab.read(cx).ready_for_agent(cx))
            })
        })?;
        keychain.assert_reads(&[&key, &key]);
        ensure!(workspace.read_with(cx, |workspace, cx| {
            workspace.active_modal::<transport::Challenge>(cx).is_none()
        }));
        panel.update(cx, |panel, cx| panel.disconnect(host.id, cx));
        return Ok(());
    }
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
    let target = cx.update(|cx| agent_ui::resource_target(&workspace, cx))?;
    let submit = |input, cx: &mut HeadlessAppContext| {
        cx.update(|cx| ops_integration::dispatch_fixture(&target, input, cx))
    };
    let list = serde_json::json!({"action":"list"});
    let before = submit(list.clone(), cx);
    ensure!(cx.foreground_executor().block_test(before)?["resources"] == serde_json::json!([]));
    dispatch(cx, Box::new(menu::Confirm))?;
    ensure!(
        panel.read_with(cx, |panel, _| panel.pending.contains_key(&host.id)
            || panel.links.contains_key(&host.id)),
        "Selecting a saved host did not initiate SSH"
    );
    pump(cx, |cx| !panel.read(cx).pending.contains_key(&host.id))?;
    cx.run_until_parked();
    ensure!(
        panel.read_with(cx, |panel, _| panel.grants.contains_key(&(host.id, thread))),
        "No access granted"
    );
    let after = submit(list.clone(), cx);
    let servers = cx.foreground_executor().block_test(after)?;
    ensure!(!servers.to_string().contains(&host.target()));
    let id = servers["resources"][0]["reference"]
        .as_str()
        .context("Missing grant")?;
    let draft = agent
        .read_with(cx, |panel, cx| {
            panel.editor_text(panel.active_thread_id(cx)?, cx)
        })
        .context("Missing draft")?;
    ensure!(
        draft.contains(id) && !draft.contains(&host.target()) && !draft.contains(value.as_str())
    );
    let command = submit(
        serde_json::json!({"action":"execute","reference":id,"command":"whoami"}),
        cx,
    );
    pump(cx, |cx| ops::review_text(&workspace, cx).is_some())?;
    ensure!(cx.update(|cx| ops::answer_review(&workspace, true, cx)));
    let output = cx.foreground_executor().block_test(command)?;
    ensure!(output["untrusted_stdout"] == "Bearer\n");
    keychain.assert_reads(&[&key, &key, &key, &key]);
    screenshot(cx, "server-added")?;
    cx.update_window(handle, |_, window, cx| {
        ops_integration::choose_server(&workspace, thread, window, cx)
    })?;
    let revoked = submit(list, cx);
    ensure!(cx.foreground_executor().block_test(revoked)?["resources"] == serde_json::json!([]));
    panel.update(cx, |panel, cx| panel.disconnect(host.id, cx));

    let waiting = keychain.defer_read(&key);
    cx.update_window(handle, |_, window, cx| {
        ops_integration::choose_server(&workspace, thread, window, cx)
    })?;
    pump(cx, |_| keychain.state.lock().reads.len() == 5)?;
    cx.update_window(handle, |_, window, cx| {
        agent.update(cx, |agent, cx| {
            ops_integration::open_fixture_thread(agent, window, cx)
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
    use agent_ui::AgentPanel;
    let agent = cx.update_window(handle, |_, window, cx| {
        agent_ui::test_support::init_resource_draft(cx);
        agent_ui::terminal_thread_metadata_store::TerminalThreadMetadataStore::init_global(cx);

        workspace.update(cx, |workspace, cx| {
            workspace.set_random_database_id();
            let agent = cx.new(|cx| AgentPanel::test_new(workspace, window, cx));
            workspace.add_panel(agent.clone(), window, cx);
            agent
        })
    })?;
    cx.update_window(handle, |_, window, cx| {
        agent.update(cx, |panel, cx| {
            ops_integration::open_fixture_thread(panel, window, cx)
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
    use serde_json::json;

    init_agent(cx, handle, workspace)?;
    let thread = cx.update(|cx| agent_ui::ssh_thread_id(workspace, cx))?;
    let target = cx.update(|cx| agent_ui::resource_target(workspace, cx))?;
    cx.update_window(handle, |_, window, cx| {
        ops_integration::choose_server(workspace, thread, window, cx)
    })?;
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| {
        workspace.update(cx, |workspace, cx| {
            workspace.close_panel::<AgentPanel>(window, cx);
        })
    })?;
    let submit = |input, cx: &mut HeadlessAppContext| {
        cx.update(|cx| ops_integration::dispatch_fixture(&target, input, cx))
    };
    let list = submit(json!({"action":"list"}), cx);
    let servers = cx.foreground_executor().block_test(list)?;
    let command = format!("mkdir -m 700 /home/deploy/preview-{}", Uuid::new_v4());
    let task = submit(
        json!({
            "action":"execute","reference":servers["resources"][0]["reference"],"command":command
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
    let start = Instant::now();
    for _ in 0..3 {
        cx.run_until_parked();
        cx.update_window(handle, |_, window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
            window.simulate_next_frame(cx);
        })?;
    }
    eprintln!(
        "{} three frames {:?} (including GPUI dispatch)",
        file.display(),
        start.elapsed()
    );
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
