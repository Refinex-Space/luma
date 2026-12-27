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
        if !action.ends_with(".list") && *action != "browser.open" {
            input["reference"] = json!(Uuid::new_v4());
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
