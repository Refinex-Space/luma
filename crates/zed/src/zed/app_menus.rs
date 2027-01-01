use collab_ui::collab_panel;
use gpui::{App, Menu, MenuItem, OsAction};
use project::DisableAiSettings;
use release_channel::ReleaseChannel;
use settings::Settings;
use terminal_view::terminal_panel;
use zed_actions::{Quit, assistant, debug_panel, dev, git_panel, project_panel};

// On Windows and Linux, OpenApplicationMenu addresses the untranslated name.
fn menu_title(name: &'static str) -> &'static str {
    if cfg!(target_os = "macos") {
        ui::t(name)
    } else {
        name
    }
}

fn tool_windows() -> MenuItem {
    MenuItem::submenu(Menu::new(ui::t("Tool Windows")).items([
        MenuItem::action(ui::t("Project"), project_panel::ToggleFocus),
        MenuItem::action(
            ui::t("Bookmarks"),
            project_bookmarks::ToggleProjectBookmarks,
        ),
        MenuItem::action(ui::t("Find"), zed_actions::search::ToggleFindPanel),
        MenuItem::action(ui::t("Run"), terminal_panel::ShowRun),
        MenuItem::action(ui::t("Debug"), debug_panel::ToggleFocus),
        MenuItem::action(ui::t("Problems"), diagnostics::ToggleProblems),
        MenuItem::action(ui::t("Structure"), outline_panel::ToggleFocus),
        MenuItem::action(
            ui::t("Services"),
            debugger_ui::spring_dashboard::ShowBootDashboard,
        ),
        MenuItem::action(ui::t("Version Control"), git_ui::ToggleGitLogFocus),
        MenuItem::action(ui::t("Commit"), git_panel::ToggleFocus),
        MenuItem::separator(),
        MenuItem::action(ui::t("Terminal"), terminal_panel::Toggle),
        MenuItem::action(ui::t("Code Quality"), diagnostics::ToggleQualityPanel),
    ]))
}

pub fn app_menus(cx: &mut App) -> Vec<Menu> {
    let mut view_items = vec![
        tool_windows(),
        MenuItem::action(ui::t("Hide Active Tool Window"), workspace::CloseActiveDock),
        MenuItem::action(ui::t("Toggle All Docks"), workspace::ToggleAllDocks),
        MenuItem::action(ui::t("Maximize Tool Window"), workspace::ToggleZoom),
        MenuItem::separator(),
        MenuItem::action(
            ui::t("Zoom In"),
            zed_actions::IncreaseBufferFontSize { persist: false },
        ),
        MenuItem::action(
            ui::t("Zoom Out"),
            zed_actions::DecreaseBufferFontSize { persist: false },
        ),
        MenuItem::action(
            ui::t("Reset Zoom"),
            zed_actions::ResetBufferFontSize { persist: false },
        ),
        MenuItem::action(
            ui::t("Reset All Zoom"),
            zed_actions::ResetAllZoom { persist: false },
        ),
        MenuItem::separator(),
        MenuItem::action(ui::t("Toggle Left Dock"), workspace::ToggleLeftDock),
        MenuItem::action(ui::t("Toggle Right Dock"), workspace::ToggleRightDock),
        MenuItem::action(ui::t("Toggle Bottom Dock"), workspace::ToggleBottomDock),
        MenuItem::submenu(Menu {
            name: ui::t("Editor Layout").into(),
            disabled: false,
            items: vec![
                MenuItem::action(ui::t("Split Up"), workspace::SplitUp::default()),
                MenuItem::action(ui::t("Split Down"), workspace::SplitDown::default()),
                MenuItem::action(ui::t("Split Left"), workspace::SplitLeft::default()),
                MenuItem::action(ui::t("Split Right"), workspace::SplitRight::default()),
            ],
        }),
        MenuItem::separator(),
    ];
    if client::CollaborationSettings::get_global(cx).enabled {
        view_items.push(MenuItem::action(
            ui::t("Collab Panel"),
            collab_panel::ToggleFocus,
        ));
    }
    if !DisableAiSettings::get_global(cx).disable_ai {
        view_items.push(MenuItem::action(
            ui::t("Agent Panel"),
            assistant::ToggleFocus,
        ));
    }

    view_items.extend([
        MenuItem::separator(),
        MenuItem::action(ui::t("Diagnostics"), diagnostics::Deploy),
        MenuItem::separator(),
    ]);

    if ReleaseChannel::try_global(cx) == Some(ReleaseChannel::Dev) {
        view_items.push(MenuItem::action(
            ui::t("Toggle GPUI Inspector"),
            dev::ToggleInspector,
        ));
        view_items.push(MenuItem::separator());
    }

    vec![
        Menu {
            name: "Luma".into(),
            disabled: false,
            items: vec![
                MenuItem::action(ui::t("About Luma"), zed_actions::About),
                MenuItem::action(ui::t("Check for Updates"), auto_update::Check),
                MenuItem::separator(),
                MenuItem::submenu(Menu::new(ui::t("Settings")).items([
                    MenuItem::action(ui::t("Open Settings"), zed_actions::OpenSettings),
                    MenuItem::action(ui::t("Open Settings File"), super::OpenSettingsFile),
                    MenuItem::action(
                        ui::t("Open Project Settings"),
                        zed_actions::OpenProjectSettings,
                    ),
                    MenuItem::action(
                        ui::t("Open Project Settings File"),
                        super::OpenProjectSettingsFile,
                    ),
                    MenuItem::action(ui::t("Open Default Settings"), super::OpenDefaultSettings),
                    MenuItem::separator(),
                    MenuItem::action(ui::t("Open Keymap"), zed_actions::OpenKeymap),
                    MenuItem::action(ui::t("Open Keymap File"), zed_actions::OpenKeymapFile),
                    MenuItem::action(
                        ui::t("Open Default Key Bindings"),
                        zed_actions::OpenDefaultKeymap,
                    ),
                    MenuItem::separator(),
                    MenuItem::action(
                        ui::t("Select Theme..."),
                        zed_actions::theme_selector::Toggle::default(),
                    ),
                    MenuItem::action(
                        ui::t("Select Icon Theme..."),
                        zed_actions::icon_theme_selector::Toggle::default(),
                    ),
                ])),
                MenuItem::separator(),
                #[cfg(target_os = "macos")]
                MenuItem::os_submenu(ui::t("Services"), gpui::SystemMenuType::Services),
                MenuItem::separator(),
                MenuItem::action(ui::t("Extensions"), zed_actions::Extensions::default()),
                #[cfg(not(target_os = "windows"))]
                MenuItem::action(ui::t("Install CLI"), install_cli::InstallCliBinary),
                MenuItem::separator(),
                #[cfg(target_os = "macos")]
                MenuItem::action(ui::t("Hide Luma"), super::Hide),
                #[cfg(target_os = "macos")]
                MenuItem::action(ui::t("Hide Others"), super::HideOthers),
                #[cfg(target_os = "macos")]
                MenuItem::action(ui::t("Show All"), super::ShowAll),
                MenuItem::separator(),
                MenuItem::action(ui::t("Quit Luma"), Quit),
            ],
        },
        Menu {
            name: menu_title("File").into(),
            disabled: false,
            items: vec![
                MenuItem::action(ui::t("New Project…"), workspace::welcome::NewProject),
                MenuItem::action(ui::t("New File"), workspace::NewFile),
                MenuItem::action(ui::t("New Window"), workspace::NewWindow),
                MenuItem::separator(),
                #[cfg(not(target_os = "macos"))]
                MenuItem::action(ui::t("Open File..."), workspace::OpenFiles),
                MenuItem::action(
                    if cfg!(not(target_os = "macos")) {
                        ui::t("Open Folder...")
                    } else {
                        ui::t("Open…")
                    },
                    workspace::Open::default(),
                ),
                MenuItem::action(ui::t("Open Recent…"), zed_actions::OpenRecent::default()),
                MenuItem::action(ui::t("Open Remote…"), zed_actions::OpenRemote::default()),
                MenuItem::separator(),
                MenuItem::action(
                    ui::t("Project Structure…"),
                    workspace::OpenProjectStructure::default(),
                ),
                MenuItem::action(ui::t("Project Settings…"), zed_actions::OpenProjectSettings),
                #[cfg(not(target_os = "macos"))]
                MenuItem::action(ui::t("Settings…"), zed_actions::OpenSettings),
                MenuItem::separator(),
                MenuItem::action(
                    ui::t("Add Folder to Project…"),
                    workspace::AddFolderToProject,
                ),
                MenuItem::separator(),
                MenuItem::action(ui::t("Save"), workspace::Save { save_intent: None }),
                MenuItem::action(ui::t("Save As…"), workspace::SaveAs),
                MenuItem::action(ui::t("Save All"), workspace::SaveAll { save_intent: None }),
                MenuItem::separator(),
                MenuItem::action(
                    ui::t("Close Editor"),
                    workspace::CloseActiveItem {
                        save_intent: None,
                        close_pinned: false,
                    },
                ),
                MenuItem::action(ui::t("Close Project"), workspace::CloseProject),
                MenuItem::action(ui::t("Close Window"), workspace::CloseWindow),
            ],
        },
        Menu {
            name: menu_title("Edit").into(),
            disabled: false,
            items: vec![
                MenuItem::os_action(ui::t("Undo"), editor::actions::Undo, OsAction::Undo),
                MenuItem::os_action(ui::t("Redo"), editor::actions::Redo, OsAction::Redo),
                MenuItem::separator(),
                MenuItem::os_action(ui::t("Cut"), editor::actions::Cut, OsAction::Cut),
                MenuItem::os_action(ui::t("Copy"), editor::actions::Copy, OsAction::Copy),
                MenuItem::action(ui::t("Copy and Trim"), editor::actions::CopyAndTrim),
                MenuItem::os_action(ui::t("Paste"), editor::actions::Paste, OsAction::Paste),
                MenuItem::action(
                    ui::t("Paste from History…"),
                    editor::actions::PasteFromHistory,
                ),
                MenuItem::action(
                    ui::t("Paste as Plain Text"),
                    editor::actions::PastePlainText,
                ),
                MenuItem::separator(),
                MenuItem::action(ui::t("Find"), search::buffer_search::Deploy::find()),
                MenuItem::action(ui::t("Replace"), zed_actions::buffer_search::DeployReplace),
                MenuItem::action(ui::t("Find in Files"), zed_actions::search::FindInFiles),
                MenuItem::action(
                    ui::t("Replace in Files"),
                    zed_actions::search::ReplaceInFiles,
                ),
                MenuItem::action(
                    ui::t("Find Tool Window"),
                    zed_actions::search::ToggleFindPanel,
                ),
                MenuItem::separator(),
                MenuItem::os_action(
                    ui::t("Select All"),
                    editor::actions::SelectAll,
                    OsAction::SelectAll,
                ),
                MenuItem::action(
                    ui::t("Expand Selection"),
                    editor::actions::SelectLargerSyntaxNode,
                ),
                MenuItem::action(
                    ui::t("Shrink Selection"),
                    editor::actions::SelectSmallerSyntaxNode,
                ),
                MenuItem::action(
                    ui::t("Select Next Sibling"),
                    editor::actions::SelectNextSyntaxNode,
                ),
                MenuItem::action(
                    ui::t("Select Previous Sibling"),
                    editor::actions::SelectPreviousSyntaxNode,
                ),
                MenuItem::separator(),
                MenuItem::action(
                    ui::t("Add Cursor Above"),
                    editor::actions::AddSelectionAbove {
                        skip_soft_wrap: true,
                    },
                ),
                MenuItem::action(
                    ui::t("Add Cursor Below"),
                    editor::actions::AddSelectionBelow {
                        skip_soft_wrap: true,
                    },
                ),
                MenuItem::action(
                    ui::t("Select Next Occurrence"),
                    editor::actions::SelectNext {
                        replace_newest: false,
                    },
                ),
                MenuItem::action(
                    ui::t("Select Previous Occurrence"),
                    editor::actions::SelectPrevious {
                        replace_newest: false,
                    },
                ),
                MenuItem::action(
                    ui::t("Select All Occurrences"),
                    editor::actions::SelectAllMatches,
                ),
                MenuItem::separator(),
                MenuItem::action(
                    ui::t("Duplicate Selection"),
                    editor::actions::DuplicateSelection,
                ),
                MenuItem::action(ui::t("Toggle Case"), editor::actions::ToggleCase),
            ],
        },
        Menu {
            name: menu_title("View").into(),
            disabled: false,
            items: view_items,
        },
        Menu {
            name: menu_title("Navigate").into(),
            disabled: false,
            items: vec![
                MenuItem::action(
                    ui::t("Search Everywhere"),
                    zed_actions::search::SearchEverywhere,
                ),
                MenuItem::action(ui::t("Go to Class"), zed_actions::search::FindClass),
                MenuItem::action(ui::t("Go to File..."), zed_actions::search::FindFile),
                MenuItem::action(
                    ui::t("Go to Symbol in Project"),
                    zed_actions::search::FindSymbol,
                ),
                MenuItem::action(ui::t("File Structure"), zed_actions::outline::ToggleOutline),
                MenuItem::action(
                    ui::t("Go to Line/Column..."),
                    editor::actions::ToggleGoToLine,
                ),
                MenuItem::separator(),
                MenuItem::action(ui::t("Recent Files"), file_finder::RecentFiles),
                MenuItem::action(ui::t("Recent Locations"), file_finder::RecentLocations),
                MenuItem::action(ui::t("Back"), workspace::GoBack),
                MenuItem::action(ui::t("Forward"), workspace::GoForward),
                MenuItem::separator(),
                MenuItem::action(
                    ui::t("Go to Definition"),
                    editor::actions::GoToDefinition::default(),
                ),
                MenuItem::action(
                    ui::t("Go to Declaration"),
                    editor::actions::GoToDeclaration::default(),
                ),
                MenuItem::action(
                    ui::t("Go to Implementation"),
                    editor::actions::GoToImplementation::default(),
                ),
                MenuItem::action(
                    ui::t("Go to Type Definition"),
                    editor::actions::GoToTypeDefinition::default(),
                ),
                MenuItem::action(ui::t("Go to Related Symbol"), editor::actions::GoToRelated),
                MenuItem::action(
                    ui::t("Go to Super Method or Class"),
                    editor::actions::GoToSuper,
                ),
                MenuItem::action(ui::t("Quick Definition"), lsp_locations::QuickDefinition),
                MenuItem::separator(),
                MenuItem::action(
                    ui::t("Next Problem"),
                    editor::actions::GoToDiagnostic::default(),
                ),
                MenuItem::action(
                    ui::t("Previous Problem"),
                    editor::actions::GoToPreviousDiagnostic::default(),
                ),
                MenuItem::action(ui::t("Toggle Bookmark"), editor::actions::ToggleBookmark),
                MenuItem::action(
                    ui::t("Bookmarks"),
                    project_bookmarks::ToggleProjectBookmarks,
                ),
            ],
        },
        Menu {
            name: menu_title("Code").into(),
            disabled: false,
            items: vec![
                MenuItem::action(ui::t("Generate…"), editor::actions::Generate),
                MenuItem::action(
                    ui::t("Show Context Actions"),
                    editor::actions::ToggleCodeActions::default(),
                ),
                MenuItem::submenu(Menu::new(ui::t("Code Completion")).items([
                    MenuItem::action(ui::t("Basic Completion"), editor::actions::ShowCompletions),
                    MenuItem::action(
                        ui::t("Type-Matching Completion"),
                        editor::actions::SmartComplete,
                    ),
                    MenuItem::action(
                        ui::t("Complete Current Statement"),
                        editor::actions::CompleteStatement,
                    ),
                ])),
                MenuItem::action(ui::t("Parameter Info"), editor::actions::ShowSignatureHelp),
                MenuItem::action(ui::t("Quick Documentation"), editor::actions::Hover),
                MenuItem::separator(),
                MenuItem::action(ui::t("Reformat Code"), editor::actions::Format),
                MenuItem::action(ui::t("Optimize Imports"), editor::actions::OrganizeImports),
                MenuItem::separator(),
                MenuItem::action(
                    ui::t("Move Statement Down"),
                    editor::actions::MoveStatementDown,
                ),
                MenuItem::action(ui::t("Move Statement Up"), editor::actions::MoveStatementUp),
                MenuItem::action(ui::t("Move Line Down"), editor::actions::MoveLineDown),
                MenuItem::action(ui::t("Move Line Up"), editor::actions::MoveLineUp),
                MenuItem::separator(),
                MenuItem::action(
                    ui::t("Toggle Line Comment"),
                    editor::actions::ToggleComments::default(),
                ),
                MenuItem::action(
                    ui::t("Toggle Block Comment"),
                    editor::actions::ToggleBlockComments,
                ),
                MenuItem::separator(),
                MenuItem::action(
                    ui::t("Find All References"),
                    editor::actions::FindAllReferences::default(),
                ),
                MenuItem::action(ui::t("Find Usages"), editor::actions::FindUsages),
                MenuItem::action(ui::t("Show Usages"), lsp_locations::ShowUsages),
                MenuItem::action(
                    ui::t("Find Usages in File"),
                    lsp_locations::FindUsagesInFile,
                ),
                MenuItem::action(
                    ui::t("Show Incoming Calls"),
                    call_hierarchy::ShowIncomingCalls,
                ),
                MenuItem::action(
                    ui::t("Show Outgoing Calls"),
                    call_hierarchy::ShowOutgoingCalls,
                ),
                MenuItem::action(ui::t("Show Supertypes"), editor::actions::ShowSupertypes),
                MenuItem::action(ui::t("Show Subtypes"), editor::actions::ShowSubtypes),
                MenuItem::action(
                    ui::t("Method Hierarchy"),
                    editor::actions::ShowMethodHierarchy,
                ),
            ],
        },
        Menu {
            name: menu_title("Refactor").into(),
            disabled: false,
            items: vec![
                MenuItem::action(ui::t("Refactor This…"), editor::actions::RefactorThis),
                MenuItem::action(ui::t("Rename"), editor::actions::Rename),
                MenuItem::action(ui::t("Change Signature"), editor::actions::ChangeSignature),
                MenuItem::action(ui::t("Move"), editor::actions::Move),
                MenuItem::separator(),
                MenuItem::action(ui::t("Extract Method"), editor::actions::ExtractMethod),
                MenuItem::action(
                    ui::t("Introduce Variable"),
                    editor::actions::IntroduceVariable,
                ),
                MenuItem::action(
                    ui::t("Introduce Constant"),
                    editor::actions::IntroduceConstant,
                ),
                MenuItem::action(ui::t("Introduce Field"), editor::actions::IntroduceField),
                MenuItem::action(ui::t("Inline Refactoring"), editor::actions::Inline),
                MenuItem::separator(),
                MenuItem::action(
                    ui::t("Undo Java Refactoring…"),
                    editor::actions::UndoRefactoring,
                ),
            ],
        },
        Menu {
            name: menu_title("Run").into(),
            disabled: false,
            items: vec![
                MenuItem::action(ui::t("Run Anything…"), zed_actions::Spawn::modal()),
                MenuItem::separator(),
                MenuItem::action(ui::t("Run"), debugger_ui::RunSelectedConfiguration),
                MenuItem::action(ui::t("Debug"), debugger_ui::DebugSelectedConfiguration),
                MenuItem::action(
                    ui::t("Run Context Configuration"),
                    debugger_ui::RunContextConfiguration,
                ),
                MenuItem::action(
                    ui::t("Debug Context Configuration"),
                    debugger_ui::DebugContextConfiguration,
                ),
                MenuItem::action(ui::t("Stop"), debugger_ui::StopActiveExecution),
                MenuItem::separator(),
                MenuItem::action(
                    ui::t("Choose Run Configuration"),
                    debugger_ui::ChooseRunConfiguration,
                ),
                MenuItem::action(
                    ui::t("Choose Debug Configuration"),
                    debugger_ui::ChooseDebugConfiguration,
                ),
                MenuItem::action(
                    ui::t("Select Run Configuration"),
                    debugger_ui::SelectRunConfiguration,
                ),
                MenuItem::action(
                    ui::t("Java Application…"),
                    debugger_ui::java::EditApplication,
                ),
                MenuItem::separator(),
                MenuItem::action(ui::t("Continue"), debugger_ui::Continue),
                MenuItem::action(ui::t("Step Over"), debugger_ui::StepOver),
                MenuItem::action(ui::t("Step Into"), debugger_ui::StepInto),
                MenuItem::action(ui::t("Smart Step Into"), debugger_ui::SmartStepInto),
                MenuItem::action(ui::t("Step Out"), debugger_ui::StepOut),
                MenuItem::action(
                    ui::t("Show Execution Point"),
                    debugger_ui::ShowExecutionPoint,
                ),
                MenuItem::action(ui::t("Run to Cursor"), editor::actions::RunToCursor),
                MenuItem::action(
                    ui::t("Evaluate Expression"),
                    editor::actions::EvaluateSelectedText,
                ),
                MenuItem::separator(),
                MenuItem::action(
                    ui::t("Toggle Breakpoint"),
                    editor::actions::ToggleBreakpoint,
                ),
                MenuItem::action(
                    ui::t("Toggle Temporary Line Breakpoint"),
                    editor::actions::ToggleTemporaryBreakpoint,
                ),
                MenuItem::action(ui::t("View Breakpoints"), debugger_ui::FocusBreakpointList),
                MenuItem::action(ui::t("Edit Breakpoint"), editor::actions::EditLogBreakpoint),
                MenuItem::action(
                    ui::t("Clear All Breakpoints"),
                    debugger_ui::ClearAllBreakpoints,
                ),
            ],
        },
        Menu {
            name: menu_title("Git").into(),
            disabled: false,
            items: vec![
                MenuItem::action(ui::t("Commit…"), git_ui::git_panel::FocusEditor),
                MenuItem::action(
                    ui::t("Local Changes"),
                    git_ui::git_panel::ShowUncommittedChanges,
                ),
                MenuItem::action(ui::t("Git Log"), git_ui::ToggleGitLogFocus),
            ],
        },
        Menu {
            // GPUI uses this exact name to register the macOS window list.
            name: "Window".into(),
            disabled: false,
            items: vec![
                MenuItem::action(ui::t("Minimize"), super::Minimize),
                MenuItem::action(ui::t("Zoom"), super::Zoom),
                MenuItem::separator(),
            ],
        },
        Menu {
            name: menu_title("Help").into(),
            disabled: false,
            items: vec![
                MenuItem::action(ui::t("Find Action"), zed_actions::search::FindAction),
                MenuItem::separator(),
                MenuItem::action(
                    ui::t("Luma Releases"),
                    auto_update_ui::ViewReleaseNotesLocally,
                ),
                MenuItem::action(ui::t("View Telemetry"), zed_actions::OpenTelemetryLog),
                MenuItem::action(ui::t("View Dependency Licenses"), zed_actions::OpenLicenses),
                MenuItem::action(ui::t("Show Welcome"), workspace::welcome::ShowWelcome),
                MenuItem::separator(),
                MenuItem::action(
                    ui::t("File Bug Report..."),
                    zed_actions::feedback::FileBugReport,
                ),
                MenuItem::action(
                    ui::t("Request Feature..."),
                    zed_actions::feedback::RequestFeature,
                ),
                MenuItem::action(ui::t("Project Feedback…"), zed_actions::feedback::EmailZed),
                MenuItem::separator(),
                MenuItem::action(
                    ui::t("Documentation"),
                    super::OpenBrowser {
                        url: super::DOCS_URL.into(),
                    },
                ),
                MenuItem::action(ui::t("Luma Repository"), feedback::OpenZedRepo),
            ],
        },
    ]
}
