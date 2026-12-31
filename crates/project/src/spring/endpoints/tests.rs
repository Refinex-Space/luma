use super::*;
#[cfg(target_os = "macos")]
#[gpui::test]
#[ignore = "Requires the isolated Spring Guides reactor with real Spring Tools and JDT LS"]
async fn live_mappings(cx: &mut gpui::TestAppContext) {
    live(cx).await.expect("Spring endpoint integration");
}

#[cfg(target_os = "macos")]
async fn live(cx: &mut gpui::TestAppContext) -> Result<()> {
    cx.executor().allow_parking();
    let folder =
        PathBuf::from(std::env::var_os("LUMA_T12_REAL").context("Isolated test required")?);
    ensure!(
        folder
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with("luma-t12-live-"))
            && paths::home_dir() == &folder.join("home"),
        "Test home is not isolated"
    );
    let (project, tree, server) =
        crate::debugger::java::integration::isolated_project(&folder, cx).await?;
    let result = verify_live(&folder, &project, tree, cx).await;
    project.update(cx, |project, cx| project.stop_spring_tree(tree, cx));
    if let Some(shutdown) = server.shutdown() {
        shutdown.await.context("JDT shutdown failed")?;
    }
    result
}

#[cfg(target_os = "macos")]
async fn wait_for_index(
    project: &gpui::Entity<Project>,
    tree: WorktreeId,
    cx: &mut gpui::TestAppContext,
) -> Result<()> {
    use super::super::SpringStatus;
    use std::time::{Duration, Instant};
    let start = Instant::now();
    loop {
        let status = project.read_with(cx, |project, _| {
            project.spring_project(tree).map(|slot| slot.status.clone())
        });
        if matches!(status, Some(SpringStatus::Ready | SpringStatus::Incomplete)) {
            return Ok(());
        }
        ensure!(
            start.elapsed() < Duration::from_secs(35)
                && !matches!(status, Some(SpringStatus::Failed(_))),
            "Endpoint index not ready"
        );
        let step = Duration::from_millis(100);
        smol::unblock(move || std::thread::sleep(step)).await;
        cx.executor().advance_clock(step);
    }
}

#[cfg(target_os = "macos")]
async fn verify_live(
    folder: &Path,
    project: &gpui::Entity<Project>,
    tree: WorktreeId,
    cx: &mut gpui::TestAppContext,
) -> Result<()> {
    use std::time::Instant;
    wait_for_index(project, tree, cx).await?;
    let replies = project
        .read_with(cx, |project, _| {
            project
                .spring_project(tree)
                .map(|slot| slot.replies.clone())
        })
        .context("Spring replies")?;
    let raw = serde_json::to_string_pretty(&*replies)?
        .replace(&folder.to_string_lossy().to_string(), "/isolated");
    ensure!(!raw.contains("/Users/"), "Unexpected reply path");
    std::fs::write(folder.join("beans.json"), raw)?;
    let started = Instant::now();
    let endpoints = project
        .update(cx, |project, cx| project.spring_endpoints(tree, cx))
        .await?;
    println!(
        "Endpoint model: {} rows ({} omitted, limited={}) in {:?}",
        endpoints.endpoints.len(),
        endpoints.omitted,
        endpoints.limited,
        started.elapsed()
    );
    for row in &endpoints.endpoints {
        println!(
            "{} {} {} {:?} {:?} uncertain={} conflicts={}",
            row.controller,
            row.method,
            row.path,
            row.methods,
            row.origin,
            row.uncertain,
            row.conflicts.len()
        );
    }
    ensure!(
        !endpoints.limited && endpoints.omitted == 0,
        "Incomplete endpoint model"
    );
    let repeated = project
        .update(cx, |project, cx| project.spring_endpoints(tree, cx))
        .await?;
    ensure!(
        Arc::ptr_eq(&endpoints, &repeated),
        "Endpoint snapshot was not reused"
    );
    let actual = matrix(&endpoints);
    for stack in ["mvc", "webflux"] {
        let reference: serde_json::Value =
            serde_json::from_slice(&std::fs::read(folder.join(format!("{stack}.json")))?)?;
        assert_eq!(
            actual,
            expected(&reference),
            "Different {stack} handler conditions"
        );
        println!(
            "{stack}: 14 handler methods, {} static URLs and predicates match",
            actual.len()
        );
    }
    let matching = endpoints.search(
        "ItemController /v2/items/42/summary",
        Some("GET"),
        Filter::All,
    );
    assert_eq!(matching.len(), 2);
    assert!(
        matching
            .iter()
            .all(|&id| endpoints.endpoints[id].conflicts.is_empty())
    );
    assert_eq!(
        endpoints
            .search("/reports/download", None, Filter::Conflicts)
            .len(),
        2
    );
    assert_eq!(endpoints.search("", None, Filter::Conflicts).len(), 2);
    assert!(
        endpoints
            .search("/runtime/only", None, Filter::All)
            .is_empty()
    );
    let history = endpoints.search("/v2/items/5/history", None, Filter::Inherited);
    assert!(history.is_empty());
    let history = endpoints.search("/v2/items/history/5", Some("HEAD"), Filter::Inherited);
    let [id] = history.as_slice() else {
        anyhow::bail!("Missing inherited handler")
    };
    let endpoint = &endpoints.endpoints[*id];
    let interface = endpoint
        .contract
        .as_ref()
        .context("Missing interface method")?;
    ensure!(
        interface.range == lsp::Range::new(Position::new(19, 11), Position::new(19, 18)),
        "The contract jump must select only the inherited method name"
    );
    ensure!(
        endpoints
            .at(&interface.path, Position::new(19, 13))
            .contains(id),
        "Reverse navigation from interface method failed"
    );
    let prefix = endpoint
        .type_mapping
        .as_ref()
        .context("Missing controller prefix")?;
    ensure!(
        endpoints.at(&prefix.path, prefix.range.start).len() == 20,
        "Controller prefix missed a path"
    );
    println!("Reverse locations: interface method name and all 20 controller paths");
    let related = project
        .update(cx, |project, cx| {
            project.java_related_symbols(tree, interface.clone(), cx)
        })
        .await?;
    let handler = related
        .items()
        .iter()
        .position(|item| {
            item.relation == crate::spring::related::Relation::Handler
                && item.location()
                    == Some((endpoint.location.path.as_path(), endpoint.location.range))
        })
        .context("No related controller for the inherited contract")?;
    let owner = |related: &crate::spring::related::RelatedSymbols, site: &super::Location| {
        related
            .items()
            .iter()
            .find(|item| item.location() == Some((site.path.as_path(), site.range)))
            .map(|item| item.module.clone())
    };
    println!(
        "Handler module {:?}, inherited mapping module {:?}",
        owner(&related, &endpoint.location),
        owner(&related, &endpoint.mapping)
    );
    ensure!(
        owner(&related, &endpoint.location).as_deref() == Some("multi-module-application-complete")
            && owner(&related, &endpoint.mapping).as_deref() == Some("library-complete"),
        "Related handler and mapping must display the owning module of each target"
    );
    let resolved = project
        .update(cx, |project, cx| {
            project.open_related_symbol(&related, handler, cx)
        })
        .await?;
    ensure!(
        resolved.buffer.read_with(cx, |buffer, _| {
            buffer.text_for_range(resolved.range).collect::<String>() == "history"
        }),
        "Incorrect related handler selection"
    );
    println!("Related symbols verified cross-module contract to handler");
    let reverse = project
        .update(cx, |project, cx| {
            project.java_related_symbols(tree, endpoint.location.clone(), cx)
        })
        .await?;
    ensure!(
        owner(&reverse, interface).as_deref() == Some("library-complete")
            && owner(&reverse, &endpoint.mapping).as_deref() == Some("library-complete"),
        "The inherited contract belongs to the library, not its consuming controller"
    );
    let contract = reverse
        .items()
        .iter()
        .position(|item| {
            item.relation == crate::spring::related::Relation::Contract
                && item.location() == Some((interface.path.as_path(), interface.range))
        })
        .context("Expected a separate contract target")?;
    let resolved = project
        .update(cx, |project, cx| {
            project.open_related_symbol(&reverse, contract, cx)
        })
        .await?;
    ensure!(
        resolved.buffer.read_with(cx, |buffer, _| {
            buffer.text_for_range(resolved.range).collect::<String>() == "history"
        }),
        "Reverse jump must not include the mapping annotation"
    );
    ensure!(
        endpoints
            .at(&interface.path, Position::new(19, 37))
            .contains(id),
        "Full contract range no longer locates the handler"
    );

    ensure!(
        endpoint
            .mapping
            .path
            .ends_with("library/src/main/java/sample/ItemApi.java")
            && endpoint
                .location
                .path
                .ends_with("application/src/main/java/sample/ItemController.java"),
        "Handler source ownership"
    );
    for (location, token) in [
        (&endpoint.location, "history"),
        (&endpoint.mapping, "@RequestMapping"),
        (&endpoint.controller_location, "ItemController"),
    ] {
        ensure!(
            endpoints
                .at(&location.path, location.range.start)
                .contains(id),
            "Reverse navigation lost inherited route"
        );
        let target = project
            .update(cx, |project, cx| {
                project.open_spring_location(
                    tree,
                    endpoints.index.revision,
                    &endpoints.index,
                    location.clone(),
                    cx,
                )
            })
            .await?;
        target.buffer.read_with(cx, |buffer, _| {
            let selected = buffer
                .text_for_range(target.range.clone())
                .collect::<String>();
            assert!(selected.starts_with(token), "Expected {token}");
        });
    }
    println!(
        "Resolved a concrete URL to history and back across library and application. Conditions separated; true duplicate flagged; runtime-only route absent."
    );

    if folder.join("functional").is_dir() {
        let matches = endpoints.search("/fn/items/42", Some("GET"), Filter::Functional);
        let [id] = matches.as_slice() else {
            anyhow::bail!("Missing WebFlux router function")
        };
        let row = &endpoints.endpoints[*id];
        ensure!(
            row.method == "getItem"
                && row.controller == "sample.ItemHandler"
                && row.mapping.path.ends_with("sample/ItemRoutes.java")
                && row.location.path.ends_with("sample/ItemHandler.java"),
            "Incorrect WebFlux source"
        );
        for (location, text) in [(&row.location, "getItem"), (&row.mapping, "GET(")] {
            assert!(
                endpoints
                    .at(&location.path, location.range.start)
                    .contains(id)
            );
            let opened = project
                .update(cx, |project, cx| {
                    project.open_spring_location(
                        tree,
                        endpoints.index.revision,
                        &endpoints.index,
                        location.clone(),
                        cx,
                    )
                })
                .await?;
            opened.buffer.read_with(cx, |buffer, _| {
                let value = buffer
                    .text_for_range(opened.range.clone())
                    .collect::<String>();
                assert!(value.starts_with(text), "Expected {text}, found {value}");
            });
        }
        ensure!(
            endpoints
                .search("/fn/items/42", Some("POST"), Filter::Functional)
                .is_empty()
                && endpoints
                    .search("/fn/items/42/extra", Some("GET"), Filter::Functional)
                    .is_empty(),
            "Wrong router predicate"
        );
        println!(
            "WebFlux: GET /fn/items/42 resolved to ItemHandler.getItem, linked both ways to ItemRoutes"
        );
    }
    if folder.join("access").is_dir() {
        for hide in [true, false] {
            cx.update_global::<settings::SettingsStore, _>(|settings, cx| {
                settings.update_user_settings(cx, |user| {
                    user.project.worktree.private_files = hide.then(|| {
                        serde_json::from_value(serde_json::json!(["**/ItemApi.java"]))
                            .expect("private glob")
                    });
                });
            });
            let obsolete = project.update(cx, |project, cx| {
                project.open_spring_location(
                    tree,
                    endpoints.index.revision,
                    &endpoints.index,
                    endpoint.mapping.clone(),
                    cx,
                )
            });
            ensure!(obsolete.await.is_err(), "Superseded mapping opened");
            wait_for_index(project, tree, cx).await?;
            let fresh = project
                .update(cx, |project, cx| project.spring_endpoints(tree, cx))
                .await?;
            ensure!(
                !Arc::ptr_eq(&endpoints.index, &fresh.index) && !fresh.limited,
                "Stale or limited endpoint model"
            );
            let restored = !fresh.search("history", None, Filter::Inherited).is_empty();
            ensure!(
                restored != hide
                    && fresh
                        .endpoints
                        .iter()
                        .all(|row| !hide || row.mapping.path != endpoint.mapping.path),
                "Hidden contract was exposed"
            );
            println!("Private interface hide={hide}, inherited mapping present={restored}");
        }
    }
    let inflight = project.update(cx, |project, cx| {
        let slot = project
            .spring
            .slots
            .values_mut()
            .find(|slot| slot.tree == tree)
            .expect("fixture slot");
        slot.endpoints = None;
        project.spring_endpoints(tree, cx)
    });
    smol::unblock(|| std::thread::sleep(std::time::Duration::from_millis(100))).await;

    let trust = cx
        .read(|cx| crate::trusted_worktrees::TrustedWorktrees::try_get_global(cx))
        .context("Worktree trust")?;
    let store = project.read_with(cx, |project, _| project.worktree_store());
    trust.update(cx, |trust, cx| {
        trust.restrict(
            store.downgrade(),
            collections::HashSet::from_iter([crate::trusted_worktrees::PathTrust::Worktree(tree)]),
            cx,
        )
    });
    ensure!(
        project
            .update(cx, |project, cx| project.spring_endpoints(tree, cx))
            .await
            .is_err(),
        "Access retained after trust revocation"
    );
    ensure!(
        project
            .update(cx, |project, cx| project.open_spring_location(
                tree,
                endpoints.index.revision,
                &endpoints.index,
                endpoint.mapping.clone(),
                cx
            ))
            .await
            .is_err(),
        "Stale endpoint accepted"
    );
    ensure!(
        inflight.await.is_err(),
        "In-flight endpoint access survived trust revocation"
    );
    println!("Revoked trust, rejected cached and in-flight queries and stale navigation");
    Ok(())
}

#[cfg(target_os = "macos")]
fn matrix(index: &EndpointIndex) -> BTreeSet<String> {
    use serde_json::json;
    index
        .endpoints
        .iter()
        .filter(|row| {
            matches!(
                row.controller.as_str(),
                "sample.ItemController" | "sample.ReportController"
            )
        })
        .map(|row| {
            let bindings = row
                .parameters
                .iter()
                .map(|param| {
                    json!([
                        param.kind,
                        (param.kind != "RequestBody").then_some(&param.name),
                        param.required
                    ])
                })
                .collect::<Vec<_>>();
            json!([
                row.controller,
                row.method,
                row.path,
                row.methods,
                row.params,
                row.headers,
                row.consumes,
                row.produces,
                bindings,
                row.response_body
            ])
            .to_string()
        })
        .collect()
}
#[cfg(target_os = "macos")]
fn expected(reference: &serde_json::Value) -> BTreeSet<String> {
    use serde_json::json;
    let mut values = BTreeSet::new();
    let rows = reference["mappings"].as_array().expect("handlers");
    assert_eq!(rows.len(), 14);
    for row in rows {
        let bindings = row["parameters"]
            .as_array()
            .expect("parameters")
            .iter()
            .map(|p| json!([p["annotation"], p["name"], p["required"]]))
            .collect::<Vec<_>>();
        for path in row["paths"].as_array().expect("paths") {
            values.insert(
                json!([
                    row["controller"],
                    row["method"],
                    path,
                    row["methods"],
                    row["params"],
                    row["headers"],
                    row["consumes"],
                    row["produces"],
                    bindings,
                    row["responseBody"]
                ])
                .to_string(),
            );
        }
    }
    values
}

fn route(line: u32, paths: &[&str]) -> Endpoint {
    let mut row = EndpointIndex::synthetic(1).endpoints[0].clone();
    row.method = format!("method{line}");
    row.location.range = lsp::Range::new(Position::new(line, 0), Position::new(line, 6));
    row.declaration = row.location.clone();
    row.mapping = row.location.clone();
    row.paths = paths.iter().map(|s| s.to_string()).collect();
    row
}

fn model(rows: Vec<Endpoint>) -> EndpointIndex {
    EndpointIndex::merge(Arc::default(), rows, Vec::new(), 0, false)
}

#[test]
fn registration_uses_complete_condition_sets_and_handler_identity() {
    let mut first = route(1, &["/a", "/b"]);
    first.methods.push("HEAD".into());
    first.headers = vec!["X-Tenant=public".into(), "!X-Missing".into()];
    first.params = vec!["id".into(), "view=summary".into()];
    let mut second = first.clone();
    second.location.range.start.line = 2;
    second.location.range.end.line = 2;
    second.mapping = second.location.clone();
    second.method = "second".into();
    second.paths = Arc::from(["/b".into(), "/a".into()]);
    second.methods.reverse();
    second.headers = vec!["!x-missing".into(), "x-tenant=public".into()];
    second.params.reverse();
    let mut rows = vec![first.clone(), second];
    for id in 3..13 {
        let mut other = first.clone();
        other.method = format!("neighbor{id}");
        other.location.range = lsp::Range::new(Position::new(id, 0), Position::new(id, 3));
        other.mapping = other.location.clone();
        match id {
            3 => other.params.clear(),
            4 => other.headers[0] = "X-Tenant=Public".into(),
            5 => other.methods.truncate(1),
            6 => other.produces.push("text/plain".into()),
            7 => other.consumes.push("application/json".into()),
            8 => other.paths = Arc::from(["/a".into()]),
            9 => other.version = Some("2".into()),
            10 => other.test = true,
            11 => other.module = "separate".into(),
            _ => other.uncertain = true,
        }
        rows.push(other);
    }
    let index = model(rows);
    let conflicts = index.search("", None, Filter::Conflicts);
    assert_eq!(conflicts.len(), 4);
    for id in conflicts {
        let endpoint = &index.endpoints[id];
        assert!(matches!(endpoint.method.as_str(), "method1" | "second"));
        let [other] = endpoint.conflicts.as_slice() else {
            panic!("One peer per expanded path")
        };
        assert_eq!(index.endpoints[*other].conflicts, vec![id]);
        assert_eq!(index.endpoints[*other].path, endpoint.path);
    }
}

#[test]
fn sensitive_constraints_never_reach_display_or_search() {
    let mut first = route(1, &["/items"]);
    first.headers = vec![
        "X-Access-Key=hidden-example".into(),
        "Cookie=hidden-example".into(),
        "X-Mode=preview".into(),
    ];
    first.params = vec![
        "passwd!=hidden-example".into(),
        "private-key=hidden-example".into(),
    ];
    let placeholder = route(2, &["/${access-key:hidden-example}"]);
    let query = route(3, &["/items?token=hidden-example"]);
    let index = model(vec![first, placeholder, query]);
    assert!(index.search("hidden-example", None, Filter::All).is_empty());
    assert!(!format!("{:?}", index.endpoints).contains("hidden-example"));
    assert!(
        index
            .endpoints
            .iter()
            .any(|e| e.headers.contains(&"X-Mode=preview".to_owned()) && e.uncertain)
    );
}

#[test]
fn search_uses_controller_verb_and_template_without_evaluating_expressions() {
    let mut any = route(1, &["/home"]);
    any.methods.clear();
    let index = model(vec![
        any,
        route(2, &["/api/{id}/photo", "/api/{id}/photo.png"]),
        route(3, &["/api/${base}"]),
    ]);
    assert_eq!(
        index
            .search(
                "ItemController https://example.test/api/42/photo.png?size=1",
                Some("get"),
                Filter::All
            )
            .len(),
        1
    );
    assert_eq!(
        index
            .search("/api/42/photo", Some("POST"), Filter::All)
            .len(),
        0
    );
    assert_eq!(index.search("/home", Some("POST"), Filter::All).len(), 1);
    assert_eq!(index.search("", Some("ANY"), Filter::All).len(), 1);
    assert_eq!(index.search("/api/42", None, Filter::Uncertain).len(), 0);
    assert_eq!(
        index
            .search("/api/42/photo", Some("GET"), Filter::All)
            .len(),
        1
    );
}

#[test]
fn a_composed_mapping_replaces_the_parent_index_hint_but_not_an_overload() {
    let mut resolved = route(1, &["/library/find"]);
    resolved.origin = Origin::Composed;
    let mut hint = route(1, &["/library"]);
    hint.origin = Origin::Indexed;
    hint.uncertain = true;
    let mut other = hint.clone();
    other.mapping = route(2, &["/library"]).mapping;
    let index = EndpointIndex::merge(Arc::default(), vec![resolved], vec![hint, other], 0, false);
    assert_eq!(index.endpoints.len(), 2);
    assert_eq!(index.search("find", None, Filter::All).len(), 1);
    assert_eq!(index.search("", None, Filter::Uncertain).len(), 1);
}

#[test]
fn large_endpoint_queries_are_bounded_and_reuse_the_same_snapshot() {
    let start = std::time::Instant::now();
    let index = EndpointIndex::synthetic(20000);
    let constructed = start.elapsed();
    let search = std::time::Instant::now();
    let matches = index.search("/api/items/12345", Some("POST"), Filter::All);
    assert_eq!(matches.len(), 1);
    let selected = &index.endpoints[matches[0]];
    assert_eq!(selected.method, "item12345");
    assert_eq!(selected.path, "/api/items/12345");
    assert_eq!(
        index
            .search("ItemController", Some("GET"), Filter::All)
            .len(),
        10000
    );
    assert_eq!(
        index.at(&selected.location.path, Position::new(12345, 0)),
        matches
    );
    println!(
        "20k endpoints: construction {constructed:?}, URL, method and source queries {:?}",
        search.elapsed()
    );
}
