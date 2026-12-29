---
title: Set up your editor in Luma
description: Open a project, adjust editor preferences, and customize your keyboard shortcuts in Luma.
---

# Set up your editor in Luma

[Install Luma](../installation.md). On the [welcome page](../getting-started.md#welcome-page), press {#kb workspace::Open} to open a project folder or select a recent project.

## Set Up Editor Preferences

Open the Settings Editor with {#kb zed::OpenSettings}. Search for `buffer_font_size` to adjust the text size, `tab_size` to set indentation, or `format_on_save` to control formatting.

Run {#action zed::OpenSettingsFile} from the [command palette](../command-palette.md) to edit your personal settings. For a project-specific change, run {#action zed::OpenProjectSettings} and edit `.zed/settings.json` in the project root.

## How to Customize Keybindings

Press {#kb search::FindAction} to search for an action and choose **Change Keybinding…** or **Add Keybinding…**. To browse all shortcuts, run {#action zed::OpenKeymap} to open the [Keymap Editor](../key-bindings.md#keymap-editor). Choose **Edit in JSON** to open your personal file.

## Navigating in a Project

Press {#kb search::SearchEverywhere} to search for files, symbols, and actions. Use {#kb search::FindFile} to search file names or {#kb search::FindSymbol} to search project symbols. See the [navigation shortcuts](../finding-navigating.md#quick-reference) for more options.

For other setup tasks, see [extensions](../extensions.md), [snippets](../snippets.md), [tasks](../tasks.md), and [AI features](../ai/overview.md).
