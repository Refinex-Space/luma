use super::*;
use agent_ui::resources::Group;
use assets::Assets;
use gpui::{
    AnyWindowHandle, HeadlessAppContext, MouseButton, MouseDownEvent, MouseUpEvent, PlatformInput,
    point, size,
};
use std::{env, io::Write as _, time::Instant};

fn draw(cx: &mut HeadlessAppContext, window: AnyWindowHandle) -> Result<()> {
    cx.run_until_parked();
    cx.update_window(window, |_, window, cx| {
        window.refresh();
        window.draw(cx).clear(cx);
        window.simulate_next_frame(cx);
    })?;
    Ok(())
}

fn wait_for(
    cx: &mut HeadlessAppContext,
    window: AnyWindowHandle,
    tab: &Entity<Browser>,
    ready: impl Fn(&Browser) -> bool,
) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(25);
    loop {
        draw(cx, window)?;
        if tab.read_with(cx, |tab, _| ready(tab)) {
            return Ok(());
        }
        ensure!(
            Instant::now() < deadline,
            "Timed out waiting for the browser frame"
        );
        std::thread::yield_now();
    }
}

fn painted(tab: &Browser) -> bool {
    tab.state["loading"] == false
        && tab.frame.as_ref().is_some_and(|frame| {
            let frame = frame.size(0);
            (frame.width.0 as u32, frame.height.0 as u32) == tab.size
        })
}

#[test]
#[ignore = "run node script/check-browser-resource.mjs --gpui with the installed browser on macOS"]
fn browser_resource_visual() -> Result<()> {
    let output = PathBuf::from(env::var("VISUAL_TEST_OUTPUT_DIR")?);
    let port = env::var("LUMA_BROWSER_TEST_PORT")?.parse::<u16>()?;
    let url = format!("http://127.0.0.1:{port}/");
    let source = output.join("ui");
    ensure!(source.join("Checkout.tsx").is_file());
    ui::i18n::init(ui::i18n::Locale::SimplifiedChinese);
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
        editor::init(cx);
        crate::init(cx);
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
    cx.foreground_executor()
        .block_test(app.fs.as_fake().insert_tree_from_real_fs(&source, &source));
    let load = project.update(&mut cx, |project, cx| {
        project.find_or_create_worktree(&output, true, cx)
    });
    cx.foreground_executor().block_test(load)?;
    let window = cx.open_window(size(px(1120.), px(720.)), |window, cx| {
        let workspace = cx.new(|cx| Workspace::new(None, project.clone(), app, window, cx));
        cx.new(|cx| MultiWorkspace::new(workspace, window, cx))
    })?;
    let workspace = window.update(&mut cx, |root, _, _| root.workspace().clone())?;
    let handle = window.into();
    cx.simulate_window_scale_factor_change(handle, 1.);
    let target = cx.update(|cx| {
        Target::for_test_workspace(&project, workspace.entity_id(), workspace.entity_id(), cx)
    });
    let submit = |reference, action: &str, arguments, cx: &mut HeadlessAppContext| {
        let task =
            cx.update(|cx| target.dispatch_test(Group::Browser, reference, action, arguments, cx));
        cx.foreground_executor().block_test(task)
    };
    let capture = |cx: &mut HeadlessAppContext, name: &str| {
        for _ in 0..3 {
            draw(cx, handle)?;
        }
        cx.capture_screenshot(handle)?
            .save(output.join(format!("gpui-{name}.png")))?;
        anyhow::Ok(())
    };
    let grant = submit(Default::default(), "open", json!({"url":url}), &mut cx)?;
    let reference = grant["reference"]
        .as_str()
        .context("missing browser reference")?
        .parse()?;
    let tab = workspace
        .read_with(&cx, |workspace, cx| workspace.active_item_as::<Browser>(cx))
        .context("preview not visible")?;
    tab.update(&mut cx, Browser::toggle_picker);
    wait_for(&mut cx, handle, &tab, painted)?;
    let call = |action: &str, arguments, cx: &mut HeadlessAppContext| {
        let mut result = submit(reference, action, arguments, cx)?;
        anyhow::Ok(result["untrusted_browser_content"].take())
    };
    let status = call("inspect", json!({"selector":"#status"}), &mut cx)?;
    assert_eq!(status["source"]["file"], "ui/Checkout.tsx");
    assert_eq!(status["text"], "Unable to calculate this total");
    let rect = &status["rect"];
    let coordinate = |name: &str| {
        rect[name]
            .as_f64()
            .map(|value| px(value as f32))
            .context("missing bounds")
    };
    let start =
        tab.read_with(&cx, |tab, _| tab.bounds.origin) + point(coordinate("x")?, coordinate("y")?);
    let end = start + point(coordinate("width")?, coordinate("height")?);
    cx.update_window(handle, |_, window, cx| {
        window.simulate_mouse_move(start, cx);
        window.dispatch_event(
            PlatformInput::MouseDown(MouseDownEvent {
                position: start,
                button: MouseButton::Left,
                modifiers: Default::default(),
                click_count: 1,
                first_mouse: false,
            }),
            cx,
        );
        window.simulate_mouse_move(end, cx);
    })?;
    capture(&mut cx, "selection")?;
    cx.update_window(handle, |_, window, cx| {
        window.dispatch_event(
            PlatformInput::MouseUp(MouseUpEvent {
                position: end,
                button: MouseButton::Left,
                modifiers: Default::default(),
                click_count: 1,
            }),
            cx,
        );
    })?;
    wait_for(&mut cx, handle, &tab, |tab| tab.target["tag"] == "region")?;
    let text = "修复订单总额，复查按钮是否可用。";
    cx.update_window(handle, |_, window, cx| {
        tab.update(cx, |tab, cx| {
            tab.comment
                .update(cx, |editor, cx| editor.set_text(text, window, cx));
            tab.annotate(cx);
        });
    })?;
    wait_for(&mut cx, handle, &tab, |tab| !tab.notes.is_empty())?;
    let notes = call("annotations", json!({}), &mut cx)?;
    assert_eq!(notes[0]["text"], text);
    assert_eq!(notes[0]["target"]["tag"], "region");
    capture(&mut cx, "note")?;
    tab.update(&mut cx, Browser::open_diagnostics);
    wait_for(&mut cx, handle, &tab, |tab| tab.diagnostics.is_some())?;
    let diagnostics = call("diagnostics", json!({}), &mut cx)?;
    ensure!(diagnostics.to_string().contains("expected numeric cents"));
    capture(&mut cx, "diagnostics")?;
    let receipt = call("screenshot", json!({}), &mut cx)?;
    assert_eq!(receipt["attachment"], "manual");
    tab.update(&mut cx, |tab, cx| {
        let serial = tab
            .shared_capture()
            .context("no reviewable capture")?
            .serial;
        tab.toggle_capture(serial, cx);
        anyhow::Ok(())
    })?;
    capture(&mut cx, "preview")?;
    cx.update_window(handle, |_, window, cx| {
        tab.update(cx, |tab, cx| {
            tab.clear_shared_capture();
            tab.inspecting = false;
            tab.source(status["source"].clone(), window, cx);
            cx.notify();
        });
    })?;
    cx.run_until_parked();
    let editor = workspace
        .read_with(&cx, |workspace, cx| workspace.active_item_as::<Editor>(cx))
        .context("source hint did not open Checkout.tsx")?;
    capture(&mut cx, "source")?;
    let original = std::fs::read_to_string(source.join("Checkout.tsx"))?;
    let edited = cx.update_window(handle, |_, window, cx| {
        editor.update(cx, |editor, cx| {
            assert_eq!(editor.text(cx), original);
            editor.set_text(original.replacen("\"1200\"", "{1200}", 1), window, cx);
            editor.text(cx)
        })
    })?;
    capture(&mut cx, "edit")?;
    let save = cx.update_window(handle, |_, window, cx| {
        workspace.update(cx, |workspace, cx| {
            workspace.save_active_item(workspace::SaveIntent::SaveWithoutFormat, window, cx)
        })
    })?;
    cx.foreground_executor().block_test(save)?;
    let files = project.read_with(&cx, |project, _| project.fs().clone());
    let saved = cx
        .foreground_executor()
        .block_test(files.load(&source.join("Checkout.tsx")))?;
    assert_eq!(saved, edited);
    std::fs::write(output.join("edited-checkout.tsx"), saved)?;
    cx.update_window(handle, |_, window, cx| {
        assert!(workspace.update(cx, |workspace, cx| {
            workspace.activate_item(&tab, true, true, window, cx)
        }));
    })?;
    draw(&mut cx, handle)?;
    // Recompile only after the selection, the user's note and the diagnostics
    // all came from the same running document.
    println!("LUMA_TEST_RECOMPILE_CHECKOUT");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    ensure!(
        answer.trim() == "updated",
        "fixture compiler did not finish"
    );
    call("navigate", json!({"url":url}), &mut cx)?;
    assert!(call("inspect", json!({"ref":status["ref"]}), &mut cx).is_err());
    assert_eq!(
        call("inspect", json!({"selector":"#total"}), &mut cx)?["text"],
        "$12.00"
    );
    let previous = tab.read_with(&cx, |tab, _| tab.frame.as_ref().map(|frame| frame.id));
    call("click", json!({"selector":"#review"}), &mut cx)?;
    let verified = call("inspect", json!({"selector":"#status"}), &mut cx)?;
    assert_eq!(verified["text"], "Order ready for review");
    let clean = call("diagnostics", json!({}), &mut cx)?;
    assert_eq!(clean["console"], json!([]));
    wait_for(&mut cx, handle, &tab, |tab| {
        painted(tab) && tab.frame.as_ref().map(|frame| frame.id) != previous
    })?;
    capture(&mut cx, "fixed")?;
    tab.update(&mut cx, |tab, cx| {
        tab.revoke();
        cx.notify();
    });
    assert!(call("snapshot", json!({}), &mut cx).is_err());
    wait_for(&mut cx, handle, &tab, painted)?;
    capture(&mut cx, "revoked")?;
    std::fs::write(
        output.join("gpui-proof.json"),
        serde_json::to_vec_pretty(&json!({
            "selection":status, "annotations":notes, "diagnostics":diagnostics,
            "capture":receipt,"verified":verified,"rechecked":clean, "revoked":true
        }))?,
    )?;
    Ok(())
}
