---
title: Getting Started with Luma
description: Get started with Luma, the open-source code editor. Essential commands, environment setup, and navigation basics.
---

# Getting Started with Luma

[Install Luma](./installation.md), open a project, and configure your editor.

Luma is a fork of [Zed](https://github.com/zed-industries/zed). Some reference pages describe upstream Zed features and hosted services. Luma keeps your application data separate and reads project settings from `.zed/settings.json`.

## Quick Start

### Welcome Page

When Luma has no file or project to open or restore, it shows the welcome page. To return to it, choose **Help → Show Welcome** or run {#action zed::ShowWelcome} from the [command palette](./command-palette.md).

### 1. Open a Project

On the welcome page, choose **Projects**.

- **Open Project** opens an existing folder. The button reads **Open** when you have recent projects. You can also press {#kb workspace::Open} on this page.
- **Clone Repository** opens the Git clone dialog.
- **New Project** creates and opens an empty local folder. Add your source files or initialize your build tools after it opens.

To reopen a recent project, search by name or folder path. Use the up and down arrow keys to select a result. Press `Enter` to open it or `Esc` to clear the search.

If a folder moved, choose **Open** and select its new location. After restoring access to a folder, choose **Refresh recent projects**.

#### Create a local project {#create-a-local-project}

1. Choose **Projects → New Project**. You can also choose **File → New Project…** or run {#action workspace::NewProject} in a local, unshared window.
2. Enter one folder name in **Name**, such as `orders`. In **Location**, enter the full path to an existing parent folder or use **Browse**.
3. Check the full path below the fields. Choose **Create** to make the folder or **Cancel** to close the dialog without creating it.

If the name is taken, choose another name or open the existing folder. Luma leaves existing files and folders intact. If creation fails, check the parent folder and your write access, then correct the fields and try again.

If Luma created the folder but could not open it, the folder stays on disk. If the dialog offers **Open**, choose it to retry. If Luma cannot verify the folder, select it again with **File → Open…** on macOS or **File → Open Folder…** on Linux and Windows.

#### Open from the terminal

If the Luma CLI is on your path, run the following command to open an existing folder.

```sh
luma ~/projects/my-app
```

By default, projects open in the current window. Use `luma -n ~/projects/my-app` for a separate window. See [Windows & Projects](./windows-and-projects.md) for opening preferences.

### 2. Learn the Essential Commands

| Action                                  | Shortcut                      |
| --------------------------------------- | ----------------------------- |
| [Command palette](./command-palette.md) | {#kb command_palette::Toggle} |
| Go to file                              | {#kb file_finder::Toggle}     |
| Go to symbol                            | {#kb outline::Toggle}         |
| Find in project                         | {#kb search::FindInFiles}     |
| Open settings                           | {#kb zed::OpenSettings}       |

If you forget a shortcut, search for the action in the command palette. For example, run {#action terminal_panel::Toggle} to show or hide the [terminal](./terminal.md).

### Panel Layout

Choose **Layout → Agentic** in the title bar to start with a [conversation](./ai/agent-panel.md). The left sidebar lists your projects and threads. Select **Files** at the top right to browse the project tree. Open a file or choose **Review Changes** to bring up the editor alongside your conversation.

Choose **Layout → Classic** to return to your editor. You can also use {#action workspace::UseAgenticLayout} and {#action workspace::UseClassicLayout} in the command palette.

In Classic, use the upper left toolbar for the project tree and the lower left for the terminal and debugger. Database and Maven open on the right by default. Click an active tool again to hide it.

Drag a panel button to a different corner, the title bar, or the status bar. Right-click it and choose **Move Button** to pick a position from a menu. The **Dock** options change where the panel opens. Turn off **Layout → Side Toolbars** to return to the single toolbar.

### 3. Configure Your Editor

On the welcome page, select **Customize** to change the color theme, icon theme, or [keybindings](./key-bindings.md). Select **Open Settings** or press {#kb zed::OpenSettings} for the Settings Editor.

- Press {#kb theme_selector::Toggle} to change the color theme.
- Search for [`buffer_font_family`](./reference/all-settings.md#buffer-font-family) to change the editor font.
- Set `format_on_save` to `on` to format each file when you save it.

#### Personal and project settings {#personal-and-project-settings}

Run {#action zed::OpenSettingsFile} for your personal `settings.json` or {#action zed::OpenKeymapFile} for `keymap.json`. Both files share the same configuration folder.

| Platform                                  | Configuration folder                                                                                 |
| ----------------------------------------- | ---------------------------------------------------------------------------------------------------- |
| macOS                                     | `~/.config/luma/`                                                                                    |
| Linux and FreeBSD                         | `$XDG_CONFIG_HOME/luma/`, usually `~/.config/luma/`. Flatpak checks `FLATPAK_XDG_CONFIG_HOME` first. |
| Windows                                   | `%APPDATA%\Luma\`                                                                                    |
| Any platform with `--user-data-dir <dir>` | `<dir>/config/`                                                                                      |

For settings specific to one folder, choose **File → Project Settings…** or run {#action zed::OpenProjectSettingsFile} to edit `.zed/settings.json` in that project. Review the project before [trusting the folder](./worktree-trust.md).

### 4. Set Up Your Language

For languages that need an extension, install it from the welcome page or the editor.

1. Select **Plugins** on the welcome page or press {#kb zed::Extensions}.
2. Search for your language.
3. Click **Install**.

See [Languages](./languages.md) for language-specific setup instructions.

### 5. Try AI Features

Open the Agent Panel with {#kb agent::ToggleFocus}. Choose **New Thread**, then select [Codex, Claude Code, OpenCode or an ACP connection](./ai/agents.md). You can write a local draft while you set up the connection.

For prompt enhancement, context summaries or Git messages, [choose an IDE assistance model](./ai/agent-settings.md#feature-specific-models) separately. See [AI Overview](./ai/overview.md).

## Coming from Another Editor?

Choose your previous editor for project setup and navigation tips.

- [IntelliJ IDEA](./migrate/intellij.md) — Adapt to Luma's approach to navigation and refactoring
- [PyCharm](./migrate/pycharm.md) — Set up Python development in Luma
- [WebStorm](./migrate/webstorm.md) — Configure JavaScript/TypeScript workflows
- [RustRover](./migrate/rustrover.md) — Rust development in Luma

For modal editing, enable [Vim mode](./vim.md) (`vim_mode`) or [Helix mode](./helix.md) (`helix_mode`) in Settings.

## Join the Community

Visit [Refinex-Space/luma](https://github.com/Refinex-Space/luma) to explore the source code. [Report a bug or suggest a feature](https://github.com/Refinex-Space/luma/issues) in the Luma issue tracker.
