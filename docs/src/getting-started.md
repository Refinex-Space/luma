---
title: Getting Started with Luma
description: Get started with Luma, the open-source code editor. Essential commands, environment setup, and navigation basics.
---

# Getting Started with Luma

[Install Luma](./installation.md), open a project, and configure your editor.

Luma is a fork of [Zed](https://github.com/zed-industries/zed). Some reference pages describe upstream Zed features and hosted services. Luma keeps your application data separate and reads project settings from `.zed/settings.json`.

## Quick Start

### Welcome Page

When you open Luma without a folder, you see the welcome page in the main editor area. The welcome page offers quick actions to open a folder, clone a repository, or view documentation. Once you open a folder or file, the welcome page disappears. If you split the editor into multiple panes, the welcome page appears only in the center pane when empty—other panes show a standard empty state.

To reopen the welcome page, close all items in the center pane or use the command palette to search for "Welcome".

### 1. Open a Project

Press {#kb workspace::Open} to open a folder. If the Luma CLI is on your path, you can also run the following command in a terminal.

```sh
luma ~/projects/my-app
```

By default, new projects open in your current window's threads sidebar. To open in a new window instead, use `luma -n ~/projects/my-app`. See [Windows & Projects](./windows-and-projects.md) for more details.

### 2. Learn the Essential Commands

| Action                                  | Shortcut                      |
| --------------------------------------- | ----------------------------- |
| [Command palette](./command-palette.md) | {#kb command_palette::Toggle} |
| Go to file                              | {#kb file_finder::Toggle}     |
| Go to symbol                            | {#kb outline::Toggle}         |
| Find in project                         | {#kb pane::DeploySearch}      |
| Open settings                           | {#kb zed::OpenSettings}       |

If you forget a shortcut, search for the action in the command palette. For example, run {#action terminal_panel::Toggle} to show or hide the [terminal](./terminal.md).

### Panel Layout

Choose **Layout → Agentic** in the title bar to start with a [conversation](./ai/agent-panel.md). The left sidebar lists your projects and threads. Select **Files** at the top right to browse the project tree. Open a file or choose **Review Changes** to bring up the editor alongside your conversation.

Choose **Layout → Classic** to return to your editor. You can also use {#action workspace::UseAgenticLayout} and {#action workspace::UseClassicLayout} in the command palette.

In Classic, use the upper left toolbar for the project tree and the lower left for the terminal and debugger. Database and Maven open on the right by default. Click an active tool again to hide it.

Drag a panel button to a different corner, the title bar, or the status bar. Right-click it and choose **Move Button** to pick a position from a menu. The **Dock** options change where the panel opens. Turn off **Layout → Side Toolbars** to return to the single toolbar.

### 3. Configure Your Editor

Open the Settings Editor with {#kb zed::OpenSettings}. Search for any setting and change it directly.

Common first changes:

- **Theme**: Press {#kb theme_selector::Toggle} to open the theme selector
- **Font**: Search for [`buffer_font_family`](./reference/all-settings.md#buffer-font-family) in Settings
- **Format on save**: Search for `format_on_save` and set to `on`

### 4. Set Up Your Language

Luma includes built-in support for many languages. For others, install the extension:

1. Open Extensions with {#kb zed::Extensions}
2. Search for your language
3. Click Install

See [Languages](./languages.md) for language-specific setup instructions.

### 5. Try AI Features

Open the Agent Panel with {#kb agent::ToggleFocus}. Choose **New Thread**, then select [Codex, Claude Code, OpenCode or an ACP connection](./ai/agents.md). You can write a local draft while you set up the connection.

For prompt enhancement, context summaries or Git messages, [choose an IDE assistance model](./ai/agent-settings.md#feature-specific-models) separately. See [AI Overview](./ai/overview.md).

## Coming from Another Editor?

We have dedicated guides for switching from other editors:

- [VS Code](./migrate/vs-code.md) — Import settings, map keybindings, find equivalent features
- [IntelliJ IDEA](./migrate/intellij.md) — Adapt to Luma's approach to navigation and refactoring
- [PyCharm](./migrate/pycharm.md) — Set up Python development in Luma
- [WebStorm](./migrate/webstorm.md) — Configure JavaScript/TypeScript workflows
- [RustRover](./migrate/rustrover.md) — Rust development in Luma

You can also enable familiar keybindings:

- **Vim**: Enable `vim_mode` in settings. See [Vim Mode](./vim.md).
- **Helix**: Enable `helix_mode` in settings. See [Helix Mode](./helix.md).

## Join the Community

Visit [Refinex-Space/luma](https://github.com/Refinex-Space/luma) to explore the source code. [Report a bug or suggest a feature](https://github.com/Refinex-Space/luma/issues) in the Luma issue tracker.
