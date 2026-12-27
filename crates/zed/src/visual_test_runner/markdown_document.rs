use super::*;
use anyhow::ensure;
use gpui::{AnyWindowHandle, MouseButton};
use markdown_preview::markdown_preview_view::MarkdownPreviewView;
use outline_panel::OutlinePanel;
use project::trusted_worktrees::{self, PathTrust, TrustedWorktrees};
use serde_json::json;
use std::{env, fs};
use theme::ActiveTheme as _;
use workspace::dock::Panel as _;

const DOCUMENT: &str = "# 版本发布指南\n\n使用本地工作区核对变更，记录测试结果，再邀请团队成员审阅。\n\n## 发布前检查\n\n- [x] 在独立环境验证构建\n- [ ] 更新使用说明和示例\n\n| 平台 | 测试范围 | 负责人 |\n| --- | --- | --- |\n| macOS | 字体、快捷键与输入法 | 设计组 |\n| Windows | 安装和文件关联 | 桌面组 |\n| Linux | 打包和窗口管理 | 工具组 |\n\n## 变更记录\n\n在 **发布说明** 中标明功能变化。用 `git diff` 核对最终内容。\n\n> 保存文档后，再检查一次相对路径。\n";

pub(super) fn run_isolated(output: &Path) -> Result<()> {
    ensure!(
        output.is_absolute()
            && (output.ends_with("light")
                || output.ends_with("dark")
                || output.ends_with("compact")),
        "Use a light, dark or compact output directory"
    );
    fs::create_dir_all(output)?;
    let sandbox = tempfile::Builder::new()
        .prefix("luma-markdown-")
        .tempdir()?;
    let home = sandbox.path().canonicalize()?;
    let root = home.join("handbook");
    fs::create_dir_all(root.join("docs"))?;
    fs::write(root.join("docs/release.md"), DOCUMENT)?;
    fs::write(root.join("notes.md"), "Draft\n")?;
    // SAFETY: this test process sets its private directories before starting GPUI.
    unsafe {
        env::set_var("HOME", &home);
        env::set_var("CFFIXED_USER_HOME", &home);
        env::set_var("XDG_CONFIG_HOME", home.join(".config"));
        env::set_var("GIT_CONFIG_GLOBAL", "/dev/null");
        env::set_var("GIT_CONFIG_NOSYSTEM", "1");
        env::set_var("GIT_ALLOW_PROTOCOL", "file");
    }
    ensure!(
        paths::settings_file().starts_with(&home) && paths::data_dir().starts_with(&home),
        "Expected isolated Markdown settings"
    );
    ui::i18n::init(ui::i18n::Locale::SimplifiedChinese);
    run_visual_tests(root, false)
}

fn hidden_window(width: f32, height: f32) -> WindowOptions {
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds {
            origin: point(px(0.), px(0.)),
            size: size(px(width), px(height)),
        })),
        focus: false,
        show: false,
        ..Default::default()
    }
}

fn settle(cx: &mut VisualTestAppContext) {
    for _ in 0..12 {
        cx.run_until_parked();
        cx.advance_clock(Duration::from_millis(25));
        std::thread::sleep(Duration::from_millis(6));
    }
}

pub(super) fn preview(
    root: &Path,
    output: &Path,
    app_state: Arc<AppState>,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    let compact = output.ends_with("compact");
    let (width, height) = if compact { (700., 610.) } else { (1180., 810.) };
    let theme_name = if output.ends_with("dark") {
        "Luma Dark"
    } else {
        "Luma Light"
    };
    let settings = json!({
        "theme": theme_name, "ui_language": "zh-CN",
        "git": {"auto_fetch":{"enabled":false}},
        "project_panel":{"default_width":228, "auto_reveal_entries":false},
        "maven": {"auto_import":false,"offline":true},
        "code_quality":{"automatic":false}
    });
    cx.update_global::<settings::SettingsStore, _>(|store, cx| {
        store.set_user_settings(&settings.to_string(), cx).result()
    })?;
    app_state.languages.add(language::markdown_lang());
    cx.update(|cx| -> Result<()> {
        let registry = theme::ThemeRegistry::global(cx);
        theme_settings::load_user_theme(
            &registry,
            include_bytes!("../../../../assets/themes/luma/luma.json"),
        )?;
        theme::GlobalTheme::update_theme(cx, registry.get(theme_name)?);
        app_state.languages.set_theme(cx.theme().clone());
        trusted_worktrees::init(Default::default(), cx);
        markdown_preview::init(cx);
        Ok(())
    })?;
    let project = create_project_with_worktree(root, &app_state, cx)?;
    let path = spring::wait_for(cx, 10, "Markdown fixture", |cx| {
        let project = project.read(cx);
        Ok(project
            .find_project_path(root.join("docs/release.md"), cx)
            .filter(|path| project.entry_for_path(path, cx).is_some()))
    })?;
    let store = project.read_with(cx, |project, _| project.worktree_store());
    cx.update(|cx| TrustedWorktrees::try_get_global(cx))
        .context("Missing trust store")?
        .update(cx, |trust, cx| {
            trust.trust(
                &store,
                [PathTrust::Worktree(path.worktree_id)]
                    .into_iter()
                    .collect(),
                cx,
            )
        });
    let handle = open_visual_window(cx, hidden_window(width, height), move |window, cx| {
        let workspace = cx.new(|cx| Workspace::new(None, project, app_state, window, cx));
        cx.new(|cx| MultiWorkspace::new(workspace, window, cx))
    })?;
    let (workspace, context) = handle.update(cx, |multi, window, cx| {
        window.focus(&multi.workspace().focus_handle(cx), cx);
        (multi.workspace().clone(), window.to_async(cx))
    })?;
    cx.background_executor.allow_parking();
    let outline = cx
        .foreground_executor
        .block_test(OutlinePanel::load(workspace.downgrade(), context.clone()))?;
    let panel = cx
        .foreground_executor
        .block_test(ProjectPanel::load(workspace.downgrade(), context))?;
    let task = handle.update(cx, |_, window, cx| {
        workspace.update(cx, |workspace, cx| {
            workspace.add_panel(outline.clone(), window, cx);
            workspace.add_panel(panel.clone(), window, cx);
            workspace.open_panel::<ProjectPanel>(window, cx);
            workspace.open_path(path.clone(), None, true, window, cx)
        })
    })?;
    cx.foreground_executor.block_test(task)?;
    cx.background_executor.forbid_parking();
    let capture =
        |window: AnyWindowHandle, name: &str, cx: &mut VisualTestAppContext| -> Result<()> {
            settle(cx);
            cx.update_window(window, |_, window, _| window.refresh())?;
            cx.run_until_parked();
            let mut file = tempfile::NamedTempFile::new_in(output)?;
            cx.capture_screenshot(window)?
                .write_to(&mut file, image::ImageFormat::Png)?;
            file.persist(output.join(format!("{name}.png")))?;
            println!("Captured {name}");
            Ok(())
        };
    let click = |x, y, cx: &mut VisualTestAppContext| {
        cx.simulate_click(handle.into(), point(px(x), px(y)), Modifiers::none());
        settle(cx);
    };
    let shot = |name: &str, cx: &mut VisualTestAppContext| capture(handle.into(), name, cx);
    let check_outline = |cx: &mut VisualTestAppContext| -> Result<()> {
        let hidden = handle.update(cx, |_, window, cx| {
            outline.read(cx).icon(window, cx).is_none() && !outline.read(cx).enabled(cx)
        })?;
        ensure!(
            hidden,
            "Markdown should not duplicate the document outline in the dock"
        );
        Ok(())
    };
    shot("01-preview", cx)?;
    check_outline(cx)?;
    cx.dispatch_action(handle.into(), outline_panel::ToggleFocus);
    shot("01a-contents", cx)?;
    check_outline(cx)?;
    click(490., 186., cx);
    let document = workspace
        .read_with(cx, |workspace, cx| {
            workspace.active_item_as::<MarkdownPreviewView>(cx)
        })
        .context("Expected a Markdown document")?;
    ensure!(
        workspace.read_with(cx, |workspace, cx| workspace.active_project_path(cx))
            == Some(path.clone()),
        "Preview lost the project path"
    );
    cx.simulate_mouse_move(
        handle.into(),
        point(px(478.), px(382.)),
        None,
        Modifiers::none(),
    );
    shot("01b-table-hover", cx)?;
    click(187., 52., cx);
    shot("02-reveal", cx)?;
    ensure!(
        panel.read_with(cx, |panel, cx| panel.selected_entry_project_path(cx)) == Some(path),
        "Reveal Active File did not select docs/release.md"
    );
    if !compact {
        handle
            .update(cx, |_, window, cx| {
                workspace.update(cx, |workspace, cx| {
                    search::find_panel::add_to_workspace(workspace, window, cx);
                    workspace.open_panel::<search::find_panel::FindPanel>(window, cx);
                    workspace.focus_panel::<ProjectPanel>(window, cx)
                })
            })?
            .context("Expected project focus beside the document")?;
        shot("02a-project-and-find", cx)?;
        handle.update(cx, |_, window, cx| {
            workspace.update(cx, |workspace, cx| {
                workspace.close_panel::<search::find_panel::FindPanel>(window, cx);
                workspace.focus_center_pane(window, cx);
            })
        })?;
        settle(cx);
    }
    let center = width - 95.;
    cx.simulate_mouse_move(
        handle.into(),
        point(px(center), px(86.)),
        None,
        Modifiers::none(),
    );
    settle(cx);
    cx.advance_clock(Duration::from_millis(560));
    shot("03-tooltip", cx)?;

    let left = if compact { 296. } else { 312. };
    let from = point(px(left + 4.), px(188.));
    let to = point(px(left + 164.), px(188.));
    cx.simulate_mouse_down(handle.into(), from, MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_move(handle.into(), to, MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_up(handle.into(), to, MouseButton::Left, Modifiers::none());
    shot("04-reading-selection", cx)?;
    click(center, 86., cx);
    shot("05-selection", cx)?;
    check_outline(cx)?;
    let first_tool = point(px(if compact { 280. } else { 293. }), px(159.));
    cx.simulate_mouse_move(handle.into(), first_tool, None, Modifiers::none());
    settle(cx);
    cx.advance_clock(Duration::from_millis(560));
    shot("05b-format-tooltip", cx)?;
    let title = document.read_with(cx, |view, cx| {
        workspace::item::Item::tab_content_text(view, 0, cx)
    });
    ensure!(title.starts_with("写作"), "Expected writing, got {title}");
    let selection = point(px(left + 92.), px(191.));
    cx.simulate_mouse_move(handle.into(), selection, None, Modifiers::none());
    cx.simulate_mouse_down(
        handle.into(),
        selection,
        MouseButton::Right,
        Modifiers::none(),
    );
    cx.simulate_mouse_up(
        handle.into(),
        selection,
        MouseButton::Right,
        Modifiers::none(),
    );
    shot("06-context", cx)?;
    cx.simulate_mouse_move(
        handle.into(),
        selection + point(px(26.), px(16.)),
        None,
        Modifiers::none(),
    );
    cx.advance_clock(Duration::from_millis(460));
    shot("06b-format", cx)?;
    click(left + 30., 188., cx);
    click(center - 32., 86., cx);
    shot("07-source", cx)?;
    check_outline(cx)?;
    let title = document.read_with(cx, |view, cx| {
        workspace::item::Item::tab_content_text(view, 0, cx)
    });
    ensure!(title.starts_with("源码"), "Expected source, got {title}");
    cx.dispatch_action(handle.into(), editor::actions::MoveToEnd);
    settle(cx);
    cx.simulate_input(handle.into(), "/");
    shot("08-slash", cx)?;
    cx.simulate_input(handle.into(), "biaoge");
    shot("09-filter", cx)?;
    ensure!(
        workspace.read_with(cx, |workspace, cx| workspace
            .active_item_as::<MarkdownPreviewView>(cx))
            == Some(document),
        "Unexpected tab change"
    );
    let settings = open_visual_window(cx, hidden_window(900., 750.), move |window, cx| {
        cx.new(|cx| SettingsWindow::test_with_workspace(Some(handle), window, cx))
    })?;
    cx.simulate_click(settings.into(), point(px(96.), px(215.)), Modifiers::none());
    capture(settings.into(), "10-settings", cx)?;
    ensure!(
        fs::read_to_string(root.join("docs/release.md"))? == DOCUMENT,
        "Unexpected save"
    );
    Ok(())
}
