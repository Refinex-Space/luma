use super::{
    add_visual_worktree, open_visual_window, run_visual_tests,
    spring::{selected, wait_for},
};
use anyhow::{Context as _, Result, ensure};
use diagnostics::{
    ShowJavaQuality,
    quality_review::{self, Drive, Snapshot},
};
use editor::Editor;
use gpui::{
    AppContext as _, Bounds, Entity, Focusable as _, VisualTestAppContext, WindowBounds,
    WindowHandle, WindowOptions, point, px, size,
};
use project::{
    LocalProjectFlags, Project,
    java_quality::{Category, Tool},
    trusted_worktrees::{self, PathTrust, TrustedWorktrees},
};
use serde_json::json;
use std::{
    env, fs,
    path::{Component, Path},
    sync::Arc,
};
use theme::ActiveTheme as _;
use workspace::{AppState, MultiWorkspace, Workspace};

const JAVA: &str = "src/main/java/sample/QualitySample.java";
const SOURCE: &[u8] = include_bytes!(
    "../../../../tooling/code_quality/fixtures/reports/src/main/java/sample/QualitySample.java"
);
const POM: &[u8] = include_bytes!("../../../../tooling/code_quality/fixtures/reports/pom.xml");
const REPORTS: [(&str, &[u8]); 4] = [
    (
        "pmd.json",
        include_bytes!("../../../../tooling/code_quality/fixtures/reports/pmd.json"),
    ),
    (
        "spotbugsXml.xml",
        include_bytes!("../../../../tooling/code_quality/fixtures/reports/spotbugsXml.xml"),
    ),
    (
        "checkstyle-result.xml",
        include_bytes!("../../../../tooling/code_quality/fixtures/reports/checkstyle-result.xml"),
    ),
    (
        "dependency-check-report.json",
        include_bytes!(
            "../../../../tooling/code_quality/fixtures/dependencies/dependency-check-report.json"
        ),
    ),
];

pub(super) fn run_isolated(output: &Path) -> Result<()> {
    ensure!(
        output.is_absolute()
            && !output.components().any(|part| part == Component::ParentDir)
            && (output.ends_with("wide") || output.ends_with("compact")),
        "Expected a wide or compact directory in LUMA_JAVA_QUALITY_VISUAL"
    );
    let private = tempfile::Builder::new()
        .prefix("luma-quality-visual-")
        .tempdir_in("/private/tmp")?;
    let tmp = private.path().join("tmp");
    let home = private.path().join("home");
    let root = private.path().join("quality-sample");
    fs::create_dir(&tmp)?;
    fs::create_dir_all(home.join("bin"))?;
    fs::create_dir_all(root.join("src/main/java/sample"))?;
    fs::write(root.join(JAVA), SOURCE)?;
    fs::write(root.join("pom.xml"), POM)?;
    let modified = fs::metadata(root.join(JAVA))?.modified()?;
    for (name, bytes) in REPORTS {
        // Copying source metadata could make the report look older than the working tree.
        fs::write(root.join(name), bytes)?;
        ensure!(
            fs::metadata(root.join(name))?.modified()? >= modified,
            "Stale sample report"
        );
    }
    fs::create_dir_all(output)?;
    ensure!(
        output.canonicalize()? == output,
        "Use an output directory without symlinks"
    );

    // SAFETY: main calls this before GPUI creates executors. Isolate HOME and
    // PATH so the fixture cannot pick up installed analyzers or user settings.
    unsafe {
        for (key, _) in env::vars_os() {
            if !matches!(
                key.to_str(),
                Some(
                    "LANG"
                        | "LC_ALL"
                        | "ZED_STATELESS"
                        | "XPC_SERVICE_NAME"
                        | "XPC_FLAGS"
                        | "__CF_USER_TEXT_ENCODING"
                        | "LUMA_JAVA_QUALITY_VISUAL"
                )
            ) {
                env::remove_var(key);
            }
        }
        env::set_var("HOME", &home);
        env::set_var("CFFIXED_USER_HOME", &home);
        env::set_var("TMPDIR", &tmp);
        env::set_var("PATH", home.join("bin"));
    }
    ensure!(
        paths::home_dir() == &home
            && paths::settings_file().starts_with(&home)
            && paths::data_dir().starts_with(&home),
        "Expected isolated UI settings and storage"
    );
    run_visual_tests(root, false)
}

fn theme_name(output: &Path) -> &'static str {
    if output.ends_with("compact") {
        "Luma Light"
    } else {
        "Luma Dark"
    }
}

pub(super) fn configure(output: &Path, cx: &mut VisualTestAppContext) -> Result<()> {
    let compact = output.ends_with("compact");
    let settings = json!({
        "ui_language": if compact { "en" } else { "zh-CN" },
        "theme": theme_name(output),
        "code_quality": {"automatic": false},
        "maven": {"auto_import": false, "offline": true}
    });
    cx.update_global::<settings::SettingsStore, _>(|store, cx| {
        store.set_user_settings(&settings.to_string(), cx).result()
    })?;
    ui::i18n::init(if compact {
        ui::i18n::Locale::English
    } else {
        ui::i18n::Locale::SimplifiedChinese
    });
    Ok(())
}

pub(super) fn preview(
    root: &Path,
    output: &Path,
    app_state: Arc<AppState>,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    let compact = output.ends_with("compact");
    cx.update(|cx| -> Result<()> {
        let registry = theme::ThemeRegistry::global(cx);
        theme_settings::load_user_theme(
            &registry,
            include_bytes!("../../../../assets/themes/luma/luma.json"),
        )?;
        theme::GlobalTheme::update_theme(cx, registry.get(theme_name(output))?);
        Ok(())
    })?;
    let project = cx.update(|cx| {
        trusted_worktrees::init(Default::default(), cx);
        diagnostics::init(cx);
        Project::local(
            app_state.client.clone(),
            app_state.managed_resources.clone(),
            app_state.user_store.clone(),
            app_state.languages.clone(),
            app_state.fs.clone(),
            None,
            LocalProjectFlags {
                init_worktree_trust: true,
                watch_global_configs: false,
            },
            cx,
        )
    });
    let project = add_visual_worktree(project, root, cx)?;
    let (tree, store, trust) = wait_for(cx, 10, "Java sample and reports", |cx| {
        let project = project.read(cx);
        let mut tree = None;
        for file in [JAVA, "pom.xml"]
            .into_iter()
            .chain(REPORTS.iter().map(|(name, _)| *name))
        {
            let Some(path) = project.find_project_path(root.join(file), cx) else {
                return Ok(None);
            };
            if project.entry_for_path(&path, cx).is_none() {
                return Ok(None);
            }
            tree = Some(path.worktree_id);
        }
        Ok(Some((
            tree.context("Missing Java worktree")?,
            project.worktree_store(),
            TrustedWorktrees::try_get_global(cx).context("Missing worktree trust")?,
        )))
    })?;
    trust.update(cx, |trust, cx| {
        trust.trust(
            &store,
            [PathTrust::Worktree(tree)].into_iter().collect(),
            cx,
        )
    });
    let width = if compact { 560 } else { 1280 };
    let handle = open_visual_window(
        cx,
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds {
                origin: point(px(0.), px(0.)),
                size: size(px(width as f32), px(800.)),
            })),
            focus: false,
            show: false,
            ..Default::default()
        },
        move |window, cx| {
            let workspace = cx.new(|cx| Workspace::new(None, project, app_state, window, cx));
            cx.new(|cx| MultiWorkspace::new(workspace, window, cx))
        },
    )?;
    let workspace = handle.update(cx, |multi, window, cx| {
        window.focus(&multi.workspace().focus_handle(cx), cx);
        multi.workspace().clone()
    })?;
    let probe = Probe {
        handle,
        workspace,
        output,
        width,
    };
    if let Err(error) = probe.exercise(root, cx) {
        probe.capture("failed", cx)?;
        return Err(error);
    }
    cx.dispatch_action(handle.into(), ShowJavaQuality);
    probe.ready(cx)?;
    trust.update(cx, |trust, cx| {
        trust.restrict(
            store.downgrade(),
            [PathTrust::Worktree(tree)].into_iter().collect(),
            cx,
        )
    });
    let blocked = wait_for(cx, 10, "revocation", |cx| {
        quality_review::ready(probe.workspace.read(cx), cx)
    })?;
    ensure!(
        blocked.error.is_some() && blocked.report.is_none() && blocked.visible.is_empty(),
        "Findings remained after revoking trust"
    );
    probe.capture("08-restricted", cx)?;
    ensure!(
        fs::read(root.join(JAVA))? == SOURCE && fs::read(root.join("pom.xml"))? == POM,
        "Sample source changed"
    );
    for (name, bytes) in REPORTS {
        ensure!(fs::read(root.join(name))? == bytes, "Sample report changed");
    }
    cx.update_window(handle.into(), |_, window, _| window.remove_window())?;
    cx.run_until_parked();
    Ok(())
}

struct Probe<'a> {
    handle: WindowHandle<MultiWorkspace>,
    workspace: Entity<Workspace>,
    output: &'a Path,
    width: u32,
}

impl Probe<'_> {
    fn capture(&self, name: &str, cx: &mut VisualTestAppContext) -> Result<()> {
        cx.update_window(self.handle.into(), |_, window, _| window.refresh())?;
        cx.run_until_parked();
        ensure!(
            cx.read(|cx| cx.theme().name.as_ref() == theme_name(self.output)),
            "Window changed the configured theme"
        );
        let frame = cx.capture_screenshot(self.handle.into())?;
        ensure!(
            frame.height() > 0 && frame.width() * 800 == frame.height() * self.width,
            "Unexpected window size"
        );
        let mut image = tempfile::NamedTempFile::new_in(self.output)?;
        frame.write_to(&mut image, image::ImageFormat::Png)?;
        image.persist(self.output.join(format!("{name}.png")))?;
        println!("Captured {name}");
        Ok(())
    }

    fn ready(&self, cx: &VisualTestAppContext) -> Result<Snapshot> {
        let state = wait_for(cx, 15, "quality review", |cx| {
            quality_review::ready(self.workspace.read(cx), cx)
        })?;
        ensure!(
            state.error.is_none(),
            "Quality review reported an error: {:?}",
            state.error
        );
        Ok(state)
    }

    fn change(&self, command: Drive, cx: &mut VisualTestAppContext) -> Result<Snapshot> {
        cx.update_window(self.handle.into(), |_, window, cx| {
            self.workspace.update(cx, |workspace, cx| {
                quality_review::drive(workspace, command, window, cx)
            })
        })??;
        self.ready(cx)
    }

    fn exercise(&self, root: &Path, cx: &mut VisualTestAppContext) -> Result<()> {
        cx.capture_screenshot(self.handle.into())?;
        cx.dispatch_action(self.handle.into(), ShowJavaQuality);
        self.capture("01-empty", cx)?;
        let empty = self.ready(cx)?;
        ensure!(
            empty.visible.is_empty()
                && empty
                    .report
                    .is_none_or(|report| report.files == 0 && report.reports == 0),
            "Opening the item unexpectedly scanned the project"
        );
        ensure!(
            empty.compact == self.output.ends_with("compact"),
            "Wrong layout"
        );
        for (index, (file, _)) in REPORTS.iter().enumerate() {
            let state = self.change(Drive::Import(root.join(file)), cx)?;
            ensure!(
                state
                    .report
                    .is_some_and(|report| report.reports == index + 1),
                "Import count mismatch for {file}"
            );
        }
        let state = self.change(Drive::Refresh, cx)?;
        let report = state.report.context("Missing report after refresh")?;
        ensure!(
            report.reports == REPORTS.len() && report.reused > 0 && report.omitted == 0,
            "Expected all four local reports and reused source data"
        );
        let group = report
            .findings
            .iter()
            .position(|finding| {
                finding.site.as_ref().is_some_and(|site| {
                    site.path == root.join(JAVA) && site.range == [21, 15, 21, 32]
                }) && [Tool::SpotBugs, Tool::Pmd, Tool::Checkstyle]
                    .iter()
                    .all(|tool| {
                        finding
                            .evidence
                            .iter()
                            .any(|item| item.tool == *tool && item.version.is_some())
                    })
            })
            .context(
                "Expected a merged group with a precise Java location and three tool versions",
            )?;
        let dependency = report
            .findings
            .iter()
            .position(|finding| {
                finding.category == Category::Dependency
                    && finding.uncertain
                    && finding.site.is_none()
                    && finding.dependency.as_deref() == Some("org.example.t19:fixture-lib:1.2.3")
            })
            .context("Expected an unmapped synthetic risk candidate")?;
        self.capture("02-findings", cx)?;
        let filtered = self.change(Drive::Source(Some(Tool::SpotBugs)), cx)?;
        ensure!(
            filtered.visible == [group],
            "Source filter lost the merged group"
        );
        self.capture("03-filter", cx)?;
        let details = self.change(Drive::Select(group), cx)?;
        ensure!(
            details.details && details.selected == Some(group),
            "Group details not visible"
        );
        self.capture("04-evidence", cx)?;
        for (source, frame) in [(Tool::Pmd, "04b-pmd"), (Tool::Checkstyle, "04c-checkstyle")] {
            let filtered = self.change(Drive::Source(Some(source)), cx)?;
            ensure!(
                filtered.visible == [group],
                "Analyzer filter lost the group"
            );
            self.change(Drive::Select(group), cx)?;
            self.capture(frame, cx)?;
        }

        self.change(Drive::Source(None), cx)?;
        let no_matches = self.change(Drive::Search("no matching rule".into()), cx)?;
        ensure!(
            no_matches.visible.is_empty() && no_matches.selected.is_none() && !no_matches.details,
            "A missed search retained stale evidence"
        );
        self.capture("04d-no-matches", cx)?;
        self.change(Drive::Search(String::new()), cx)?;
        cx.simulate_keystrokes(self.handle.into(), "/");
        cx.capture_screenshot(self.handle.into())?;
        cx.simulate_input(self.handle.into(), "fixture-lib");
        ensure!(
            self.ready(cx)?.visible == [dependency],
            "Dependency search failed"
        );
        self.capture("05-search", cx)?;
        cx.simulate_keystrokes(self.handle.into(), "escape space enter");
        let candidate = self.ready(cx)?;
        ensure!(
            candidate.details
                && candidate.selected == Some(dependency)
                && cx.read(|cx| self
                    .workspace
                    .read(cx)
                    .active_item_as::<Editor>(cx)
                    .is_none()),
            "Unresolved dependency navigated to a file"
        );
        self.capture("06-dependency", cx)?;

        self.change(Drive::Search(String::new()), cx)?;
        self.change(Drive::Select(group), cx)?;
        cx.simulate_keystrokes(self.handle.into(), "enter");
        wait_for(cx, 15, "exact Java source range", |cx| {
            Ok(selected(
                self.workspace.read(cx),
                &root.join(JAVA),
                lsp::Position::new(21, 15),
                r#"status == "ready""#,
                cx,
            ))
        })?;
        self.capture("07-source", cx)?;
        Ok(())
    }
}
