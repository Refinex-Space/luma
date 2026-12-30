---
title: Getting Started with Luma
description: Get started with Luma, the open-source code editor. Essential commands, environment setup, and navigation basics.
---

# Getting Started with Luma

[Install Luma](./installation.md), open a project, and configure your editor.

Luma uses JetBrains-style shortcuts for your platform. Press {#kb search::SearchEverywhere} to find files, classes, symbols, or actions. To change an individual shortcut, open the [Keymap Editor](./key-bindings.md#keymap-editor).

## Quick Start

### Welcome Page

When Luma has no file or project to open or restore, it shows the welcome page. To return to it, choose **Help → Show Welcome** or run {#action zed::ShowWelcome} from [Find Action](./command-palette.md).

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

| Action                            | Shortcut                       |
| --------------------------------- | ------------------------------ |
| Search Everywhere                 | {#kb search::SearchEverywhere} |
| Find an action                    | {#kb search::FindAction}       |
| Find a class                      | {#kb search::FindClass}        |
| Find a file                       | {#kb search::FindFile}         |
| Find a project symbol             | {#kb search::FindSymbol}       |
| Show the current file's structure | {#kb outline::Toggle}          |
| Show recent files                 | {#kb file_finder::RecentFiles} |
| Find text in the project          | {#kb search::FindInFiles}      |
| Open settings                     | {#kb zed::OpenSettings}        |

Choose **Help → Find Action** and search for {#action terminal_panel::Toggle}. Choose **Run** to show or hide the [terminal](./terminal.md), or **Change Keybinding…** to [edit its shortcut](./key-bindings.md).

When the last editor tab closes, choose **Project** to return to the project tree, **Go to File** to search by name or **Recent Files** to reopen a file. **Find Action** opens the same search as {#kb search::FindAction}.

### Panel Layout

Choose **Layout → Agentic** in the title bar to start with a [conversation](./ai/agent-panel.md). The left sidebar lists your projects and threads. Select **Files** at the top right to browse the project tree. Open a file or choose **Review Changes** to bring up the editor alongside your conversation.

Choose **Layout → Classic** to return to your editor. You can also use {#action workspace::UseAgenticLayout} and {#action workspace::UseClassicLayout} in **Find Action**.

In Classic, use the upper left toolbar for the project tree and the lower left for the terminal and debugger. Database and Maven open on the right by default. Click an active tool again to hide it.

Drag a panel button to a different corner, the title bar, or the status bar. Right-click it and choose **Move Button** to pick a position from a menu. The **Dock** options change where the panel opens. Turn off **Layout → Side Toolbars** to return to the single toolbar.

### 3. Configure Your Editor

On the welcome page, select **Customize** to change the color theme, icon theme, or [keybindings](./key-bindings.md). Select **Open Settings** or press {#kb zed::OpenSettings} for [Settings and Preferences](./configuring-zed.md).

- Run {#action theme_selector::Toggle} to preview and change the color theme.
- In **Appearance**, search for **Font Family** and choose a font for the editor.
- Search for **Format on Save** and select **On**. Choose **Apply** to save changes or **OK** to save and close.

#### Personal and project settings {#personal-and-project-settings}

Run {#action zed::OpenSettingsFile} for your personal `settings.json` or {#action zed::OpenKeymapFile} for `keymap.json`. Both files share the same configuration folder.

| Platform                                  | Configuration folder                                                                                 |
| ----------------------------------------- | ---------------------------------------------------------------------------------------------------- |
| macOS                                     | `~/.config/luma/`                                                                                    |
| Linux and FreeBSD                         | `$XDG_CONFIG_HOME/luma/`, usually `~/.config/luma/`. Flatpak checks `FLATPAK_XDG_CONFIG_HOME` first. |
| Windows                                   | `%APPDATA%\Luma\`                                                                                    |
| Any platform with `--user-data-dir <dir>` | `<dir>/config/`                                                                                      |

For settings specific to one folder, choose **File → Project Settings…** and select the folder at the top of the window. Luma stores those preferences in `.zed/settings.json` when you apply them. Review the project before [trusting the folder](./worktree-trust.md).

### 4. Set Up Your Language

For languages that need an extension, install it from the welcome page or the editor.

1. Select **Plugins** on the welcome page or run {#action zed::Extensions} from an open project.
2. Search for your language.
3. Click **Install**.

See [Languages](./languages.md) for language-specific setup instructions.

### 5. Try AI Features

Choose **View → Agent Panel** or run {#action agent::ToggleFocus}. Choose **New Thread**, then select [Codex, Claude Code, OpenCode or an ACP connection](./ai/agents.md). You can write a local draft while you set up the connection.

For prompt enhancement, context summaries or Git messages, [choose an IDE assistance model](./ai/agent-settings.md#feature-specific-models) separately. See [AI Overview](./ai/overview.md).

## Join the Community

Visit [Refinex-Space/luma](https://github.com/Refinex-Space/luma) to explore the source code. [Report a bug or suggest a feature](https://github.com/Refinex-Space/luma/issues) in the Luma issue tracker.

Luma is a fork of [Zed](https://github.com/zed-industries/zed). Some reference pages describe upstream Zed features and hosted services. Luma keeps your application data separate and reads project settings from `.zed/settings.json`.
