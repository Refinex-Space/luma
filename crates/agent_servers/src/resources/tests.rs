use super::*;
use gpui::TestAppContext;

pub(crate) const STEPS: usize = 12;

pub(crate) struct Fixture {
    target: Target,
    grants: Vec<Grant>,
    index: usize,
    reads: Rc<Cell<usize>>,
}

impl Fixture {
    pub(crate) fn new(target: Target, cx: &mut App) -> Result<Self> {
        let reads = Rc::new(Cell::new(0));
        let mut grants = Vec::new();
        for (group, expected) in [
            (Group::Database, "catalog"),
            (Group::Ssh, "browse"),
            (Group::Browser, "snapshot"),
        ] {
            let reads = reads.clone();
            grants.push(target.share(
                group,
                "local-target-only".into(),
                "read".into(),
                |_| true,
                move |call, cx| {
                    assert!(call.validate(cx).is_ok());
                    assert_eq!(call.action, expected);
                    assert_eq!(call.arguments, json!({}));
                    reads.set(reads.get() + 1);
                    Task::ready(Ok(json!({"marker":format!("approved-{}",group.name())})))
                },
                cx,
            )?);
        }
        Ok(Self {
            target,
            grants,
            index: 0,
            reads,
        })
    }

    #[cfg(all(target_os = "macos", feature = "e2e"))]
    pub(crate) fn for_project(project: &Entity<Project>, cx: &mut TestAppContext) -> Result<Self> {
        cx.update(|cx| Self::new(Target::for_test(project, project.entity_id(), cx), cx))
    }

    #[cfg(all(target_os = "macos", feature = "e2e"))]
    pub(crate) async fn answer(
        &mut self,
        permit: &ide::Permit,
        cx: &mut TestAppContext,
    ) -> Result<Value> {
        let request = permit.code_request().context("resource request")?.clone();
        let grant = self.grants.get(self.index / 4).context("extra request")?;
        let phase = self.index % 4;
        self.index += 1;
        let operation = Operation::parse(&request)?;
        ensure!(operation.group == grant.0.group && (phase == 0) == (operation.action == "list"));
        if phase > 0 {
            ensure!(operation.reference == Some(grant.reference()));
        }
        if phase == 2 {
            grant.revoke();
            return Ok(json!("denied"));
        }
        let task = cx.update(|cx| self.target.scope(cx)?.begin(permit, request.clone(), cx));
        if phase == 3 {
            ensure!(matches!(task,Err(error) if error.to_string()=="not_shared"));
            return Ok(json!("not_shared"));
        }
        let data = task?.await?;
        ensure!(!data.to_string().contains("local-target-only"));
        Ok(
            json!({"version":1,"action":request.action,"reference":grant.reference(),"locations":[],"data":data}),
        )
    }
    #[cfg(all(target_os = "macos", feature = "e2e"))]
    pub(crate) fn revoke(&self, index: usize) {
        self.grants.get(index).expect("grant").revoke();
    }
    #[cfg(all(target_os = "macos", feature = "e2e"))]
    pub(crate) fn verify(&self) {
        assert_eq!(self.reads.get(), 3);
        assert!(self.grants.iter().all(|grant| !grant.active()));
        eprintln!(
            "resources: database.catalog, ssh.browse, browser.snapshot: discovery, scoped read, denial, revoked reference rejected"
        );
    }
}

#[test]
fn resource_actions_are_disjoint_from_code_and_do_not_accept_routing_or_secrets() {
    for action in ACTIONS {
        let mut input = json!({"action":action});
        if !action.ends_with(".list") && !matches!(*action, "browser.open" | "ssh.resolve") {
            input["reference"] = json!(Uuid::new_v4());
        }
        if let Some(fields) = ssh_arguments(action) {
            input["value"] = json!(fields.to_string());
        }
        assert!(parse(&input).is_ok(), "{action}");
        assert!(code::Request::parse(&input).is_err());
        input["thread"] = json!("untrusted");
        assert!(parse(&input).is_err());
    }
    for input in [
        json!({"action":"browser.open","value":r#"{"url":"https://example.org"}"#}),
        json!({"action":"browser.open","value":r#"{"url":"http://localhost:9000/#secret"}"#}),
        json!({"action":"database.list","value":"{}"}),
        json!({"action":"ssh.execute","reference":Uuid::new_v4(),"value":r#"{"approved":true}"#}),
        json!({"action":"database.query","reference":Uuid::new_v4(),"value":r#"{"text":"password = redacted"}"#}),
        json!({"action":"browser.snapshot","reference":Uuid::new_v4(),"value":r#"{"url":"https://elsewhere"}"#}),
        json!({"action":"database.read_result","reference":Uuid::new_v4(),"value":r#"{"cursor":-1}"#}),
        json!({"action":"ssh.read","reference":"other-session"}),
        json!({"action":"unknown"}),
    ] {
        assert!(parse(&input).is_err());
    }
}

#[gpui::test]
async fn references_are_bound_to_the_grant_session_and_project(cx: &mut TestAppContext) {
    let fs = crate::e2e_tests::init_test(cx).await;
    fs.insert_tree(util::path!("/first"), json!({})).await;
    fs.insert_tree(util::path!("/second"), json!({})).await;
    let project = Project::test(fs.clone(), [util::path!("/first").as_ref()], cx).await;
    let other = Project::test(fs, [util::path!("/second").as_ref()], cx).await;
    let first = cx.update(|cx| Target::for_test(&project, EntityId::from(1201), cx));
    let second = cx.update(|cx| Target::for_test(&project, EntityId::from(1202), cx));
    let foreign = cx.update(|cx| Target::for_test(&other, EntityId::from(1201), cx));
    let fixture = cx
        .update(|cx| Fixture::new(first.clone(), cx))
        .expect("shared fixtures");
    let independent = cx
        .update(|cx| Fixture::new(second.clone(), cx))
        .expect("other session");
    for grant in &fixture.grants {
        let group = grant.0.group;
        let action = match group {
            Group::Database => "catalog",
            Group::Browser => "snapshot",
            Group::Ssh => "browse",
        };
        let list = cx
            .update(|cx| first.dispatch_test(group, Uuid::nil(), "list", json!({}), cx))
            .await
            .expect("list");
        assert_eq!(list["resources"][0]["reference"], json!(grant.reference()));
        assert!(!list.to_string().contains("local-target-only"));
        for target in [&second, &foreign] {
            assert!(
                cx.update(|cx| target.dispatch_test(
                    group,
                    grant.reference(),
                    action,
                    json!({}),
                    cx
                ))
                .await
                .is_err()
            );
        }
        assert!(
            cx.update(|cx| first.dispatch_test(group, grant.reference(), action, json!({}), cx))
                .await
                .is_ok()
        );
        grant.revoke();
        assert!(
            cx.update(|cx| first.dispatch_test(group, grant.reference(), action, json!({}), cx))
                .await
                .is_err()
        );
    }
    assert_eq!(fixture.reads.get(), 3);
    assert_eq!(independent.reads.get(), 0);
    assert!(independent.grants.iter().all(Grant::active));
}

#[gpui::test]
async fn cancellation_after_dispatch_leaves_a_warning_without_leaving_a_grant(
    cx: &mut TestAppContext,
) {
    let fs = crate::e2e_tests::init_test(cx).await;
    let project = Project::test(fs, [], cx).await;
    let target = cx.update(|cx| Target::for_test(&project, project.entity_id(), cx));
    let start = Rc::new(Cell::new(0));
    let marker = start.clone();
    let grant = cx
        .update(|cx| {
            target.share(
                Group::Ssh,
                "host".into(),
                "read".into(),
                |_| true,
                move |call, cx| {
                    marker.set(marker.get() + 1);
                    call.mark_dispatched();
                    cx.spawn(async move |_| {
                        call.cancelled().await;
                        Ok(json!({"unexpected":true}))
                    })
                },
                cx,
            )
        })
        .expect("grant");
    let run = cx.update(|cx| {
        target.dispatch_test(
            Group::Ssh,
            grant.reference(),
            "execute",
            json!({"command":"pwd"}),
            cx,
        )
    });
    cx.run_until_parked();
    assert_eq!(start.get(), 1);
    let other = cx
        .update(|cx| {
            target.dispatch_test(
                Group::Ssh,
                grant.reference(),
                "execute",
                json!({"command":"pwd"}),
                cx,
            )
        })
        .await;
    assert_eq!(other.expect_err("only one operation").to_string(), "busy");
    cx.update(|cx| close(target.id, cx));
    drop(run);
    cx.run_until_parked();
    assert!(!grant.active());
    assert!(cx.read(|cx| {
        cx.global::<Registry>()
            .outcomes
            .get(&target.id)
            .is_some_and(|flag| flag.get())
    }));
    assert_eq!(start.get(), 1);
}

#[gpui::test]
async fn queued_resource_result_stays_revoked_after_policy_is_restored(cx: &mut TestAppContext) {
    let fs = crate::e2e_tests::init_test(cx).await;
    let project = Project::test(fs, [], cx).await;
    let denied_input = Rc::new(Cell::new(None::<&str>));
    let target = cx.read(|cx| {
        Target::for_test(&project, project.entity_id(), cx).with_test_policy({
            let denied_input = denied_input.clone();
            move |group, inputs, _| {
                group != Group::Database
                    || !inputs
                        .iter()
                        .any(|input| Some(input.as_str()) == denied_input.get())
            }
        })
    });
    let grant = cx
        .update(|cx| {
            target.share(
                Group::Database,
                "local".into(),
                "metadata".into(),
                |_| true,
                |call, cx| {
                    Task::ready(
                        call.check_policy(&["Catalog local".into()], cx)
                            .map(|()| json!({"marker":"queued-catalog-data"})),
                    )
                },
                cx,
            )
        })
        .expect("share");
    let read = async |filter: &str, cx: &mut TestAppContext| -> Result<(ide::Permit, Value)> {
        let request = code::Request {
            action: "database.catalog".into(),
            reference: Some(grant.reference().to_string()),
            value: Some(json!({"filter":filter}).to_string()),
        };
        let ticket = ide::Authority::fixture(Uuid::new_v4())
            .issue()
            .context("ticket")?
            .with_code(Some(request.clone()));
        let queued = ticket.clone();
        let data = cx
            .update(|cx| target.scope(cx)?.begin(&ticket, request.clone(), cx))?
            .await?;
        Ok((
            queued,
            json!({"version":1,"action":request.action,"data":data}),
        ))
    };
    let check_delivery = |(queued, answer): &(ide::Permit, Value), expected: bool| {
        assert_eq!(queued.valid_for_code(), expected);
        for structured in [false, true] {
            let result = queued
                .clone()
                .structured(structured)
                .code_result(answer.clone());
            assert_eq!(result["success"], expected);
            assert_eq!(result.to_string().contains("queued-catalog-data"), expected);
        }
        assert!(grant.active());
    };
    let private = read("private-catalog", cx).await.expect("approved read");
    let public = read("public-catalog", cx).await.expect("approved read");
    check_delivery(&private, true);
    cx.update_global::<settings::SettingsStore, _>(|store, cx| {
        store.update_user_settings(cx, |settings| settings.auto_update = Some(false));
    });
    check_delivery(&private, true);
    cx.update_global::<settings::SettingsStore, _>(|_, _| {
        denied_input.set(Some("private-catalog"))
    });
    check_delivery(&private, false);
    check_delivery(&public, true);
    assert!(read("private-catalog", cx).await.is_err());
    cx.update_global::<settings::SettingsStore, _>(|_, _| denied_input.set(Some("Catalog local")));
    check_delivery(&public, false);
    cx.update_global::<settings::SettingsStore, _>(|_, _| denied_input.set(None));
    check_delivery(&private, false);
    check_delivery(&public, false);
    let renewed = read("private-catalog", cx).await.expect("new read");
    check_delivery(&renewed, true);
}

#[gpui::test]
async fn a_changed_resource_withholds_the_queued_result(cx: &mut TestAppContext) {
    let fs = crate::e2e_tests::init_test(cx).await;
    let project = Project::test(fs, [], cx).await;
    let valid = Rc::new(Cell::new(true));
    let scope = cx.update(|cx| Target::for_test(&project, project.entity_id(), cx));
    let entry = cx
        .update(|cx| {
            scope.share(
                Group::Database,
                "only local".into(),
                "metadata".into(),
                {
                    let valid = valid.clone();
                    move |_| valid.get()
                },
                |_, _| Task::ready(Ok(json!({"ack":true}))),
                cx,
            )
        })
        .expect("share");
    let request = code::Request {
        action: "database.catalog".into(),
        reference: Some(entry.reference().to_string()),
        value: None,
    };
    let ticket = ide::Authority::fixture(Uuid::new_v4())
        .issue()
        .expect("ticket")
        .with_code(Some(request.clone()));
    let task = cx
        .update(|cx| scope.scope(cx).expect("scope").begin(&ticket, request, cx))
        .expect("read");
    assert!(task.await.is_ok());
    let queued = ticket.clone();
    entry.revoke();
    assert!(!queued.valid_for_code());
    assert!(
        !queued
            .code_result(json!({"version":1,"action":"database.catalog","data":{"ack":true}}))
            .to_string()
            .contains("ack")
    );
    let changed = cx
        .update(|cx| {
            scope.share(
                Group::Database,
                "new".into(),
                "metadata".into(),
                {
                    let valid = valid.clone();
                    move |_| valid.get()
                },
                |_, _| Task::ready(Ok(json!({}))),
                cx,
            )
        })
        .expect("second share");
    valid.set(false);
    assert!(
        cx.update(|cx| scope.dispatch_test(
            Group::Database,
            changed.reference(),
            "catalog",
            json!({}),
            cx
        ))
        .await
        .is_err()
    );
    assert!(!changed.active());
}

#[gpui::test]
async fn delivery_rechecks_the_resolved_destination_and_the_grant(cx: &mut TestAppContext) {
    let fs = crate::e2e_tests::init_test(cx).await;
    let project = Project::test(fs, [], cx).await;
    let target = cx.read(|cx| Target::for_test(&project, project.entity_id(), cx));
    let destination = Arc::new(AtomicBool::new(true));
    let listed = Rc::new(Cell::new(true));
    let grant = cx
        .update(|cx| {
            target.share(
                Group::Ssh,
                "dev".to_string(),
                "read".to_string(),
                {
                    let listed = listed.clone();
                    move |_| listed.get()
                },
                {
                    let destination = destination.clone();
                    move |call, cx| {
                        let destination = destination.clone();
                        Task::ready(
                            call.watch_delivery_policy(
                                move |_| destination.load(Ordering::Acquire),
                                cx,
                            )
                            .map(|()| json!({"review":"result"})),
                        )
                    }
                },
                cx,
            )
        })
        .expect("share");
    let response = async |action: &str, cx: &mut TestAppContext| -> Result<ide::Permit> {
        let request = code::Request {
            action: action.into(),
            reference: (action != "ssh.list").then(|| grant.reference().to_string()),
            value: None,
        };
        let permit = ide::Authority::fixture(Uuid::new_v4())
            .issue()
            .context("authority")?
            .with_code(Some(request.clone()));
        cx.update(|cx| target.scope(cx)?.begin(&permit, request, cx))?
            .await?;
        Ok(permit)
    };
    let discovery = response("ssh.list", cx)
        .await
        .expect("discover shared destination");
    let first = response("ssh.browse", cx).await.expect("response");
    assert!(first.valid_for_code());
    cx.update_global::<settings::SettingsStore, _>(|_, _| {
        destination.store(false, Ordering::Release)
    });
    cx.update_global::<settings::SettingsStore, _>(|_, _| {
        destination.store(true, Ordering::Release)
    });
    assert!(!first.valid_for_code());
    assert!(grant.active());
    assert!(discovery.valid_for_code());
    let second = response("ssh.browse", cx).await.expect("renewed");
    assert!(second.valid_for_code());
    cx.update_global::<settings::SettingsStore, _>(|_, _| listed.set(false));
    assert!(!second.valid_for_code());
    assert!(!discovery.valid_for_code());
    assert!(!grant.active());
}

fn ssh_arguments(action: &str) -> Option<Value> {
    Some(match action {
        "ssh.resolve" => json!({"alias":"投标 UAT","service":"knowledge","minutes":15}),
        "ssh.diagnose" => json!({"service":"knowledge","minutes":15}),
        "ssh.download" => json!({"path":"service.log","local_path":"app/log","lines":20}),
        "ssh.stat" => json!({"path":"service.log"}),
        "ssh.tail" => json!({"path":"service.log","lines":10}),
        "ssh.job" | "ssh.cancel" => json!({"job_id":"job"}),
        "ssh.run" => json!({"command":"pwd","path":"."}),
        "ssh.diff" => json!({"path":"service.ini","text":"port=8090"}),
        "ssh.apply" => json!({"change_id":"change"}),
        _ => return None,
    })
}

#[test]
fn ssh_discovery_and_risk_are_declared_and_checked_at_the_protocol_boundary() {
    let tool = definition();
    let actions = tool["inputSchema"]["properties"]["action"]["enum"]
        .as_array()
        .expect("schema");
    for (action, writes) in [
        ("ssh.resolve", false),
        ("ssh.diagnose", false),
        ("ssh.download", true),
        ("ssh.stat", false),
        ("ssh.tail", false),
        ("ssh.job", false),
        ("ssh.cancel", true),
        ("ssh.run", true),
        ("ssh.diff", false),
        ("ssh.apply", true),
    ] {
        assert!(actions.contains(&json!(action)), "{action}");
        assert!(native_review(action), "{action}");
        let mut request =
            json!({"action":action, "value":ssh_arguments(action).expect("fixture").to_string()});
        if action == "ssh.resolve" {
            assert!(parse(&json!({"action":action})).is_ok());
            assert!(parse(&json!({"action":action, "reference":Uuid::new_v4()})).is_err());
        } else {
            assert!(parse(&request).is_err(), "{action}");
            request["reference"] = json!(Uuid::new_v4());
        }
        assert_eq!(parse(&request).expect("valid request").writes(), writes);
        if !matches!(action, "ssh.resolve" | "ssh.diagnose") {
            request["value"] = json!("{}");
            assert!(parse(&request).is_err(), "{action}");
        }
    }
    assert!(!native_review("ssh.list"));
    assert!(!native_review("ssh.read"));
    assert!(mutating("ssh.execute") && native_review("ssh.upload"));
    for args in [
        json!({"address":"localhost"}),
        json!({"port":22}),
        json!({"user":"admin"}),
        json!({"approved":true}),
        json!({"command":"pwd"}),
        json!({"minutes":-1}),
        json!({"service":["knowledge"]}),
        json!({"alias":true}),
        json!({"minutes":"15"}),
        json!({"prompt":"投标 UAT"}),
        json!({"provider":"external"}),
    ] {
        assert!(parse(&json!({"action":"ssh.resolve","value":args.to_string()})).is_err());
    }
    for (action, args) in [
        ("ssh.diagnose", json!({"command":"pwd"})),
        ("ssh.tail", json!({"path":"test.log","lines":-1})),
        ("ssh.stat", json!({"path":"test.log","command":"pwd"})),
        ("ssh.apply", json!({"change_id":"x","text":"replace"})),
        ("ssh.apply", json!({"change_id":"x","reload":"shell"})),
        ("ssh.apply", json!({"change_id":"x","rollback":true})),
        ("ssh.job", json!({"job_id":1})),
    ] {
        assert!(
            parse(&json!({"action":action,"reference":Uuid::new_v4(),"value":args.to_string()}))
                .is_err()
        );
    }
}

const SSH_PROMPT: &str = "帮我看看投标 UAT 的 knowledge 服务最近 15 分钟为什么反复报 502";

fn share_ssh(target: &Target, cx: &mut App) -> Result<Grant> {
    target.share(
        Group::Ssh,
        "local only".into(),
        "diagnose".into(),
        |_| true,
        |call, cx| {
            assert!(call.validate(cx).is_ok());
            Task::ready(Ok(json!({"action":call.action})))
        },
        cx,
    )
}

#[gpui::test]
async fn ssh_resolve_tracks_only_the_new_lease_until_delivery(cx: &mut TestAppContext) {
    let fs = crate::e2e_tests::init_test(cx).await;
    let project = Project::test(fs, [], cx).await;
    let owner = cx.update(|cx| Target::for_test(&project, EntityId::from(1001), cx));
    let permitted = Arc::new(AtomicBool::new(true));
    let granted = Rc::new(RefCell::new(Vec::new()));
    cx.update(|cx| {
        register_browser_opener(
            |_, _, _, _| panic!("SSH must not use the browser opener"),
            cx,
        );
        register_ssh_resolver(
            {
                let granted = granted.clone();
                let permitted = permitted.clone();
                move |target, call, prompt, cx| {
                    assert_eq!(target.provider(), "Fixture");
                    assert_eq!(prompt, SSH_PROMPT);
                    assert!(call.validate(cx).is_ok());
                    assert_eq!(call.action, "resolve");
                    assert!(call.reference.is_nil());
                    let permitted = permitted.clone();
                    call.watch_delivery_policy(move |_| permitted.load(Ordering::Acquire), cx)
                        .expect("watch resolved SSH policy");
                    assert!(
                        target
                            .share(
                                Group::Browser,
                                "preview".into(),
                                "read".into(),
                                |_| true,
                                |_, _| unreachable!(),
                                cx
                            )
                            .is_err()
                    );
                    granted
                        .borrow_mut()
                        .push(share_ssh(&target, cx).expect("new lease"));
                    assert!(share_ssh(&target, cx).is_err());
                    Task::ready(Ok(json!({"evidence":"recent errors"})))
                }
            },
            cx,
        );
    });
    let resolve = json!({"action":"ssh.resolve"});
    let first = cx
        .update(|cx| owner.dispatch_ssh_test(SSH_PROMPT, resolve.clone(), cx))
        .await
        .expect("cold start");
    assert_eq!(first["reference"], json!(granted.borrow()[0].reference()));
    assert_eq!(first["evidence"], "recent errors");
    let manual = cx.update(|cx| share_ssh(&owner, cx)).expect("manual share");
    let request = parse(&resolve).expect("wire request");
    let permit = ide::Authority::fixture(Uuid::new_v4())
        .issue()
        .expect("permit")
        .with_code(Some(request.clone()));
    let second = cx
        .update(|cx| owner.scope(cx)?.begin(&permit, request, cx))
        .expect("resolve with prior shares")
        .await
        .expect("second lease");
    assert_eq!(second["reference"], json!(granted.borrow()[1].reference()));
    assert_ne!(first["reference"], second["reference"]);
    let other = cx.update(|cx| Target::for_test(&project, EntityId::from(1002), cx));
    let followup = json!({"action":"ssh.diagnose","reference":second["reference"]});
    assert!(
        cx.update(|cx| other.dispatch_ssh_test(SSH_PROMPT, followup.clone(), cx))
            .await
            .is_err()
    );
    assert!(
        cx.update(|cx| owner.dispatch_ssh_test(SSH_PROMPT, followup, cx))
            .await
            .is_ok()
    );
    manual.revoke();
    {
        let grants = granted.borrow();
        grants[0].revoke();
        assert!(permit.valid_for_code());
        grants[1].revoke();
        assert!(!permit.valid_for_code());
        assert!(
            !permit
                .code_result(json!({"version":1,"action":"ssh.resolve","data":second}))
                .to_string()
                .contains("recent errors")
        );
    }
    let request = parse(&resolve).expect("resolve for delivery");
    let queued = ide::Authority::fixture(Uuid::new_v4())
        .issue()
        .expect("permit")
        .with_code(Some(request.clone()));
    cx.update(|cx| owner.scope(cx)?.begin(&queued, request, cx))
        .expect("new connection")
        .await
        .expect("resolved destination");
    assert!(queued.valid_for_code());
    cx.update_global::<settings::SettingsStore, _>(|_, _| {
        permitted.store(false, Ordering::Release)
    });
    cx.update_global::<settings::SettingsStore, _>(|_, _| permitted.store(true, Ordering::Release));
    assert!(!queued.valid_for_code());
    assert!(granted.borrow().last().is_some_and(|grant| grant.active()));
}

#[gpui::test]
async fn incomplete_ssh_registrations_are_rolled_back_even_when_the_handler_is_late(
    cx: &mut TestAppContext,
) {
    let fs = crate::e2e_tests::init_test(cx).await;
    let project = Project::test(fs, [], cx).await;
    let owner = cx.update(|cx| Target::for_test(&project, project.entity_id(), cx));
    let manual = cx.update(|cx| share_ssh(&owner, cx)).expect("manual share");
    let resolve = |cx: &mut TestAppContext| {
        cx.update(|cx| owner.dispatch_ssh_test(SSH_PROMPT, json!({"action":"ssh.resolve"}), cx))
    };
    assert!(resolve(cx).await.is_err());
    for case in [
        "missing",
        "failure",
        "invalid",
        "oversize",
        "revoke",
        "cancel",
        "timeout",
        "late",
        "unsuccessful",
    ] {
        let registered = Rc::new(RefCell::new(None));
        cx.update(|cx| {
            register_ssh_resolver(
                {
                    let registered = registered.clone();
                    move |target, _, _, cx| {
                        if case == "missing" {
                            return Task::ready(Ok(json!({"reference":Uuid::new_v4()})));
                        }
                        if case == "late" {
                            *registered.borrow_mut() = Some((target, None));
                            return cx.spawn(async move |_| std::future::pending().await);
                        }
                        let grant = share_ssh(&target, cx).expect("share");
                        if case == "revoke" {
                            grant.revoke();
                        }
                        *registered.borrow_mut() = Some((target, Some(grant)));
                        match case {
                            "cancel" | "timeout" => {
                                cx.spawn(async move |_| std::future::pending().await)
                            }
                            "invalid" => Task::ready(Ok(json!("not an object"))),
                            "oversize" => Task::ready(Ok(json!({"data":"x".repeat(MAX_OUTPUT)}))),
                            "failure" => Task::ready(Err(anyhow!("restricted"))),
                            "unsuccessful" => Task::ready(Ok(json!({"success":false}))),
                            _ => Task::ready(Ok(json!({}))),
                        }
                    }
                },
                cx,
            )
        });
        let task = resolve(cx);
        cx.run_until_parked();
        if matches!(case, "cancel" | "late") {
            drop(task);
            cx.run_until_parked();
        } else {
            if case == "timeout" {
                cx.executor().advance_clock(Duration::from_secs(86));
            }
            assert!(task.await.is_err(), "{case}");
        }
        if let Some((late, grant)) = registered.take() {
            assert!(grant.as_ref().is_none_or(|grant| !grant.active()), "{case}");
            assert!(cx.update(|cx| share_ssh(&late, cx)).is_err());
        } else {
            assert_eq!(case, "missing");
        }
        assert!(manual.active());
    }
    let listed = cx
        .update(|cx| owner.dispatch_test(Group::Ssh, Uuid::nil(), "list", json!({}), cx))
        .await
        .expect("current shares");
    assert_eq!(
        listed["resources"],
        json!([{"alias":"ssh-1","access":"diagnose","reference":manual.reference()}])
    );
}

#[test]
fn queued_ssh_replies_observe_the_lease_deadline() {
    let lease = Lease {
        reference: Uuid::new_v4(),
        revoked: Arc::default(),
        created: Instant::now()
            .checked_sub(LIFETIME)
            .expect("elapsed lifetime"),
    };
    assert!(!lease.active());
}

// This child only speaks the local SDK wire protocol. All IDE requests
// traverse the application runtime with a real session, trust and owner.
#[cfg(feature = "test-support")]
#[gpui::test]
async fn ssh_resolve_from_a_native_session_with_no_prior_shares(cx: &mut TestAppContext) {
    use crate::NativeProvider;
    use project::trusted_worktrees::{self, PathTrust, TrustedWorktrees};
    let fixture = r#"
        const assert = require("node:assert/strict")
        const send = message => console.log(JSON.stringify(message))
        const sessionId = "ssh_fixture"
        const tool = "luma_resources_v1"
        const title = "luma01_" + tool
        let turn = 0
        let turnId
        const event = params => send({ method: "event", params: { sessionId, turnId, ...params } })
        require("node:readline").createInterface({input:process.stdin}).on("line", line => {
            const {method, id, params, result} = JSON.parse(line)
            if (method === "open") {
                assert.equal(params.resourceTool.name, tool)
                assert(params.resourceTool.inputSchema.properties.action.enum.includes("ssh.resolve"))
                send({id, result: {sessionId, version:"2.6.7", capabilities:["ide-read","model"],
                    model:"fixture/local", models:[{id:"fixture/local", name:"Local", providerID:"fixture"}],
                    openCode:{ideToolName:"luma01_luma_project_overview_v1"}}})
            } else if (method === "turn/start") {
                turnId = "turn" + (++turn)
                send({id, result: {turn:{id:turnId}}})
                event({type:"delivery", state:"delivered"})
                const callId = "call" + turn
                event({type:"tool", id:callId, kind:"other", title, status:"running"})
                send({id:callId, method:"ide/read", params:{sessionId, turnId, callId, tool,
                    arguments:{action:"ssh.resolve",value:JSON.stringify({alias:"投标 UAT"})}}})
            } else {
                assert.equal(id, "call" + turn)
                assert.equal(result.success, turn === 1)
                if (turn === 1) {
                    const reply = result.structuredContent
                    assert.equal(reply.action, "ssh.resolve")
                    assert.equal(reply.data.evidence, "fixture logs")
                    assert.equal(reply.reference.length, 36)
                    assert.equal(reply.data.reference, reply.reference)
                    assert(!JSON.stringify(reply).includes("投标 UAT"))
                } else {
                    assert.equal(result.structuredContent, undefined)
                    assert(!JSON.stringify(result).includes("fixture logs"))
                }
                event({type:"tool", id, kind:"other", title, status:result.success ? "completed" : "failed"})
                send({method:"turn/completed", params:{turn:{id:turnId, status:"completed"}}})
            }
        })
    "#;
    static INSTALL_FIXTURE: std::sync::Once = std::sync::Once::new();
    INSTALL_FIXTURE.call_once(|| {
        NativeProvider::use_opencode_fixture(
            which::which("node").expect("local Node"),
            vec!["-e".into(), fixture.into()],
        )
        .expect("OpenCode fixture");
    });
    let fs = crate::e2e_tests::init_test(cx).await;
    let temp = tempfile::tempdir().expect("project");
    let root = temp.path().canonicalize().expect("absolute path");
    fs.insert_tree(&root, json!({"pom.xml":"<project/>"})).await;
    let project = Project::test(fs, [root.as_path()], cx).await;
    cx.run_until_parked();
    cx.update(|cx| {
        trusted_worktrees::init(Default::default(), cx);
        let store = project.read(cx).worktree_store();
        let tree = project
            .read(cx)
            .visible_worktrees(cx)
            .next()
            .expect("worktree")
            .read(cx)
            .id();
        trusted_worktrees::track_worktree_trust(store.clone(), None, None, None, cx);
        TrustedWorktrees::try_get_global(cx)
            .expect("trust")
            .update(cx, |trust, cx| {
                trust.trust(
                    &store,
                    collections::HashSet::from_iter([PathTrust::Worktree(tree)]),
                    cx,
                )
            });
    });
    let provider = NativeProvider::OpenCode;
    let thread = crate::e2e_tests::new_test_thread(provider, project.clone(), &root, cx).await;
    let allow = Rc::new(Cell::new(true));
    let grants = Rc::new(RefCell::new(Vec::new()));
    cx.update(|cx| {
        let target = Target::new(
            &thread,
            project.entity_id(),
            provider.label().into(),
            |_| true,
            {
                let allow = allow.clone();
                move |_, _, _| allow.get()
            },
            cx,
        )
        .with_provider(provider.id().to_string());
        assert!(target.is_current(cx));
        bind(target, cx);
        assert!(lookup(thread.entity_id(), cx).is_none());
        register_ssh_resolver(
            {
                let grants = grants.clone();
                let thread = thread.downgrade();
                move |target, call, prompt, cx| {
                    assert_eq!(prompt, SSH_PROMPT);
                    assert_eq!(target.provider(), "luma.native.opencode");
                    assert_eq!(call.arguments["alias"], "投标 UAT");
                    assert!(call.validate(cx).is_ok());
                    let grant = share_ssh(&target, cx).expect("one new SSH grant");
                    let mut grants = grants.borrow_mut();
                    if !grants.is_empty() {
                        cancel_submission(&thread.upgrade().expect("owner"), cx);
                        assert!(call.validate_job(cx).is_err());
                    }
                    grants.push((grant, call));
                    Task::ready(Ok(json!({"evidence":"fixture logs"})))
                }
            },
            cx,
        )
    });
    for (turn, prompt) in [
        Some(SSH_PROMPT),
        None,
        Some(SSH_PROMPT),
        Some(SSH_PROMPT),
        Some("appended context"),
    ]
    .into_iter()
    .enumerate()
    {
        allow.set(turn != 2);
        let submission = thread.update(cx, |thread, cx| {
            thread.send(vec![SSH_PROMPT.into(), "appended context".into()], cx)
        });
        cx.update(|cx| record_submission(&thread, submission.id, prompt.map(str::to_owned), cx));
        assert!(submission.await.expect("native tool round trip").is_some());
        assert_eq!(grants.borrow().len(), if turn >= 3 { 2 } else { 1 });
        if turn == 0 {
            let grants = grants.borrow();
            let (grant, call) = &grants[0];
            assert!(grant.active());
            assert!(cx.read(|cx| call.validate_job(cx)).is_err());
            cx.update(|cx| revoke(&thread, grant.reference(), cx));
            assert!(!grant.active());
        }
    }
    assert!(grants.borrow().iter().all(|(grant, _)| !grant.active()));
    cx.update(|cx| unbind(&thread, cx));
    let (connection, session_id) = thread.read_with(cx, |thread, _| {
        (thread.connection().clone(), thread.session_id().clone())
    });
    cx.update(|cx| connection.close_session(&session_id, cx))
        .await
        .expect("close fixture");
}

#[gpui::test]
async fn ssh_job_controls_do_not_consume_or_clear_the_pending_review(cx: &mut TestAppContext) {
    let fs = crate::e2e_tests::init_test(cx).await;
    let project = Project::test(fs, [], cx).await;
    let owner = cx.update(|cx| Target::for_test(&project, project.entity_id(), cx));
    let grant = cx
        .update(|cx| {
            owner.share(
                Group::Ssh,
                "job host".into(),
                "review".into(),
                |_| true,
                |call, cx| {
                    assert!(call.validate(cx).is_ok());
                    if call.action == "execute" {
                        return cx.spawn(async move |_| std::future::pending().await);
                    }
                    Task::ready(Ok(json!({"action":call.action})))
                },
                cx,
            )
        })
        .expect("SSH grant");
    let scope = cx.update(|cx| owner.scope(cx)).expect("scope");
    let run = |action, arguments, cx: &mut App| {
        owner.dispatch_test(Group::Ssh, grant.reference(), action, arguments, cx)
    };
    let primary = cx.update(|cx| run("execute", json!({"command":"pwd"}), cx));
    cx.run_until_parked();
    let review: PermissionRequestId =
        serde_json::from_value(json!(Uuid::new_v4())).expect("review");
    scope.pending.set(Some(review));
    let args = json!({"job_id":Uuid::new_v4()});
    let (status, concurrent) = cx.update(|cx| {
        (
            run("job", args.clone(), cx),
            run("cancel", args.clone(), cx),
        )
    });
    assert_eq!(
        concurrent
            .await
            .expect_err("one control at a time")
            .to_string(),
        "busy"
    );
    assert_eq!(status.await.expect("inspect while busy")["action"], "job");
    let cancel = cx.update(|cx| run("cancel", args, cx));
    assert_eq!(cancel.await.expect("cancel while busy")["action"], "cancel");
    assert_eq!(scope.pending.get(), Some(review));
    assert!(scope.busy.get());
    drop(primary);
    cx.run_until_parked();
    assert!(!scope.busy.get());
    assert!(scope.pending.get().is_none());
}

#[gpui::test]
async fn disconnect_requires_a_fresh_user_submission_before_resolving_again(
    cx: &mut TestAppContext,
) {
    let files = crate::e2e_tests::init_test(cx).await;
    let project = Project::test(files, [], cx).await;
    let owner = cx.update(|cx| Target::for_test(&project, project.entity_id(), cx));
    let profile = Uuid::new_v4();
    let held = Rc::new(RefCell::new(None));
    cx.update(|cx| {
        register_ssh_resolver(
            {
                let held = held.clone();
                move |target, call, _, cx| {
                    let result = call.claim_ssh_target(profile, cx).and_then(|()| {
                        *held.borrow_mut() = Some(share_ssh(&target, cx)?);
                        Ok(json!({"success":true}))
                    });
                    Task::ready(result)
                }
            },
            cx,
        )
    });
    let resolve = json!({"action":"ssh.resolve"});
    cx.update(|cx| owner.dispatch_ssh_test(SSH_PROMPT, resolve.clone(), cx))
        .await
        .expect("first resolution");
    held.borrow_mut().take();
    let request = parse(&resolve).expect("resolve request");
    let permit = ide::Authority::fixture(Uuid::new_v4())
        .issue()
        .expect("permit")
        .with_code(Some(request.clone()));
    let repeated = cx
        .update(|cx| owner.scope(cx)?.begin(&permit, request, cx))
        .expect("parse replay");
    assert_eq!(
        repeated.await.expect_err("cannot reconnect").to_string(),
        "revoked"
    );
    assert!(held.borrow().is_none());
    cx.update(|cx| owner.dispatch_ssh_test(SSH_PROMPT, resolve, cx))
        .await
        .expect("fresh user request");
}
