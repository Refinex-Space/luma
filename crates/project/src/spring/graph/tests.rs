use super::*;
use std::time::Instant;

#[test]
fn large_neighborhood_is_indexed_without_recursive_walks() {
    let started = Instant::now();
    let graph = BeanGraph::synthetic(20_000);
    let built = started.elapsed();
    assert!(!graph.truncated);
    assert_eq!(graph.nodes.len(), 20_000);
    assert_eq!(graph.outgoing(0).len(), 32);
    assert_eq!(graph.cycles.len(), 20);
    let start = Instant::now();
    let mut count = 0;
    for node in 0..20_000 {
        count += graph.incoming(node).len() + graph.outgoing(node).len();
    }
    assert_eq!(count, graph.edges.len() * 2);
    let elapsed = start.elapsed();
    let search = Instant::now();
    assert_eq!(graph.search("Bean12345", Filter::All), [12345]);
    assert_eq!(graph.search("", Filter::Cycles).len(), 60);
    println!(
        "20k beans, {} edges, build {built:?}, 40k adjacency reads {elapsed:?}, name and cycle filters {:?}",
        graph.edges.len(),
        search.elapsed()
    );
}

use crate::java_project::{JavaModule, JavaOrigin, JavaProjectKind, JavaRootKind, JavaSourceRoot};
use serde_json::{Value, json};

fn index_from(response: Value) -> Result<Arc<BeanIndex>> {
    let folder = std::env::temp_dir().join("isolated-bean-graph");
    let directory = folder.join("application");
    let module = JavaModule {
        roots: vec![JavaSourceRoot {
            path: directory.join("src/main/java"),
            kind: JavaRootKind::Source,
            kind_origin: JavaOrigin::Jdt,
            test: false,
            source_set: None,
            generated: None,
            output: None,
        }],
        directory,
        name: Some("application".into()),
        kind: JavaProjectKind::Maven,
        output: None,
        dependencies: Vec::new(),
        libraries: Vec::new(),
        compiler: Default::default(),
        unresolved_entries: 0,
    };
    let mut index = BeanIndex::default();
    let root =
        url::Url::from_directory_path(&folder).map_err(|_| anyhow::anyhow!("Invalid test path"))?;
    let response = serde_json::from_str(
        &response
            .to_string()
            .replace("file:///isolated/", root.as_str()),
    )?;
    index.add_project(&folder, &module, BTreeMap::new(), response)?;
    index.index_types();
    Ok(Arc::new(index))
}

fn id(index: &BeanIndex, name: &str) -> usize {
    index
        .beans
        .iter()
        .position(|bean| bean.name == name)
        .expect("expected Bean")
}

fn location(line: u32) -> Value {
    json!({"uri":"file:///isolated/application/src/main/java/sample/BeanProbe.java",
        "range":{"start":{"line":line,"character":4},"end":{"line":line,"character":10}}})
}

#[test]
fn simulated_boolean_conditions_keep_candidate_origin_and_default_graph() -> Result<()> {
    let index = index_from(json!([
        {"name":"sender","type":"api.Sender","location":location(10),"annotations":[
            {"annotationType":"org.springframework.boot.autoconfigure.condition.ConditionalOnBooleanProperty",
              "location":location(9),"attributes":{"name":[{"name":"mailer.on"}]}},
            {"annotationType":"org.springframework.context.annotation.Conditional","isMetaAnnotation":true,
              "attributes":{"value":[{"name":"org.springframework.boot.autoconfigure.condition.OnPropertyCondition"}]}}
        ]},
        {"name":"consumer","type":"app.Service","location":location(40),"injectionPoints":[
            {"name":"sender","type":"api.Sender","location":location(42)}
        ]}
    ]))?;
    let (sender, consumer) = (id(&index, "sender"), id(&index, "consumer"));
    let base = BeanGraph::build(index.clone(), &Scenario::default());
    for (input, state, confidence) in [
        ("mailer.on=true", Availability::Included, Confidence::Strong),
        ("!mailer.on", Availability::Excluded, Confidence::Excluded),
        (
            "mailer.on=sampleMarker",
            Availability::Excluded,
            Confidence::Excluded,
        ),
        ("", Availability::Unknown, Confidence::Possible),
    ] {
        let graph = BeanGraph::build(index.clone(), &Scenario::parse("", input)?);
        let node = graph.nodes.get(sender).context("candidate")?;
        assert_eq!(node.availability, state);
        assert_eq!(node.conditions.len(), 1);
        let condition = node.conditions.first().context("condition")?;
        assert_eq!(condition.name, "@ConditionalOnBooleanProperty(mailer.on)");
        assert_eq!(
            condition
                .location
                .as_ref()
                .context("source")?
                .range
                .start
                .line,
            9
        );
        assert!(!format!("{condition:?}").contains("sampleMarker"));
        let edge = *graph.outgoing(consumer).first().context("candidate edge")?;
        assert_eq!(
            graph.edges.get(edge).context("edge")?.confidence,
            confidence
        );
        assert_eq!(graph.incoming(sender), graph.outgoing(consumer));
        assert_eq!(
            base.nodes.get(sender).context("default")?.availability,
            Availability::Unknown
        );
    }
    Ok(())
}

#[test]
fn conditional_parent_and_method_have_separate_candidates_and_origins() -> Result<()> {
    let factory = json!({
        "name":"red","type":"api.Client","isConfiguration":false,"location":location(32),
        "annotations":[{"annotationType":"org.springframework.context.annotation.Bean","location":location(31),
        "attributes":{"name":[{"name":"red"},{"name":"alias"}]}},
        {"annotationType":"org.springframework.context.annotation.Profile","location":location(30),"attributes":{"value":[{"name":"release"}]}}]
    });
    let index = index_from(json!([
        factory,
        {"name":"cfg","type":"app.Configuration","location":location(12),"isConfiguration":true,
          "annotations":[{"annotationType":"org.springframework.context.annotation.Profile","location":location(10),"attributes":{"value":[{"name":"dev"}]}}],
          "children":[factory]},
        {"name":"consumer","type":"app.Client","location":location(50),"injectionPoints":[
          {"name":"client","type":"api.Client","location":location(52),
          "annotations":[{"annotationType":"org.springframework.beans.factory.annotation.Qualifier","attributes":{"value":[{"name":"alias"}]}}]},
          {"name":"setting","type":"java.lang.String","location":location(54),"annotations":[{"annotationType":"org.springframework.beans.factory.annotation.Value"}]}]},
        {"name":"auto","type":"app.Auto","location":location(55),"annotations":[{"annotationType":"org.springframework.boot.autoconfigure.AutoConfiguration"}]}
    ]))?;
    assert_eq!(index.beans.len(), 4);
    let (red, cfg, consumer, auto) = (
        id(&index, "red"),
        id(&index, "cfg"),
        id(&index, "consumer"),
        id(&index, "auto"),
    );
    for (input, state, confidence) in [
        ("", Availability::Unknown, Confidence::Possible),
        ("dev", Availability::Excluded, Confidence::Excluded),
        ("release", Availability::Excluded, Confidence::Excluded),
        ("dev,release", Availability::Included, Confidence::Strong),
    ] {
        let graph = BeanGraph::build(index.clone(), &Scenario::parse(input, "")?);
        assert_eq!(graph.nodes[red].configuration, Some(cfg));
        assert_eq!(graph.nodes[auto].availability, Availability::Unknown);
        assert_eq!(graph.nodes[red].conditions.len(), 2);
        assert_eq!(graph.nodes[red].availability, state);
        assert_eq!(graph.outgoing(consumer).len(), 1);
        assert_eq!(graph.incoming(red), graph.outgoing(consumer));
        assert_eq!(
            graph.edges[graph.outgoing(consumer)[0]].confidence,
            confidence
        );
        assert_eq!(
            graph.at(&index.beans[red].location.path, Position::new(32, 4)),
            Some(red)
        );
    }
    Ok(())
}

#[test]
fn cycles_include_real_edges_and_keep_deferred_and_dynamic_dependencies_distinct() -> Result<()> {
    let index = index_from(json!([
        {"name":"left","type":"app.Left","location":location(1),"injectionPoints":[
            {"name":"right","type":"app.Right","location":location(2)},
            {"name":"provider","type":"org.springframework.beans.factory.ObjectProvider<app.Later>","location":location(3)},
            {"name":"items","type":"java.util.List<app.Right>","location":location(4)},
            {"name":"product","type":"app.Product","location":location(5)}]},
        {"name":"right","type":"app.Right","location":location(11),"injectionPoints":[
            {"name":"left","type":"app.Left","location":location(12)}]},
        {"name":"later","type":"app.Later","location":location(21),"injectionPoints":[
            {"name":"left","type":"app.Left","location":location(22)}]},
        {"name":"creator","type":"app.Factory","location":location(31),"supertypes":["org.springframework.beans.factory.FactoryBean<app.Product>"]}
    ]))?;
    let graph = BeanGraph::build(index, &Scenario::default());
    assert_eq!(graph.cycles.len(), 1);
    assert!(!graph.cycles[0].possible);
    assert_eq!(graph.cycles[0].members.len(), 2);
    // The consumer is also searchable by its injection type. The deferred
    // provider itself must not join the eager component.
    assert_eq!(
        graph.search("later", Filter::Cycles),
        [id(&graph.index, "left")]
    );
    assert_eq!(graph.nodes[id(&graph.index, "later")].cycle, None);
    assert_eq!(
        graph.cycles[0].members,
        [id(&graph.index, "left"), id(&graph.index, "right")]
    );
    assert!(
        graph
            .edges
            .iter()
            .any(|e| e.reason == Reason::Deferred && !e.cycle)
    );
    assert!(
        graph
            .edges
            .iter()
            .any(|e| e.reason == Reason::Collection && e.cycle)
    );
    assert!(
        graph
            .edges
            .iter()
            .any(|e| e.reason == Reason::FactoryProduct && e.confidence == Confidence::Unknown)
    );
    Ok(())
}

#[test]
fn high_fanout_never_chooses_an_arbitrary_single_match() -> Result<()> {
    let mut beans = (0..MAX_CANDIDATES as u32 + 1)
        .map(|i| json!({"name":format!("s{i}"),"type":"app.Common","location":location(i)}))
        .collect::<Vec<_>>();
    beans.push(
        json!({"name":"consumer","type":"app.Client","location":location(2000),
        "injectionPoints":[{"name":"unknown","type":"app.Common","location":location(2001)}]}),
    );
    let graph = BeanGraph::build(index_from(Value::Array(beans))?, &Scenario::default());
    assert!(graph.truncated);
    assert_eq!(graph.edges.len(), 1);
    assert!(
        graph
            .edges
            .iter()
            .all(|e| e.reason == Reason::Limit && e.to.is_none())
    );
    Ok(())
}

#[test]
#[ignore = "Requires the isolated Spring Tools, JDT member and container recordings"]
fn compare_with_live_spring_contexts() -> Result<()> {
    let dir = PathBuf::from(
        std::env::var_os("LUMA_BEAN_GRAPH_PROBE").context("Missing T11 probe folder")?,
    );
    let recording = |name: &str| -> Result<Value> {
        Ok(serde_json::from_slice(&std::fs::read(dir.join(name))?)?)
    };
    let index = index_from(recording("beans.json")?)?;
    assert_eq!(index.omitted, 0);
    assert_eq!(index.beans.len(), 15);
    let client = id(&index, "routeClient");
    let path = index.beans[client].location.path.clone();
    index
        .sites
        .record(path.clone(), recording("symbols.json")?)?;
    let oracle = recording("container.json")?;
    let states = oracle["states"]
        .as_array()
        .context("No container observations")?;
    assert_eq!(states.len(), 4);
    for state in states {
        let profiles = state["profiles"][0].as_str().context("Active profiles")?;
        let property = format!("probe.enabled={}", state["enabled"]);
        let graph = BeanGraph::build(index.clone(), &Scenario::parse(profiles, &property)?);
        let mut routes = graph
            .nodes
            .iter()
            .zip(&index.beans)
            .filter(|(node, bean)| {
                node.availability == Availability::Included
                    && bean.supertypes.iter().any(|ty| ty == "sample.Route")
            })
            .map(|(_, bean)| bean.name.as_str())
            .collect::<Vec<_>>();
        routes.sort_unstable();
        assert_eq!(json!(routes), state["routes"]);
        assert_eq!(
            graph.at(&path, Position::new(34, 25)),
            Some(id(&index, "routeSummary"))
        );
        assert_eq!(graph.at(&path, Position::new(35, 10)), None);
        let mut strong = BTreeMap::new();
        let mut sites = BTreeMap::new();
        for (edge_id, edge) in graph.edges.iter().enumerate() {
            let owner = &index.beans[edge.from];
            let point = &owner.injections[edge.injection];
            let name = format!("{}.{}", owner.name, point.name);
            sites.insert(name.clone(), graph.site(edge_id));
            assert_eq!(graph.at(&path, point.location.range.start), Some(edge.from));
            if let Some(target) = edge.to {
                assert!(graph.incoming(target).contains(&edge_id));
                if edge.confidence == Confidence::Strong {
                    assert!(
                        strong
                            .insert(name, index.beans[target].name.clone())
                            .is_none()
                    );
                }
            }
        }
        for (site, kind) in [
            ("routeClient.direct", InjectionKind::Constructor),
            ("routeClient.pinned", InjectionKind::Field),
            ("routeClient.forced", InjectionKind::Method),
            ("routeClient.fallback", InjectionKind::Method),
            ("routeSummary.base", InjectionKind::FactoryMethod),
            ("routeSummary.backup", InjectionKind::FactoryMethod),
            ("leftLink.peer", InjectionKind::Field),
            ("rightLink.peer", InjectionKind::Field),
        ] {
            assert_eq!(sites.get(site), Some(&kind), "{site}");
        }
        let mut expected = state["injections"]
            .as_object()
            .context("Container injections")?
            .clone();
        expected.retain(|_, target| !target.is_null());
        assert_eq!(json!(strong), Value::Object(expected));
        assert_eq!(
            graph.nodes[id(&index, "routeSummary")].configuration,
            Some(id(&index, "beanProbe"))
        );
        let ambiguous = graph.outgoing(id(&index, "ambiguousClient"));
        assert_eq!(ambiguous.len(), 2);
        assert!(
            ambiguous
                .iter()
                .all(|&id| graph.edges[id].confidence == Confidence::Possible)
        );
        assert_eq!(
            graph.nodes[id(&index, "dynamicFactory")].origin,
            Origin::FactoryBean
        );
        assert!(
            graph
                .outgoing(id(&index, "productClient"))
                .iter()
                .all(|&id| graph.edges[id].confidence == Confidence::Unknown)
        );
        assert_eq!(graph.cycles.len(), 1);
        assert_eq!(graph.cycles[0].members.len(), 2);
        assert!(!graph.cycles[0].possible);
        println!(
            "Matched {profiles}, {property}: {} resolved injection sites, {} total sites, two codec candidates, one mutual dependency, unknown factory product",
            strong.len(),
            sites.len()
        );
    }
    Ok(())
}

#[test]
fn lazy_and_provider_self_references_do_not_form_eager_cycles() -> Result<()> {
    let index = index_from(json!([
        {"name":"provider","type":"sample.Provider","location":location(1),"injectionPoints":[
            {"name":"self","type":"org.springframework.beans.factory.ObjectProvider<sample.Provider>","location":location(2)}]},
        {"name":"lazy","type":"sample.Lazy","location":location(3),"injectionPoints":[
            {"name":"self","type":"sample.Lazy","location":location(4),"annotations":[{"annotationType":"org.springframework.context.annotation.Lazy"}]}]},
        {"name":"direct","type":"sample.Direct","location":location(5),"injectionPoints":[
            {"name":"self","type":"sample.Direct","location":location(6)}]}
    ]))?;
    let graph = BeanGraph::build(index, &Scenario::default());
    assert_eq!(graph.cycles.len(), 1);
    assert!(graph.cycles[0].possible);
    assert_eq!(graph.cycles[0].members, [id(&graph.index, "direct")]);
    assert_eq!(
        graph
            .edges
            .iter()
            .filter(|edge| edge.reason == Reason::Deferred && !edge.cycle)
            .count(),
        2
    );
    Ok(())
}

#[cfg(target_os = "macos")]
#[gpui::test]
#[ignore = "Requires a fresh isolated Spring Guides worktree and real Java and Spring language servers"]
async fn live_graph_refresh(cx: &mut gpui::TestAppContext) {
    run_live_graph(cx)
        .await
        .expect("Spring Tools and JDT Bean graph");
}

#[cfg(target_os = "macos")]
async fn run_live_graph(cx: &mut gpui::TestAppContext) -> Result<()> {
    cx.executor().allow_parking();
    let folder = PathBuf::from(
        std::env::var_os("LUMA_T11_REAL").context("Explicit isolated Spring fixture required")?,
    );
    ensure!(
        paths::home_dir() == &folder.join("home"),
        "Expected an isolated Spring home"
    );
    let (project, tree, server) =
        crate::debugger::java::integration::isolated_project(&folder, cx).await?;
    let result = check_live_graph(folder, project.clone(), tree, &server, cx).await;
    project.update(cx, |project, cx| project.stop_spring_tree(tree, cx));
    if let Some(shutdown) = server.shutdown() {
        shutdown.await.context("JDT shutdown failed")?;
    }
    result
}

#[cfg(target_os = "macos")]
async fn check_live_graph(
    folder: PathBuf,
    project: gpui::Entity<Project>,
    tree: WorktreeId,
    server: &Arc<lsp::LanguageServer>,
    cx: &mut gpui::TestAppContext,
) -> Result<()> {
    use crate::{
        spring::{SpringStatus, fixture::BEAN_PROBE},
        trusted_worktrees::{PathTrust, TrustedWorktrees},
    };
    use gpui::Entity;
    use std::time::Duration;

    async fn wait(
        project: &Entity<Project>,
        tree: WorktreeId,
        cx: &mut gpui::TestAppContext,
    ) -> Result<Arc<BeanGraph>> {
        let begin = Instant::now();
        loop {
            let status = project.read_with(cx, |project, _| {
                project.spring_project(tree).map(|slot| slot.status.clone())
            });
            if matches!(status, Some(SpringStatus::Ready | SpringStatus::Incomplete))
                && project.read_with(cx, |project, _| {
                    project
                        .spring_project(tree)
                        .is_some_and(|slot| slot.pending_modules.is_empty())
                })
            {
                return project
                    .update(cx, |project, cx| {
                        project.spring_bean_graph(tree, Scenario::default(), cx)
                    })
                    .await;
            }
            ensure!(
                begin.elapsed() < Duration::from_secs(32)
                    && !matches!(status, Some(SpringStatus::Failed(_))),
                "Spring graph not available: {status:?}"
            );
            let step = Duration::from_millis(100);
            smol::unblock(move || std::thread::sleep(step)).await;
            cx.executor().advance_clock(step);
        }
    }
    let graph = wait(&project, tree, cx).await?;
    let same = project
        .update(cx, |project, cx| {
            project.spring_bean_graph(tree, Scenario::default(), cx)
        })
        .await?;
    ensure!(
        Arc::ptr_eq(&same, &graph),
        "Default graph was rebuilt for the same BeanIndex"
    );
    let simulation = project
        .update(cx, |project, cx| {
            project.spring_bean_graph(
                tree,
                Scenario::parse("dev", "probe.enabled=true").expect("test scenario"),
                cx,
            )
        })
        .await?;
    ensure!(
        !Arc::ptr_eq(&simulation, &graph) && Arc::ptr_eq(&simulation.index, &graph.index),
        "Scenario contaminated the cached graph"
    );
    println!("Default graph reused, explicit condition simulation isolated");
    let source = folder.join("reactor").join(BEAN_PROBE);
    // Record member ranges for the same two public files used by the hidden GPUI runner.
    for (file, name) in [
        (crate::spring::fixture::APPLICATION, "application"),
        (crate::spring::fixture::SERVICE, "library"),
    ] {
        let uri = lsp::Uri::from_file_path(folder.join("reactor").join(file))
            .ok()
            .context("Fixture URI")?;
        let params = serde_json::from_value(json!({"textDocument":{"uri":uri}}))?;
        let symbols = server
            .request::<lsp::request::DocumentSymbolRequest>(params, Duration::from_secs(8))
            .await
            .into_response()?
            .context("Missing fixture members")?;
        let bytes = serde_json::to_vec(&symbols)?;
        ensure!(
            !String::from_utf8_lossy(&bytes).contains("/Users/"),
            "Private path in fixture symbol data"
        );
        std::fs::write(folder.join(format!("{name}-symbols.json")), bytes)?;
    }
    let client = id(&graph.index, "routeClient");
    let first = graph.index.beans[client].location.clone();
    ensure!(first.path == source, "Unexpected source");
    let point = graph.index.beans[client]
        .injections
        .iter()
        .find(|injection| injection.name == "direct")
        .context("Direct injection")?;
    project.read_with(cx, |project, cx| {
        let file = project
            .find_project_path(&point.location.path, cx)
            .expect("injection path");
        println!(
            "Injection before lookup, loaded {} deferred {}",
            project.entry_for_path(&file, cx).is_some(),
            crate::symbol_index::pending_source_directory(project, &file, cx).is_some()
        );
    });
    let before = Instant::now();
    let related = project
        .update(cx, |project, cx| {
            project.java_related_symbols(tree, point.location.clone(), cx)
        })
        .await?;
    println!("Cold related constructor lookup {:?}", before.elapsed());
    let primary = &graph.index.beans[id(&graph.index, "primaryRoute")].location;
    let target = related
        .items()
        .iter()
        .position(|item| {
            item.relation == crate::spring::related::Relation::Bean
                && item.location() == Some((primary.path.as_path(), primary.range))
        })
        .context("Missing primary bean at the injection point")?;
    project
        .update(cx, |project, cx| {
            project.open_related_symbol(&related, target, cx)
        })
        .await?;
    println!("Related symbols reached the primary Bean at the exact injection site");
    ensure!(
        project.read_with(cx, |project, _| {
            project
                .spring_project(tree)
                .is_some_and(|slot| slot.endpoints.is_none() && slot.configuration.index.is_none())
        }),
        "A plain constructor lookup started unrelated controller or configuration analysis"
    );
    // JDT can already be ready while Spring is still discovering its modules.
    // Keep that interval deterministic without depending on filesystem speed.
    let (status, modules) = project.update(cx, |project, _| {
        let slot = project
            .spring
            .slots
            .values_mut()
            .find(|slot| slot.tree == tree)
            .expect("isolated Spring project");
        (
            std::mem::replace(&mut slot.status, SpringStatus::Importing),
            std::mem::take(&mut slot.modules),
        )
    });
    let pending = project
        .update(cx, |project, cx| {
            project.java_related_symbols(tree, point.location.clone(), cx)
        })
        .await;
    project.update(cx, |project, _| {
        let slot = project
            .spring
            .slots
            .values_mut()
            .find(|slot| slot.tree == tree)
            .expect("isolated Spring project");
        slot.modules = modules;
        slot.status = status;
    });
    let pending = pending?;
    ensure!(
        pending.incomplete && pending.items().is_empty(),
        "Unfinished Spring discovery was reported as a complete empty query"
    );
    ensure!(
        !project.read_with(cx, |project, cx| pending.current(project, cx)),
        "An incomplete query survived Spring discovery"
    );
    println!("Spring discovery withheld a complete answer and invalidated it on readiness");
    project
        .update(cx, |project, cx| {
            project.load_spring_sites(tree, graph.clone(), (0..graph.edges.len()).collect(), cx)
        })
        .await?;
    for (edge, actual) in graph.edges.iter().enumerate() {
        let owner = &graph.index.beans[actual.from];
        let point = &owner.injections[actual.injection];
        let kind = match (owner.name.as_str(), point.name.as_str()) {
            ("routeClient", "direct")
            | ("myService", "serviceProperties")
            | ("demoApplication", "myService") => InjectionKind::Constructor,
            ("routeClient", "forced" | "fallback") => InjectionKind::Method,
            ("routeSummary", _) => InjectionKind::FactoryMethod,
            ("leftLink" | "rightLink" | "productClient" | "routeClient", _) => InjectionKind::Field,
            _ => continue,
        };
        ensure!(
            graph.site(edge) == kind,
            "Unexpected injection kind for {}.{}: {:?}",
            owner.name,
            point.name,
            graph.site(edge)
        );
    }
    let alternate = folder.join("OtherFlag.java");
    let race = alternate.exists();
    let bean_count = graph.index.beans.len();
    ensure!(
        bean_count == if race { 19 } else { 18 },
        "Expected the public application, library and probe definitions"
    );
    println!(
        "Live JDT and Spring Tools: {bean_count} beans, {} edges with verified member ranges",
        graph.edges.len()
    );
    let buffer = project
        .update(cx, |project, cx| project.open_local_buffer(&source, cx))
        .await?;
    let result = async {
        project.update(cx, |project, cx| {
            project.spring_buffer_event(&buffer, Some(&language::BufferEvent::Saved), cx)
        });
        let obsolete = project.update(cx, |project, cx| {
            project.open_spring_location(
                tree,
                graph.index.revision,
                &graph.index,
                first.clone(),
                cx,
            )
        });
        ensure!(
            obsolete.await.is_err(),
            "Saved Java source still accepted the previous graph"
        );
        ensure!(
            project
                .update(cx, |project, cx| project
                    .open_related_symbol(&related, target, cx))
                .await
                .is_err(),
            "Saved source still accepted a previous related Bean"
        );
        let refreshed = wait(&project, tree, cx).await?;
        ensure!(
            !Arc::ptr_eq(&refreshed.index, &graph.index),
            "Old symbols reused after save"
        );
        println!("Pre-save graph invalidated before navigation; refreshed graph available");
        let tree_store = project.read_with(cx, |project, _| project.worktree_store());
        let path = project
            .read_with(cx, |project, cx| project.find_project_path(&source, cx))
            .context("Fixture path")?;
        let entries: worktree::UpdatedEntriesSet = vec![(
            path.path,
            worktree::ProjectEntryId::MIN,
            worktree::PathChange::Updated,
        )]
        .into();
        project.update(cx, |project, cx| {
            project.on_worktree_store_event(
                tree_store,
                &crate::WorktreeStoreEvent::WorktreeUpdatedEntries(tree, entries),
                cx,
            )
        });
        ensure!(
            project
                .update(cx, |project, cx| project.load_spring_sites(
                    tree,
                    refreshed.clone(),
                    vec![0],
                    cx
                ))
                .await
                .is_err(),
            "Old site query remained usable after external change"
        );
        let mut previous = wait(&project, tree, cx).await?;
        ensure!(
            previous.nodes.len() == bean_count,
            "External change notification lost definitions"
        );
        println!("Re-indexed {bean_count} beans after the external notification");
        let ordinary = folder.join("external").exists();
        if ordinary {
            replace_flag(&folder, &project, tree, &previous, false, cx)?;
            previous = wait(&project, tree, cx).await?;
            ensure!(
                previous
                    .index
                    .beans
                    .iter()
                    .any(|bean| bean.name == "otherFlag")
                    && !previous
                        .index
                        .beans
                        .iter()
                        .any(|bean| bean.name == "firstFlag"),
                "An ordinary same-length source replacement returned a stale bean"
            );
            println!("Reconciled same-length external edit outside rescan");
        }
        for policy in ["private_files", "file_scan_exclusions"] {
            for hide in [true, false] {
                cx.update_global::<settings::SettingsStore, _>(|settings, cx| {
                    settings.update_user_settings(cx, |user| {
                        if policy == "private_files" {
                            user.project.worktree.private_files = hide.then(|| {
                                serde_json::from_value(json!(["**/BeanProbe.java"]))
                                    .expect("private glob")
                            });
                        } else {
                            user.project.worktree.file_scan_exclusions = hide.then(|| {
                                serde_json::from_value(json!(["**/BeanProbe.java"]))
                                    .expect("exclusion")
                            });
                        }
                    });
                });
                if race && !ordinary && policy == "private_files" && hide {
                    replace_flag(&folder, &project, tree, &previous, true, cx)?;
                }
                let refreshed = wait(&project, tree, cx).await?;
                if race {
                    let has =
                        |name: &str| refreshed.index.beans.iter().any(|bean| bean.name == name);
                    ensure!(
                        has("otherFlag") && !has("firstFlag"),
                        "A simultaneous same-length source replacement returned a stale bean"
                    );
                    if !ordinary && policy == "private_files" && hide {
                        println!("Reconciled same-length external edit during {policy} rescan");
                    }
                }
                let returned = refreshed.index.beans.len();
                println!("{policy} hide={hide}, returned {returned} beans");
                ensure!(
                    !Arc::ptr_eq(&refreshed.index, &previous.index),
                    "Graph reused after {policy} changed"
                );
                ensure!(
                    refreshed
                        .index
                        .beans
                        .iter()
                        .any(|bean| bean.name == "routeClient")
                        != hide,
                    "Unexpected visible beans after {policy} changed to {hide}"
                );
                if hide {
                    let jump = project.update(cx, |project, cx| {
                        project.open_spring_location(
                            tree,
                            refreshed.index.revision,
                            &refreshed.index,
                            first.clone(),
                            cx,
                        )
                    });
                    ensure!(jump.await.is_err(), "Private or excluded target opened");
                }
                previous = refreshed;
            }
            println!("Dynamic {policy}: withheld source and stale index, restored on reset");
        }
        Ok::<_, anyhow::Error>(())
    }
    .await;
    let store = project.read_with(cx, |project, _| project.worktree_store());
    let trust = cx
        .read(|cx| TrustedWorktrees::try_get_global(cx))
        .context("Missing worktree trust")?;
    trust.update(cx, |trust, cx| {
        trust.restrict(
            store.downgrade(),
            collections::HashSet::from_iter([PathTrust::Worktree(tree)]),
            cx,
        )
    });
    ensure!(
        project
            .update(cx, |project, cx| project.spring_bean_graph(
                tree,
                Scenario::default(),
                cx
            ))
            .await
            .is_err(),
        "Graph returned after revocation"
    );
    ensure!(
        !project.read_with(cx, |project, cx| related.usable(target, project, cx)),
        "Related location remained visible after revocation"
    );
    println!("Access rejected after trust revocation");
    result
}

#[cfg(target_os = "macos")]
fn replace_flag(
    folder: &Path,
    project: &gpui::Entity<Project>,
    tree: WorktreeId,
    previous: &BeanGraph,
    during_scan: bool,
    cx: &mut gpui::TestAppContext,
) -> Result<()> {
    let flag = folder.join("reactor/application/src/main/java/sample/FlagState.java");
    let alternate = folder.join("OtherFlag.java");
    ensure!(
        folder
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with("luma-t11-live-"))
            && flag.symlink_metadata()?.is_file()
            && flag.canonicalize()?.starts_with(folder.canonicalize()?)
            && std::fs::read(&flag)? == include_bytes!("../fixtures/bean_graph/FirstFlag.java")
            && std::fs::read(&alternate)?
                == include_bytes!("../fixtures/bean_graph/OtherFlag.java"),
        "Unexpected isolated source"
    );
    ensure!(
        flag.metadata()?.len() == alternate.metadata()?.len(),
        "Expected equal byte counts"
    );
    ensure!(
        previous
            .index
            .beans
            .iter()
            .any(|bean| bean.name == "firstFlag"),
        "Missing first flag"
    );
    std::fs::copy(&alternate, &flag)?;
    let changed = project
        .read_with(cx, |project, cx| project.find_project_path(&flag, cx))
        .context("Changed source location")?;
    // Deliver the real write's event before the scanner finishes. Waiting for
    // the platform watcher would not reliably exercise this interleaving.
    let events: worktree::UpdatedEntriesSet = vec![(
        changed.path,
        worktree::ProjectEntryId::MIN,
        worktree::PathChange::Updated,
    )]
    .into();
    project.update(cx, |project, cx| {
        ensure!(
            project.spring_project(tree).context("Spring")?.rescan == during_scan,
            "Unexpected worktree rescan state"
        );
        project.on_worktree_store_event(
            project.worktree_store(),
            &crate::WorktreeStoreEvent::WorktreeUpdatedEntries(tree, events),
            cx,
        );
        Ok(())
    })
}
