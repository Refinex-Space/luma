use super::*;
use agent_ui::resources::{Grant, Group};

pub(super) struct SharedPage {
    target: Target,
    origin: String,
    grant: Grant,
    capture: Option<Capture>,
}

pub(super) struct Capture {
    pub(super) serial: u64,
    data: String,
    image: Arc<gpui::Image>,
    reviewing: bool,
}

fn matches_origin(url: &str, origin: &str) -> bool {
    Url::parse(url).is_ok_and(|url| {
        matches!(url.scheme(), "http" | "https")
            && matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
            && url.username().is_empty()
            && url.password().is_none()
            && url.port() != Some(0)
            && url.origin().ascii_serialization() == origin
    })
}

fn bounded_content(mut result: Value) -> Result<Value> {
    // The inspector also serves the standalone MCP transport, whose budget is
    // larger. Keep complete records and their element references on this route.
    let mut truncated = false;
    while serde_json::to_vec(&result)?.len() > 30 * 1024 {
        let (path, length) = [
            "",
            "/elements",
            "/accessibility/tree",
            "/console",
            "/network",
        ]
        .into_iter()
        .filter_map(|path| Some((path, result.pointer(path)?.as_array()?.len())))
        .max_by_key(|(_, length)| *length)
        .filter(|(_, length)| *length > 1)
        .context("failed")?;
        result
            .pointer_mut(path)
            .and_then(Value::as_array_mut)
            .context("failed")?
            .truncate(length / 2);
        truncated = true;
    }
    let mut output = json!({"untrusted_browser_content": result});
    if truncated {
        output["truncated"] = true.into();
    }
    Ok(output)
}

fn capture_reply(mut result: Value, serial: u64) -> Result<(Value, Capture)> {
    let Value::String(data) = result.get_mut("data").context("failed")?.take() else {
        anyhow::bail!("failed");
    };
    let image = Arc::new(agent_ui::browser_image(&data)?);
    let (width, height) = image::ImageReader::with_format(
        std::io::Cursor::new(image.bytes()),
        image::ImageFormat::Png,
    )
    .into_dimensions()?;
    // These routes carry text only. Never put pixels, a file path or a link in
    // the result. Attaching the reviewed image requires a separate user action.
    Ok((
        json!({"untrusted_browser_content": {
            "captured": true, "width": width, "height": height, "attachment": "manual"
        }}),
        Capture {
            serial,
            image,
            data,
            reviewing: false,
        },
    ))
}

impl Browser {
    pub(super) fn bind_target(
        &mut self,
        target: Target,
        origin: String,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let workspace = self.workspace.upgrade().context("revoked")?;
        ensure!(
            self.previewing
                && !self.external
                && self.share.is_none()
                && self.workspace.entity_id() == target.workspace_id()
                && workspace.read(cx).project().entity_id() == target.project_id()
                && self.trusted(cx)
                && matches_origin(&self.url, &origin),
            "revoked"
        );
        let generation = self.generation;
        let tab = cx.weak_entity();
        let grant = target.share(
            Group::Browser,
            origin.clone(),
            "loopback".into(),
            {
                let tab = tab.clone();
                move |cx| {
                    tab.upgrade()
                        .is_some_and(|tab| tab.read(cx).share_live(generation, cx))
                }
            },
            move |call, cx| Self::resource_call(tab.clone(), generation, call, cx),
            cx,
        )?;
        self.share = Some(SharedPage {
            target,
            origin,
            grant,
            capture: None,
        });
        self.previewing = false;
        Ok(())
    }

    pub(super) fn share_live(&self, generation: u64, cx: &App) -> bool {
        self.generation == generation
            && !self.engine.exited.get()
            && self.share.as_ref().is_some_and(|page| {
                page.grant.active()
                    && page.target.is_current(cx)
                    && self.trusted(cx)
                    && matches_origin(&self.url, &page.origin)
                    && self.workspace.upgrade().is_some_and(|workspace| {
                        workspace.read(cx).project().entity_id() == page.target.project_id()
                    })
            })
    }

    fn validate_page(&self, generation: u64, call: &Call, cx: &App) -> Result<()> {
        ensure!(
            self.share_live(generation, cx)
                && self.share.as_ref().is_some_and(|page| {
                    page.grant.reference() == call.reference
                        && page.grant.thread_id() == call.thread
                }),
            "revoked"
        );
        Ok(())
    }

    fn resource_call(
        tab: WeakEntity<Self>,
        generation: u64,
        call: Call,
        cx: &mut App,
    ) -> Task<Result<Value>> {
        cx.spawn(async move |cx| {
            ensure!(call.action != "open", "invalid_arguments");
            let request = ide_ai::browser::validated_request(&call.action, call.arguments.clone())?;
            let (sender, receiver) = oneshot::channel();
            let (guard, serial, revision) = cx.update(|cx| {
                call.validate(cx)?;
                tab.update(cx, |this, cx| {
                    this.validate_page(generation, &call, cx)?;
                    if call.action == "navigate" {
                        let url = request["url"].as_str().context("invalid_arguments")?;
                        ensure!(
                            this.share
                                .as_ref()
                                .is_some_and(|page| matches_origin(url, &page.origin)),
                            "restricted"
                        );
                    }
                    call.mark_dispatched();
                    this.request(
                        json!({"op":"agent","generation":generation,"request":request}),
                        Reply::Tool(sender),
                    )?;
                    let guard = util::defer(this.engine.cancel(this.id, generation, this.serial));
                    anyhow::Ok((guard, this.serial, this.capture_revision))
                })?
            })?;
            let result = futures::select_biased! {
                _ = call.cancelled().fuse() => anyhow::bail!("revoked"),
                result = receiver.fuse() => result.context("revoked")?,
            };
            guard.abort();
            let result = result?;
            call.set_location({
                let tab = tab.clone();
                move |window, cx| {
                    let tab = tab.upgrade().context("stale")?;
                    let workspace = tab.read(cx).workspace.upgrade().context("revoked")?;
                    ensure!(
                        workspace.update(cx, |workspace, cx| workspace
                            .activate_item(&tab, true, true, window, cx)),
                        "stale"
                    );
                    Ok(())
                }
            });
            let screenshot = call.action == "screenshot";
            let (output, capture) = cx
                .background_spawn(async move {
                    if screenshot {
                        capture_reply(result, serial)
                            .map(|(output, capture)| (output, Some(capture)))
                    } else {
                        bounded_content(result).map(|output| (output, None))
                    }
                })
                .await?;
            cx.update(|cx| {
                call.validate(cx)?;
                tab.update(cx, |this, cx| {
                    this.validate_page(generation, &call, cx)?;
                    if let Some(capture) = capture {
                        ensure!(
                            this.capture_revision == revision && this.state["loading"] == false,
                            "stale"
                        );
                        this.share.as_mut().context("revoked")?.capture = Some(capture);
                        cx.notify();
                    }
                    Ok(output)
                })?
            })
        })
    }

    pub(super) fn clear_shared_capture(&mut self) {
        if let Some(page) = &mut self.share {
            page.capture = None;
        }
    }

    pub(super) fn toggle_capture(&mut self, serial: u64, cx: &mut Context<Self>) {
        if let Some(capture) = self.share.as_mut().and_then(|page| page.capture.as_mut())
            && capture.serial == serial
        {
            capture.reviewing = !capture.reviewing;
            cx.notify();
        }
    }

    pub(super) fn shared_recipient(&self) -> Option<String> {
        self.share.as_ref().map(|page| page.target.recipient())
    }

    pub(super) fn shared_capture(&self) -> Option<&Capture> {
        self.share
            .as_ref()
            .filter(|page| page.grant.active())?
            .capture
            .as_ref()
    }

    fn attach_shared_capture(
        &self,
        serial: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let changed = t("Browser tab or conversation changed. Capture the page again.");
        let workspace = self.workspace.upgrade().context(changed)?;
        let page = self.share.as_ref().context(changed)?;
        let capture = self
            .shared_capture()
            .filter(|capture| capture.serial == serial && capture.reviewing)
            .context(changed)?;
        ensure!(
            self.share_live(self.generation, cx)
                && page.target.is_current(cx)
                && window.is_window_active()
                && !self.hidden
                && self.state["loading"] == false
                && workspace
                    .read(cx)
                    .active_item(cx)
                    .is_some_and(|item| item.item_id() == cx.entity_id())
                && agent_ui::browser_thread_id(&workspace, cx)? == page.grant.thread_id(),
            changed
        );
        let target = agent_ui::browser_image_target(&workspace, cx)?;
        agent_ui::append_browser_image(&workspace, target, &capture.data, window, cx)
    }
}

impl Capture {
    pub(super) fn button(&self, cx: &Context<Browser>) -> impl IntoElement {
        let serial = self.serial;
        let (label, icon) = if self.reviewing {
            (t("Back"), IconName::ArrowLeft)
        } else {
            (t("Review screenshot"), IconName::Image)
        };
        Button::new("review-capture", label)
            .start_icon(Icon::new(icon).size(IconSize::Small))
            .on_click(cx.listener(move |browser, _, _, cx| {
                browser.toggle_capture(serial, cx);
            }))
    }

    pub(super) fn reviewing(&self) -> bool {
        self.reviewing
    }

    pub(super) fn preview(&self, focus: &FocusHandle, cx: &Context<Browser>) -> impl IntoElement {
        let serial = self.serial;
        v_flex()
            .track_focus(focus)
            .flex_1()
            .min_h_0()
            .w_full()
            .p_2()
            .gap_2()
            .child(
                gpui::img(self.image.clone())
                    .w_full()
                    .flex_1()
                    .min_h_0()
                    .object_fit(gpui::ObjectFit::ScaleDown),
            )
            .child(
                h_flex()
                    .flex_none()
                    .flex_wrap()
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new("dismiss-capture", t("Dismiss")).on_click(cx.listener(
                            move |browser, _, _, cx| {
                                if browser
                                    .shared_capture()
                                    .is_some_and(|capture| capture.serial == serial)
                                {
                                    browser.clear_shared_capture();
                                    cx.notify();
                                }
                            },
                        )),
                    )
                    .child(
                        Button::new("attach-capture", t("Add to Agent draft")).on_click(
                            cx.listener(move |browser, _, window, cx| {
                                match browser.attach_shared_capture(serial, window, cx) {
                                    Ok(()) => {
                                        browser.clear_shared_capture();
                                        browser.status = t("Added to the Agent draft").into();
                                    }
                                    Err(error) => browser.status = error.to_string(),
                                }
                                cx.notify();
                            }),
                        ),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_pins_scheme_host_and_port() {
        let origin = "http://localhost:3000";
        assert!(matches_origin("http://localhost:3000/app", origin));
        assert!(matches_origin("https://[::1]:3000/", "https://[::1]:3000"));
        for page in [
            "http://user@localhost:3000/",
            "http://localhost:3001/",
            "https://localhost:3000/",
            "http://127.0.0.1:3000/",
            "http://localhost.example.com:3000/",
            "file:///tmp/index.html",
        ] {
            assert!(!matches_origin(page, origin));
        }
        assert!(!matches_origin(
            "https://example.org/",
            "https://example.org"
        ));
    }

    #[test]
    fn shared_browser_bounds_output_without_splitting_references() -> Result<()> {
        let row = json!({"ref": "element-1", "text": "界\"".repeat(300)});
        for (result, path) in [
            (json!({"elements": vec![row.clone(); 64]}), "/elements"),
            (
                json!({"accessibility":{"tree":vec![row.clone(); 64]}}),
                "/accessibility/tree",
            ),
            (json!({"console":vec![row.clone(); 64]}), "/console"),
            (json!({"network":vec![row.clone(); 64]}), "/network"),
            (json!(vec![row.clone(); 64]), ""),
        ] {
            let output = bounded_content(result)?;
            assert!(serde_json::to_vec(&output)?.len() <= 32 * 1024);
            assert_eq!(output["truncated"], true);
            assert_eq!(
                output["untrusted_browser_content"].pointer(&format!("{path}/0")),
                Some(&row)
            );
        }
        assert!(bounded_content(json!({"text":"x".repeat(32 * 1024)})).is_err());
        Ok(())
    }

    #[test]
    fn screenshot_reply_keeps_pixels_in_the_tab() -> Result<()> {
        let data = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";
        let (reply, capture) = capture_reply(json!({"data": data}), 42)?;
        assert_eq!(
            reply,
            json!({"untrusted_browser_content": {
                "width":1,"height":1,"captured":true,"attachment":"manual"
            }})
        );
        assert!(!capture.reviewing());
        assert_eq!(capture.serial, 42);
        assert_eq!(capture.data, data);
        assert!(capture_reply(json!({"data":"invalid"}), 43).is_err());
        assert!(capture_reply(json!(false), 44).is_err());
        Ok(())
    }

    #[cfg(feature = "e2e")]
    #[gpui::test]
    #[ignore = "requires the installed Luma Browser runtime"]
    async fn browser_resource_displays_one_page_in_its_workspace(cx: &mut gpui::TestAppContext) {
        use agent_ui::{AgentPanel, test_support};
        use smol::io::{AsyncReadExt as _, AsyncWriteExt as _};
        use std::time::Instant;
        use workspace::{AppState, OpenMode};

        cx.executor().allow_parking();
        test_support::init_test(cx);
        let opened = cx
            .update(|cx| {
                crate::init(cx);
                let state = AppState::test(cx);
                test_support::init_resource_draft(cx);
                Workspace::new_local(Vec::new(), state, None, None, None, OpenMode::NewWindow, cx)
            })
            .await
            .expect("test workspace");
        let workspace = opened.workspace;
        let project = workspace.read_with(cx, |workspace, _| workspace.project().clone());
        let visual = &mut gpui::VisualTestContext::from_window(opened.window.into(), cx);
        visual.simulate_resize(gpui::size(px(1360.), px(820.)));
        test_support::register_test_sidebar(false, visual);
        let panel = workspace.update_in(visual, |workspace, window, cx| {
            window.activate_window();
            workspace.set_random_database_id();
            let panel = cx.new(|cx| AgentPanel::test_new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            workspace.focus_panel::<AgentPanel>(window, cx);
            panel
        });
        test_support::open_thread_with_connection(&panel, Default::default(), visual);
        let target = cx
            .update(|cx| agent_ui::resource_target(&workspace, cx))
            .expect("connected agent");
        let other = cx.update(|cx| {
            Target::for_test_workspace(&project, project.entity_id(), workspace.entity_id(), cx)
        });
        let listener = smol::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("local page");
        let url = format!("http://{}/", listener.local_addr().expect("local address"));
        let server: smol::Task<anyhow::Result<()>> = smol::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await?;
                let mut request = [0_u8; 1024];
                if socket.read(&mut request).await? > 0 {
                    socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nConnection: close\r\n\r\n\
                        <title>Checkout</title><button id='review' onclick=\"this.textContent='Ready'\">Review</button>").await?;
                }
            }
        });
        let submit =
            |owner: &Target, reference, action: &str, arguments, cx: &mut gpui::TestAppContext| {
                cx.update(|cx| {
                    owner.dispatch_test(Group::Browser, reference, action, arguments, cx)
                })
            };
        let none = Default::default();
        let list = submit(&target, none, "list", json!({}), cx)
            .await
            .expect("list");
        assert_eq!(list["resources"], json!([]));
        let opening = json!({"url":url});
        let grant = submit(&target, none, "open", opening.clone(), cx)
            .await
            .expect("approved isolated preview");
        assert_eq!(grant["page"]["opened"], true);
        let reference = grant["reference"]
            .as_str()
            .expect("temporary reference")
            .parse()
            .expect("uuid");
        assert!(submit(&target, none, "open", opening, cx).await.is_err());
        let list = submit(&other, none, "list", json!({}), cx)
            .await
            .expect("other session");
        assert_eq!(list["resources"], json!([]));
        assert!(
            submit(&other, reference, "snapshot", json!({}), cx)
                .await
                .is_err()
        );
        let snapshot = submit(&target, reference, "snapshot", json!({}), cx)
            .await
            .expect("snapshot");
        assert_eq!(snapshot["untrusted_browser_content"]["title"], "Checkout");
        let element = json!({"selector":"#review"});
        submit(&target, reference, "click", element.clone(), cx)
            .await
            .expect("click");
        let button = submit(&target, reference, "inspect", element, cx)
            .await
            .expect("inspect");
        assert_eq!(button["untrusted_browser_content"]["text"], "Ready");
        let screenshot = submit(&target, reference, "screenshot", json!({}), cx)
            .await
            .expect("capture");
        assert_eq!(
            screenshot["untrusted_browser_content"]["attachment"],
            "manual"
        );
        let tab = workspace
            .read_with(cx, |workspace, cx| workspace.active_item_as::<Browser>(cx))
            .expect("visible tab");
        tab.update_in(visual, |tab, window, cx| {
            tab.notes = vec![json!({"text": "password=synthetic"})];
            tab.draft(false, window, cx);
            assert_eq!(
                tab.status,
                t("Potential sensitive literal. Value withheld.")
            );
            tab.notes.clear();
        });
        let serial = tab.update_in(visual, |tab, window, cx| {
            let serial = tab.shared_capture().expect("pending image").serial;
            assert!(tab.attach_shared_capture(serial, window, cx).is_err());
            tab.toggle_capture(serial, cx);
            serial
        });
        visual.run_until_parked();
        tab.update_in(visual, |tab, window, cx| {
            assert!(tab.attach_shared_capture(serial + 1, window, cx).is_err());
            tab.attach_shared_capture(serial, window, cx)
                .expect("attach reviewed screenshot");
            tab.revoke();
            assert!(tab.shared_capture().is_none());
            cx.notify();
        });
        assert!(
            submit(&target, reference, "snapshot", json!({}), cx)
                .await
                .is_err()
        );
        let prompt = |visual: &mut gpui::VisualTestContext| {
            tab.update_in(visual, |tab, window, cx| tab.confirm(false, window, cx));
            assert!(visual.pending_prompt().is_some_and(|(_, detail)| {
                detail.contains(url.trim_end_matches('/')) && detail.contains(&target.recipient())
            }));
        };
        prompt(visual);
        visual.simulate_prompt_answer(t("Cancel"));
        visual.run_until_parked();
        assert!(!tab.read_with(cx, |tab, _| tab.shared()));
        prompt(visual);
        visual.simulate_prompt_answer(t("Share"));
        let deadline = Instant::now() + Duration::from_secs(10);
        let fresh = loop {
            visual.run_until_parked();
            if let Some(reference) = tab.read_with(cx, |tab, _| {
                tab.share.as_ref().map(|page| page.grant.reference())
            }) {
                break reference;
            }
            assert!(
                Instant::now() < deadline,
                "helper did not authorize the tab"
            );
            std::thread::yield_now();
        };
        assert_ne!(fresh, reference);
        assert!(
            submit(&target, reference, "snapshot", json!({}), cx)
                .await
                .is_err()
        );
        assert!(
            submit(&target, fresh, "snapshot", json!({}), cx)
                .await
                .is_ok()
        );
        tab.update(cx, |tab, _| tab.revoke());
        prompt(visual);
        test_support::open_thread_with_connection(&panel, Default::default(), visual);
        visual.simulate_prompt_answer(t("Share"));
        visual.run_until_parked();
        assert!(!tab.read_with(cx, |tab, _| tab.shared()));
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        pane.update_in(visual, |pane, window, cx| {
            pane.close_item_by_id(tab.entity_id(), workspace::SaveIntent::Close, window, cx)
        })
        .await
        .expect("close the preview");
        drop(tab);
        visual.run_until_parked();
        assert!(server.cancel().await.is_none());
        cx.quit();
    }
}
