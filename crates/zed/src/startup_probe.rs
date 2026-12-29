use std::{
    cell::{Cell, RefCell},
    env,
    io::{self, Write as _},
    mem::MaybeUninit,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::Duration,
};

use anyhow::{Context as _, Result, ensure};
use editor::{Editor, MultiBufferOffset, actions::MoveRight};
use futures::{FutureExt as _, channel::oneshot};
use gpui::{App, AppContext as _, AsyncApp, Focusable as _, UpdateGlobal as _, WindowOptions};
use nix::libc;
use project::{symbol_index::SymbolIndex, trusted_worktrees::TrustedWorktrees};
use release_channel::ReleaseChannel;
use serde_json::{Value, json};
use settings::SettingsStore;
use uuid::Uuid;
use workspace::{
    AppState, MultiWorkspace, OpenMode, ToggleWorktreeSecurity, Workspace,
    security_modal::SecurityModal,
};

use crate::{Args, STARTUP_TIME};

pub(super) struct Probe {
    root: PathBuf,
    source: PathBuf,
    settle: Duration,
}

pub(super) fn fail(error: anyhow::Error) -> ! {
    eprintln!("Startup probe failed: {error}");
    std::process::exit(1)
}

fn temporary(path: &Path) -> bool {
    path.starts_with("/private/tmp") || path.starts_with("/private/var/folders")
}

struct FirstDraw {
    collector: gpui::profiler::FrameTimingCollector,
    restore: bool,
    window: workspace::WindowOpenProbe,
}

impl FirstDraw {
    fn start(cx: &mut App) -> Self {
        let window = workspace::WindowOpenProbe::default();
        cx.set_global(window.clone());
        let restore = gpui::profiler::set_trace_enabled(true);
        Self {
            window,
            restore,
            collector: gpui::profiler::FrameTimingCollector::new(),
        }
    }

    fn finish(mut self, id: gpui::WindowId, observed: std::time::Instant) -> Result<Value> {
        let startup = *STARTUP_TIME.get().context("missing start")?;
        let timing = self.window.0.get().context("missing root construction")?;
        ensure!(timing.id == id, "unexpected foreground window");
        let draw = self
            .collector
            .collect_unseen()
            .into_iter()
            .find_map(|event| {
                if let gpui::profiler::FrameEvent::Draw(draw) = event
                    && draw.window_id == id
                {
                    Some(draw)
                } else {
                    None
                }
            })
            .context("first window did not draw")?;
        ensure!(
            [
                startup,
                timing.requested,
                timing.ready,
                timing.root,
                draw.draw_start,
                draw.draw_end,
                observed
            ]
            .is_sorted(),
            "out-of-order window measurements"
        );
        let elapsed = |at: std::time::Instant| at.duration_since(startup).as_secs_f64() * 1000.;
        let ms = |value: Duration| value.as_secs_f64() * 1000.;
        Ok(json!({
            "requested":elapsed(timing.requested),
            "scheduled":timing.scheduled.map(elapsed),
            "ready":elapsed(timing.ready),
            "root":elapsed(timing.root),
            "draw_start":elapsed(draw.draw_start),
            "draw_end":elapsed(draw.draw_end),
            "observed":elapsed(observed),
            "layout_request":ms(draw.phases.request_layout),
            "prepaint":ms(draw.phases.prepaint),
            "paint":ms(draw.phases.paint)
        }))
    }
}

impl Drop for FirstDraw {
    fn drop(&mut self) {
        if self.restore {
            gpui::profiler::set_trace_enabled(false);
        }
    }
}

impl Probe {
    pub(super) fn from_args(args: &Args) -> Result<Option<Self>> {
        let Some(settle_ms) = args.startup_probe else {
            return Ok(None);
        };
        ensure!(
            !cfg!(debug_assertions)
                && *release_channel::RELEASE_CHANNEL == ReleaseChannel::Dev
                && env::var_os("ZED_DEVELOPMENT_USE_KEYCHAIN").is_none()
                && !*zed_env_vars::ZED_STATELESS,
            "expected a release build of the dev channel without a keychain or stateless override"
        );
        ensure!(
            args.askpass.is_none()
                && args.crash_handler.is_none()
                && !args.printenv
                && !args.dump_all_actions
                && !args.system_specs
                && settle_ms <= 60_000,
            "incompatible startup arguments"
        );
        let home = paths::home_dir();
        let data = home.join("data");
        ensure!(
            home.parent() == Some(Path::new("/private/tmp"))
                && home
                    .file_name()
                    .is_some_and(|name| name.as_encoded_bytes().starts_with(b"luma-native-"))
                && home.canonicalize()? == *home
                && env::var_os("CFFIXED_USER_HOME").as_deref() == Some(home.as_os_str())
                && env::temp_dir() == home.join("tmp")
                && args.user_data_dir.as_deref().map(Path::new) == Some(data.as_path())
                && data.canonicalize()? == data
                && data.read_dir()?.next().is_none(),
            "run through script/native-startup-probe.mjs with a fresh private home"
        );
        let [root, source] = args.paths_or_urls.as_slice() else {
            anyhow::bail!("expected an isolated project root and source file");
        };
        let root = PathBuf::from(root);
        let source = PathBuf::from(source);
        ensure!(
            temporary(&root)
                && root.is_dir()
                && !home.starts_with(&root)
                && !root.starts_with(home)
                && root.canonicalize()? == root
                && source.starts_with(&root)
                && source.is_file()
                && source.canonicalize()? == source,
            "expected a temporary source tree without symlinks"
        );
        mark("preflight")?;
        Ok(Some(Self {
            root,
            source,
            settle: Duration::from_millis(settle_ms),
        }))
    }

    pub(super) fn open(self, state: Arc<AppState>, cx: &mut App) {
        cx.spawn(async move |cx| {
            if let Err(error) = self.measure(state, cx).await {
                fail(error);
            }
            cx.update(|cx| cx.quit());
        })
        .detach();
    }

    async fn measure(self, state: Arc<AppState>, cx: &mut AsyncApp) -> Result<()> {
        ensure!(
            !state.client.telemetry().metrics_enabled()
                && !state.client.telemetry().diagnostics_enabled(),
            "telemetry must be disabled"
        );
        mark("desktop_initialized")?;
        cx.update(|cx| {
            ensure!(
                cx.graphical_environment().is_none(),
                "expected headless startup"
            );
            // Git metadata is deliberately absent from the isolated fixture.
            // Include deeply nested files just as the normal repository scan does.
            SettingsStore::update_global(cx, |store, cx| {
                store
                    .set_user_settings(r#"{"file_scan_depth":0}"#, cx)
                    .result()
            })?;
            Ok::<_, anyhow::Error>(())
        })?;
        let observed = Rc::new(RefCell::new(None));
        let _observer = cx.update(|cx| {
            let observed = observed.clone();
            cx.observe_new::<SymbolIndex>(move |_, _, cx| {
                observed.replace(Some(cx.entity()));
            })
        });

        // GPUI's open_window_sync draws its initial scene before delivering the
        // MultiWorkspace creation effect. Hidden windows do not promise a display tick.
        let drawn = Rc::new(Cell::new(None));
        let _first_scene = cx.update(|cx| {
            let drawn = drawn.clone();
            cx.observe_new::<MultiWorkspace>(move |_, window, _| {
                if let Some(window) = window
                    && drawn.get().is_none()
                {
                    drawn.set(Some((
                        window.window_handle().window_id(),
                        std::time::Instant::now(),
                    )));
                    if let Err(error) = mark("first_scene") {
                        fail(error);
                    }
                }
            })
        });
        let (sender, prompt) = oneshot::channel();
        let sender = Cell::new(Some(sender));
        let _security = cx.update(|cx| {
            cx.observe_new::<SecurityModal>(move |_, _, _| {
                if let Some(sender) = sender.take()
                    && sender.send(()).is_err()
                {
                    log::error!("startup probe no longer waiting for restricted mode");
                }
            })
        });

        // open_paths also activates its returned window. Add with no target
        // constructs the same local project without ever ordering the window front.
        let verification = env::var("LUMA_VERIFY_STARTUP").ok();
        // The dev channel normally enables the profiler. Exercise both initial
        // states explicitly in the isolated process, then restore the channel setting.
        let reset = match verification.as_deref() {
            Some("plain") => gpui::profiler::set_trace_enabled(false).then_some(true),
            Some("traced") => gpui::profiler::set_trace_enabled(true).then_some(false),
            Some(_) => anyhow::bail!("Invalid profiler verification mode"),
            None => None,
        };
        let prior = gpui::profiler::trace_enabled();
        let first_draw = cx.update(FirstDraw::start);
        let opened = cx
            .update(|cx| {
                Workspace::new_local(
                    vec![self.root.clone(), self.source.clone()],
                    state,
                    None,
                    Some(Default::default()),
                    None,
                    OpenMode::Add,
                    cx,
                )
            })
            .await
            .context("could not open the local workspace")?;
        let (id, observed_at) = drawn.get().context("missing initial workspace scene")?;
        ensure!(
            id == gpui::AnyWindowHandle::from(opened.window).window_id(),
            "mismatched initial window"
        );
        let window_timing = first_draw.finish(id, observed_at)?;
        ensure!(
            gpui::profiler::trace_enabled() == prior,
            "Profiler setting changed"
        );
        if let Some(enabled) = reset {
            gpui::profiler::set_trace_enabled(enabled);
        }
        for item in opened.opened_items.into_iter().flatten() {
            item.context("could not open the requested document")?;
        }
        mark("document_opened")?;
        let workspace = opened.workspace;
        let window = opened.window.into();
        let project = workspace.read_with(cx, |workspace, _| workspace.project().clone());
        let restricted = |cx: &App| {
            TrustedWorktrees::has_restricted_worktrees(&project.read(cx).worktree_store(), cx)
        };
        ensure!(
            cx.update(|cx| restricted(cx)),
            "expected a restricted worktree"
        );
        futures::select_biased! {
            result = prompt.fuse() => result.context("missing worktree security prompt")?,
            _ = cx.background_executor().timer(Duration::from_secs(10)).fuse() => {
                anyhow::bail!("timed out waiting for the worktree security prompt");
            }
        }
        cx.update_window(window, |_, window, cx| -> Result<()> {
            let modal = workspace
                .read(cx)
                .active_modal::<SecurityModal>(cx)
                .context("expected the worktree security prompt")?;
            window.draw(cx).clear(cx);
            let handle = modal.focus_handle(cx);
            ensure!(handle.is_rendered(window), "security prompt did not render");
            handle.dispatch_action(&ToggleWorktreeSecurity, window, cx);
            Ok(())
        })??;

        cx.update_window(window, |_, window, cx| -> Result<()> {
            ensure!(
                restricted(cx)
                    && !window.has_active_prompt()
                    && !workspace
                        .update(cx, |workspace, cx| workspace.has_active_modal(window, cx)),
                "restricted mode was not applied"
            );
            let item = workspace
                .read(cx)
                .active_item(cx)
                .context("no active item")?;
            let path = item.project_path(cx).context("missing project path")?;
            let project = project.read(cx);
            ensure!(
                project.absolute_path(&path, cx).as_deref() == Some(self.source.as_path())
                    && project
                        .worktree_for_id(path.worktree_id, cx)
                        .is_some_and(
                            |root| root.read(cx).abs_path().as_ref() == self.root.as_path()
                        ),
                "the active document is not in the requested project"
            );
            let editor = workspace
                .read(cx)
                .active_item_as::<Editor>(cx)
                .context("the active item is not an editor")?;
            ensure!(!editor.read(cx).read_only(cx), "the editor is read only");
            let handle = editor.focus_handle(cx);
            handle.focus(window, cx);
            window.draw(cx).clear(cx);
            ensure!(
                handle.is_rendered(window) && handle.is_focused(window),
                "editor did not take GPUI focus"
            );
            let cursor = |cx: &mut App| {
                editor.update(cx, |editor, cx| {
                    editor
                        .selections
                        .newest::<MultiBufferOffset>(&editor.display_snapshot(cx))
                        .head()
                })
            };
            let before = cursor(cx);
            handle.dispatch_action(&MoveRight, window, cx);
            ensure!(cursor(cx) > before, "editor did not respond to MoveRight");
            window.draw(cx).clear(cx);
            Ok(())
        })??;
        mark("editor_ready")?;
        cx.update(check_hidden)?;

        // This observation follows the editor check. A scan that completed
        // earlier is already ready, so this is only an upper bound.
        project
            .read_with(cx, |project, cx| project.wait_for_initial_scan(cx))
            .await;
        mark("scan_observed")?;
        let index = observed.take().context("missing workspace symbol index")?;
        let progress = loop {
            let progress = index.read_with(cx, |index, _| index.progress());
            if !progress.building {
                break progress;
            }
            cx.background_executor()
                .timer(Duration::from_millis(10))
                .await;
        };
        mark("index_complete")?;
        cx.background_executor().timer(self.settle).await;
        mark("settled")?;
        cx.update(check_hidden)?;
        let files = project.read_with(cx, |project, cx| {
            project
                .visible_worktrees(cx)
                .map(|tree| tree.read(cx).visible_file_count())
                .sum::<usize>()
        });
        ensure!(files > 0, "no project files were scanned");
        let interaction = if verification.is_some() {
            Some(check_interaction(window, &workspace, index.clone(), cx).await?)
        } else {
            None
        };
        let storage = index.read_with(cx, |index, _| index.snapshot().posting_stats());
        report(json!({
            "ok": true,
            "window_timing": window_timing,
            "trace_initially_enabled": prior,
            "interaction": interaction,
            "visible_files": files,
            "indexed_files": progress.parsed + progress.reused,
            "index_layout": {
                "names": storage.names,
                "singletons": storage.singletons,
                "wide_tables": storage.wide_tables,
                "postings_bytes": storage.bytes,
                "previous_bytes": storage.names * size_of::<usize>()
                    + progress.declarations * size_of::<(u32, u32)>(),
            },
            "skipped": progress.skipped,
            "declarations": progress.declarations,
            "restricted": true,
            "hidden": true,
        }))
    }
}

// Keep editing, navigation and the extra frames after the settled sample. The
// disabled-by-default probe never writes changes to its read-only source tree.
async fn check_interaction(
    window: gpui::AnyWindowHandle,
    workspace: &gpui::Entity<Workspace>,
    index: gpui::Entity<SymbolIndex>,
    cx: &mut AsyncApp,
) -> Result<Value> {
    use project::symbol_index::{SymbolQuery, can_navigate};
    use std::{sync::atomic::AtomicBool, time::Instant};

    let elapsed = |start: Instant, end: Instant| end.duration_since(start).as_secs_f64() * 1000.;
    let editor = workspace
        .read_with(cx, |workspace, cx| workspace.active_item_as::<Editor>(cx))
        .context("Expected the original editor")?;
    let selection = |cx: &mut AsyncApp| {
        editor.update(cx, |editor, cx| {
            let selection = editor
                .selections
                .newest::<MultiBufferOffset>(&editor.display_snapshot(cx));
            selection.start.0..selection.end.0
        })
    };
    let before = editor.read_with(cx, |editor, cx| editor.text(cx));
    let original = selection(cx);
    ensure!(original.is_empty(), "Expected a single caret");
    let offset = original.start;
    let (input, handled, drawn, cleared) = cx.update_window(window, |_, window, cx| {
        let input = Instant::now();
        editor.update(cx, |editor, cx| editor.handle_input("x", window, cx));
        let handled = Instant::now();
        let frame = window.draw(cx);
        let drawn = Instant::now();
        frame.clear(cx);
        (input, handled, drawn, Instant::now())
    })?;
    let flushed = Instant::now();
    let changed = editor.read_with(cx, |editor, cx| editor.text(cx));
    ensure!(
        changed.get(..offset) == before.get(..offset)
            && changed.get(offset..offset + 1) == Some("x")
            && changed.get(offset + 1..) == before.get(offset..)
            && selection(cx) == (offset + 1..offset + 1),
        "Text input or caret mismatch"
    );
    let undo = Instant::now();
    let undone = cx.update_window(window, |_, window, cx| {
        editor
            .focus_handle(cx)
            .dispatch_action(&editor::actions::Undo, window, cx);
        window.draw(cx).clear(cx);
        Instant::now()
    })?;
    let undo_flushed = Instant::now();
    ensure!(
        editor.read_with(cx, |editor, cx| editor.text(cx)) == before && selection(cx) == original,
        "Undo changed the source or caret"
    );
    drop((before, changed));
    cx.update(check_hidden)?;
    let project = workspace.read_with(cx, |workspace, _| workspace.project().clone());
    let started = Instant::now();
    let snapshot = index.read_with(cx, |index, _| index.snapshot());
    let captured = Instant::now();
    let (matching, matched, symbol) = cx
        .background_spawn(async move {
            let matching = Instant::now();
            let symbol = snapshot
                .search(
                    SymbolQuery {
                        text: "ProjectPanel",
                        types: true,
                        members: false,
                        include_ignored: false,
                        limit: 5,
                        excluded: &Default::default(),
                    },
                    &AtomicBool::new(false),
                )
                .into_iter()
                .next()
                .map(|item| item.symbol);
            (matching, Instant::now(), symbol)
        })
        .await;
    let queried = Instant::now();
    let symbol = symbol.context("Missing indexed class")?;
    ensure!(
        symbol.name.as_str() == "ProjectPanel"
            && symbol.path.path.as_unix_str() == "crates/project_panel/src/project_panel.rs",
        "Unexpected first symbol result"
    );
    let path = symbol.path.clone();
    let buffer = project
        .update(cx, |owner, cx| {
            ensure!(
                can_navigate(owner, &path, false, cx) && owner.get_open_buffer(&path, cx).is_none(),
                "Expected an unopened navigable file"
            );
            anyhow::Ok(owner.open_buffer(path.clone(), cx))
        })?
        .await?;
    let opened = Instant::now();
    let destination = index
        .update(cx, |index, cx| {
            index.resolve_in_buffer(symbol, buffer.clone(), false, cx)
        })
        .await?
        .context("Stale symbol")?;
    let resolved = Instant::now();
    let (activated, selected, redrawn, checked) =
        cx.update_window(window, |_, window, cx| -> Result<_> {
            let range = destination.current_range(cx).context("Target changed")?;
            let snapshot = buffer.read(cx).as_text_snapshot();
            let points = snapshot.offset_to_point(range.start)..snapshot.offset_to_point(range.end);
            let editor = workspace.update(cx, |workspace, cx| {
                workspace.open_project_item::<Editor>(
                    None,
                    buffer.clone(),
                    true,
                    true,
                    true,
                    false,
                    window,
                    cx,
                )
            });
            let activated = Instant::now();
            editor.update(cx, |editor, cx| {
                editor.go_to_singleton_buffer_range(points, window, cx)
            });
            let selected = Instant::now();
            window.draw(cx).clear(cx);
            let redrawn = Instant::now();
            let selection = editor.update(cx, |editor, cx| {
                editor
                    .selections
                    .newest::<MultiBufferOffset>(&editor.display_snapshot(cx))
            });
            ensure!(
                workspace.read(cx).active_item_as::<Editor>(cx) == Some(editor.clone())
                    && selection.start.0 == range.start
                    && selection.end.0 == range.end
                    && editor.read(cx).text(cx).get(range) == Some("ProjectPanel"),
                "Wrong jump location"
            );
            Ok((activated, selected, redrawn, Instant::now()))
        })??;
    let finished = Instant::now();
    cx.update(check_hidden)?;
    Ok(json!({
        "input_draw_ms": elapsed(input, cleared),
        "undo": true,
        "unopened_top_result": true,
        "index_reused": destination.reused_index,
        "lookup_ms": elapsed(started, queried),
        "lookup_to_draw_ms": elapsed(started, finished),
        "phases_ms": {
            "handle_input": elapsed(input, handled),
            "input_frame": elapsed(handled, drawn),
            "input_clear": elapsed(drawn, cleared),
            "input_flush": elapsed(cleared, flushed),
            "input_check": elapsed(flushed, undo),
            "undo_draw": elapsed(undo, undone),
            "undo_flush": elapsed(undone, undo_flushed),
            "lookup_snapshot": elapsed(started, captured),
            "lookup_queue": elapsed(captured, matching),
            "lookup_match": elapsed(matching, matched),
            "lookup_return": elapsed(matched, queried),
            "target_open": elapsed(queried, opened),
            "syntax": destination.syntax_wait.as_secs_f64() * 1000.,
            "resolve": (resolved - opened - destination.syntax_wait).as_secs_f64() * 1000.,
            "activate": elapsed(resolved, activated),
            "select": elapsed(activated, selected),
            "redraw": elapsed(selected, redrawn),
            "jump_check": elapsed(redrawn, checked),
            "jump_flush": elapsed(checked, finished)
        }
    }))
}

pub(super) fn check_paths() -> Result<()> {
    for directory in [
        paths::data_dir(),
        paths::config_dir(),
        paths::database_dir(),
        paths::state_dir(),
        paths::logs_dir(),
        paths::temp_dir(),
        &env::temp_dir(),
    ] {
        ensure!(
            directory.starts_with(paths::home_dir()),
            "path outside the isolated profile"
        );
        std::fs::create_dir_all(directory)?;
        ensure!(
            directory.canonicalize()? == *directory,
            "profile contains a symlink"
        );
    }
    Ok(())
}

pub(super) fn hidden_window_options(display: Option<Uuid>, cx: &mut App) -> WindowOptions {
    WindowOptions {
        show: false,
        focus: false,
        tabbing_identifier: None,
        ..crate::build_window_options(display, cx)
    }
}

fn check_hidden(cx: &mut App) -> Result<()> {
    // GPUI visibility alone also returns false for occluded windows. Assert
    // AppKit's isVisible flag from the native diagnostics as a separate check.
    let state = cx.debug_state();
    ensure!(
        cx.windows().len() == 1
            && state
                .pointer("/platform/app_is_active")
                .and_then(Value::as_bool)
                == Some(false)
            && state
                .pointer("/windows/0/platform/is_visible")
                .and_then(Value::as_bool)
                == Some(false)
            && state
                .pointer("/windows/0/platform/is_key_window")
                .and_then(Value::as_bool)
                == Some(false),
        "the probe must stay hidden and inactive"
    );
    Ok(())
}

fn mark(phase: &str) -> Result<()> {
    let elapsed = STARTUP_TIME
        .get()
        .context("missing startup time")?
        .elapsed();
    let mut task = MaybeUninit::<libc::proc_taskinfo>::uninit();
    let mut usage = MaybeUninit::<libc::rusage>::uninit();
    let size = i32::try_from(size_of::<libc::proc_taskinfo>())?;
    // SAFETY: each buffer matches the requested Darwin structure. Both
    // calls operate on this process and are checked before reading the data.
    let (resident, peak) = unsafe {
        let bytes = libc::proc_pidinfo(
            libc::getpid(),
            libc::PROC_PIDTASKINFO,
            0,
            task.as_mut_ptr().cast(),
            size,
        );
        ensure!(
            bytes == size && libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) == 0,
            "could not sample this process's memory"
        );
        (
            task.assume_init().pti_resident_size,
            usage.assume_init().ru_maxrss,
        )
    };
    ensure!(resident > 0 && peak > 0, "empty memory sample");
    report(json!({
        "phase": phase,
        "main_ms": elapsed.as_secs_f64() * 1000.0,
        "rss_bytes": resident,
        "peak_rss_bytes": peak,
    }))
}

fn report(value: Value) -> Result<()> {
    let mut output = io::stdout().lock();
    writeln!(output, "LUMA_STARTUP {value}")?;
    output.flush()?;
    Ok(())
}
