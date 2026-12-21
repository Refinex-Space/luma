use super::*;

#[test]
fn service_and_profile_names_are_bounded_and_cannot_change_the_request_path() {
    for name in ["inventory", "demo-1", "region.inventory", "account_svc"] {
        assert!(service_name(name));
    }
    for name in [
        "", "-a", "%2e", "a/b", "a@b", "a?x", "a b", "a#b", "svc:9090",
    ] {
        assert!(!service_name(name));
    }
    assert_eq!(
        profiles("local, staging").ok(),
        Some(vec!["local".into(), "staging".into()])
    );
    assert!(profiles("ENV=value").is_err());
    assert!(profiles("dev,,qa").is_err());
    assert!(service_name("Client.v2"));
    assert!(!service_name("client.2.v"));
    assert!(!service_name(&"A6b4".repeat(10)));
    assert!(!service_name(&["sk", "untrusted"].join("-")));
}

#[test]
fn source_cursor_and_reverse_links_use_half_open_ranges() {
    let tree = WorktreeId::from_usize(1);
    let site = |name: &str| Location {
        path: name.into(),
        range: lsp::Range::new(lsp::Position::new(2, 5), lsp::Position::new(2, 13)),
    };
    let origin = site("Caller.java");
    let target = site("Client.java");
    let rows = vec![Row {
        module: "orders".into(),
        kind: Kind::Call,
        evidence: Evidence::Source,
        resolution: Resolution::Candidate,
        title: "orders → inventory".into(),
        detail: "find".into(),
        service: Some("inventory".into()),
        location: Some(origin.clone()),
        links: vec![Link {
            module: "api".into(),
            title: "getStock".into(),
            location: target.clone(),
        }],
    }];
    let model = Microservices::synthetic(tree, rows);
    assert_eq!(model.at(&origin.path, origin.range.start), vec![0]);
    assert_eq!(model.at(&target.path, target.range.start), vec![0]);
    assert!(model.at(&target.path, target.range.end).is_empty());
    assert_eq!(
        model.search("GETSTOCK  inventory", Some("orders"), Some(Kind::Call)),
        vec![0]
    );
    assert!(model.search("", Some("other"), None).is_empty());
}

#[cfg(target_os = "macos")]
#[gpui::test]
#[ignore = "needs T18/real.mjs, verified Spring Cloud libraries, JDT LS and Spring Tools"]
async fn live_services(cx: &mut gpui::TestAppContext) {
    cx.executor().allow_parking();
    let folder = PathBuf::from(std::env::var_os("LUMA_T18_REAL").expect("isolated home"));
    assert!(
        folder
            .file_name()
            .is_some_and(|f| f.to_string_lossy().starts_with("luma-t18-live-"))
            && paths::home_dir() == &folder.join("home")
    );
    let (project, tree, server) = crate::debugger::java::integration::isolated_project(&folder, cx)
        .await
        .expect("JDT import");
    let result = exercise(&folder, &project, tree, cx).await;
    project.update(cx, |p, cx| p.stop_spring_tree(tree, cx));
    if let Some(shutdown) = server.shutdown() {
        shutdown.await.expect("JDT shutdown");
    }
    println!("Closed isolated Spring and JDT services");
    result.expect("Microservices integration");
}

#[cfg(target_os = "macos")]
async fn exercise(
    folder: &Path,
    project: &gpui::Entity<Project>,
    tree: WorktreeId,
    cx: &mut gpui::TestAppContext,
) -> Result<()> {
    use std::time::{Duration, Instant};
    let begin = Instant::now();
    loop {
        let status = project.read_with(cx, |p, _| p.spring_project(tree).map(|s| s.status.clone()));
        if matches!(status, Some(SpringStatus::Ready | SpringStatus::Incomplete)) {
            break;
        }
        ensure!(
            begin.elapsed() < Duration::from_secs(55)
                && !matches!(status, Some(SpringStatus::Failed(_))),
            "Spring indexing unavailable: {status:?}"
        );
        let step = Duration::from_millis(100);
        smol::unblock(move || std::thread::sleep(step)).await;
        cx.executor().advance_clock(step);
    }
    let load = |profile: &str, cx: &mut gpui::TestAppContext| {
        project.update(cx, |p, cx| {
            p.spring_microservices(tree, profile.to_owned(), cx)
        })
    };
    let started = Instant::now();
    let initial = load("", cx).await?;
    println!(
        "Loaded {} rows in {:?}, limited={} omitted={}",
        initial.rows.len(),
        started.elapsed(),
        initial.limited,
        initial.omitted
    );
    project.read_with(cx,|p,cx|{
        let slot=p.spring_project(tree).expect("active Spring services");
        println!("Coverage: status={:?}, missing_modules={}, beans={:?}, endpoint_omissions={:?}, config_omissions={:?}, issues={:?}",
            slot.status,slot.pending_modules.len(),slot.index.as_ref().map(|i|i.omitted),
            slot.endpoints.as_ref().map(|i|i.omitted),slot.configuration.index.as_ref().map(|i|i.omitted),
            slot.modules.values().map(|m|&m.issues).collect::<Vec<_>>());
        assert!(p.microservices_current(&initial,cx));
    });
    for row in &initial.rows {
        println!(
            "{:?} {} {:?} {} {} links={}",
            row.kind,
            row.module,
            row.resolution,
            row.title,
            row.detail,
            row.links.len()
        );
    }
    for kind in [
        Kind::Client,
        Kind::Call,
        Kind::Mapping,
        Kind::LoadBalanced,
        Kind::RefreshScope,
        Kind::Discovery,
        Kind::Launch,
    ] {
        ensure!(
            !initial.search("", None, Some(kind)).is_empty(),
            "missing {kind:?}"
        );
    }
    ensure!(
        initial.search("", None, Some(Kind::Service)).len() == 2,
        "two service owners"
    );
    ensure!(
        initial
            .search("spring-cloud-openfeign-core", None, Some(Kind::Build))
            .len()
            == 1,
        "expected actual Feign classpath in one module"
    );
    ensure!(
        initial.search("Nacos", None, None).is_empty()
            && initial.search("Consul", None, None).is_empty(),
        "provider assumed"
    );
    ensure!(
        initial
            .rows
            .iter()
            .filter(|r| r.kind == Kind::Launch)
            .all(|r| r.service.is_none()),
        "unverified service name in launch configuration"
    );
    let calls = initial.search("placeOrder", None, Some(Kind::Call));
    let [id] = calls.as_slice() else {
        anyhow::bail!("unexpected caller count")
    };
    let row = initial.rows.get(*id).context("caller")?;
    ensure!(
        row.service.as_deref() == Some("inventory")
            && row.resolution == Resolution::Candidate
            && row.title.contains("GET /api/stock/{sku}"),
        "unexpected mapping"
    );
    for target in [
        "OrderService.java",
        "InventoryClient.java",
        "InventoryApi.java",
        "InventoryController.java",
    ] {
        let link = row
            .links
            .iter()
            .position(|link| link.location.path.ends_with(target));
        let site = if let Some(position) = link {
            &row.links.get(position).context("link")?.location
        } else {
            row.location.as_ref().context("caller location")?
        };
        ensure!(site.path.ends_with(target), "missing target {target}");
        ensure!(
            initial.at(&site.path, site.range.start).contains(id),
            "reverse link {target}"
        );
        let location = project
            .update(cx, |p, cx| {
                p.open_microservice_location(initial.clone(), *id, link, cx)
            })
            .await?;
        let opened = location.buffer.read_with(cx, |buffer, cx| {
            buffer
                .file()
                .and_then(|file| file.as_local())
                .map(|file| file.abs_path(cx))
        });
        ensure!(opened.as_ref() == Some(&site.path), "wrong editor");
        println!(
            "PASS {target} {}:{}",
            site.range.start.line, site.range.start.character
        );
    }
    let route = initial
        .search("stock-route", None, Some(Kind::Route))
        .into_iter()
        .next()
        .context("Gateway route")?;
    let gateway = initial.rows.get(route).context("route")?;
    ensure!(
        gateway.title.contains("inventory")
            && gateway.detail.contains("/stock/**")
            && gateway.resolution == Resolution::Candidate,
        "Gateway target"
    );
    let location = project
        .update(cx, |p, cx| {
            p.open_microservice_location(initial.clone(), route, None, cx)
        })
        .await?;
    ensure!(
        location.buffer.read_with(cx, |buffer, cx| buffer
            .file()
            .is_some_and(|file| file.file_name(cx) == "application.yml")),
        "route config navigation"
    );
    println!("PASS no registry, actual classpath, cross-service endpoints and Gateway YAML");
    let updated = Instant::now();
    for (profile, expected) in [
        ("duplicate", Resolution::Ambiguous),
        ("direct", Resolution::External),
        ("canary", Resolution::Unresolved),
    ] {
        let scenario = load(profile, cx).await?;
        let listing = scenario
            .rows
            .iter()
            .find(|row| row.kind == Kind::Call)
            .context("profile call")?;
        ensure!(
            listing.resolution == expected,
            "{profile} expected {expected:?}, got {:?}",
            listing.resolution
        );
        if profile == "duplicate" {
            ensure!(
                listing
                    .links
                    .iter()
                    .filter(|link| link.title == "inventory")
                    .count()
                    == 2,
                "multiple candidates"
            );
        } else if profile == "direct" {
            ensure!(
                listing.probe_service().is_none()
                    && !format!("{listing:?}").contains("example.invalid"),
                "direct URL must bypass discovery"
            );
        } else {
            ensure!(
                listing.service.as_deref() == Some("beta")
                    && scenario.search("stock-route", None, None).is_empty()
                    && scenario
                        .search("staged-route", None, Some(Kind::Route))
                        .len()
                        == 1,
                "profile list replacement"
            );
        }
        println!("PASS {profile} → {expected:?}");
    }
    for (profile, expected) in [
        ("consul", "Consul Discovery"),
        ("central", "Spring Cloud Config"),
        ("alibaba", "Nacos Discovery"),
    ] {
        let scenario = load(profile, cx).await?;
        ensure!(
            !scenario.search(expected, None, None).is_empty(),
            "missing {expected}"
        );
        println!("PASS {profile} → {expected}");
    }
    println!("Six profile comparisons in {:?}", updated.elapsed());
    registry_change(project, &initial, *id, cx).await?;
    let path = folder.join("reactor/library/src/main/resources/application.properties");
    let previous = path.metadata()?.modified()?;
    let original =
        include_str!("../fixtures/microservices/library/src/main/resources/application.properties");
    ensure!(
        path.canonicalize()? == path && std::fs::read_to_string(&path)? == original,
        "unexpected fixture"
    );
    let changed = project
        .read_with(cx, |p, cx| p.find_project_path(&path, cx))
        .context("resource")?;
    let replacement = original.replace("inventory", "warehouse");
    ensure!(original.len() == replacement.len(), "same size change");
    std::fs::write(&path, replacement)?;
    std::fs::File::options()
        .write(true)
        .open(&path)?
        .set_modified(previous)?;
    let event = crate::WorktreeStoreEvent::WorktreeUpdatedEntries(
        tree,
        vec![(
            changed.path,
            worktree::ProjectEntryId::MIN,
            worktree::PathChange::Updated,
        )]
        .into(),
    );
    project.update(cx, |p, cx| {
        p.on_worktree_store_event(p.worktree_store(), &event, cx)
    });
    ensure!(
        !project.read_with(cx, |p, cx| p.microservices_current(&initial, cx)),
        "stale snapshot"
    );
    ensure!(
        project
            .update(cx, |p, cx| p.open_microservice_location(
                initial.clone(),
                *id,
                None,
                cx
            ))
            .await
            .is_err(),
        "old location"
    );
    let current = load("", cx).await?;
    ensure!(
        current
            .rows
            .iter()
            .any(|row| row.kind == Kind::Call && row.resolution == Resolution::Unresolved)
            && current.search("warehouse", None, Some(Kind::Service)).len() == 1,
        "old endpoint still linked"
    );
    println!(
        "PASS same-length configuration replacement, stale navigation rejected, previous target removed"
    );
    Ok(())
}

#[cfg(target_os = "macos")]
async fn registry_change(
    project: &gpui::Entity<Project>,
    index: &Arc<Microservices>,
    id: usize,
    cx: &mut gpui::TestAppContext,
) -> Result<()> {
    use futures::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let listener = smol::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
    let port = listener.local_addr()?.port();
    for (body, instances) in [
        (
            r#"[{"Service":{"Service":"inventory"},"Checks":[{"Status":"passing"}]}]"#,
            1,
        ),
        ("[]", 0),
    ] {
        let mock = async {
            let (mut stream, peer) = listener.accept().await?;
            ensure!(peer.ip().is_loopback(), "non-local sample");
            let mut request = String::new();
            while !request.ends_with("\r\n\r\n") {
                let mut buffer = [0u8; 512];
                let count = stream.read(&mut buffer).await?;
                ensure!(count > 0 && request.len() < 1024, "request bound");
                request.push_str(std::str::from_utf8(&buffer[..count])?);
            }
            ensure!(
                request.starts_with("GET /v1/health/service/inventory HTTP/1.1\r\n"),
                "unexpected probe"
            );
            stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",body.len()).as_bytes()).await?;
            anyhow::Ok(())
        };
        let request = project.update(cx, |p, cx| {
            p.observe_microservice(index.clone(), id, Provider::Consul, port, cx)
        });
        let ((), result) = futures::try_join!(mock, request)?;
        ensure!(
            !result.expired() && result.instances == instances && result.healthy == instances,
            "wrong registry count"
        );
        ensure!(
            index.rows.get(id).context("caller")?.resolution == Resolution::Candidate,
            "runtime mutated static facts"
        );
    }
    println!("PASS authorized isolated Consul read 1 → 0, static topology unchanged");
    Ok(())
}
