use super::*;
use agent_ui::AgentPanel;
use anyhow::ensure;
use editor::Editor;
use fs::Fs as _;
use project::{
    symbol_index::{RootIndexState, SymbolIndex},
    trusted_worktrees::{self, PathTrust, TrustedWorktrees},
};
use serde_json::json;
use std::{
    cell::RefCell,
    sync::atomic::{AtomicBool, Ordering},
};
use theme::ActiveTheme as _;

const FILE: &str = "/dispatch/src/Pricing.java";
const OVERLOADS: &str = "    int fee(int n) { return n; } int fee(long n) { return 7; }";
const SECOND: &str = "int fee(long n) { return 7; }";
const UNSAVED: &str = "int freight(long n) { return 8; }";

pub(super) fn requested(output: &Path) -> bool {
    output.ends_with("selection-dark") || output.ends_with("selection-light")
}

fn settle(cx: &VisualTestAppContext) {
    cx.run_until_parked();
    cx.advance_clock(Duration::from_millis(700));
    cx.run_until_parked();
}

pub(super) fn preview(
    output: &Path,
    app_state: Arc<AppState>,
    cx: &mut VisualTestAppContext,
) -> Result<()> {
    let theme = if output.ends_with("selection-dark") {
        "Luma Dark"
    } else {
        "Luma Light"
    };
    std::fs::create_dir_all(output)?;
    let settings = json!({
        "theme": theme, "ui_language": "zh-CN", "load_direnv": "disabled",
        "enable_language_server": false, "code_quality": {"automatic": false},
        "agent": {"default_width": 490}, "title_bar": {"show_sign_in": false}
    });
    cx.update_global::<settings::SettingsStore, _>(|store, cx| {
        store.set_user_settings(&settings.to_string(), cx).result()
    })?;
    let fs = app_state.fs.as_fake();
    app_state.languages.add(language::markdown_lang());
    let source = |methods: &str| {
        if methods.is_empty() {
            String::new()
        } else {
            format!("package dispatch;\n\nclass Pricing {{\n{methods}\n}}\n")
        }
    };
    cx.foreground_executor.block_test(fs.insert_tree(
        "/dispatch",
        json!({"src":{"Pricing.java":source(OVERLOADS)}}),
    ));
    let indexes = Rc::new(RefCell::new(Vec::new()));
    let _index_observer = cx.update({
        let indexes = indexes.clone();
        |cx| {
            cx.observe_new(move |_: &mut SymbolIndex, _, cx| {
                indexes.borrow_mut().push(cx.entity_id());
            })
        }
    });
    let project = cx.update(|cx| -> Result<_> {
        let registry = theme::ThemeRegistry::global(cx);
        theme_settings::load_user_theme(
            &registry,
            include_bytes!("../../../../assets/themes/luma/luma.json"),
        )?;
        theme::GlobalTheme::update_theme(cx, registry.get(theme)?);
        trusted_worktrees::init(Default::default(), cx);
        file_finder::init_search_everywhere(cx, command_palette::searchable_command_name);
        let bindings = settings::KeymapFile::load_asset_allow_partial_failure(
            "keymaps/default-macos.json",
            cx,
        )?;
        cx.bind_keys(bindings);
        Ok(Project::local(
            app_state.client.clone(),
            app_state.managed_resources.clone(),
            app_state.user_store.clone(),
            app_state.languages.clone(),
            app_state.fs.clone(),
            Some(Default::default()),
            project::LocalProjectFlags {
                init_worktree_trust: false,
                watch_global_configs: false,
            },
            cx,
        ))
    })?;
    let project = add_visual_worktree(project, Path::new("/dispatch"), cx)?;
    let path = cx.update(|cx| -> Result<_> {
        let project = project.read(cx);
        let store = project.worktree_store();
        let path = project
            .find_project_path(FILE, cx)
            .context("Missing Pricing.java")?;
        ensure!(project.fs().is_fake() && project.visible_worktrees(cx).count() == 1);
        let trust = TrustedWorktrees::try_get_global(cx).context("Missing test trust store")?;
        trust.update(cx, |trust, cx| {
            trust.trust(
                &store,
                [PathTrust::Worktree(path.worktree_id)]
                    .into_iter()
                    .collect(),
                cx,
            );
        });
        Ok(path)
    })?;
    let handle = open_visual_window(
        cx,
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds {
                origin: point(px(0.), px(0.)),
                size: size(px(1320.), px(690.)),
            })),
            focus: false,
            show: false,
            ..Default::default()
        },
        {
            let project = project.clone();
            move |window, cx| {
                let workspace = cx.new(|cx| Workspace::new(None, project, app_state, window, cx));
                cx.new(|cx| MultiWorkspace::new(workspace, window, cx))
            }
        },
    )?;
    let workspace = handle.update(cx, |multi, window, cx| {
        let workspace = multi.workspace().clone();
        window.focus(&workspace.focus_handle(cx), cx);
        workspace
    })?;
    settle(cx);
    ensure!(
        indexes.borrow().len() == 1,
        "Expected Search Everywhere to own the project index"
    );
    let index = cx.update(|cx| SymbolIndex::shared(project.clone(), cx));
    let root = cx
        .read(|cx| index.read(cx).root_progress(path.worktree_id))
        .context("Missing root")?;
    ensure!(
        root.state == RootIndexState::Ready && root.progress.parsed == 1,
        "{root:?}"
    );
    ensure!(cx.read(|cx| project.read(cx).get_open_buffer(&path, cx).is_none()));
    let sent = Arc::new(AtomicBool::new(false));
    let reread = Arc::new(AtomicBool::new(false));
    let writes = fs.write_count_for_path(FILE);
    let capture = |name: &str, cx: &mut VisualTestAppContext| -> Result<()> {
        settle(cx);
        for _ in 0..3 {
            handle.update(cx, |_, window, cx| {
                window.simulate_next_frame(cx);
                window.refresh();
            })?;
            cx.run_until_parked();
        }
        ensure!(handle.update(cx, |_, window, _| !window.is_window_active())?);
        ensure!(!sent.load(Ordering::Acquire));
        ensure!(!reread.load(Ordering::Acquire), "Source was loaded again");
        ensure!(
            fs.write_count_for_path(FILE) == writes,
            "Unexpected source write"
        );
        ensure!(indexes.borrow().as_slice() == [index.entity_id()]);
        cx.read(|cx| -> Result<()> {
            ensure!(cx.theme().name.as_ref() == theme);
            ensure!(
                project
                    .read(cx)
                    .language_server_statuses(cx)
                    .next()
                    .is_none()
            );
            ensure!(index.read(cx).root_progress(path.worktree_id) == Some(root));
            Ok(())
        })?;
        let mut file = tempfile::NamedTempFile::new_in(output)?;
        cx.capture_screenshot(handle.into())?
            .write_to(&mut file, image::ImageFormat::Png)?;
        file.persist(output.join(format!("{name}.png")))?;
        println!(
            "Captured {name} active=false sent=false servers=0 indexes=1 id={} generation={}",
            index.entity_id().as_u64(),
            root.generation
        );
        Ok(())
    };
    let modal = |cx: &mut VisualTestAppContext| {
        handle.update(cx, |_, window, cx| {
            workspace.update(cx, |workspace, cx| workspace.has_active_modal(window, cx))
        })
    };
    let search = |query: &str, cx: &mut VisualTestAppContext| -> Result<()> {
        cx.dispatch_action(handle.into(), zed_actions::search::FindSymbol);
        settle(cx);
        ensure!(modal(cx)?, "Find Symbol did not open");
        cx.simulate_input(handle.into(), query);
        settle(cx);
        Ok(())
    };
    let jump =
        |expected: &str, column: usize, cx: &mut VisualTestAppContext| -> Result<Entity<Editor>> {
            cx.simulate_keystrokes(handle.into(), "enter");
            settle(cx);
            ensure!(!modal(cx)?, "Find Symbol did not navigate");
            let editor = cx
                .read(|cx| workspace.read(cx).active_item_as::<Editor>(cx))
                .context("Missing editor")?;
            ensure!(cx.read(|cx| workspace.read(cx).active_project_path(cx)) == Some(path.clone()));
            editor.update(cx, |editor, cx| -> Result<()> {
                let selection = editor
                    .selections
                    .newest::<language::Point>(&editor.display_snapshot(cx));
                println!(
                    "Find Symbol {expected} {:?}..{:?}",
                    selection.start, selection.end
                );
                ensure!(selection.start == language::Point::new(3, column as u32));
                ensure!(selection.end == language::Point::new(3, (column + expected.len()) as u32));
                Ok(())
            })?;
            Ok(editor)
        };
    let first = OVERLOADS.find("fee").context("Missing first name")?;
    let second = OVERLOADS.rfind("fee").context("Missing second name")?;
    ensure!(first < second);
    search("fee", cx)?;
    cx.simulate_keystrokes(handle.into(), "down");
    capture("01-search-overloads", cx)?;
    let editor = jump("fee", second, cx)?;
    capture("02-search-jump", cx)?;
    fs.before_load_bytes(
        FILE,
        Box::pin({
            let reread = reread.clone();
            async move { reread.store(true, Ordering::Release) }
        }),
    );

    let connection = StubAgentConnection::new();
    connection.set_next_prompt_action({
        let sent = sent.clone();
        move |_, _| {
            sent.store(true, Ordering::Release);
            anyhow::bail!("The preview must leave the prompt unsent")
        }
    });
    // MessageEditor delegates focus to its private Editor. Inspect the real
    // completion menu without introducing a second provider for the fixture.
    let editors = Rc::new(RefCell::new(Vec::new()));
    let editor_observer = cx.update({
        let editors = editors.clone();
        |cx| {
            cx.observe_new(move |_: &mut Editor, _, cx| {
                editors.borrow_mut().push(cx.weak_entity());
            })
        }
    });
    let panel = handle.update(cx, |_, window, cx| {
        let panel = workspace.update(cx, |workspace, cx| {
            let panel = cx.new(|cx| AgentPanel::test_new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });
        panel.update(cx, |panel, cx| {
            panel.open_draft_with_server(Rc::new(StubAgentServer::new(connection)), window, cx);
        });
        workspace.update(cx, |workspace, cx| {
            workspace.open_panel::<AgentPanel>(window, cx);
        });
        panel
    })?;
    settle(cx);
    let thread = cx
        .read(|cx| panel.read(cx).active_thread_view(cx))
        .context("No offline draft")?;
    let draft = cx.read(|cx| thread.read(cx).message_editor.clone());
    let prompt = cx
        .read(|cx| {
            editors
                .borrow()
                .iter()
                .filter_map(|editor| editor.upgrade())
                .find(|editor| editor.focus_handle(cx) == draft.focus_handle(cx))
        })
        .context("Missing prompt editor")?;
    drop(editor_observer);
    let mention = |name: &str, cx: &mut VisualTestAppContext| -> Result<Vec<String>> {
        handle.update(cx, |_, window, cx| {
            draft.update(cx, |draft, cx| draft.clear(window, cx));
            window.focus(&draft.focus_handle(cx), cx);
        })?;
        settle(cx);
        cx.simulate_input(handle.into(), &format!("@symbol {name}"));
        settle(cx);
        ensure!(cx.read(|cx| draft.read(cx).text(cx)) == format!("@symbol {name}"));
        let labels = cx
            .read(|cx| prompt.read(cx).current_completions())
            .unwrap_or_default()
            .into_iter()
            .map(|completion| completion.label.text)
            .collect::<Vec<_>>();
        println!("Agent candidates {labels:?}");
        Ok(labels)
    };
    let attach = |name: &str, expected: &str, cx: &mut VisualTestAppContext| -> Result<()> {
        cx.dispatch_action(handle.into(), editor::actions::ConfirmCompletion::default());
        settle(cx);
        let task = draft.update(cx, |draft, cx| draft.draft_contents(cx));
        let blocks = cx.foreground_executor.block_test(task)?;
        let [
            acp_v2::ContentBlock::Resource(acp_v2::EmbeddedResource {
                resource: acp_v2::EmbeddedResourceResource::TextResourceContents(resource),
                ..
            }),
        ] = blocks.as_slice()
        else {
            anyhow::bail!("Expected exactly one embedded text resource")
        };
        let uri = acp_thread::MentionUri::Symbol {
            abs_path: FILE.into(),
            name: name.to_owned(),
            line_range: 3..=3,
        };
        ensure!(resource.uri == uri.to_uri().to_string());
        ensure!(
            resource.text == expected,
            "Unexpected draft body {:?}",
            resource.text
        );
        println!("Draft body {expected:?}");
        ensure!(cx.read(|cx| panel.read(cx).active_thread_is_draft(cx)));
        Ok(())
    };
    let candidates = mention("fee", cx)?;
    cx.simulate_keystrokes(handle.into(), "down");
    capture("03-agent-overloads", cx)?;
    attach("fee", SECOND, cx)?;
    capture("04-agent-draft", cx)?;
    ensure!(
        candidates
            == [
                format!("fee Pricing.java L4:{}", first + 1),
                format!("fee Pricing.java L4:{}", second + 1)
            ]
    );

    let buffer = cx
        .read(|cx| editor.read(cx).active_buffer(cx))
        .context("Missing Pricing.java")?;
    let edit = |methods: &str, cx: &mut VisualTestAppContext| -> Result<()> {
        handle.update(cx, |_, window, cx| {
            window.focus(&editor.focus_handle(cx), cx);
            buffer.update(cx, |buffer, cx| buffer.set_text(source(methods), cx));
        })?;
        settle(cx);
        ensure!(cx.read(|cx| buffer.read(cx).is_dirty()));
        ensure!(
            cx.foreground_executor
                .block_test(fs.load(Path::new(FILE)))?
                == source(OVERLOADS)
        );
        Ok(())
    };
    edit(&format!("    {UNSAVED}"), cx)?;
    search("freight", cx)?;
    capture("05-search-dirty", cx)?;
    ensure!(jump("freight", 8, cx)? == editor);
    ensure!(mention("freight", cx)? == ["freight Pricing.java L4"]);
    capture("06-agent-dirty", cx)?;
    attach("freight", UNSAVED, cx)?;
    capture("07-unsaved-draft", cx)?;
    edit("", cx)?;
    for query in ["freight", "fee"] {
        handle.update(cx, |_, window, cx| {
            window.focus(&editor.focus_handle(cx), cx)
        })?;
        search(query, cx)?;
        if query == "fee" {
            capture("08-search-deleted", cx)?;
        }
        cx.simulate_keystrokes(handle.into(), "enter");
        settle(cx);
        ensure!(modal(cx)?, "Deleted symbol {query} still navigated");
        cx.simulate_keystrokes(handle.into(), "escape");
        ensure!(
            mention(query, cx)?.is_empty(),
            "Deleted symbol {query} appeared in Agent"
        );
    }
    capture("09-agent-deleted", cx)?;
    ensure!(cx.update(|cx| SymbolIndex::shared(project.clone(), cx)) == index);
    handle.update(cx, |_, window, _| window.remove_window())?;
    cx.run_until_parked();
    Ok(())
}
