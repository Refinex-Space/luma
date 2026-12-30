use super::{add_visual_worktree, open_visual_window, run_visual_tests, spring::wait_for};
use anyhow::{Context as _, Result, ensure};
use git::repository::{LogOrder, LogSource};
use git_ui::{
    commit_view::CommitView,
    git_panel::GitPanel,
    merge_editor::MergeEditor,
    project_diff::{ProjectDiff, ProjectDiffToolbar},
    solo_diff_view::SoloDiffView,
};
use gpui::{
    AppContext as _, Bounds, Entity, Focusable as _, Modifiers, MouseButton, VisualTestAppContext,
    WindowBounds, WindowHandle, WindowOptions, point, px, size,
};
use project::{
    LocalProjectFlags, Project,
    trusted_worktrees::{self, PathTrust, TrustedWorktrees},
};
use serde_json::json;
use std::{
    env, fs,
    io::Write as _,
    path::Path,
    process::{Command, Stdio},
    sync::Arc,
    time::Duration,
};
use theme::ActiveTheme as _;
use workspace::{AppState, MultiWorkspace, Workspace};

pub(super) fn run_isolated(output: &Path) -> Result<()> {
    ensure!(
        output.is_absolute()
            && matches!(
                output.file_name().and_then(|name| name.to_str()),
                Some("dark" | "light" | "compact")
            ),
        "Expected an absolute screenshot directory ending in dark, light or compact"
    );
    fs::create_dir_all(output)?;
    let sandbox = tempfile::Builder::new().prefix("luma-git-").tempdir()?;
    let base = sandbox.path().canonicalize()?;
    let root = base.join("inventory");
    let home = base.join("home");
    let tmp = base.join("tmp");
    fs::create_dir(&root)?;
    fs::create_dir(&home)?;
    fs::create_dir(&tmp)?;
    // SAFETY: the visual runner starts its executors only after this function sets up the fixture.
    unsafe {
        for (key, _) in env::vars_os() {
            if !matches!(
                key.to_str(),
                Some(
                    "LANG"
                        | "ZED_STATELESS"
                        | "XPC_SERVICE_NAME"
                        | "XPC_FLAGS"
                        | "__CF_USER_TEXT_ENCODING"
                        | "LUMA_GIT_VISUAL"
                        | "LUMA_GIT_SCENE"
                )
            ) {
                env::remove_var(key);
            }
        }
        env::set_var("HOME", &home);
        env::set_var("CFFIXED_USER_HOME", &home);
        env::set_var("TMPDIR", &tmp);
        env::set_var("PATH", "/usr/bin:/bin");
        env::set_var("GIT_CONFIG_GLOBAL", "/dev/null");
        env::set_var("GIT_CONFIG_NOSYSTEM", "1");
        env::set_var("GIT_TERMINAL_PROMPT", "0");
        env::set_var("GIT_ALLOW_PROTOCOL", "file");
    }
    ensure!(
        paths::home_dir() == &home
            && paths::settings_file().starts_with(&home)
            && paths::data_dir().starts_with(&home),
        "Expected isolated Git settings and storage"
    );
    ui::i18n::init(ui::i18n::Locale::SimplifiedChinese);
    if env::var("LUMA_GIT_SCENE").as_deref() == Ok("timeline") {
        let ledger = base.join("ledger");
        fs::create_dir(&ledger)?;
        timeline_fixture(&root)?;
        timeline_fixture(&ledger)?;
    } else {
        fixture(&root)?;
    }
    run_visual_tests(root, false)
}

fn git(root: &Path, args: &[&str], input: &[u8]) -> Result<()> {
    let mut command = Command::new("/usr/bin/git")
        .current_dir(root)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    command
        .stdin
        .take()
        .context("Missing Git input")?
        .write_all(input)?;
    let result = command.wait_with_output()?;
    ensure!(
        result.status.success(),
        "Fixture {args:?} failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    Ok(())
}

fn inventory(limit: u32, reserve: u32) -> String {
    format!(
        r#"pub struct Warehouse {{
    pub stock: u32,
    pub reserved: u32,
}}

impl Warehouse {{
    pub fn available(&self) -> u32 {{
        self.stock.saturating_sub(self.reserved)
    }}

    pub fn reserve(&mut self, requested: u32) -> bool {{
        if requested > self.available() || requested > {limit} {{
            return false;
        }}
        self.reserved += requested;
        true
    }}

    pub fn needs_restock(&self) -> bool {{
        self.available() < {reserve}
    }}
}}
"#
    )
}

fn timeline_fixture(root: &Path) -> Result<()> {
    git(root, &["init", "--quiet", "--initial-branch=main"], &[])?;
    let mut stream = Vec::new();
    for index in 1..=367 {
        let author = if index == 15 {
            "Ada Lin"
        } else if index % 2 == 0 {
            "River"
        } else {
            "Mina"
        };
        let message = if index == 15 {
            "修复批量预留的快照范围 [v2.0]".to_string()
        } else {
            format!("盘点第 {index} 批商品的可用数量")
        };
        let timestamp = 1783000000 + index * 900;
        writeln!(
            stream,
            "commit refs/heads/main\nmark :{index}\ncommitter {author} <fixture@localhost.invalid> {timestamp} +0800\ndata {}\n{message}",
            message.len()
        )?;
        if index > 1 {
            writeln!(stream, "from :{}", index - 1)?;
        }
        let contents = inventory(10 + index, 5);
        writeln!(
            stream,
            "M 100644 inline src/inventory.rs\ndata {}\n{contents}\n",
            contents.len()
        )?;
    }
    git(root, &["fast-import", "--quiet"], &stream)?;
    git(root, &["read-tree", "-m", "-u", "HEAD"], &[])
}

fn fixture(root: &Path) -> Result<()> {
    git(root, &["init", "--quiet", "--initial-branch=main"], &[])?;
    let mut stream = Vec::new();
    let mut commit = |index: u32,
                      branch: &str,
                      parents: &[u32],
                      title: &str,
                      files: &[(&str, &str)]|
     -> Result<()> {
        let author = match index % 3 {
            0 => "Lin",
            1 => "River",
            _ => "Mina",
        };
        let timestamp = 1795560000 + index * 4200;
        writeln!(
            stream,
            "commit refs/heads/{branch}\nmark :{index}\ncommitter {author} <dev{index}@example.test> {timestamp} +0800\ndata {}\n{title}",
            title.len()
        )?;
        for (parent_index, parent) in parents.iter().enumerate() {
            let directive = if parent_index == 0 { "from" } else { "merge" };
            writeln!(stream, "{directive} :{parent}")?;
        }
        for (path, text) in files {
            writeln!(
                stream,
                "M 100644 inline {path}\ndata {}\n{text}",
                text.len()
            )?;
        }
        writeln!(stream)?;
        Ok(())
    };
    commit(
        1,
        "main",
        &[],
        "初始化仓储服务",
        &[
            ("README.md", "# Inventory\n\n库存与预留管理\n"),
            ("src/lib.rs", "pub mod inventory;\n"),
            ("src/inventory.rs", &inventory(10, 5)),
        ],
    )?;
    commit(
        2,
        "main",
        &[1],
        "添加仓库预留规则",
        &[("fixtures/stock.toml", "limit = 10\n")],
    )?;
    commit(
        3,
        "main",
        &[2],
        "为批量预留增加单次上限",
        &[("src/inventory.rs", &inventory(25, 5))],
    )?;
    commit(
        4,
        "feature/audit",
        &[3],
        "记录库存调整的来源",
        &[("src/audit.rs", "pub enum Source { Import, Transfer }\n")],
    )?;
    commit(
        5,
        "main",
        &[3],
        "新增缺货预警与补货建议",
        &[("src/inventory.rs", &inventory(25, 8))],
    )?;
    commit(
        6,
        "main",
        &[5],
        "更新仓库操作说明",
        &[(
            "README.md",
            "# Inventory\n\n库存与预留管理\n\n## 补货规则\n\n可用库存小于 8 时提醒补货。\n",
        )],
    )?;
    commit(
        7,
        "feature/audit",
        &[4],
        "区分导入和调拨事件",
        &[(
            "src/audit.rs",
            "pub enum Source { Import, Transfer, Return }\n",
        )],
    )?;
    commit(
        8,
        "main",
        &[6, 7],
        "合并库存审计分支",
        &[
            (
                "src/audit.rs",
                "pub enum Source { Import, Transfer, Return }\n",
            ),
            ("src/lib.rs", "pub mod inventory;\npub mod audit;\n"),
        ],
    )?;
    commit(
        9,
        "main",
        &[8],
        "补充空库存边界测试",
        &[(
            "tests/reserve.rs",
            "#[test]\nfn limit_is_positive() {\n    assert!(25 > 0);\n}\n",
        )],
    )?;
    commit(
        10,
        "fix/overflow",
        &[9],
        "修复预留数量溢出",
        &[("src/inventory.rs", &inventory(35, 8))],
    )?;
    commit(
        11,
        "main",
        &[9],
        "调整低库存通知阈值",
        &[("fixtures/stock.toml", "limit = 25\nthreshold = 8\n")],
    )?;
    commit(
        12,
        "main",
        &[11, 10],
        "合并预留数量检查",
        &[("src/inventory.rs", &inventory(35, 8))],
    )?;
    commit(
        13,
        "main",
        &[12],
        "统一批量预留上限与补货阈值",
        &[
            ("src/inventory.rs", &inventory(50, 12)),
            ("fixtures/stock.toml", "limit = 50\nthreshold = 12\n"),
            (
                "tests/reserve.rs",
                "#[test]\nfn limit_is_positive() {\n    assert!(50 > 0);\n}\n",
            ),
        ],
    )?;
    git(root, &["fast-import", "--quiet"], &stream)?;
    git(root, &["read-tree", "-m", "-u", "HEAD"], &[])?;
    for (reference, commit) in [
        ("refs/remotes/origin/main", "main~2"),
        ("refs/remotes/origin/release", "main~3"),
        ("refs/tags/v1.1.0", "main~2"),
        ("refs/tags/v1.0.0", "main~5"),
        ("refs/heads/review", "main~3"),
    ] {
        git(root, &["update-ref", reference, commit], &[])?;
    }
    git(
        root,
        &[
            "worktree",
            "add",
            "--quiet",
            "../inventory-review",
            "review",
        ],
        &[],
    )?;
    fs::write(root.join("src/inventory.rs"), inventory(75, 12))?;
    fs::write(
        root.join("fixtures/stock.toml"),
        "limit = 75\nthreshold = 12\n",
    )?;
    git(
        root,
        &["add", "--", "src/inventory.rs", "fixtures/stock.toml"],
        &[],
    )?;
    let working_tree = inventory(75, 15)
        .replace("    pub stock: u32,", "        pub stock: u32,")
        .replace("    pub fn needs_restock", "    pub fn release(&mut self, count: u32) {\n        self.reserved = self.reserved.saturating_sub(count);\n    }\n\n    pub fn needs_restock")
        ;
    fs::write(root.join("src/inventory.rs"), working_tree)?;
    fs::write(
        root.join("README.md"),
        "# Inventory\n\n库存与预留管理\n\n## 补货规则\n\n可用库存小于 15 时提醒补货。\n\n## 预留上限\n\n单次最多预留 75 件。\n",
    )?;
    fs::write(
        root.join("src/notifications.rs"),
        "pub const LOW_STOCK: &str = \"需要补货\";\n",
    )?;
    Ok(())
}

pub(super) fn preview(
    root: &Path,
    output: &Path,
    app_state: Arc<AppState>,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    let compact = output.ends_with("compact");
    let theme_name = if output.ends_with("dark") {
        "Luma Dark"
    } else {
        "Luma Light"
    };
    let settings = json!({
        "theme": theme_name, "ui_language": "zh-CN",
        "git": {"auto_fetch": {"enabled": false}},
        "git_panel": {"tree_view":true, "default_width": if compact { 280 } else { 340 }},
        "maven": {"auto_import":false, "offline":true},
        "code_quality": {"automatic":false},
        "title_bar": {"show_sign_in":false}
    });
    cx.update_global::<settings::SettingsStore, _>(|store, cx| {
        store.set_user_settings(&settings.to_string(), cx).result()
    })?;
    app_state.languages.add(language::rust_lang());
    app_state.languages.add(Arc::new(language::Language::new(
        language::LanguageConfig {
            name: "Git Commit".into(),
            ..Default::default()
        },
        None,
    )));
    cx.update(|cx| -> Result<()> {
        let registry = theme::ThemeRegistry::global(cx);
        theme_settings::load_user_theme(
            &registry,
            include_bytes!("../../../../assets/themes/luma/luma.json"),
        )?;
        theme::GlobalTheme::update_theme(cx, registry.get(theme_name)?);
        app_state.languages.set_theme(cx.theme().clone());
        trusted_worktrees::init(Default::default(), cx);
        Ok(())
    })?;
    ensure!(
        cx.read(|cx| cx.theme().name.as_ref() == theme_name),
        "Unexpected theme"
    );
    let base = root.parent().context("Missing fixture directory")?;
    let only = env::var("LUMA_GIT_SCENE").unwrap_or_default();
    if only == "timeline" {
        cx.update(|cx| -> Result<()> {
            cx.clear_key_bindings();
            for asset in [
                settings::DEFAULT_KEYMAP_PATH,
                settings::SPECIFIC_OVERRIDES_KEYMAP_PATH,
            ] {
                let mut bindings =
                    settings::KeymapFile::load_asset_allow_partial_failure(asset, cx)?;
                for binding in &mut bindings {
                    binding.set_meta(settings::KeybindSource::Default.meta());
                }
                cx.bind_keys(bindings);
            }
            Ok(())
        })?;
        return run_workspace(root, output, Scenario::Timeline, app_state, cx);
    }
    ensure!(
        matches!(only.as_str(), "" | "review" | "merge" | "checks")
            || (only == "history" && !compact),
        "Unknown Git scene or unsupported window size"
    );
    if only == "checks" {
        return run_workspace(root, output, Scenario::Review, app_state, cx);
    }
    if only.is_empty() || only == "review" {
        run_workspace(root, output, Scenario::Review, app_state.clone(), cx)?;
        run_workspace(
            &base.join("inventory-review"),
            output,
            Scenario::Clean,
            app_state.clone(),
            cx,
        )?;
    }
    if only.is_empty() || only == "merge" {
        let merge = base.join("fulfilment");
        branch_fixture(&merge, true)?;
        run_workspace(&merge, output, Scenario::Merge, app_state.clone(), cx)?;
    }
    if !compact && (only.is_empty() || only == "history") {
        let history = base.join("orders");
        branch_fixture(&history, false)?;
        run_workspace(&history, output, Scenario::History, app_state, cx)?;
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scenario {
    Review,
    Clean,
    Merge,
    History,
    Timeline,
}

fn branch_fixture(root: &Path, conflict: bool) -> Result<()> {
    fs::create_dir(root)?;
    git(
        root,
        &["init", "--quiet", "--initial-branch=topic/orders"],
        &[],
    )?;
    let mut stream = Vec::new();
    let versions = [
        ("建立订单模块", "topic/orders", 10, 5),
        ("验证批量预留", "topic/orders", 20, 5),
        ("修改预留上限", "topic/orders", 50, 5),
        ("更新库存预警阈值", "topic/orders", 50, 12),
        ("调整库存策略", "policy/incoming", 75, 15),
    ];
    for (index, (subject, branch, limit, reserve)) in versions
        .iter()
        .take(if conflict { 5 } else { 4 })
        .enumerate()
    {
        let contents = inventory(*limit, *reserve);
        writeln!(
            stream,
            "commit refs/heads/{branch}\nmark :{}\ncommitter Lin <lin@example.test> {} +0800\ndata {}\n{subject}",
            index + 1,
            1795561200 + index * 13400,
            subject.len()
        )?;
        if index > 0 {
            writeln!(stream, "from :{}", if index == 4 { 1 } else { index })?;
        }
        writeln!(
            stream,
            "M 100644 inline src/inventory.rs\ndata {}\n{contents}\n",
            contents.len()
        )?;
    }
    git(root, &["fast-import", "--quiet"], &stream)?;
    git(root, &["read-tree", "-m", "-u", "HEAD"], &[])?;
    if conflict {
        git(
            root,
            &["read-tree", "-m", "HEAD~3", "HEAD", "policy/incoming"],
            &[],
        )?;
        let ours = inventory(50, 12);
        let incoming = inventory(75, 15);
        let base = inventory(10, 5);
        let mut working = String::new();
        for ((left, right), original) in ours.lines().zip(incoming.lines()).zip(base.lines()) {
            if left == right {
                working.push_str(left);
            } else {
                working.push_str(&format!("<<<<<<< HEAD\n{left}\n||||||| base\n{original}\n=======\n{right}\n>>>>>>> policy/incoming"));
            }
            working.push('\n');
        }
        fs::write(root.join("src/inventory.rs"), working)?;
    }
    Ok(())
}

fn run_workspace(
    root: &Path,
    output: &Path,
    scenario: Scenario,
    app_state: Arc<AppState>,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    let compact = output.ends_with("compact");
    let clean = scenario == Scenario::Clean;
    let (width, height) = if compact { (820., 660.) } else { (1650., 960.) };
    let project = cx.update(|cx| {
        Project::local(
            app_state.client.clone(),
            app_state.managed_resources.clone(),
            app_state.user_store.clone(),
            app_state.languages.clone(),
            app_state.fs.clone(),
            Some(Default::default()),
            LocalProjectFlags {
                init_worktree_trust: true,
                watch_global_configs: false,
            },
            cx,
        )
    });
    let project = add_visual_worktree(project, root, cx)?;
    let (path, store, trust) = wait_for(cx, 15, "the inventory worktree", |cx| {
        let project = project.read(cx);
        Ok(project
            .find_project_path(root.join("src/inventory.rs"), cx)
            .filter(|path| project.entry_for_path(path, cx).is_some())
            .map(|path| {
                (
                    path,
                    project.worktree_store(),
                    TrustedWorktrees::try_get_global(cx),
                )
            }))
    })?;
    trust
        .context("Missing test trust store")?
        .update(cx, |trust, cx| {
            trust.trust(
                &store,
                [PathTrust::Worktree(path.worktree_id)]
                    .into_iter()
                    .collect(),
                cx,
            )
        });
    let repository = wait_for(cx, 20, "Git status, branches and worktrees", |cx| {
        Ok(project.read(cx).active_repository(cx).filter(|repo| {
            let repo = repo.read(cx);
            repo.is_trusted()
                && match scenario {
                    Scenario::Review | Scenario::Clean => {
                        repo.branch_list.len() >= 4
                            && repo.linked_worktrees().len() == 1
                            && repo.status_summary().count == if clean { 0 } else { 4 }
                    }
                    Scenario::Merge => repo
                        .cached_status()
                        .any(|entry| entry.status.is_conflicted()),
                    Scenario::History | Scenario::Timeline => {
                        repo.head_commit.is_some() && repo.status_summary().count == 0
                    }
                }
        }))
    })?;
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
            let workspace = cx.new(|cx| Workspace::new(None, project, app_state, window, cx));
            cx.new(|cx| MultiWorkspace::new(workspace, window, cx))
        },
    )?;
    let (workspace, context) = handle.update(cx, |multi, window, cx| {
        window.focus(&multi.workspace().focus_handle(cx), cx);
        (multi.workspace().clone(), window.to_async(cx))
    })?;
    cx.background_executor.allow_parking();
    let panel = cx
        .foreground_executor
        .block_test(GitPanel::load(workspace.downgrade(), context))?;
    let task = cx.update_window(handle.into(), |_, window, cx| {
        workspace.update(cx, |workspace, cx| {
            let toolbar = workspace.active_pane().read(cx).toolbar().clone();
            toolbar.update(cx, |toolbar, cx| {
                let project_diff = cx.new(|cx| ProjectDiffToolbar::new(workspace, cx));
                toolbar.add_item(project_diff, window, cx);
            });
            workspace.add_panel(panel.clone(), window, cx);
            git_ui::add_git_log_panel(workspace, window, cx);
            workspace.open_panel::<GitPanel>(window, cx);
            (!clean).then(|| workspace.open_path(path, None, true, window, cx))
        })
    })?;
    if let Some(task) = task {
        cx.foreground_executor.block_test(task)?;
    }
    cx.background_executor.forbid_parking();
    wait_for(cx, 10, "the Git panel", |cx| {
        Ok((workspace
            .read(cx)
            .project()
            .read(cx)
            .active_repository(cx)
            .is_some()
            && ((panel.read(cx).total_staged_count() == 0) == (scenario != Scenario::Review)))
            .then_some(()))
    })?;
    let toggle = cx.read(|cx| cx.build_action("git_log::ToggleFocus", None))?;
    cx.update_window(handle.into(), |_, window, cx| {
        window.dispatch_action(toggle, cx)
    })?;
    let probe = Probe {
        handle,
        workspace,
        compact,
        output,
    };
    let result = (|| -> Result<()> {
        wait_for(cx, 15, "the Git log", |cx| {
            Ok(repository
                .read(cx)
                .get_graph_data(LogSource::All, LogOrder::DateOrder)
                .filter(|data| {
                    data.commit_data.len()
                        == match scenario {
                            Scenario::Review | Scenario::Clean => 13,
                            Scenario::History => 4,
                            Scenario::Timeline => 367,
                            Scenario::Merge => 5,
                        }
                })
                .map(|_| ()))
        })?;
        match scenario {
            Scenario::Clean => probe.capture("00-clean", cx),
            Scenario::Review => {
                if env::var("LUMA_GIT_SCENE").as_deref() != Ok("checks") {
                    probe.exercise(cx)?;
                }
                if env::var("LUMA_GIT_SCENE").as_deref() == Ok("checks") {
                    let before = cx.read(|cx| panel.read(cx).total_staged_count());
                    git(root, &["mv", "src/lib.rs", "src/warehouse.rs"], &[])?;
                    wait_for(cx, 10, "the staged rename", |cx| {
                        Ok((panel.read(cx).total_staged_count() > before).then_some(()))
                    })?;
                }
                let versions = || -> Result<_> {
                    let index = Command::new("/usr/bin/git")
                        .current_dir(root)
                        .args(["ls-files", "--stage", "-z"])
                        .stdin(Stdio::null())
                        .output()?;
                    ensure!(index.status.success());
                    Ok((index.stdout, fs::read(root.join("src/inventory.rs"))?))
                };
                let before = versions()?;
                let staged = cx.read(|cx| panel.read(cx).total_staged_count());
                ensure!(staged > 0, "Expected a partially staged checkout");
                cx.update(|cx| panel.update(cx, |panel, cx| panel.run_commit_checks(cx)));
                wait_for(cx, 10, "the staged-only review", |cx| {
                    let panel = panel.read(cx);
                    ensure!(
                        panel.total_staged_count() == staged,
                        "Review changed the index selection"
                    );
                    match panel.staged_changes_verified(cx) {
                        Some(verified) => {
                            ensure!(
                                !verified,
                                "Partial staging cannot certify a working-tree test"
                            );
                            Ok(Some(()))
                        }
                        None => Ok(None),
                    }
                })?;
                ensure!(
                    versions()? == before,
                    "Commit checks changed the index or working file"
                );
                probe.capture("10-commit-checks", cx)?;
                if env::var("LUMA_GIT_SCENE").as_deref() == Ok("checks") {
                    let owner = cx.read(|cx| probe.workspace.read(cx).project().clone());
                    let second = root
                        .parent()
                        .context("fixture parent")?
                        .join("orders-check");
                    branch_fixture(&second, false)?;
                    let owner = add_visual_worktree(owner, &second, cx)?;
                    let id = wait_for(cx, 10, "second review worktree", |cx| {
                        let project = owner.read(cx);
                        Ok(project
                            .visible_worktrees(cx)
                            .find(|tree| tree.read(cx).abs_path().as_ref() == second)
                            .map(|tree| tree.read(cx).id()))
                    })?;
                    let trees = cx.read(|cx| owner.read(cx).worktree_store());
                    cx.update(|cx| -> Result<()> {
                        TrustedWorktrees::try_get_global(cx)
                            .context("missing trust")?
                            .update(cx, |trust, cx| {
                                trust.trust(
                                    &trees,
                                    [PathTrust::Worktree(id)].into_iter().collect(),
                                    cx,
                                )
                            });
                        Ok(())
                    })?;
                    wait_for(cx, 10, "review repositories", |cx| {
                        Ok((owner.read(cx).repositories(cx).len() >= 2).then_some(()))
                    })?;
                    cx.update(|cx| {
                        repository.update(cx, |repo, cx| repo.set_as_active_repository(cx))
                    });
                    wait_for(cx, 10, "original review checkout", |cx| {
                        Ok(
                            (owner.read(cx).active_repository(cx).as_ref() == Some(&repository)
                                && panel.read(cx).total_staged_count() == staged)
                                .then_some(()),
                        )
                    })?;
                    cx.update(|cx| panel.update(cx, |panel, cx| panel.run_commit_checks(cx)));
                    wait_for(cx, 10, "report before repository change", |cx| {
                        Ok((panel.read(cx).staged_changes_verified(cx) == Some(false))
                            .then_some(()))
                    })?;
                    let git = cx.read(|cx| owner.read(cx).git_store().clone());
                    cx.update(|cx| {
                        git.update(cx, |git, cx| git.set_active_repo_for_worktree(id, cx))
                    });
                    wait_for(cx, 10, "report cleared after repository change", |cx| {
                        let panel = panel.read(cx);
                        Ok((owner
                            .read(cx)
                            .active_repository(cx)
                            .is_some_and(|selected| selected != repository)
                            && panel.total_staged_count() == 0
                            && panel.staged_changes_verified(cx).is_none())
                        .then_some(()))
                    })?;
                    probe.capture("10a-checkout-changed", cx)?;
                }
                Ok(())
            }
            Scenario::Merge => probe.merge(cx),
            Scenario::History => probe.history(root, cx),
            Scenario::Timeline => probe.timeline(root, cx),
        }
    })();
    if result.is_err() {
        probe.capture("failed", cx)?;
    }
    cx.update_window(handle.into(), |_, window, _| window.remove_window())?;
    cx.run_until_parked();
    result
}

struct Probe<'a> {
    handle: WindowHandle<MultiWorkspace>,
    workspace: Entity<Workspace>,
    compact: bool,
    output: &'a Path,
}

impl Probe<'_> {
    fn settle(&self, cx: &mut VisualTestAppContext) {
        for _ in 0..20 {
            cx.run_until_parked();
            cx.advance_clock(Duration::from_millis(10));
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn capture(&self, name: &str, cx: &mut VisualTestAppContext) -> Result<()> {
        self.settle(cx);
        cx.update_window(self.handle.into(), |_, window, _| window.refresh())?;
        cx.run_until_parked();
        let mut file = tempfile::NamedTempFile::new_in(self.output)?;
        cx.capture_screenshot(self.handle.into())?
            .write_to(&mut file, image::ImageFormat::Png)?;
        file.persist(self.output.join(format!("{name}.png")))?;
        println!("Captured {name}");
        Ok(())
    }

    fn click(&self, x: f32, y: f32, cx: &mut VisualTestAppContext) {
        cx.simulate_click(self.handle.into(), point(px(x), px(y)), Modifiers::none());
        cx.run_until_parked();
    }

    fn dispatch(&self, name: &str, cx: &mut VisualTestAppContext) -> Result<()> {
        let action = cx.read(|cx| cx.build_action(name, None))?;
        cx.update_window(self.handle.into(), |_, window, cx| {
            window.dispatch_action(action, cx)
        })?;
        self.settle(cx);
        Ok(())
    }

    fn merge(&self, cx: &mut VisualTestAppContext) -> Result<()> {
        self.capture("10-conflicts", cx)?;
        self.click(143., if self.compact { 212. } else { 224. }, cx);
        wait_for(cx, 5, "the three-way editor", |cx| {
            Ok(self.workspace.read(cx).active_item_as::<MergeEditor>(cx))
        })?;
        self.capture("11-merge", cx)?;
        if self.compact {
            self.dispatch("git::AcceptRight", cx)?;
        } else {
            self.click(612., 87., cx);
        }
        wait_for(cx, 5, "the first merge decision", |cx| {
            Ok(self
                .workspace
                .read(cx)
                .active_item_as::<MergeEditor>(cx)
                .filter(|view| workspace::Item::is_dirty(view.read(cx), cx)))
        })?;
        self.capture("12-merge-resolution", cx)?;
        self.dispatch("git::AcceptLeft", cx)?;
        self.capture("12b-merge-ready", cx)?;
        if !self.compact {
            self.click(1486., 87., cx);
            self.capture("12c-merge-base", cx)?;
        }
        Ok(())
    }

    fn timeline(&self, root: &Path, cx: &mut VisualTestAppContext) -> Result<()> {
        use git_ui::timeline_preview;
        let base = root.parent().context("Sample directory")?;
        ensure!(
            base.file_name()
                .and_then(|value| value.to_str())
                .is_some_and(|value| value.starts_with("luma-git-"))
                && base.canonicalize()? == base
                && paths::home_dir() == &base.join("home")
        );
        let ledger = base.join("ledger");
        let project = cx.read(|cx| self.workspace.read(cx).project().clone());
        let project = add_visual_worktree(project, &ledger, cx)?;
        let (store, tree) = wait_for(cx, 10, "ledger metadata", |cx| {
            let project = project.read(cx);
            Ok(project
                .find_project_path(ledger.join("src/inventory.rs"), cx)
                .map(|file| (project.worktree_store(), file.worktree_id)))
        })?;
        cx.update(|cx| -> Result<()> {
            TrustedWorktrees::try_get_global(cx)
                .context("Trust store")?
                .update(cx, |trust, cx| {
                    trust.trust(
                        &store,
                        [PathTrust::Worktree(tree)].into_iter().collect(),
                        cx,
                    );
                });
            Ok(())
        })?;
        wait_for(cx, 12, "both local Git roots", |cx| {
            let roots = project.read(cx).repositories(cx);
            Ok((roots.len() == 2
                && roots
                    .values()
                    .all(|repo| repo.read(cx).head_commit.is_some()))
            .then_some(()))
        })?;
        self.handle
            .update(cx, |_, window, cx| {
                timeline_preview::open(&self.workspace, window, cx)
            })?
            .context("Git timeline")?;
        let check =
            |rows: usize, failed: usize, more: bool, cx: &mut VisualTestAppContext| -> Result<_> {
                wait_for(cx, 10, &format!("{rows} rows, {failed} failures"), |cx| {
                    Ok(
                        timeline_preview::results(self.workspace.read(cx), cx).filter(|state| {
                            state.count == rows
                                && state.failed.len() == failed
                                && state.more == more
                        }),
                    )
                })
            };
        check(300, 0, true, cx)?;
        self.capture("01-first", cx)?;
        cx.update(|cx| timeline_preview::older(&self.workspace, cx))
            .context("Next page")?;
        check(600, 0, true, cx)?;
        self.capture("02-older", cx)?;
        cx.simulate_input(self.handle.into(), "Ada [V2.0] 快照");
        let results = check(2, 0, false, cx)?;
        ensure!(results.selected.as_deref() == Some("inventory"));
        self.capture("03-deep", cx)?;
        cx.simulate_keystrokes(self.handle.into(), "down");
        ensure!(check(2, 0, false, cx)?.selected.as_deref() == Some("ledger"));
        self.capture("04-selection", cx)?;
        cx.simulate_keystrokes(self.handle.into(), "up escape");
        check(300, 0, true, cx)?;
        cx.simulate_input(self.handle.into(), "NoSuchCommit-4789");
        check(0, 0, false, cx)?;
        self.capture("05-empty", cx)?;
        cx.simulate_keystrokes(self.handle.into(), "escape");
        check(300, 0, true, cx)?;
        cx.simulate_input(self.handle.into(), "快照");
        check(2, 0, false, cx)?;
        // Exercise a real Git read failure only in the throwaway second repository.
        let objects = ledger.join(".git/objects");
        let parked = base.join("objects-unavailable");
        ensure!(objects.canonicalize()? == objects && objects.is_dir() && !parked.exists());
        fs::rename(&objects, &parked)?;
        let result = (|| -> Result<()> {
            cx.update(|cx| timeline_preview::refresh(&self.workspace, cx))
                .context("Refresh")?;
            let results = check(1, 1, false, cx)?;
            ensure!(
                results.selected.as_deref() == Some("inventory")
                    && results.failed.first().is_some_and(|name| name == "ledger")
            );
            self.capture("06-partial", cx)
        })();
        fs::rename(&parked, &objects)?;
        result?;
        cx.update(|cx| timeline_preview::refresh(&self.workspace, cx))
            .context("Retry")?;
        check(2, 0, false, cx)?;
        self.capture("07-restored", cx)?;
        // An externally created commit must invalidate the finished index even
        // if the filter and focus have not changed.
        git(
            &ledger,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@localhost.invalid",
                "commit",
                "--quiet",
                "--allow-empty",
                "-m",
                "同步月末库存快照",
            ],
            &[],
        )?;
        check(3, 0, false, cx)?;
        self.capture("07a-refreshed", cx)?;
        // A tag can be the only ref reaching a commit. Neither of these
        // external operations changes the current branch, HEAD or index.
        let message = "仅由标签保留的库存快照";
        let stream = format!(
            "commit refs/tags/stock-only\ncommitter Fixture <fixture@localhost.invalid> 1783500000 +0800\ndata {}\n{message}\n\n",
            message.len()
        );
        git(&ledger, &["fast-import", "--quiet"], stream.as_bytes())?;
        check(4, 0, false, cx)?;
        self.capture("07b-tag-only", cx)?;
        git(&ledger, &["tag", "-d", "stock-only"], &[])?;
        check(3, 0, false, cx)?;
        self.capture("07c-tag-removed", cx)?;
        cx.simulate_keystrokes(self.handle.into(), "escape");
        check(300, 0, true, cx)?;
        cx.simulate_input(self.handle.into(), "ledger ada 快照");
        ensure!(check(1, 0, false, cx)?.selected.as_deref() == Some("ledger"));
        self.capture("08-root", cx)?;
        let focused = |cx: &mut VisualTestAppContext| {
            self.handle.update(cx, |_, window, cx| {
                timeline_preview::search_focused(self.workspace.read(cx), window, cx)
            })
        };
        ensure!(focused(cx)?, "The search field lost focus");
        cx.simulate_keystrokes(self.handle.into(), "tab");
        ensure!(!focused(cx)?, "Tab did not enter the commit list");
        cx.simulate_keystrokes(self.handle.into(), "cmd-f");
        ensure!(focused(cx)?, "Find did not return to the filter");
        if self.compact {
            cx.simulate_keystrokes(self.handle.into(), "enter");
        } else {
            cx.simulate_keystrokes(self.handle.into(), "shift-tab");
            ensure!(!focused(cx)?, "Shift-Tab did not enter the list");
            cx.simulate_keystrokes(self.handle.into(), "cmd-d");
        }
        let correct = wait_for(cx, 10, "the selected change in the correct root", |cx| {
            Ok(timeline_preview::selected_diff(self.workspace.read(cx), cx))
        })?;
        ensure!(correct, "Opened another owner for a shared object");
        self.capture("09-diff", cx)?;
        self.handle
            .update(cx, |_, window, cx| {
                timeline_preview::focus_search(&self.workspace, window, cx)
            })?
            .context("Filter")?;
        cx.simulate_keystrokes(self.handle.into(), "cmd-enter");
        let correct = wait_for(
            cx,
            12,
            "the corresponding selection in the repository log",
            |cx| {
                Ok(timeline_preview::log_matches_diff(
                    self.workspace.read(cx),
                    cx,
                ))
            },
        )?;
        ensure!(correct, "The repository log selected a different commit");
        self.capture("10-revealed", cx)?;
        Ok(())
    }

    fn history(&self, root: &Path, cx: &mut VisualTestAppContext) -> Result<()> {
        self.capture("13-local-history", cx)?;
        let point = point(px(730.), px(699.));
        cx.simulate_mouse_down(
            self.handle.into(),
            point,
            MouseButton::Right,
            Modifiers::none(),
        );
        cx.simulate_mouse_up(
            self.handle.into(),
            point,
            MouseButton::Right,
            Modifiers::none(),
        );
        self.capture("14-history-actions", cx)?;
        self.click(820., 581., cx);
        let started = std::time::Instant::now();
        loop {
            self.settle(cx);
            let visible = cx.update_window(self.handle.into(), |_, window, cx| {
                self.workspace
                    .update(cx, |workspace, cx| workspace.has_active_modal(window, cx))
            })?;
            if visible {
                break;
            }
            ensure!(
                started.elapsed() < Duration::from_secs(8),
                "No rebase preview"
            );
        }
        self.capture("15-rebase-preview", cx)?;
        self.dispatch("menu::Cancel", cx)?;
        let project = cx.read(|cx| self.workspace.read(cx).project().clone());
        let second = root.parent().context("fixture parent")?.join("inventory");
        let project = add_visual_worktree(project, &second, cx)?;
        let (store, id) = wait_for(cx, 10, "second Git root", |cx| {
            let project = project.read(cx);
            Ok(project
                .find_project_path(second.join("src/inventory.rs"), cx)
                .map(|path| (project.worktree_store(), path.worktree_id)))
        })?;
        cx.update(|cx| -> Result<()> {
            TrustedWorktrees::try_get_global(cx)
                .context("missing trust")?
                .update(cx, |trust, cx| {
                    trust.trust(&store, [PathTrust::Worktree(id)].into_iter().collect(), cx)
                });
            Ok(())
        })?;
        wait_for(cx, 10, "two active Git repositories", |cx| {
            Ok((project.read(cx).repositories(cx).len() >= 2).then_some(()))
        })?;
        self.capture("16-roots", cx)?;
        self.click(510., 607., cx);
        self.capture("17-timeline", cx)?;
        self.click(740., 643., cx);
        cx.simulate_input(self.handle.into(), "inventory");
        self.capture("18-filtered-timeline", cx)?;
        self.click(1546., 644., cx);
        wait_for(cx, 8, "another repository's commit", |cx| {
            Ok(self.workspace.read(cx).active_item_as::<CommitView>(cx))
        })?;
        self.capture("19-timeline-diff", cx)?;
        Ok(())
    }

    fn exercise(&self, cx: &mut VisualTestAppContext) -> Result<()> {
        self.capture("01-log", cx)?;
        cx.read(|cx| -> Result<()> {
            let workspace = self.workspace.read(cx);
            ensure!(
                workspace
                    .bottom_dock()
                    .read(cx)
                    .visible_panel()
                    .is_some_and(|panel| panel.persistent_name() == "GitLogPanel"),
                "Git log not visible"
            );
            ensure!(
                workspace
                    .left_dock()
                    .read(cx)
                    .visible_panel()
                    .is_some_and(|panel| panel.persistent_name() == "GitPanel"),
                "Git panel not visible"
            );
            Ok(())
        })?;
        let (x, y) = if self.compact {
            (495., 399.)
        } else {
            (780., 675.)
        };
        self.click(x, y, cx);
        self.capture("02-selection", cx)?;
        if !self.compact {
            self.click(x, y + 72., cx);
            cx.simulate_click(self.handle.into(), point(px(x), px(y)), Modifiers::shift());
            wait_for(cx, 5, "two-revision comparison", |cx| {
                let item = self.workspace.read(cx).active_item_as::<CommitView>(cx);
                Ok(item.filter(|item| {
                    workspace::Item::tab_content_text(item.read(cx), 0, cx).contains('→')
                }))
            })?;
            self.capture("02b-compare-commits", cx)?;
            self.click(x, y, cx);
        }
        self.click(171., 269., cx);
        wait_for(cx, 5, "the working tree diff", |cx| {
            Ok(self.workspace.read(cx).active_item_as::<SoloDiffView>(cx))
        })?;
        self.capture("03-workspace-diff", cx)?;
        if !self.compact {
            self.click(954., 409., cx);
            self.capture("03d-actions", cx)?;
            self.click(772., 84., cx);
            self.click(1560., 86., cx);
            self.capture("03a-unified", cx)?;
            self.click(1527., 86., cx);
            self.capture("03c-after-split", cx)?;
        }
        cx.dispatch_action(self.handle.into(), git_ui::project_diff::Diff);
        wait_for(cx, 5, "the project diff", |cx| {
            Ok(self.workspace.read(cx).active_item_as::<ProjectDiff>(cx))
        })?;
        self.capture("03b-project-diff", cx)?;
        if self.compact {
            let position = point(px(x), px(y));
            cx.simulate_event(
                self.handle.into(),
                gpui::MouseDownEvent {
                    position,
                    click_count: 2,
                    button: MouseButton::Left,
                    ..Default::default()
                },
            );
            cx.simulate_event(
                self.handle.into(),
                gpui::MouseUpEvent {
                    position,
                    click_count: 2,
                    button: MouseButton::Left,
                    ..Default::default()
                },
            );
        } else {
            self.click(1404., 758., cx);
        }
        wait_for(cx, 5, "the historical diff", |cx| {
            Ok(self.workspace.read(cx).active_item_as::<CommitView>(cx))
        })?;
        self.capture("04-commit-diff", cx)?;
        if !self.compact {
            let position = point(px(480.), px(818.));
            cx.simulate_mouse_down(
                self.handle.into(),
                position,
                MouseButton::Right,
                Modifiers::none(),
            );
            cx.simulate_mouse_up(
                self.handle.into(),
                position,
                MouseButton::Right,
                Modifiers::none(),
            );
            self.capture("05-branch", cx)?;
            self.click(1100., 58., cx);
        }
        let (console_x, title_y) = if self.compact {
            (424., 307.)
        } else {
            (484., 607.)
        };
        self.click(console_x, title_y, cx);
        self.capture("06-console", cx)?;
        self.click(console_x + 70., title_y, cx);
        self.capture("07-worktrees", cx)?;
        self.click(if self.compact { 368. } else { 437. }, title_y, cx);
        self.click(171., 269., cx);
        self.settle(cx);
        self.dispatch("git_panel::MoveToNewChangelist", cx)?;
        cx.simulate_input(self.handle.into(), "Stock limits");
        self.capture("08-list-name", cx)?;
        self.dispatch("menu::Confirm", cx)?;
        self.capture("09-changelist", cx)?;
        if !self.compact {
            self.click(1500., 86., cx);
            self.capture("09b-whitespace", cx)?;
            self.click(1386., 207., cx);
            wait_for(cx, 8, "the read-only whitespace comparison", |cx| {
                let workspace = self.workspace.read(cx);
                Ok(workspace
                    .active_item_as::<editor::Editor>(cx)
                    .filter(|editor| editor.read(cx).read_only(cx)))
            })?;
            self.capture("09c-filtered", cx)?;
        }
        Ok(())
    }
}
