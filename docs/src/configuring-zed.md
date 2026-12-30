---
title: Settings and Preferences - Luma
description: Find a setting, change it for a project or a language, and review and apply your changes in Luma.
---

# Settings and Preferences

Open **Settings** with {#kb zed::OpenSettings} or run {#action zed::OpenSettings} in the [command palette](./command-palette.md). To change an editor shortcut, choose **Keymap → Open Keymap** and [edit the binding](./key-bindings.md).

## Settings Editor

To set a wrap guide for one project, open its folder and follow these steps.

1. Select the project at the top of Settings. **User** applies to every project. If you have several folders open, use the scope menu to find the right folder.
2. Search for **Wrap Guides** or go to **Appearance → Guides**. Enable **Show Wrap Guides**.
3. Open **Wrap Guides**, enter a column such as `96` and confirm the list. The pencil marks a scope with pending changes.
4. Choose **Apply** to save and keep working. Choose **OK** to save and close.

You can move between pages and scopes while you edit. **Apply** and **OK** save all pending scopes. **Reset** in the footer discards pending changes in the current scope. The undo arrow beside a setting removes that specific override so the inherited value can take effect when you apply. **Cancel** closes the window and discards all unapplied changes.

If a field is invalid, choose **Locate** to return to it. Correct the input or reset the scope. If another editor has changed the same setting, review the updated file before retrying. Finish saving or reverting any unsaved edits to the project settings file first. Luma checks all changes to one file together. If an earlier file saved successfully, **Retry** only processes the remaining changes.

| Action in Settings             | Shortcut                                      |
| ------------------------------ | --------------------------------------------- |
| Focus the search field         | {#kb search::FocusSearch}                     |
| Search by exact setting path   | Type `#buffer_font_size` or `#terminal.shell` |
| Clear an active search         | `Esc`                                         |
| Apply and keep the window open | {#kb settings_editor::ApplySettings}          |
| Apply and close on success     | {#kb settings_editor::AcceptSettings}         |

For [themes, fonts and icons](./appearance.md), start in **Appearance**. For a particular programming language, choose it under **Languages & Tools**. See [Configuring Languages](./configuring-languages.md) for file associations, formatters and language servers.

## Settings Files

### User Settings

Run {#action zed::OpenSettingsFile} to inspect the personal settings file. Luma accepts JSON with comments.

| Platform                                          | File                                                                                                                           |
| ------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------ |
| macOS                                             | `~/.config/luma/settings.json`                                                                                                 |
| Linux and FreeBSD                                 | `$XDG_CONFIG_HOME/luma/settings.json`, usually `~/.config/luma/settings.json`. Flatpak checks `FLATPAK_XDG_CONFIG_HOME` first. |
| Windows                                           | `%APPDATA%\Luma\settings.json`                                                                                                 |
| Any platform started with `--user-data-dir <dir>` | `<dir>/config/settings.json`                                                                                                   |

### Default Settings

Run {#action zed::OpenDefaultSettings} to read the built-in defaults. The [settings reference](./reference/all-settings.md) describes the available values.

### Project Settings

Run {#action zed::OpenProjectSettings} or choose **File → Project Settings…** to open the settings for a project folder. Review the folder before [trusting it](./worktree-trust.md). A project can override editor and tool settings such as tab size, formatters and analysis rules. Appearance settings that affect the whole application, such as the color theme, belong to your personal configuration.

Project settings are stored in `.zed/settings.json`. You can also place a settings file inside a subdirectory's `.zed` folder. The following example sets the default indentation to two columns and enables formatting on save.

```json [settings]
{
  "tab_size": 2,
  "format_on_save": "on"
}
```

## How Settings Merge

Luma starts with its built-in defaults, layers on your personal preferences, then applies project settings from the root down to the file's directory. A narrower scope can change one property without copying every preference from its parent. For example, a project may define the shell for new terminals while your personal terminal font still applies.

Under **General → Scoped Settings**, choose **Choose Profile** to select a saved profile for this session. To edit an existing profile, select it in the scope menu. A profile with `"base": "user"` inherits your preferences. A profile with `"base": "default"` starts from the built-in defaults.

## Per-file Settings

Some settings can be set on individual files through [modelines](./modelines.md).

## Per-Release Channel Overrides

Choose **General → Scoped Settings → Edit Preview Settings** for preferences that apply to Preview builds. Select **User** to go back to common preferences.

For example, this configuration uses the dark theme by default and switches to the light theme on Preview.

```json [settings]
{
  "theme": "Luma Dark",
  "preview": {
    "theme": "Luma Light"
  }
}
```

See [Platform and Release-Channel Overrides](./reference/all-settings.md#platform-and-release-channel-overrides) for platform-specific settings.

## Settings Deep Links

Copy the link beside a setting to open it directly in Luma. On a language page the link also identifies the language. Clear the search to see the rest of its settings.

```
luma://settings/theme
luma://settings/buffer_font_size
luma://settings/terminal.line_height
luma://settings/languages/Rust/tab_size
```

## Example Configuration

This example changes the editor font, sets Python indentation and adds two vertical guides.

```json [settings]
{
  "buffer_font_family": "JetBrains Mono",
  "buffer_font_size": 14,
  "show_wrap_guides": true,
  "wrap_guides": [80, 120],
  "languages": {
    "Python": {
      "tab_size": 4
    }
  }
}
```

## What's Next

- [Appearance](./appearance.md)
- [Key bindings](./key-bindings.md)
- [Integrated terminal](./terminal.md)
- [Local code quality](./code-quality.md)
- [All settings](./reference/all-settings.md)
