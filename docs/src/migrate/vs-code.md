---
title: Set up your editor in Luma
description: Open a project, adjust editor preferences, and customize your keyboard shortcuts in Luma.
---

# Set up your editor in Luma

[Install Luma](../installation.md) and open your project folder with {#kb workspace::Open}. You can also choose a recent project on the [welcome page](../getting-started.md#welcome-page).

## Set Up Editor Preferences

Open the Settings Editor with {#kb zed::OpenSettings}. Search for `buffer_font_size` to adjust the text size, `tab_size` to set indentation, or `format_on_save` to control formatting.

Run {#action zed::OpenSettingsFile} from the [command palette](../command-palette.md) to edit your personal settings. For a project-specific change, run {#action zed::OpenProjectSettings} and edit `.zed/settings.json` in the project root.

## How to Customize Keybindings

Open the [Keymap Editor](../key-bindings.md#keymap-editor) with {#kb zed::OpenKeymap}. Search for an action and press `Enter` to edit its shortcut. To edit your bindings as JSON, run {#action zed::OpenKeymapFile}.

## Navigating in a Project

Press {#kb search::SearchEverywhere} to search for files, symbols, and actions. See the [navigation shortcuts](../finding-navigating.md#quick-reference) for more options.

For other setup tasks, see [extensions](../extensions.md), [snippets](../snippets.md), [tasks](../tasks.md), and [AI features](../ai/overview.md).
