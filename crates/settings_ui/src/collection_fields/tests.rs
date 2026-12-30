use super::*;
use gpui::{TestAppContext, VisualTestContext};

fn items(owner: &SettingsWindow) -> Vec<&SettingItem> {
    let mut items = Vec::new();
    for item in owner.pages.iter().flat_map(|page| page.items.iter()) {
        match item {
            SettingsPageItem::SettingItem(item) => items.push(item),
            SettingsPageItem::DynamicItem(group) => items.extend(group.fields.iter().flatten()),
            _ => {}
        }
    }
    items
}

fn field<T: 'static>(owner: &SettingsWindow, path: &'static str) -> SettingField<T> {
    items(owner)
        .into_iter()
        .find(|item| item.field.json_path() == Some(path))
        .and_then(|item| item.field.as_any().downcast_ref::<SettingField<T>>())
        .copied()
        .unwrap_or_else(|| panic!("missing typed field {path}"))
}

#[test]
fn collection_fields_have_native_renderers() {
    let mut renderer = SettingFieldRenderer::default();
    register(&mut renderer);
    let registered = renderer.renderers.borrow();
    for (setting, kind) in [
        ("wrap_guides", TypeId::of::<Vec<usize>>()),
        (
            "private_files",
            TypeId::of::<settings::ExtendingVec<String>>(),
        ),
        (
            "file_scan_exclusions",
            TypeId::of::<settings::SplicingVec>(),
        ),
        (
            "buffer_font_fallbacks",
            TypeId::of::<Vec<settings::FontFamilyName>>(),
        ),
        ("terminal.shell.args", TypeId::of::<Vec<String>>()),
        (
            "language_servers",
            TypeId::of::<Vec<settings::ConfiguredLanguageServer>>(),
        ),
        (
            "prettier.plugins",
            TypeId::of::<collections::HashSet<String>>(),
        ),
    ] {
        assert!(
            registered.contains_key(&kind),
            "missing native control for {setting}"
        );
    }
}

#[gpui::test]
async fn collection_fields_use_the_typed_metadata_including_shell_variants(
    cx: &mut TestAppContext,
) {
    let (workspace, _) = crate::test::keymap_settings_source(cx).await;
    let window = cx.add_window(|window, cx| SettingsWindow::new(Some(workspace), window, cx));
    window
        .read_with(cx, |settings, cx| {
            let fields = items(settings);
            let registered = cx.global::<SettingFieldRenderer>().renderers.borrow();
            for (path, kind, project) in [
                ("wrap_guides", TypeId::of::<Vec<usize>>(), true),
                ("code_quality.exclude", TypeId::of::<Vec<String>>(), true),
                (
                    "code_quality.java_reports",
                    TypeId::of::<Vec<String>>(),
                    true,
                ),
                (
                    "languages.$(language).wrap_guides",
                    TypeId::of::<Vec<usize>>(),
                    true,
                ),
                ("private_files", TypeId::of::<ExtendingVec<String>>(), false),
                ("file_scan_exclusions", TypeId::of::<SplicingVec>(), false),
                ("file_scan_inclusions", TypeId::of::<SplicingVec>(), false),
                ("hidden_files", TypeId::of::<SplicingVec>(), false),
                (
                    "languages.$(language).edit_predictions_disabled_in",
                    TypeId::of::<SplicingVec>(),
                    true,
                ),
                (
                    "buffer_font_fallbacks",
                    TypeId::of::<Vec<FontFamilyName>>(),
                    false,
                ),
                (
                    "ui_font_fallbacks",
                    TypeId::of::<Vec<FontFamilyName>>(),
                    false,
                ),
                (
                    "terminal.font_fallbacks",
                    TypeId::of::<Vec<FontFamilyName>>(),
                    false,
                ),
                ("terminal.shell.args", TypeId::of::<Vec<String>>(), true),
                (
                    "languages.$(language).debuggers",
                    TypeId::of::<Vec<String>>(),
                    true,
                ),
                (
                    "languages.$(language).language_servers",
                    TypeId::of::<Vec<ConfiguredLanguageServer>>(),
                    true,
                ),
                (
                    "languages.$(language).prettier.plugins",
                    TypeId::of::<collections::HashSet<String>>(),
                    true,
                ),
            ] {
                let mut matching = fields
                    .iter()
                    .filter(|item| item.field.json_path() == Some(path));
                let item = matching.next().unwrap_or_else(|| panic!("missing {path}"));
                assert!(matching.next().is_none(), "duplicate {path}");
                assert_eq!(
                    AnySettingField::type_id(item.field.as_ref()),
                    kind,
                    "{path}"
                );
                assert!(registered.contains_key(&kind), "no renderer for {path}");
                assert!(item.files.contains(USER), "{path}");
                assert_eq!(item.files.contains(PROJECT), project, "{path}");
            }
        })
        .expect("settings metadata");
}

#[test]
fn collection_fields_preserve_their_typed_values() {
    let arguments = vec![
        "".to_owned(),
        "  quoted \"a b\"  ".to_owned(),
        r"C:\Program Files\tool".to_owned(),
        " ".to_owned(),
    ];
    assert_eq!(
        parse::<Vec<String>>(arguments.entries(), Kind::Arguments).expect("arguments"),
        arguments
    );
    assert!(parse::<Vec<String>>(arguments.entries(), Kind::Text).is_err());
    assert!(parse::<Vec<String>>(vec!["a\0b".into()], Kind::Arguments).is_err());
    for values in [
        vec!["synthetic-private-value".to_owned()],
        vec!["synthetic-private-value".to_owned(), "".to_owned()],
    ] {
        let summary = Kind::Arguments.summary(&values);
        assert!(!summary.contains("synthetic"));
        assert!(summary.contains(&values.len().to_string()));
    }
    let patterns = settings::SplicingVec(vec!["!*.tmp".into(), "...".into(), "**/build/**".into()]);
    assert_eq!(
        parse::<settings::SplicingVec>(patterns.entries(), Kind::Patterns).expect("patterns"),
        patterns
    );
    let private = settings::ExtendingVec(vec!["**/private/**".to_owned()]);
    assert_eq!(
        parse::<settings::ExtendingVec<String>>(private.entries(), Kind::AdditionalPatterns)
            .expect("private"),
        private
    );
    let servers = vec![
        settings::ConfiguredLanguageServer::from("!jdtls"),
        settings::ConfiguredLanguageServer::from("..."),
        settings::ConfiguredLanguageServer::from("custom"),
    ];
    assert_eq!(
        parse::<Vec<settings::ConfiguredLanguageServer>>(servers.entries(), Kind::Servers)
            .expect("servers"),
        servers
    );
    assert!(
        parse::<Vec<settings::ConfiguredLanguageServer>>(vec!["!".into()], Kind::Servers).is_err()
    );
    let fonts = vec![
        settings::FontFamilyName::from("Noto Sans".to_owned()),
        settings::FontFamilyName::from("系统字体".to_owned()),
    ];
    assert_eq!(
        parse::<Vec<settings::FontFamilyName>>(fonts.entries(), Kind::Text).expect("fonts"),
        fonts
    );
    let plugins =
        parse::<collections::HashSet<String>>(vec!["z".into(), "a".into()], Kind::Plugins)
            .expect("plugins");
    assert_eq!(plugins.entries(), ["a", "z"]);
    assert!(
        parse::<collections::HashSet<String>>(vec!["a".into(), "a".into()], Kind::Plugins).is_err()
    );
    let patterns = vec!["**/*.rs".to_owned(), "synthetic-[".to_owned()];
    for kind in [Kind::AdditionalPatterns, Kind::Patterns] {
        let (row, message) =
            parse::<settings::SplicingVec>(patterns.clone(), kind).expect_err("invalid pattern");
        assert_eq!(row, 1);
        assert!(!message.contains("synthetic"));
    }
    assert!(parse::<settings::SplicingVec>(patterns, Kind::Scopes).is_ok());
}

#[test]
fn collection_fields_quality_exclusions_match_worktree_globs() {
    let kind = Kind::for_field::<Vec<String>>(Some("code_quality.exclude"));
    let patterns = vec!["**/build/**".to_owned(), "**/*.{xml,json}".to_owned()];
    assert_eq!(
        parse::<Vec<String>>(patterns.clone(), kind).expect("globs"),
        patterns
    );
    assert!(parse::<Vec<String>>(vec!["[".into()], kind).is_err());
}

#[test]
fn collection_fields_quality_reports_enforce_the_scanner_policy() {
    let kind = Kind::for_field::<Vec<String>>(Some("code_quality.java_reports"));
    let valid = vec![
        "build reports/pmd.xml".to_owned(),
        "target/dependency-check-report.json".to_owned(),
    ];
    assert_eq!(
        parse::<Vec<String>>(valid.clone(), kind).expect("relative reports"),
        valid
    );
    for invalid in [
        "/absolute/pmd.xml",
        "../pmd.xml",
        "nested/../pmd.xml",
        "https://invalid/report.xml",
        "C:\\reports\\audit.json",
        ".config/report.xml",
        "output/report.txt",
        "output/report.XML",
        "node_modules/report.xml",
        "settings.json",
        "build/credentials.json",
        "output/line\nbreak.xml",
    ] {
        let result = parse::<Vec<String>>(vec!["target/report.xml".into(), invalid.into()], kind);
        let (index, message) = result.expect_err("invalid report path");
        assert_eq!(index, 1);
        assert!(!message.contains(invalid));
    }
}

#[gpui::test]
async fn collection_fields_shell_arguments_and_private_patterns_stay_in_scope(
    cx: &mut TestAppContext,
) {
    let (workspace, _) = crate::test::keymap_settings_source(cx).await;
    let mut arguments = vec![
        "".to_owned(),
        "  words with spaces  ".to_owned(),
        "a\"b".to_owned(),
        r"c:\sample folder".to_owned(),
    ];
    let text = serde_json::json!({
        "terminal":{"shell":{"with_arguments":{"program":"sh","args":arguments}}},
        "private_files":["private/**"],
        "profiles":{"work":{"settings":{}}}
    })
    .to_string();
    cx.update_global::<SettingsStore, _>(|store, cx| {
        store
            .set_user_settings(&text, cx)
            .expect("synthetic settings")
    });
    let preferences = cx.add_window(|window, cx| SettingsWindow::new(Some(workspace), window, cx));
    let mut view = VisualTestContext::from_window(preferences.into(), cx);
    let (args, entries) = preferences
        .read_with(&view, |owner, cx| {
            let args = field::<Vec<String>>(owner, "terminal.shell.args");
            let private = field::<ExtendingVec<String>>(owner, "private_files");
            let entries = Kind::Arguments
                .for_editing(&owner.changes, args, &SettingsUiFile::User, cx)
                .expect("personal arguments");
            assert!(entries == arguments);
            for scope in [
                SettingsUiFile::Layer(UserSettingsLayer::Profile {
                    name: "work".to_owned(),
                    base: settings::ProfileBase::User,
                }),
                SettingsUiFile::Layer(UserSettingsLayer::Preview),
                SettingsUiFile::Project((WorktreeId::from_usize(17), RelPath::empty_arc())),
            ] {
                assert!(owner.changes.value(&scope, args.pick, cx).1.is_some());
                assert!(
                    Kind::Arguments
                        .for_editing(&owner.changes, args, &scope, cx)
                        .is_none()
                );
                assert!(
                    Kind::AdditionalPatterns
                        .for_editing(&owner.changes, private, &scope, cx)
                        .is_none()
                );
            }
            (args, entries)
        })
        .expect("settings");
    let write = args.writer(SettingsUiFile::User);
    let panel = view.update(|window, cx| {
        cx.new(|cx| {
            CollectionEditor::new(
                "Arguments",
                Kind::Arguments,
                &entries,
                move |values, window, cx| {
                    let values = parse::<Vec<String>>(values, Kind::Arguments)?;
                    write(Some(values), window, cx).map_err(|_| (0, "staging failed"))
                },
                window,
                cx,
            )
        })
    });
    panel.update_in(&mut view, |panel, window, cx| {
        panel.add_row(window, cx);
        assert!(panel.confirm(window, cx));
    });
    arguments.push(String::new());
    view.run_until_parked();
    preferences
        .read_with(&view, |owner, cx| {
            let staged = owner
                .changes
                .content(&SettingsUiFile::User, cx)
                .and_then(args.pick);
            assert!(staged == Some(&arguments));
        })
        .expect("argument draft");
}

#[gpui::test]
async fn collection_fields_quality_empty_list_disables_discovery(cx: &mut TestAppContext) {
    let (workspace, _) = crate::test::keymap_settings_source(cx).await;
    let preferences = cx.add_window(|window, cx| SettingsWindow::new(Some(workspace), window, cx));
    let mut view = VisualTestContext::from_window(preferences.into(), cx);
    let field = preferences
        .read_with(&view, |owner, _| {
            field::<Vec<String>>(owner, "code_quality.java_reports")
        })
        .expect("settings");
    let write = field.writer(SettingsUiFile::User);
    let kind = Kind::for_field::<Vec<String>>(field.json_path);
    let popup = view.update(|window, cx| {
        cx.new(|cx| {
            CollectionEditor::new(
                "Java Build Reports",
                kind,
                &[],
                move |rows, window, cx| {
                    let reports = parse::<Vec<String>>(rows, kind)?;
                    write(Some(reports), window, cx).map_err(|_| (0, "staging failed"))
                },
                window,
                cx,
            )
        })
    });
    popup.update_in(&mut view, |panel, window, cx| {
        panel.remove_row(0, window, cx);
        assert!(panel.confirm(window, cx));
    });
    view.run_until_parked();
    preferences
        .read_with(&view, |owner, cx| {
            let reports = owner
                .changes
                .content(&SettingsUiFile::User, cx)
                .and_then(field.pick);
            assert!(reports.is_some_and(Vec::is_empty));
        })
        .expect("pending report configuration");
}

#[test]
fn collection_fields_require_positive_columns_and_allow_an_empty_list() {
    assert_eq!(
        parse::<Vec<usize>>(vec!["120".into(), "80".into()], Kind::Columns).expect("columns"),
        [120, 80]
    );
    assert!(
        parse::<Vec<usize>>(vec![], Kind::Columns)
            .expect("clear guides")
            .is_empty()
    );
    for invalid in ["", "0", "-5", "1.5", "abc", "9999999999999999999999999"] {
        let error = parse::<Vec<usize>>(vec!["80".into(), invalid.into()], Kind::Columns)
            .expect_err("invalid column");
        assert_eq!(error.0, 1);
    }
}

#[gpui::test]
async fn collection_fields_stage_the_captured_language_only(cx: &mut TestAppContext) {
    let (workspace, _) = crate::test::keymap_settings_source(cx).await;
    let preferences = cx.add_window(|window, cx| SettingsWindow::new(Some(workspace), window, cx));
    let mut view = VisualTestContext::from_window(preferences.into(), cx);
    let field = preferences
        .read_with(&view, |owner, _| {
            field::<Vec<usize>>(owner, "languages.$(language).wrap_guides")
        })
        .expect("settings window");
    let write = with_language(Some("Rust".into()), || field.writer(SettingsUiFile::User));
    with_language(Some("Java".into()), || {
        view.update(|window, cx| write(Some(vec![92, 121]), window, cx).expect("stage guides"));
        view.run_until_parked();
    });
    preferences
        .read_with(&view, |settings, cx| {
            let content = settings
                .changes
                .content(&SettingsUiFile::User, cx)
                .expect("draft");
            assert_eq!(
                with_language(Some("Rust".into()), || (field.pick)(content).cloned()),
                Some(vec![92, 121])
            );
            assert!(with_language(Some("Java".into()), || (field.pick)(content).is_none()));
            assert!(content.project.all_languages.defaults.wrap_guides.is_none());
            assert!(
                SettingsStore::global(cx)
                    .raw_user_settings()
                    .is_none_or(|user| user
                        .content
                        .project
                        .all_languages
                        .defaults
                        .wrap_guides
                        .is_none())
            );
        })
        .expect("read draft");
}

fn settle(view: &mut VisualTestContext) {
    view.run_until_parked();
    for _ in 0..3 {
        view.update(|window, cx| {
            window.simulate_next_frame(cx);
        });
        view.run_until_parked();
    }
}

fn add_with_keyboard(editor: &Entity<CollectionEditor>, view: &mut VisualTestContext) {
    let before = editor.read_with(view, |panel, _| panel.rows.len());
    for _ in 0..(4 * before + 3) {
        if editor.update_in(view, |panel, window, cx| {
            assert!(
                panel.scope.contains_focused(window, cx),
                "Tab escaped the list"
            );
            panel.add.is_focused(window)
        }) {
            break;
        }
        view.simulate_keystrokes("tab");
        settle(view);
    }
    editor.update_in(view, |panel, window, _| {
        assert!(panel.add.is_focused(window))
    });
    view.simulate_keystrokes("enter");
    view.simulate_event(gpui::KeyUpEvent {
        keystroke: gpui::Keystroke::parse("enter").expect("Enter"),
    });
    settle(view);
    editor.update_in(view, |panel, window, cx| {
        assert_eq!(panel.rows.len(), before + 1);
        assert!(
            panel
                .rows
                .last()
                .expect("new row")
                .focus_handle(cx)
                .is_focused(window)
        );
    });
}

fn click_row_action(view: &mut VisualTestContext, row: &'static str, icon: &'static str) {
    let row = view.debug_bounds(row).expect("visible row");
    let action = view.debug_bounds(icon).expect("row action");
    view.simulate_click(
        point(action.center().x, row.center().y),
        gpui::Modifiers::none(),
    );
    settle(view);
}

#[derive(Clone, Copy, PartialEq)]
enum ListChange {
    Reload,
    ReloadUnderDraft,
    Draft,
    OtherField,
    OtherScope,
}

async fn check_open_list(change: ListChange, cx: &mut TestAppContext) {
    let (workspace, _) = crate::test::keymap_settings_source(cx).await;
    let initial = if change == ListChange::ReloadUnderDraft {
        70
    } else {
        80
    };
    let reload = |guides: usize, cx: &mut TestAppContext| {
        let text = serde_json::json!({"wrap_guides": [guides], "vim_mode": true}).to_string();
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.set_user_settings(&text, cx).expect("load fixture");
        });
    };
    cx.update_global::<SettingsStore, _>(|store, cx| {
        let text = serde_json::json!({"wrap_guides": [initial]}).to_string();
        store.set_user_settings(&text, cx).expect("initial guides");
    });
    let popup = Rc::new(RefCell::new(None));
    let _watch = cx.update({
        let popup = popup.clone();
        move |cx| {
            let keys = settings::KeymapFile::load_asset_allow_partial_failure(
                settings::DEFAULT_KEYMAP_PATH,
                cx,
            )
            .expect("platform bindings");
            cx.bind_keys(keys);
            cx.observe_new(move |_: &mut CollectionEditor, _, cx| {
                popup.replace(Some(cx.weak_entity()));
            })
        }
    });
    let preferences = cx.add_window(|window, cx| {
        window.activate_window();
        SettingsWindow::new(Some(workspace), window, cx)
    });
    let mut view = VisualTestContext::from_window(preferences.into(), cx);
    view.simulate_resize(gpui::size(px(626.), px(680.)));
    let stage = |guides, view: &mut VisualTestContext| {
        preferences
            .update(view, |owner, _, cx| {
                owner.stage(
                    SettingsUiFile::User,
                    |content, _| {
                        content.project.all_languages.defaults.wrap_guides = Some(vec![guides]);
                    },
                    cx,
                );
            })
            .expect("stage synthetic guides");
    };
    if change == ListChange::ReloadUnderDraft {
        stage(80, &mut view);
    }
    settle(&mut view);
    view.simulate_input("#wrap_guides");
    settle(&mut view);
    let trigger = view
        .debug_bounds("settings-list-wrap_guides")
        .expect("guides");
    view.simulate_click(trigger.center(), gpui::Modifiers::none());
    settle(&mut view);
    let editor = popup
        .borrow()
        .as_ref()
        .and_then(WeakEntity::upgrade)
        .expect("open guides");
    editor.read_with(&view, |editor, _| assert_eq!(editor.initial, ["80"]));
    match change {
        ListChange::Reload | ListChange::ReloadUnderDraft => reload(90, cx),
        ListChange::OtherField => reload(80, cx),
        ListChange::Draft => stage(90, &mut view),
        ListChange::OtherScope => {}
    }
    settle(&mut view);
    add_with_keyboard(&editor, &mut view);
    view.simulate_input("100");
    if change == ListChange::OtherScope {
        preferences
            .update(&mut view, |owner, _, _| {
                owner.current_file = SettingsUiFile::Layer(UserSettingsLayer::Preview);
            })
            .expect("switch scope");
        editor.update_in(&mut view, |editor, window, cx| {
            assert!(
                !editor.confirm(window, cx),
                "old callback cannot write either scope"
            );
        });
    } else {
        view.simulate_keystrokes("enter");
    }
    settle(&mut view);
    if change == ListChange::OtherField {
        assert!(view.debug_bounds("settings-collection-editor").is_none());
    } else {
        editor.read_with(&view, |editor, cx| {
            assert_eq!(
                editor.issue,
                Some((0, ui::t("Settings changed. Reopen this list.")))
            );
            assert_eq!(
                editor
                    .rows
                    .iter()
                    .map(|row| row.read(cx).text(cx))
                    .collect::<Vec<_>>(),
                ["80", "100"]
            );
        });
        if change != ListChange::OtherScope {
            assert!(view.debug_bounds("settings-collection-editor").is_some());
        }
    }
    preferences
        .read_with(&view, |owner, cx| {
            let content = owner
                .changes
                .content(&SettingsUiFile::User, cx)
                .expect("user content");
            let expected = match change {
                ListChange::OtherField => vec![80, 100],
                ListChange::Reload | ListChange::Draft => vec![90],
                ListChange::ReloadUnderDraft | ListChange::OtherScope => vec![80],
            };
            assert_eq!(
                content.project.all_languages.defaults.wrap_guides.as_ref(),
                Some(&expected)
            );
            if change == ListChange::OtherField {
                assert_eq!(content.vim_mode, Some(true));
            }
            assert_eq!(
                owner.changes.modified(&SettingsUiFile::User),
                matches!(
                    change,
                    ListChange::ReloadUnderDraft | ListChange::Draft | ListChange::OtherField
                )
            );
            assert!(
                !owner
                    .changes
                    .modified(&SettingsUiFile::Layer(UserSettingsLayer::Preview))
            );
        })
        .expect("preserved latest source");
}

#[gpui::test]
async fn collection_fields_open_list_rejects_external_replacement(cx: &mut TestAppContext) {
    check_open_list(ListChange::Reload, cx).await;
}

#[gpui::test]
async fn collection_fields_open_list_checks_external_value_under_draft(cx: &mut TestAppContext) {
    check_open_list(ListChange::ReloadUnderDraft, cx).await;
}

#[gpui::test]
async fn collection_fields_open_list_rejects_changed_draft(cx: &mut TestAppContext) {
    check_open_list(ListChange::Draft, cx).await;
}

#[gpui::test]
async fn collection_fields_open_list_preserves_unrelated_reload(cx: &mut TestAppContext) {
    check_open_list(ListChange::OtherField, cx).await;
}

#[gpui::test]
async fn collection_fields_open_list_rejects_scope_switch(cx: &mut TestAppContext) {
    check_open_list(ListChange::OtherScope, cx).await;
}

#[gpui::test]
async fn collection_fields_open_list_distinguishes_language_edits_from_navigation(
    cx: &mut TestAppContext,
) {
    let (workspace, _) = crate::test::keymap_settings_source(cx).await;
    let reload = |java: usize, cx: &mut TestAppContext| {
        let content = serde_json::json!({
            "wrap_guides": [72],
            "languages": {"Rust": {"wrap_guides": [80]}, "Java": {"wrap_guides": [java]}}
        });
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store
                .set_user_settings(&content.to_string(), cx)
                .expect("language preferences");
        });
    };
    reload(90, cx);
    let preferences = cx.add_window(|window, cx| SettingsWindow::new(Some(workspace), window, cx));
    let mut view = VisualTestContext::from_window(preferences.into(), cx);
    let guides = preferences
        .update(&mut view, |owner, _, _| {
            owner.sub_page_stack.push(SubPage::new(
                SubPageLink {
                    title: "Rust".into(),
                    r#type: SubPageType::Language,
                    description: None,
                    search_aliases: &[],
                    json_path: Some("languages.Rust"),
                    in_json: true,
                    files: USER | PROJECT,
                    render: |_, _, _, _| div().into_any_element(),
                },
                "Languages".into(),
            ));
            field::<Vec<usize>>(owner, "languages.$(language).wrap_guides")
        })
        .expect("language binding");
    let open = |view: &mut VisualTestContext| {
        view.update(|window, cx| {
            open_list(
                "Wrap Guides",
                guides,
                SettingsUiFile::User,
                Some("Rust".into()),
                window,
                cx,
            )
            .expect("Rust list")
        })
    };
    let first = open(&mut view);
    first.read_with(&view, |editor, _| assert_eq!(editor.initial, ["80"]));
    reload(91, cx);
    with_language(Some("Java".into()), || {
        first.update_in(&mut view, |editor, window, cx| {
            editor.push("100", window, cx);
            assert!(editor.confirm(window, cx));
        });
        assert_eq!(capture_language().as_deref(), Some("Java"));
    });
    let stale = open(&mut view);
    stale.read_with(&view, |editor, _| assert_eq!(editor.initial, ["80", "100"]));
    preferences
        .update(&mut view, |owner, _, _| owner.sub_page_stack.clear())
        .expect("leave language page");
    stale.update_in(&mut view, |editor, window, cx| {
        editor.push("120", window, cx);
        assert!(!editor.confirm(window, cx));
        assert_eq!(
            editor.issue,
            Some((0, ui::t("Settings changed. Reopen this list.")))
        );
    });
    preferences
        .read_with(&view, |owner, cx| {
            let draft = owner
                .changes
                .content(&SettingsUiFile::User, cx)
                .expect("draft");
            let current = |name: &'static str| {
                with_language(Some(name.into()), || (guides.pick)(draft).cloned())
            };
            assert_eq!(current("Rust"), Some(vec![80, 100]));
            assert_eq!(current("Java"), Some(vec![91]));
            assert_eq!(
                draft.project.all_languages.defaults.wrap_guides,
                Some(vec![72])
            );
        })
        .expect("language-specific changes");
}

#[gpui::test]
async fn collection_fields_edit_guides_without_writing_before_apply(cx: &mut TestAppContext) {
    let (workspace, _) = crate::test::keymap_settings_source(cx).await;
    let panel = Rc::new(RefCell::new(None));
    let observer = panel.clone();
    let subscription = cx.update(|cx| {
        let keys = settings::KeymapFile::load_asset_allow_partial_failure(
            settings::DEFAULT_KEYMAP_PATH,
            cx,
        )
        .expect("default platform keys");
        cx.bind_keys(keys);
        cx.observe_new(move |_: &mut CollectionEditor, _, cx| {
            observer.replace(Some(cx.weak_entity()));
        })
    });
    let fs = cx.read(|cx| <dyn fs::Fs>::global(cx).as_fake());
    let before = fs.write_count_for_path(paths::settings_file());
    let preferences = cx.add_window(|window, cx| {
        window.activate_window();
        SettingsWindow::new(Some(workspace), window, cx)
    });
    let mut view = VisualTestContext::from_window(preferences.into(), cx);
    view.simulate_resize(gpui::size(px(626.), px(680.)));
    view.simulate_accessibility_activation();
    settle(&mut view);
    view.simulate_input("#wrap_guides");
    settle(&mut view);
    let open = |view: &mut VisualTestContext| {
        let bounds = view
            .debug_bounds("settings-list-wrap_guides")
            .expect("guides trigger");
        view.simulate_click(bounds.center(), gpui::Modifiers::none());
        settle(view);
        panel
            .borrow()
            .as_ref()
            .and_then(WeakEntity::upgrade)
            .expect("open guides")
    };
    let editor = open(&mut view);
    view.simulate_input("bad");
    view.simulate_keystrokes("enter");
    settle(&mut view);
    view.update(|window, _| {
        let tree: serde_json::Value = serde_json::from_str(
            &window
                .debug_a11y_tree_json()
                .expect("settings accessibility"),
        )
        .expect("tree JSON");
        let nodes = tree["nodes"].as_object().expect("nodes");
        for (role, name) in [
            ("Dialog", ui::t("Wrap Guides")),
            ("Button", ui::t("Add column")),
            ("Alert", ui::t("Enter a positive whole number.")),
        ] {
            assert!(
                nodes
                    .values()
                    .any(|node| { node["aria"]["role"] == role && node["aria"]["label"] == name }),
                "missing {role} for {name}"
            );
        }
    });
    editor.update_in(&mut view, |editor, window, cx| {
        assert_eq!(editor.issue.map(|issue| issue.0), Some(0));
        let row = editor.rows.first().expect("first guide");
        assert_eq!(row.read(cx).text(cx), "bad");
        assert!(row.focus_handle(cx).is_focused(window));
    });
    assert!(
        !preferences
            .read_with(&view, |owner, _| owner.changes.dirty())
            .expect("settings")
    );
    let select_all = if cfg!(target_os = "macos") {
        "cmd-a"
    } else {
        "ctrl-a"
    };
    view.simulate_keystrokes(select_all);
    view.simulate_input("120");
    add_with_keyboard(&editor, &mut view);
    view.simulate_input("80");
    let popup = view
        .debug_bounds("settings-collection-editor")
        .expect("visible editor");
    assert!(popup.left() >= px(0.) && popup.right() <= px(626.));
    assert!(popup.top() >= px(0.) && popup.bottom() <= px(680.));
    click_row_action(&mut view, "collection-input-1", "ICON-ArrowUp");
    editor.read_with(&view, |panel, cx| {
        assert_eq!(
            panel.rows.first().expect("moved row").read(cx).text(cx),
            "80"
        );
    });
    add_with_keyboard(&editor, &mut view);
    click_row_action(&mut view, "collection-input-2", "ICON-Trash");
    view.simulate_keystrokes("enter");
    settle(&mut view);
    assert!(view.debug_bounds("settings-collection-editor").is_none());
    let draft = |view: &VisualTestContext| {
        preferences
            .read_with(view, |owner, cx| {
                owner
                    .changes
                    .content(&SettingsUiFile::User, cx)
                    .and_then(|content| content.project.all_languages.defaults.wrap_guides.clone())
            })
            .expect("settings")
    };
    assert_eq!(draft(&view), Some(vec![80, 120]));
    let reopened = open(&mut view);
    reopened.read_with(&view, |editor, _| assert_eq!(editor.initial, ["80", "120"]));
    view.simulate_keystrokes(select_all);
    view.simulate_input("130");
    view.simulate_keystrokes("escape");
    settle(&mut view);
    assert!(view.debug_bounds("settings-collection-editor").is_none());
    assert_eq!(draft(&view), Some(vec![80, 120]));
    assert_eq!(fs.write_count_for_path(paths::settings_file()), before);
    view.simulate_keystrokes(if cfg!(target_os = "macos") {
        "cmd-s"
    } else {
        "ctrl-s"
    });
    settle(&mut view);
    assert_eq!(fs.write_count_for_path(paths::settings_file()), before + 1);
    let text = String::from_utf8(
        fs.read_file_sync(paths::settings_file())
            .expect("saved settings"),
    )
    .expect("UTF-8");
    let saved: SettingsContent = settings::parse_json_with_comments(&text).expect("settings JSONC");
    assert_eq!(
        saved.project.all_languages.defaults.wrap_guides,
        Some(vec![80, 120])
    );
    drop(subscription);
}
