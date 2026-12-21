use super::spring::{selected, wait_for};
use anyhow::{Context as _, Result, ensure};
use debugger_ui::annotation_processing as ui;
use editor::{Editor, SelectionEffects, actions::ShowAnnotationProcessing, scroll::Autoscroll};
use gpui::{Focusable as _, VisualTestAppContext, WindowHandle};
use language::Point;
use project::{
    WorktreeId, java_annotation_processing::RowKind, java_project::JavaProjectKind,
    spring::fixture::selected_path,
};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};
use workspace::MultiWorkspace;

const CUSTOMER: &str = "src/main/java/sample/Customer.java";
const MAPPER: &str = "src/main/java/sample/CustomerMapper.java";
const IMPLEMENTATION: &str = "target/generated-sources/annotations/sample/CustomerMapperImpl.java";

fn input(artifacts: &Path, name: &str) -> Result<PathBuf> {
    let path = artifacts.join(name);
    let metadata = path.symlink_metadata()?;
    ensure!(
        metadata.is_file() && metadata.len() <= 4 * 1024 * 1024 && path.canonicalize()? == path,
        "Unexpected processor fixture input"
    );
    Ok(path)
}

pub(super) fn fixtures(root: &Path, artifacts: &Path) -> Result<()> {
    for file in [
        CUSTOMER,
        MAPPER,
        "src/main/java/sample/CustomerView.java",
        "src/main/java/sample/CustomerService.java",
        IMPLEMENTATION,
    ] {
        let source = input(artifacts, file)?;
        let target = root.join("application").join(file);
        fs::create_dir_all(target.parent().context("Missing Java directory")?)?;
        fs::copy(source, target)?;
    }
    Ok(())
}

fn replay(jdt: &lsp::FakeLanguageServer, module: &Path, artifacts: &Path) -> Result<()> {
    let mut data: Value = serde_json::from_slice(&fs::read(input(artifacts, "symbols.json")?)?)?;
    let customer = module.join(CUSTOMER);
    let mapper = module.join(MAPPER);
    let members: lsp::DocumentSymbolResponse = serde_json::from_value(data["customer"].take())?;
    let declaration: lsp::DocumentSymbolResponse = serde_json::from_value(data["mapper"].take())?;
    let mut implementation: lsp::Location = serde_json::from_value(data["implementation"].take())?;
    implementation.uri = lsp::Uri::from_file_path(module.join(IMPLEMENTATION))
        .ok()
        .context("Invalid generated Java path")?;
    jdt.set_request_handler::<lsp::request::DocumentSymbolRequest, _, _>({
        let mapper = mapper.clone();
        move |request, _| {
            let path = request.text_document.uri.to_file_path().ok();
            let reply = match path.as_ref() {
                Some(path) if path == &customer => Some(members.clone()),
                Some(path) if path == &mapper => Some(declaration.clone()),
                _ => None,
            };
            async move { Ok(reply) }
        }
    });
    jdt.set_request_handler::<lsp::request::GotoImplementation, _, _>(move |request, _| {
        let location = request.text_document_position_params;
        let matches = location.text_document.uri.to_file_path().ok().as_ref() == Some(&mapper)
            && location.position.line == 11
            && (17..31).contains(&location.position.character);
        let reply =
            matches.then(|| lsp::GotoDefinitionResponse::Array(vec![implementation.clone()]));
        async move { Ok(reply) }
    });
    Ok(())
}

pub(super) fn preview(
    handle: WindowHandle<MultiWorkspace>,
    root: &Path,
    output: &Path,
    jdt: &lsp::FakeLanguageServer,
    tree: WorktreeId,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    let artifacts = selected_path("LUMA_APT_PROBE")?;
    let module = root.join("application");
    replay(jdt, &module, &artifacts)?;
    let effective = fs::read_to_string(input(&artifacts, "effective-pom.xml")?)?.replace(
        "/fixture",
        module.to_str().context("Invalid fixture directory")?,
    );
    let workspace = handle.update(cx, |multi, _, _| multi.workspace().clone())?;
    let project = cx.read(|cx| workspace.read(cx).project().clone());
    // Maven discovers reactors asynchronously. Install the recorded model only
    // once discovery has published this module, so it cannot clear the fixture.
    let maven = project.update(cx, |project, cx| project.maven(cx));
    wait_for(cx, 15, "Maven module discovery", |cx| {
        let store = maven.read(cx);
        Ok((store.enabled() && store.get(&module).is_some()).then_some(()))
    })?;
    project.update(cx, |project, cx| {
        project.apply_processing_fixture(tree, &effective, cx)
    })?;
    cx.run_until_parked();
    wait_for(cx, 10, "effective processor path", |cx| {
        Ok(project
            .read(cx)
            .java_project(tree)
            .and_then(|state| state.snapshot())
            .filter(|model| !model.annotation_processing(&module).is_empty())
            .map(|_| ()))
    })?;

    let capture = |name: &str, cx: &mut VisualTestAppContext| -> Result<()> {
        cx.update_window(handle.into(), |_, window, _| window.refresh())?;
        cx.run_until_parked();
        let image = cx.capture_screenshot(handle.into())?;
        ensure!(
            image.width() > 0 && image.height() > 0,
            "Missing annotation processing pixels"
        );
        let mut file = tempfile::NamedTempFile::new_in(output)?;
        image.write_to(&mut file, image::ImageFormat::Png)?;
        file.persist(output.join(format!("{name}.png")))?;
        println!("Captured {name}");
        Ok(())
    };
    let source = |file: &str, caret: Point, cx: &mut VisualTestAppContext| -> Result<()> {
        let path = cx
            .read(|cx| project.read(cx).find_project_path(module.join(file), cx))
            .context("Missing processor source")?;
        let task = cx.update_window(handle.into(), |_, window, cx| {
            workspace.update(cx, |workspace, cx| {
                workspace.open_path(path, None, true, window, cx)
            })
        })?;
        cx.background_executor.allow_parking();
        let item = cx.foreground_executor.block_test(task);
        cx.background_executor.forbid_parking();
        let editor = item?
            .downcast::<Editor>()
            .context("Expected a Java editor")?;
        cx.update_window(handle.into(), |_, window, cx| {
            editor.update(cx, |editor, cx| {
                editor.change_selections(
                    SelectionEffects::scroll(Autoscroll::center()),
                    window,
                    cx,
                    |selections| selections.select_ranges([caret..caret]),
                );
            });
            window.focus(&editor.focus_handle(cx), cx);
            window.refresh();
        })?;
        cx.run_until_parked();
        cx.capture_screenshot(handle.into())?;
        Ok(())
    };
    let inspect = |cx: &mut VisualTestAppContext| {
        cx.dispatch_action(handle.into(), ShowAnnotationProcessing);
        wait_for(cx, 15, "annotation processing report", |cx| {
            Ok(ui::ready(workspace.read(cx), cx))
        })
        .or_else(|error| {
            capture("failed-report", cx)?;
            Err(error)
        })
    };
    let check_match = |index, cx: &VisualTestAppContext| {
        wait_for(cx, 5, "filtered processor row", |cx| {
            Ok(ui::selection(workspace.read(cx), cx)
                .and_then(|(compact, count, row)| (count == 1 && row == index).then_some(compact)))
        })
    };
    let navigate = |file: &str, position, symbol: &str, cx: &mut VisualTestAppContext| {
        cx.simulate_keystrokes(handle.into(), "enter");
        let path = module.join(file);
        wait_for(cx, 12, "processor source navigation", |cx| {
            Ok(selected(workspace.read(cx), &path, position, symbol, cx)
                .map(|editor| editor.read(cx).read_only(cx)))
        })
    };

    source(CUSTOMER, Point::new(11, 21), cx)?;
    let started = Instant::now();
    let customer = inspect(cx)?;
    let open = started.elapsed();
    capture("01-lombok", cx)?;
    ensure!(
        customer.build == JavaProjectKind::Maven && customer.source_set == "main",
        "Unexpected module"
    );
    for (kind, title) in [
        (RowKind::Processor, "org.projectlombok:lombok:1.18.44"),
        (
            RowKind::Processor,
            "org.mapstruct:mapstruct-processor:1.6.3",
        ),
        (RowKind::Processor, "org.mapstruct.ap.MappingProcessor"),
        (RowKind::Root, "target/generated-sources/annotations"),
        (RowKind::GeneratedType, "Customer.CustomerBuilder"),
        (RowKind::GeneratedMember, "Customer.builder()"),
    ] {
        ensure!(
            customer
                .rows
                .iter()
                .any(|row| row.kind == kind && row.title == title),
            "Missing {title}"
        );
    }
    let getter = customer
        .rows
        .iter()
        .position(|row| row.kind == RowKind::GeneratedMember && row.title == "Customer.getName()")
        .context("Missing Lombok getter")?;
    cx.simulate_keystrokes(handle.into(), "/");
    cx.capture_screenshot(handle.into())?;
    let started = Instant::now();
    cx.simulate_input(handle.into(), "getName");
    let compact = check_match(getter, cx)?;
    let search = started.elapsed();
    ensure!(
        compact == std::env::var_os("LUMA_BEAN_COMPACT").is_some(),
        "Unexpected responsive layout"
    );
    let started = Instant::now();
    let refreshed = inspect(cx)?;
    check_match(getter, cx)?;
    let refresh = started.elapsed();
    ensure!(
        !Arc::ptr_eq(&customer, &refreshed),
        "Stale processing report after refresh"
    );
    capture("02-filtered-refresh", cx)?;
    ensure!(
        !navigate(CUSTOMER, lsp::Position::new(15, 25), "name", cx)?,
        "Original source locked"
    );
    capture("03-field", cx)?;

    source(MAPPER, Point::new(11, 19), cx)?;
    let mapper = inspect(cx)?;
    let implementation = mapper
        .rows
        .iter()
        .position(|row| {
            row.kind == RowKind::GeneratedType
                && row.location.as_ref().is_some_and(|location| {
                    location.path == module.join(IMPLEMENTATION)
                        && location.range.start == lsp::Position::new(9, 13)
                })
        })
        .context("Missing JDT mapper implementation")?;
    capture("04-mapper", cx)?;
    cx.simulate_keystrokes(handle.into(), "right right right");
    check_match(implementation, cx)?;
    capture("05-generated-type", cx)?;
    let locked = navigate(
        IMPLEMENTATION,
        lsp::Position::new(9, 13),
        "CustomerMapperImpl",
        cx,
    )?;
    ensure!(locked, "Generated source is editable");
    capture("06-generated-source", cx)?;
    let metrics = json!({
        "compact": compact, "customer_rows": customer.rows.len(), "mapper_rows": mapper.rows.len(),
        "incomplete": customer.incomplete || mapper.incomplete,
        "open_us": open.as_micros(), "search_us": search.as_micros(), "refresh_us": refresh.as_micros(),
        "generated_read_only": locked, "field_read_only": false
    });
    fs::write(
        output.join("metrics.json"),
        serde_json::to_vec_pretty(&metrics)?,
    )?;
    println!("Annotation processing replay {metrics}");
    Ok(())
}
