use super::*;
use anyhow::ensure;
use editor::{
    Editor,
    actions::ShowLocalHistory,
    local_history::{self, HistorySnapshot},
};
use project::{
    ProjectPath,
    local_history::HistorySource,
    trusted_worktrees::{self, PathTrust, TrustedWorktrees},
};
use serde_json::json;
use std::{env, fs};
use theme::ActiveTheme as _;

const STOCK: &str = "src/inventory.rs";
const ARCHIVE: &str = "src/archive/quote.rs";
const FIRST: &str = "pub fn available(stock: u32) -> u32 {\n    stock\n}\n";
const SECOND: &str =
    "pub fn available(stock: u32, reserved: u32) -> u32 {\n    stock - reserved\n}\n";
const LAST: &str =
    "pub fn available(stock: u32, reserved: u32) -> u32 {\n    stock.saturating_sub(reserved)\n}\n";
const PRICE: &str = "pub fn total(units: u32, rate: u32) -> u32 {\n    units * rate\n}\n";

pub(super) fn run_isolated(output: &Path) -> Result<()> {
    ensure!(
        output.is_absolute()
            && !output
                .components()
                .any(|component| component == std::path::Component::ParentDir)
            && ["light", "dark", "compact", "short"]
                .iter()
                .any(|name| output.ends_with(name)),
        "Expected an absolute local history screenshot directory"
    );
    fs::create_dir_all(output)?;
    let sandbox = tempfile::Builder::new()
        .prefix("luma-history-window-")
        .tempdir()?;
    let home = sandbox.path().canonicalize()?;
    let root = home.join("warehouse");
    fs::create_dir_all(root.join("src/archive"))?;
    fs::write(root.join(STOCK), FIRST)?;
    fs::write(root.join(ARCHIVE), PRICE)?;
    if env::var_os("LUMA_PASTE_HISTORY_VISUAL").is_some() {
        let rows = (1..=480)
            .map(|row| format!("    Package::new({row}, \"入库记录\"),\n"))
            .collect::<String>();
        fs::write(
            root.join("src/packages.rs"),
            format!("let packages = [\n{rows}];\n"),
        )?;
    }
    // SAFETY: main selects one fixture before initializing the GPUI threads.
    unsafe {
        env::set_var("HOME", &home);
        env::set_var("CFFIXED_USER_HOME", &home);
        env::set_var("XDG_CONFIG_HOME", home.join(".config"));
        env::set_var("GIT_CONFIG_GLOBAL", "/dev/null");
        env::set_var("GIT_CONFIG_NOSYSTEM", "1");
    }
    ensure!(
        paths::settings_file().starts_with(&home)
            && paths::data_dir().starts_with(&home)
            && !paths::data_dir().starts_with(&root),
        "History must be outside the fixture"
    );
    ui::i18n::init(
        if output.parent().is_some_and(|parent| parent.ends_with("en")) {
            ui::i18n::Locale::English
        } else {
            ui::i18n::Locale::SimplifiedChinese
        },
    );
    run_visual_tests(root, false)
}

fn location(
    project: &Entity<Project>,
    root: &Path,
    name: &str,
    cx: &VisualTestAppContext,
) -> Result<ProjectPath> {
    spring::wait_for(cx, 10, "history worktree entry", |cx| {
        let project = project.read(cx);
        Ok(project
            .find_project_path(root.join(name), cx)
            .filter(|path| project.entry_for_path(path, cx).is_some()))
    })
}

fn trusted(
    root: &Path,
    app: &Arc<AppState>,
    cx: &mut VisualTestAppContext,
) -> Result<Entity<Project>> {
    let project = create_project_with_worktree(root, app, cx)?;
    let path = location(&project, root, STOCK, cx)?;
    cx.update(|cx| {
        let store = project.read(cx).worktree_store();
        trusted_worktrees::track_worktree_trust(store.clone(), None, None, None, cx);
        let trust = TrustedWorktrees::try_get_global(cx).context("Missing trust store")?;
        trust.update(cx, |trust, cx| {
            trust.trust(
                &store,
                [PathTrust::Worktree(path.worktree_id)]
                    .into_iter()
                    .collect(),
                cx,
            )
        });
        anyhow::Ok(())
    })?;
    cx.run_until_parked();
    Ok(project)
}

fn seed(root: &Path, app: &Arc<AppState>, cx: &mut VisualTestAppContext) -> Result<()> {
    let project = trusted(root, app, cx)?;
    let archived = location(&project, root, ARCHIVE, cx)?;
    let id = project
        .read_with(cx, |project, cx| {
            project.entry_for_path(&archived, cx).map(|entry| entry.id)
        })
        .context("Missing file to delete")?;
    cx.background_executor.allow_parking();
    let open = project.update(cx, |project, cx| {
        project.open_local_buffer(root.join(STOCK), cx)
    });
    let buffer = cx.foreground_executor.block_test(open)?;
    for text in [SECOND, LAST] {
        buffer.update(cx, |buffer, cx| buffer.set_text(text, cx));
        let save = project.update(cx, |project, cx| project.save_buffer(buffer.clone(), cx));
        cx.foreground_executor.block_test(save)?;
        ensure!(
            fs::read_to_string(root.join(STOCK))? == text,
            "Save did not complete"
        );
    }
    let remove = project
        .update(cx, |project, cx| project.delete_entry(id, cx))
        .context("Missing deletion")?;
    cx.foreground_executor.block_test(remove)?;
    ensure!(!root.join(ARCHIVE).try_exists()?, "File still present");
    cx.background_executor.forbid_parking();
    Ok(())
}

struct Scene<'a> {
    handle: WindowHandle<MultiWorkspace>,
    workspace: Entity<Workspace>,
    root: &'a Path,
    output: &'a Path,
}

impl Scene<'_> {
    fn wait(
        &self,
        label: &str,
        cx: &mut VisualTestAppContext,
        ready: impl Fn(&HistorySnapshot) -> bool,
    ) -> Result<HistorySnapshot> {
        let view = spring::wait_for(cx, 12, label, |cx| {
            let Some(view) = local_history::snapshot(self.workspace.read(cx), cx) else {
                return Ok(None);
            };
            if let Some(message) = view.error {
                anyhow::bail!("{label}: {message}");
            }
            Ok(ready(&view).then_some(view))
        })?;
        ensure!(
            cx.update_window(self.handle.into(), |_, window, _| view
                .focus
                .is_focused(window))?,
            "Lost focus during {label}"
        );
        Ok(view)
    }

    fn press(&self, keys: &str, cx: &mut VisualTestAppContext) {
        cx.simulate_keystrokes(self.handle.into(), keys);
        cx.run_until_parked();
    }

    fn capture(&self, name: &str, cx: &mut VisualTestAppContext) -> Result<()> {
        cx.update_window(self.handle.into(), |_, window, _| {
            ensure!(!window.is_window_active(), "History window activated");
            window.refresh();
            anyhow::Ok(())
        })??;
        cx.run_until_parked();
        let mut stage = tempfile::NamedTempFile::new_in(self.output)?;
        cx.capture_screenshot(self.handle.into())?
            .write_to(&mut stage, image::ImageFormat::Png)?;
        stage.persist_noclobber(self.output.join(format!("{name}.png")))?;
        println!("Captured {name} active=false");
        Ok(())
    }

    fn confirm(&self, name: &str, cx: &mut VisualTestAppContext) -> Result<()> {
        self.press("r", cx);
        spring::wait_for(cx, 10, "restore confirmation", |cx| {
            Ok(local_history::confirmation_ready(self.workspace.read(cx), cx)?.then_some(()))
        })?;
        self.capture(name, cx)
    }

    fn apply(&self, name: &str, cx: &mut VisualTestAppContext) -> Result<()> {
        self.press("cmd-enter", cx);
        let view = self.wait(name, cx, |view| view.ready && view.receipt)?;
        ensure!(
            view.source == Some(HistorySource::Restore) && !view.conflict,
            "Missing the exact undo action after {name}"
        );
        self.capture(name, cx)
    }

    fn history(&self, editor: bool, cx: &mut VisualTestAppContext) -> Result<()> {
        cx.dispatch_action(self.handle.into(), ShowLocalHistory);
        let view = self.wait("scoped history", cx, |view| view.ready)?;
        if editor {
            ensure!(
                view.entries == 2
                    && view.scope.path.as_unix_str() == STOCK
                    && view.source == Some(HistorySource::Save)
                    && view.index == 0
                    && view.files == 1
                    && view.selected_path.as_deref() == Some(STOCK),
                "Incorrect file history scope"
            );
        } else {
            ensure!(
                view.entries == 1
                    && view.scope.path.as_unix_str() == "src/archive"
                    && view.source == Some(HistorySource::Delete)
                    && view.files == 1
                    && view.selected_path.as_deref() == Some(ARCHIVE),
                "Incorrect directory history scope"
            );
        }
        Ok(())
    }

    fn paste_history(&self, cx: &mut VisualTestAppContext) -> Result<()> {
        let project = self
            .workspace
            .read_with(cx, |workspace, _| workspace.project().clone());
        let open = |name: &str, cx: &mut VisualTestAppContext| -> Result<Entity<Editor>> {
            let path = location(&project, self.root, name, cx)?;
            let open = cx.update_window(self.handle.into(), |_, window, cx| {
                self.workspace.update(cx, |workspace, cx| {
                    workspace.open_path(path, None, true, window, cx)
                })
            })?;
            cx.background_executor.allow_parking();
            let result = cx.foreground_executor.block_test(open);
            cx.background_executor.forbid_parking();
            let editor = result?
                .downcast::<Editor>()
                .context("Expected a source editor")?;
            cx.update_window(self.handle.into(), |_, window, cx| {
                window.focus(&editor.focus_handle(cx), cx)
            })?;
            cx.run_until_parked();
            Ok(editor)
        };
        let count = |cx: &VisualTestAppContext| {
            self.workspace.read_with(cx, |workspace, cx| {
                workspace.paste_history().read(cx).items(cx).count()
            })
        };
        let file = open(STOCK, cx)?;
        ensure!(count(cx) == 0);
        self.press("cmd-shift-v", cx);
        self.capture("01-empty", cx)?;
        self.press("escape cmd-a cmd-c", cx);
        ensure!(count(cx) == 1, "copy");
        open(ARCHIVE, cx)?;
        self.press("cmd-a cmd-c", cx);
        ensure!(count(cx) == 2, "second copy");
        open("src/packages.rs", cx)?;
        self.press("cmd-a cmd-c", cx);
        ensure!(count(cx) == 3, "long copy");
        open(STOCK, cx)?;
        self.press("cmd-a cmd-c", cx);
        ensure!(count(cx) == 3, "duplicate");
        self.press("cmd-shift-v", cx);
        self.capture("02-history", cx)?;
        self.press("down", cx);
        self.capture("03-long", cx)?;
        self.press("delete", cx);
        ensure!(count(cx) == 2, "remove");
        self.press("cmd-f q u o t e", cx);
        self.capture("04-filter", cx)?;
        self.press("enter", cx);
        ensure!(
            file.read_with(cx, |editor, cx| editor.text(cx) == PRICE),
            "Paste result"
        );
        self.capture("05-paste", cx)?;
        self.press("cmd-z", cx);
        ensure!(
            file.read_with(cx, |editor, cx| editor.text(cx) == FIRST),
            "Undo result"
        );
        self.press("cmd-a cmd-shift-v shift-down", cx);
        self.capture("06-combine", cx)?;
        self.press("alt-enter", cx);
        ensure!(
            file.read_with(cx, |editor, cx| editor.text(cx)
                == format!("{PRICE}\n{FIRST}")),
            "Combined result"
        );
        self.capture("07-plain", cx)?;
        self.press("cmd-z", cx);
        ensure!(
            file.read_with(cx, |editor, cx| editor.text(cx) == FIRST),
            "Combined undo"
        );
        self.press("cmd-shift-v", cx);
        cx.update(|cx| {
            let project = project.read(cx);
            let store = project.worktree_store().downgrade();
            let paths = project
                .visible_worktrees(cx)
                .map(|tree| PathTrust::Worktree(tree.read(cx).id()))
                .collect();
            TrustedWorktrees::try_get_global(cx)
                .context("trust")?
                .update(cx, |trust, cx| {
                    trust.restrict(store, paths, cx);
                });
            anyhow::Ok(())
        })?;
        cx.run_until_parked();
        ensure!(count(cx) == 0, "Restriction clears history");
        self.capture("08-restricted", cx)?;
        ensure!(fs::read_to_string(self.root.join(STOCK))? == FIRST);
        Ok(())
    }

    fn run(&self, panel: &Entity<ProjectPanel>, cx: &mut VisualTestAppContext) -> Result<()> {
        let project = self
            .workspace
            .read_with(cx, |workspace, _| workspace.project().clone());
        let directory = location(&project, self.root, "src/archive", cx)?;
        cx.update_window(self.handle.into(), |_, window, cx| {
            panel.update(cx, |panel, cx| {
                panel.select_path_for_test(directory, cx);
                cx.notify();
            });
            window.focus(&panel.focus_handle(cx), cx);
        })?;
        cx.run_until_parked();
        self.capture("01-directory", cx)?;
        ensure!(
            self.workspace
                .read_with(cx, |workspace, cx| workspace.active_item(cx).is_none()),
            "Expected no editor"
        );
        self.history(false, cx)?;
        self.capture("02-deleted", cx)?;
        self.press("enter enter", cx);
        self.capture("03-deleted-preview", cx)?;
        self.confirm("04-restore", cx)?;
        ensure!(
            !self.root.join(ARCHIVE).try_exists()?,
            "Preview wrote a file"
        );
        self.apply("05-restored", cx)?;
        ensure!(
            fs::read_to_string(self.root.join(ARCHIVE))? == PRICE,
            "Wrong contents"
        );
        self.confirm("06-undo", cx)?;
        self.apply("07-undone", cx)?;
        ensure!(
            !self.root.join(ARCHIVE).try_exists()?,
            "Expected inverse deletion"
        );
        self.press("escape", cx);
        ensure!(
            cx.update_window(self.handle.into(), |_, window, cx| panel
                .focus_handle(cx)
                .is_focused(window))?,
            "History did not return focus to Project"
        );
        let location = location(&project, self.root, STOCK, cx)?;
        let open = cx.update_window(self.handle.into(), |_, window, cx| {
            self.workspace.update(cx, |workspace, cx| {
                workspace.open_path(location, None, true, window, cx)
            })
        })?;
        cx.background_executor.allow_parking();
        let editor = cx
            .foreground_executor
            .block_test(open)?
            .downcast::<Editor>()
            .context("Missing inventory editor")?;
        cx.background_executor.forbid_parking();
        cx.update_window(self.handle.into(), |_, window, cx| {
            window.focus(&editor.focus_handle(cx), cx)
        })?;
        cx.run_until_parked();
        self.history(true, cx)?;
        self.capture("08-file", cx)?;
        self.press("down", cx);
        self.wait("earliest version", cx, |view| {
            view.ready && view.index == 1 && !view.conflict
        })?;
        self.press("enter", cx);
        self.capture("09-earlier", cx)?;
        self.confirm("10-review", cx)?;
        self.press("escape", cx);
        ensure!(
            fs::read_to_string(self.root.join(STOCK))? == LAST,
            "Cancel wrote a file"
        );
        self.confirm("11-confirm", cx)?;
        self.apply("12-file-restored", cx)?;
        let check = |text: &str, cx: &VisualTestAppContext| -> Result<()> {
            ensure!(
                fs::read_to_string(self.root.join(STOCK))? == text
                    && editor.read_with(cx, |editor, cx| editor.text(cx) == text
                        && editor
                            .active_buffer(cx)
                            .is_some_and(|buffer| !buffer.read(cx).is_dirty())),
                "Saved revision and active document diverged"
            );
            Ok(())
        };
        check(FIRST, cx)?;
        self.confirm("13-file-undo", cx)?;
        self.apply("14-file-undone", cx)?;
        check(LAST, cx)?;
        self.press("escape", cx);
        ensure!(
            cx.update_window(self.handle.into(), |_, window, cx| editor
                .focus_handle(cx)
                .is_focused(window))?,
            "History did not return focus to the editor"
        );
        self.press("alt-shift-c", cx);
        let view = self.wait("recent changes", cx, |view| view.ready)?;
        ensure!(
            view.scope.path.is_empty() && view.entries == 7,
            "Expected exactly seven worktree operations, got {}",
            view.entries
        );
        self.capture("15-recent", cx)?;
        for (query, count, frame) in [
            ("quote", 3, "15a-path"),
            ("units", 2, "15b-content"),
            ("unmatched", 0, "15c-empty"),
        ] {
            self.press("cmd-f", cx);
            ensure!(
                cx.update_window(self.handle.into(), |_, window, cx| {
                    local_history::snapshot(self.workspace.read(cx), cx)
                        .is_some_and(|view| view.filter_focus.is_focused(window))
                })?,
                "History filter did not take focus"
            );
            cx.simulate_input(self.handle.into(), query);
            self.press("enter", cx);
            let row = self.wait("filtered timeline", cx, |view| {
                !view.filtering && (view.ready || view.empty) && view.query == query
            })?;
            ensure!(
                row.entries == count && row.empty == (count == 0),
                "Unexpected number of revisions for {query}: {}",
                row.entries
            );
            if count > 0 {
                ensure!(
                    row.selected_path.as_deref() == Some(ARCHIVE),
                    "History filter selected a different file"
                );
            }
            self.capture(frame, cx)?;
        }
        self.press("escape", cx);
        self.wait("unfiltered timeline", cx, |view| {
            view.ready && view.query.is_empty() && view.entries == 7
        })?;

        self.press("delete", cx);
        self.capture("16-clear-cancel", cx)?;
        self.press("escape escape", cx);
        let document = editor
            .read_with(cx, |editor, cx| editor.active_buffer(cx))
            .context("Missing source")?;
        document.update(cx, |buffer, cx| buffer.set_text(SECOND, cx));
        cx.dispatch_action(self.handle.into(), ShowLocalHistory);
        self.wait("dirty file conflict", cx, |view| {
            view.ready && view.conflict
        })?;
        self.capture("17-conflict", cx)?;
        self.press("enter", cx);
        self.capture("17a-conflict-diff", cx)?;
        self.press("r cmd-enter", cx);
        ensure!(
            fs::read_to_string(self.root.join(STOCK))? == LAST
                && document.read_with(cx, |buffer, _| buffer.text() == SECOND && buffer.is_dirty()),
            "Conflict overwrote pending edits"
        );
        self.press("escape", cx);
        Ok(())
    }
}

pub(super) fn preview(
    root: &Path,
    output: &Path,
    app: Arc<AppState>,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    let theme = if output.ends_with("dark") {
        "Luma Dark"
    } else {
        "Luma Light"
    };
    let settings = json!({"theme":theme,"ui_language":if ui::is_chinese(){"zh-CN"}else{"en"},
        "git":{"auto_fetch":{"enabled":false}},"project_panel":{"default_width":225},
        "code_quality":{"automatic":false},"maven":{"auto_import":false,"offline":true}});
    cx.update_global::<settings::SettingsStore, _>(|store, cx| {
        store.set_user_settings(&settings.to_string(), cx).result()
    })?;
    app.languages.add(language::rust_lang());
    cx.update(|cx| -> Result<()> {
        let registry = theme::ThemeRegistry::global(cx);
        theme_settings::load_user_theme(
            &registry,
            include_bytes!("../../../../assets/themes/luma/luma.json"),
        )?;
        theme::GlobalTheme::update_theme(cx, registry.get(theme)?);
        app.languages.set_theme(cx.theme().clone());
        trusted_worktrees::init(Default::default(), cx);
        cx.clear_key_bindings();
        for path in [
            settings::DEFAULT_KEYMAP_PATH,
            settings::SPECIFIC_OVERRIDES_KEYMAP_PATH,
        ] {
            let mut bindings = settings::KeymapFile::load_asset_allow_partial_failure(path, cx)?;
            for binding in &mut bindings {
                binding.set_meta(settings::KeybindSource::Default.meta());
            }
            cx.bind_keys(bindings);
        }
        Ok(())
    })?;
    let paste_history = env::var_os("LUMA_PASTE_HISTORY_VISUAL").is_some();
    if !paste_history {
        seed(root, &app, cx)?;
    }
    cx.run_until_parked();
    let project = trusted(root, &app, cx)?;
    let (width, height) = if output.ends_with("short") {
        (465., 450.)
    } else if output.ends_with("compact") {
        (700., 584.)
    } else {
        (1280., 840.)
    };
    let handle = open_visual_window(
        cx,
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds {
                origin: point(px(0.), px(0.)),
                size: size(px(width), px(height)),
            })),
            focus: false,
            show: false,
            ..Default::default()
        },
        move |window, cx| {
            let workspace = cx.new(|cx| Workspace::new(None, project, app, window, cx));
            cx.new(|cx| MultiWorkspace::new(workspace, window, cx))
        },
    )?;
    let (workspace, context) = handle.update(cx, |multi, window, cx| {
        (multi.workspace().clone(), window.to_async(cx))
    })?;
    cx.background_executor.allow_parking();
    let panel = cx
        .foreground_executor
        .block_test(ProjectPanel::load(workspace.downgrade(), context))?;
    cx.background_executor.forbid_parking();
    handle.update(cx, |_, window, cx| {
        workspace.update(cx, |workspace, cx| {
            workspace.add_panel(panel.clone(), window, cx);
            workspace.open_panel::<ProjectPanel>(window, cx);
        })
    })?;
    let scene = Scene {
        root,
        output,
        handle,
        workspace,
    };
    let result = if paste_history {
        scene.paste_history(cx)
    } else {
        scene.run(&panel, cx)
    };
    cx.update_window(handle.into(), |_, window, _| window.remove_window())?;
    cx.run_until_parked();
    result
}
