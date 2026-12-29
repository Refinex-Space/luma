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

pub fn app_menus(cx: &mut App) -> Vec<Menu> {
    let mut view_items = vec![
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
        MenuItem::action(ui::t("Toggle All Docks"), workspace::ToggleAllDocks),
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
        MenuItem::action(ui::t("Project Panel"), project_panel::ToggleFocus),
        MenuItem::action(ui::t("Outline Panel"), outline_panel::ToggleFocus),
    ];
    if client::CollaborationSettings::get_global(cx).enabled {
        view_items.push(MenuItem::action(
            ui::t("Collab Panel"),
            collab_panel::ToggleFocus,
        ));
    }
    view_items.extend([
        MenuItem::action(ui::t("Terminal Panel"), terminal_panel::Toggle),
        MenuItem::action(ui::t("Debugger Panel"), debug_panel::ToggleFocus),
    ]);

    if !DisableAiSettings::get_global(cx).disable_ai {
        view_items.push(MenuItem::action(
            ui::t("Agent Panel"),
            assistant::ToggleFocus,
        ));
    }

    view_items.extend([
        MenuItem::action(ui::t("Git Panel"), git_panel::ToggleFocus),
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
                        close_pinned: true,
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
                MenuItem::action(
                    ui::t("Toggle Line Comment"),
                    editor::actions::ToggleComments::default(),
                ),
            ],
        },
        Menu {
            name: menu_title("Selection").into(),
            disabled: false,
            items: vec![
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
                MenuItem::action(ui::t("Move Line Up"), editor::actions::MoveLineUp),
                MenuItem::action(ui::t("Move Line Down"), editor::actions::MoveLineDown),
                MenuItem::action(
                    ui::t("Duplicate Selection"),
                    editor::actions::DuplicateLineDown,
                ),
            ],
        },
        Menu {
            name: menu_title("View").into(),
            disabled: false,
            items: view_items,
        },
        Menu {
            name: menu_title("Go").into(),
            disabled: false,
            items: vec![
                MenuItem::action(ui::t("Back"), workspace::GoBack),
                MenuItem::action(ui::t("Forward"), workspace::GoForward),
                MenuItem::separator(),
                MenuItem::action(
                    ui::t("Command Palette..."),
                    zed_actions::command_palette::Toggle,
                ),
                MenuItem::separator(),
                MenuItem::action(
                    ui::t("Go to File..."),
                    workspace::ToggleFileFinder::default(),
                ),
                MenuItem::action(
                    ui::t("Search Everywhere"),
                    zed_actions::search::SearchEverywhere,
                ),
                MenuItem::action(ui::t("Go to Class"), zed_actions::search::FindClass),
                MenuItem::action(
                    ui::t("Go to Symbol in Project"),
                    zed_actions::search::FindSymbol,
                ),
                MenuItem::action(
                    ui::t("Go to Symbol in Editor..."),
                    zed_actions::outline::ToggleOutline,
                ),
                MenuItem::action(
                    ui::t("Go to Line/Column..."),
                    editor::actions::ToggleGoToLine,
                ),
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
                    ui::t("Go to Type Definition"),
                    editor::actions::GoToTypeDefinition::default(),
                ),
                MenuItem::action(
                    ui::t("Find All References"),
                    editor::actions::FindAllReferences::default(),
                ),
                MenuItem::action(
                    ui::t("Show Incoming Calls"),
                    call_hierarchy::ShowIncomingCalls,
                ),
                MenuItem::action(
                    ui::t("Show Outgoing Calls"),
                    call_hierarchy::ShowOutgoingCalls,
                ),
                MenuItem::separator(),
                MenuItem::action(
                    ui::t("Next Problem"),
                    editor::actions::GoToDiagnostic::default(),
                ),
                MenuItem::action(
                    ui::t("Previous Problem"),
                    editor::actions::GoToPreviousDiagnostic::default(),
                ),
            ],
        },
        Menu {
            name: menu_title("Run").into(),
            disabled: false,
            items: vec![
                MenuItem::action(
                    ui::t("Spawn Task"),
                    zed_actions::Spawn::ViaModal {
                        reveal_target: None,
                    },
                ),
                MenuItem::action(ui::t("Start Debugger"), debugger_ui::Start),
                MenuItem::separator(),
                MenuItem::action(ui::t("Edit tasks.json…"), zed_actions::OpenProjectTasks),
                MenuItem::action(
                    ui::t("Edit debug.json…"),
                    zed_actions::OpenProjectDebugTasks,
                ),
                MenuItem::separator(),
                MenuItem::action(ui::t("Continue"), debugger_ui::Continue),
                MenuItem::action(ui::t("Step Over"), debugger_ui::StepOver),
                MenuItem::action(ui::t("Step Into"), debugger_ui::StepInto),
                MenuItem::action(ui::t("Step Out"), debugger_ui::StepOut),
                MenuItem::separator(),
                MenuItem::action(
                    ui::t("Toggle Breakpoint"),
                    editor::actions::ToggleBreakpoint,
                ),
                MenuItem::action(ui::t("Edit Breakpoint"), editor::actions::EditLogBreakpoint),
                MenuItem::action(
                    ui::t("Clear All Breakpoints"),
                    debugger_ui::ClearAllBreakpoints,
                ),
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
