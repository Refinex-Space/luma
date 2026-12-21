use super::spring::wait_for;
use anyhow::{Context as _, Result, ensure};
use debugger_ui::jvm::{self, Drive, ShowJvmIntelligence, Snapshot};
use editor::Editor;
use gpui::{Focusable as _, VisualTestAppContext, WindowHandle};
use language::ToPointUtf16 as _;
use project::jvm::{Kind, Report};
use std::{fs, path::Path, time::Instant};
use workspace::MultiWorkspace;

pub(super) fn fixtures(root: &Path, artifacts: &Path) -> Result<()> {
    let copy = |source: &str, target: &str| -> Result<()> {
        let input = artifacts.join(source);
        ensure!(
            input.canonicalize()? == input && input.is_file(),
            "Missing JVM test input"
        );
        let file = root.join(target);
        fs::create_dir_all(file.parent().context("Missing target directory")?)?;
        fs::copy(input, file)?;
        Ok(())
    };
    for name in ["BytecodeDemo", "ModernApi"] {
        let relative = format!("src/main/java/sample/{name}.java");
        copy(
            &format!("t14-class/release-17/{relative}"),
            &format!("application/{relative}"),
        )?;
    }
    for name in ["BytecodeDemo", "ModernApi", "BytecodeDemo$Inner"] {
        let relative = format!("target/classes/sample/{name}.class");
        copy(
            &format!("t14-class/release-17/{relative}"),
            &format!("application/{relative}"),
        )?;
    }
    for name in ["sample.hprof", "threads.txt", "sample.jfr"] {
        copy(&format!("t14-dumps/jdk25/{name}"), name)?;
    }
    copy("t14-class/truncated.class", "truncated.class")
}

pub(super) fn fixture_symbols(jdt: &lsp::FakeLanguageServer, root: &Path) {
    let source = root.join("application/src/main/java/sample/BytecodeDemo.java");
    // The visual harness replays the project import without a live server.
    // The offline_project integration test exercises the real JDT response.
    jdt.set_request_handler::<lsp::request::DocumentSymbolRequest, _, _>(move |request, _| {
        let matches = request.text_document.uri.to_file_path().ok().as_ref() == Some(&source);
        async move {
            ensure!(matches, "Unexpected JVM fixture source");
            let span = |row, column, end_row, end_column| {
                lsp::Range::new(
                    lsp::Position::new(row, column),
                    lsp::Position::new(end_row, end_column),
                )
            };
            Ok(serde_json::from_value(serde_json::json!([{
                "name": "BytecodeDemo<T>", "kind": 5,
                "range": span(13, 0, 98, 1), "selectionRange": span(14, 19, 14, 31),
                "children": [{
                    "name": "Inner", "kind": 5,
                    "range": span(82, 4, 97, 5), "selectionRange": span(82, 23, 82, 28)
                }]
            }]))?)
        }
    });
}

fn report(state: &Snapshot) -> Result<&Report> {
    state
        .report
        .as_deref()
        .with_context(|| format!("Missing report: {:?}", state.error))
}

pub(super) fn preview(
    handle: WindowHandle<MultiWorkspace>,
    root: &Path,
    output: &Path,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    let workspace = handle.update(cx, |multi, window, cx| {
        window.focus(&multi.workspace().focus_handle(cx), cx);
        multi.workspace().clone()
    })?;
    let capture = |name: &str, cx: &mut VisualTestAppContext| -> Result<()> {
        cx.update_window(handle.into(), |_, window, _| window.refresh())?;
        cx.run_until_parked();
        let mut image = tempfile::NamedTempFile::new_in(output)?;
        cx.capture_screenshot(handle.into())?
            .write_to(&mut image, image::ImageFormat::Png)?;
        image.persist(output.join(format!("{name}.png")))?;
        println!("Captured {name}");
        Ok(())
    };
    let drive = |command: Drive, cx: &mut VisualTestAppContext| -> Result<()> {
        cx.update_window(handle.into(), |_, window, cx| {
            workspace.update(cx, |workspace, cx| {
                jvm::drive(workspace, command, window, cx)
            })
        })??;
        Ok(())
    };
    let ready = |cx: &VisualTestAppContext| {
        wait_for(cx, 45, "JVM inspection", |cx| {
            jvm::ready(workspace.read(cx), cx)
        })
    };
    let change = |command, cx: &mut VisualTestAppContext| -> Result<Snapshot> {
        drive(command, cx)?;
        ready(cx)
    };
    let section =
        |state: &Snapshot, name: &str, cx: &mut VisualTestAppContext| -> Result<Snapshot> {
            let index = report(state)?
                .sections
                .iter()
                .position(|s| s.title == name)
                .with_context(|| format!("Missing {name}"))?;
            let result = change(Drive::Section(index), cx)?;
            ensure!(
                result.section == index && result.matches > 0,
                "Section {name} not visible"
            );
            Ok(result)
        };
    cx.dispatch_action(handle.into(), ShowJvmIntelligence);
    let empty = ready(cx)?;
    ensure!(
        empty.report.is_none() && empty.error.is_none(),
        "Unexpected initial result"
    );
    capture("01-open", cx)?;
    let class = root.join("application/target/classes/sample/BytecodeDemo.class");
    let source = root.join("application/src/main/java/sample/BytecodeDemo.java");
    let first = change(Drive::Open(class.clone()), cx)?;
    ensure!(
        report(&first)?.source.as_ref() == Some(&source),
        "Missing Java source"
    );
    capture("02-class", cx)?;
    let bytecode = section(&first, "Bytecode", cx)?;
    let line = report(&bytecode)?.sections[bytecode.section]
        .rows
        .iter()
        .position(|r| r.line == Some(57) && r.label.parse::<u32>().is_ok())
        .context("Missing line 57")?;
    change(Drive::Select(line), cx)?;
    capture("03-bytecode", cx)?;
    drive(Drive::Source, cx)?;
    wait_for(cx, 15, "mapped Java source", |cx| {
        let Some(item) = workspace.read(cx).active_item_as::<Editor>(cx) else {
            return Ok(None);
        };
        let editor = item.read(cx);
        let selection = editor.selections.newest_anchor();
        let multi = editor.buffer().read(cx);
        let (buffer, anchor) = multi
            .text_anchor_for_position(selection.start, cx)
            .context("Missing source")?;
        let text = buffer.read(cx);
        ensure!(
            text.file()
                .and_then(|f| f.as_local())
                .is_some_and(|f| f.abs_path(cx) == source)
                && anchor.to_point_utf16(text).row == 56,
            "Wrong source position"
        );
        Ok(Some(()))
    })?;
    capture("04-source", cx)?;
    cx.dispatch_action(handle.into(), ShowJvmIntelligence);
    let reverse = ready(cx)?;
    let code = &report(&reverse)?.sections[reverse.section];
    ensure!(
        code.title == "Bytecode"
            && reverse
                .selected
                .and_then(|id| code.rows.get(id))
                .and_then(|r| r.line)
                == Some(57),
        "Source did not restore bytecode at 57"
    );
    capture("05-reverse", cx)?;
    for (name, file) in [
        ("Methods", "06-methods"),
        ("Fields", "07-fields"),
        ("Signatures", "08-signatures"),
        ("Annotations", "09-annotations"),
        ("Constant pool", "10-constants"),
    ] {
        section(&reverse, name, cx)?;
        capture(file, cx)?;
    }
    let found = change(Drive::Search("ArrayList".into()), cx)?;
    ensure!(found.matches > 0, "Constant pool search failed");
    capture("11-search", cx)?;
    change(Drive::Open(class.with_file_name("ModernApi.class")), cx)?;
    let api = change(Drive::Release(Some(8)), cx)?;
    section(&api, "JDK API", cx)?;
    ensure!(
        report(&api)?.warnings.len() >= 2,
        "Missing API or class warning"
    );
    capture("12-compatibility", cx)?;
    for (file, title, name) in [
        ("sample.hprof", "Heap histogram", "13-heap"),
        ("threads.txt", "Thread states", "14-threads"),
        ("sample.jfr", "Recording events", "15-jfr"),
    ] {
        let opened = change(Drive::Open(root.join(file)), cx)?;
        section(&opened, title, cx)?;
        capture(name, cx)?;
        if file == "sample.jfr" {
            section(&opened, "GC and memory", cx)?;
            capture("16-gc", cx)?;
        }
    }
    let options = change(
        Drive::Check(17, "-Xms2g -Xmx512m -XX:+UseG1GC -XX:+UseSerialGC".into()),
        cx,
    )?;
    ensure!(
        report(&options)?.kind == Kind::Options && report(&options)?.warnings.len() >= 2,
        "Options did not expose conflicts"
    );
    capture("17-options", cx)?;
    let inactive = change(Drive::Runtime, cx)?;
    ensure!(inactive.report.is_none(), "Unexpected live data");
    capture("18-runtime", cx)?;
    let error = change(Drive::Open(root.join("truncated.class")), cx)?;
    ensure!(
        error.report.is_none() && error.error.is_some(),
        "Damaged class was presented as valid"
    );
    capture("19-invalid", cx)?;
    drive(Drive::Open(class), cx)?;
    let stopped = change(Drive::Cancel, cx)?;
    ensure!(stopped.report.is_none(), "Cancelled request was published");
    capture("20-cancel", cx)?;
    let started = Instant::now();
    let large = change(Drive::Synthetic(50000), cx)?;
    let open = started.elapsed();
    ensure!(large.matches == 50000, "Large result truncated");
    let started = Instant::now();
    let filtered = change(Drive::Search("instruction 43925".into()), cx)?;
    let search = started.elapsed();
    ensure!(
        filtered.visible == [43925] && filtered.selected == Some(43925),
        "Incorrect original row identity"
    );
    let frame = Instant::now();
    cx.update_window(handle.into(), |_, window, _| window.refresh())?;
    cx.run_until_parked();
    ensure!(
        cx.capture_screenshot(handle.into())?.width() > 0,
        "No JVM pixels"
    );
    let frame = frame.elapsed();
    capture("21-large", cx)?;
    let metrics = serde_json::json!({"rows":50000,"compact":filtered.compact,"open_us":open.as_micros(),"search_us":search.as_micros(),"refresh_and_readback_us":frame.as_micros()});
    fs::write(
        output.join("performance.json"),
        serde_json::to_vec_pretty(&metrics)?,
    )?;
    println!("JVM timings {metrics}");
    Ok(())
}
