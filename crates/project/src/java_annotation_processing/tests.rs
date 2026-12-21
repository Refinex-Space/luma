use super::*;
use gpui::{Entity, TestAppContext};
use text::PointUtf16;

#[cfg(target_os = "macos")]
#[gpui::test]
#[ignore = "requires the verified T15 Maven or Gradle fixture, JDT LS, Lombok agent and JDK 25"]
async fn real_project(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let folder = PathBuf::from(std::env::var_os("LUMA_T15_REAL").expect("Isolated fixture"));
    assert!(
        folder
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with("luma-t15-"))
    );
    assert_eq!(paths::home_dir(), &folder.join("home"));
    let (project, tree, server) = crate::debugger::java::integration::isolated_project(&folder, cx)
        .await
        .expect("JDT import");
    let result = run(&folder, &project, tree, &server, cx).await;
    if let Some(stop) = server.shutdown() {
        stop.await.expect("Stop the test JDT");
    }
    println!("Closed the isolated Java server");
    result.expect("Processing integration");
}

#[cfg(target_os = "macos")]
async fn run(
    folder: &Path,
    project: &Entity<Project>,
    tree: WorktreeId,
    server: &LanguageServer,
    cx: &mut TestAppContext,
) -> Result<()> {
    use language::Capability;
    use std::time::Instant;
    let root = folder.join("reactor");
    let sources = root.join("src/main/java/sample");
    let customer = sources.join("Customer.java");
    let mapper = sources.join("CustomerMapper.java");
    let gradle = root.join("settings.gradle").is_file();
    let generated = if gradle {
        project
            .update(cx, |p, cx| p.import_gradle_processing(customer.clone(), cx))
            .await?;
        root.join(
            "build/generated/sources/annotationProcessor/java/main/sample/CustomerMapperImpl.java",
        )
    } else {
        let effective = std::fs::read_to_string(folder.join("effective.xml"))?;
        let maven = project.update(cx, |p, cx| p.maven(cx));
        let start = Instant::now();
        while !maven.read_with(cx, |store, _| store.enabled() && store.get(&root).is_some()) {
            ensure!(
                start.elapsed() < Duration::from_secs(8),
                "Maven discovery timed out"
            );
            cx.executor().timer(Duration::from_millis(40)).await;
        }
        project.update(cx, |p, cx| p.apply_processing_fixture(tree, &effective, cx))?;
        root.join("target/generated-sources/annotations/sample/CustomerMapperImpl.java")
    };
    let imported = Instant::now();
    while !project.read_with(cx, |p, _| {
        p.java_project(tree).is_some_and(|state| {
            state.status() == &JavaImportStatus::Ready
                && state
                    .snapshot()
                    .is_some_and(|snapshot| snapshot.annotation_processing(&root).len() == 2)
        })
    }) {
        ensure!(
            imported.elapsed() < Duration::from_secs(5),
            "Missing build processor sets"
        );
        cx.executor().timer(Duration::from_millis(30)).await;
    }
    println!(
        "{} processing sets published for main and test",
        if gradle { "Gradle" } else { "Maven" }
    );
    for path in [&customer, &mapper] {
        let uri = lsp::Uri::from_file_path(path).ok().context("URI")?;
        server.notify::<lsp::notification::DidOpenTextDocument>(
            lsp::DidOpenTextDocumentParams {
                text_document: lsp::TextDocumentItem {
                    uri,
                    language_id: "java".to_owned(),
                    version: 1,
                    text: std::fs::read_to_string(path)?,
                },
            },
        )?;
    }
    let customer_buffer = project
        .update(cx, |p, cx| p.open_local_buffer(&customer, cx))
        .await?;
    let revision = |cx: &mut TestAppContext| {
        project.read_with(cx, |p, _| {
            p.java_project(tree).map(|state| {
                (
                    state.generated_revision(),
                    state.snapshot().map(|model| model.revision),
                )
            })
        })
    };
    let before = revision(cx);
    let first = project
        .update(cx, |p, cx| {
            p.java_processing_report(customer.clone(), PointUtf16::new(11, 20), cx)
        })
        .await
        .with_context(|| format!("Initial report {before:?} to {:?}", revision(cx)))?;
    for row in &first.rows {
        println!("{:?} {}", row.kind, row.title);
    }
    ensure!(
        first
            .rows
            .iter()
            .any(|r| r.title == "org.mapstruct.ap.MappingProcessor")
            && first
                .rows
                .iter()
                .any(|r| r.title.ends_with("$AnnotationProcessor")),
        "Missing verified JAR services"
    );
    ensure!(
        first
            .rows
            .iter()
            .any(|r| r.kind == RowKind::GeneratedMember && r.title.ends_with("builder()")),
        "Missing builder"
    );
    let getter = first
        .rows
        .iter()
        .position(|r| r.kind == RowKind::GeneratedMember && r.title.ends_with("getName()"))
        .context("Missing getter")?;
    let jump = project
        .update(cx, |p, cx| p.open_processing_location(&first, getter, cx))
        .await?;
    ensure!(
        jump.buffer == customer_buffer
            && customer_buffer
                .read_with(cx, |b, _| b.text_for_range(jump.range).collect::<String>())
                == "name",
        "Getter must point to the field"
    );
    ensure!(
        customer_buffer.read_with(cx, |b, _| b.capability() == Capability::ReadWrite),
        "Handwritten source is not writable"
    );
    println!("Getter to field and builder, hand-written source writable");
    let inspect_mapper = |cx: &mut TestAppContext| {
        project.update(cx, |p, cx| {
            p.java_processing_report(mapper.clone(), PointUtf16::new(19, 19), cx)
        })
    };
    let mapper_report = inspect_mapper(cx).await?;
    let find_generated = |report: &ProcessingReport| {
        report.rows.iter().position(|row| {
            row.kind == RowKind::GeneratedType
                && row.location.as_ref().is_some_and(|location| {
                    location.path == generated && location.range.start.line > 0
                })
        })
    };
    let index = find_generated(&mapper_report).context("No generated implementation via JDT")?;
    let target = project
        .update(cx, |p, cx| {
            p.open_processing_location(&mapper_report, index, cx)
        })
        .await?;
    let member = target.buffer.read_with(cx, |buffer, _| {
        buffer.text_for_range(target.range).collect::<String>()
    });
    ensure!(
        member == "toView",
        "Expected generated method, got {member}"
    );
    ensure!(
        target
            .buffer
            .read_with(cx, |b, _| b.capability() == Capability::ReadOnly),
        "Generated buffer remained editable"
    );
    ensure!(
        project.read_with(cx, |p, _| p.is_generated_java(&generated)),
        "Unprotected generated root"
    );
    let reverse = project
        .update(cx, |p, cx| {
            p.java_processing_report(generated.clone(), PointUtf16::new(9, 17), cx)
        })
        .await?;
    let index = reverse
        .rows
        .iter()
        .position(|r| {
            r.kind == RowKind::Origin && r.location.as_ref().is_some_and(|l| l.path == mapper)
        })
        .context("Missing original mapper")?;
    let origin = project
        .update(cx, |p, cx| p.open_processing_location(&reverse, index, cx))
        .await?;
    ensure!(
        origin.buffer.read_with(cx, |b, _| b
            .text_for_range(origin.range)
            .collect::<String>())
            == "CustomerMapper",
        "Incorrect reverse link"
    );
    println!("Mapper method to generated code and back, generated file read-only");

    for action in ["clean", "compile"] {
        let old = project.read_with(cx, |p, _| {
            p.java_project(tree).expect("import").generated_revision()
        });
        println!("Request fixture {action}");
        let start = Instant::now();
        loop {
            let changed = project.read_with(cx, |p, _| {
                p.java_project(tree)
                    .is_some_and(|s| s.generated_revision() > old)
            });
            if changed && folder.join(format!("{action}.done")).exists() {
                break;
            }
            ensure!(
                start.elapsed() < Duration::from_secs(45),
                "Missing {action} events"
            );
            cx.executor().timer(Duration::from_millis(40)).await;
        }
        ensure!(
            !project.read_with(cx, |p, cx| p.processing_report_current(&mapper_report, cx)),
            "Report should be invalidated"
        );
        // The compiler and processor can finish in separate filesystem batches.
        // A superseded report must be rejected, and only after an observed revision
        // change do we issue a fresh request against the current import.
        let mut attempts = 0;
        loop {
            let requested = revision(cx);
            let report = match inspect_mapper(cx).await {
                Ok(report) => report,
                Err(error)
                    if requested != revision(cx)
                        && attempts < 15
                        && error.to_string()
                            == i18n::t("The project changed. Refresh annotation processing.") =>
                {
                    println!("Discarded report superseded by a second {action} batch");
                    attempts += 1;
                    cx.executor().timer(Duration::from_millis(200)).await;
                    continue;
                }
                Err(error) => return Err(error),
            };
            let exists = report
                .rows
                .iter()
                .any(|r| r.location.as_ref().is_some_and(|l| l.path == generated));
            if action == "clean" && !exists
                || action == "compile" && find_generated(&report).is_some()
            {
                break;
            }
            attempts += 1;
            ensure!(attempts < 15, "Failed to refresh {action}");
            cx.executor().timer(Duration::from_millis(150)).await;
        }
        println!(
            "Confirmed {action} revision and generated implementation {}",
            action == "compile"
        );
    }
    Ok(())
}
