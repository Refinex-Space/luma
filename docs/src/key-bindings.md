---
title: Key Bindings and Shortcuts - Luma
description: Find an action or shortcut, change its keys, resolve conflicts, and restore platform defaults in Luma.
---

# Key bindings

Press {#kb search::FindAction} to find an action by name. Select a result and choose **Change Keybinding…** or **Add Keybinding…** to edit its shortcut. **Run** executes the action.

Luma uses JetBrains-style shortcuts for your platform. Press {#kb search::SearchEverywhere} to search across files, classes, symbols, and actions. To check the built-in bindings, run {#action zed::OpenDefaultKeymap}.

## Keymap Editor {#keymap-editor}

Open the Settings Editor with {#kb zed::OpenSettings}, then choose **Keymap → Open Keymap**. You can also run {#action zed::OpenKeymap} from [Find Action](./command-palette.md).

1. Search for an action by name. With the Chinese interface, you can search in Chinese or English. If you know the keys, choose **Search by Keystrokes** ({#kb keymap_editor::ToggleKeystrokeSearch}) and press them. Use **Toggle Exact Match Mode** to exclude partial matches.
2. Check the context, arguments, and source. Arguments appear next to the action or below it in a narrow pane. The same action can have different bindings in the editor, a search field, and the terminal.
3. Double-click the binding or press {#kb keymap_editor::EditBinding}. To add another shortcut, choose **Create Keybinding** and select the action from the suggestions.
4. Record the keys, check the context, and choose **Save**. Choose **Cancel** to leave the binding unchanged.
5. Return to the relevant editor or panel and try the shortcut. Luma saves your changes in [`keymap.json`](#user-keymaps).

If a conflict warning appears, review the other action. Choose a different key or narrow the [context](#contexts). To override the existing binding, choose **Save** again without changing the keys or context. If the file changed while you were editing, reopen the binding and check the new values.

Use **Filters → Conflicts** to find competing personal bindings. Filter by source to see your bindings (User), built-in bindings (Default), or modal editing rules (Vim). Turn on **No Action** to include keys disabled with `null`.

To use [Vim](./vim.md) or [Helix](./helix.md), open **Keymap → Modal Editing** in the Settings Editor and enable the mode you want. Enabling one turns off the other.

## Editing shortcuts {#editing-shortcuts}

These defaults apply in a code editor. For files, classes, and symbols, see [navigation shortcuts](./finding-navigating.md#quick-reference).

| Action                                  | Shortcut                                                                     |
| --------------------------------------- | ---------------------------------------------------------------------------- |
| Show code actions                       | {#kb editor::ToggleCodeActions}                                              |
| Show completions                        | {#kb editor::ShowCompletions}                                                |
| Match the expected type                 | {#kb editor::SmartComplete}                                                  |
| Complete the current statement          | {#kb editor::CompleteStatement}                                              |
| Refactor this selection                 | {#kb editor::RefactorThis}                                                   |
| Show parameter information              | {#kb editor::ShowSignatureHelp}                                              |
| Rename a symbol                         | {#kb editor::Rename}                                                         |
| Format the file                         | {#kb editor::Format}                                                         |
| Duplicate the selection or current line | {#kb editor::DuplicateSelection}                                             |
| Delete a line                           | {#kb editor::DeleteLine}                                                     |
| Move a line up or down                  | {#kb editor::MoveLineUp} / {#kb editor::MoveLineDown}                        |
| Expand or shrink the selection          | {#kb editor::SelectLargerSyntaxNode} / {#kb editor::SelectSmallerSyntaxNode} |
| Toggle line comments                    | {#kb editor::ToggleComments}                                                 |
| Go back or forward                      | {#kb pane::GoBack} / {#kb pane::GoForward}                                   |

## Paste from history {#paste-history}

In a file editor, choose **Edit → Paste from History…** or press {#kb editor::PasteFromHistory}. The list contains text you copied, cut, or copied with **Copy and Trim** in this workspace. Filter by text or file path and inspect the preview before pasting.

- Use the arrow keys to move. Hold Shift to select a range. Hold Command on macOS or Ctrl on Windows and Linux while clicking to select separate entries.
- Press Enter or double-click to paste. With the list focused, keys 1 through 9 and 0 paste the first ten entries. Delete removes selected entries. **Clear all** empties this workspace’s list.
- A single entry keeps its original whole-line and multiple-cursor behavior. Several entries paste in list order, joined with line breaks. Undo the paste in one step. Esc cancels.
- Choose **Paste as Plain Text** in the dialog or press Option+Enter on macOS or Alt+Enter on Windows and Linux to skip formatting. To paste the current clipboard as plain text directly, press {#kb editor::PastePlainText}. This skips whole-line placement, automatic indentation, and Markdown link conversion.

Luma keeps up to 50 entries in memory, with a 256 KiB limit per entry including selection data and a 1 MiB total limit. A truncated preview still pastes the full selection. History is available for editable files in a trusted, local, unshared workspace. Private files and password fields are excluded. Closing the workspace clears its history. Luma does not monitor the system clipboard or replace it when you paste from history.

Markdown, SVG, and table previews remain available from their editor controls and Find Action. Use {#kb search::FindAction} and search for **Open Preview** or **Open Preview to the Side**.

## Personal keymap {#user-keymaps}

In the Keymap Editor, choose **Edit in JSON** to open `keymap.json`. You can also run {#action zed::OpenKeymapFile}. The file belongs to your [personal configuration folder](./getting-started.md#personal-and-project-settings).

| Platform                                  | Location                                                                                                                    |
| ----------------------------------------- | --------------------------------------------------------------------------------------------------------------------------- |
| macOS                                     | `~/.config/luma/keymap.json`                                                                                                |
| Windows                                   | `%APPDATA%\Luma\keymap.json`                                                                                                |
| Linux and FreeBSD                         | `$XDG_CONFIG_HOME/luma/keymap.json`, normally `~/.config/luma/keymap.json`. Flatpak checks `FLATPAK_XDG_CONFIG_HOME` first. |
| Any platform with `--user-data-dir <dir>` | `<dir>/config/keymap.json`                                                                                                  |

The file contains an array of binding groups. To add an example to an existing file, copy the object inside the outer brackets into your array. Separate groups with commas.

This example gives **Rename** a second shortcut in full editors. Press `Ctrl+Alt+Shift+U`, release the keys, then press `R`.

```json [keymap]
[
  {
    "context": "Editor && mode == full",
    "bindings": {
      "ctrl-alt-shift-u r": "editor::Rename"
    }
  }
]
```

Luma reloads the file when you save it. If the JSON is invalid, your last working bindings stay active. If Luma reports an unknown action, it can still apply the other valid bindings. Choose **Open Keymap File** in the notification, fix the entry, and save again.

### Keybinding syntax {#keybinding-syntax}

Use hyphens to join modifiers to a key and spaces to separate keystrokes. For example, `shift-f6` means hold Shift and press F6. The sequence `shift shift` means press and release Shift twice.

| Modifier                 | Meaning                                                         |
| ------------------------ | --------------------------------------------------------------- |
| `ctrl-`                  | Control                                                         |
| `alt-`                   | Alt or Option                                                   |
| `shift-`                 | Shift                                                           |
| `cmd-`, `win-`, `super-` | Command on macOS, the Windows key on Windows, or Super on Linux |
| `secondary-`             | Command on macOS or Control on Windows and Linux                |
| `fn-`                    | Function, when the keyboard sends it to the application         |

Use a single character such as `a` or `ç`, or a named key such as `enter`, `tab`, `left`, or `f6`. For a punctuation key, record the shortcut in the Keymap Editor to check what your keyboard sends.

### Contexts {#contexts}

Run {#action dev::OpenKeyContextView} and focus the control you want to customize. A code editor might show the following path.

```text
Workspace os=macos
  Pane
    Editor mode=full extension=rs
```

Omit `context` to make a binding global. To limit a shortcut to one part of Luma, match the names and attributes along the focus path.

| Context                       | Where it applies                           |
| ----------------------------- | ------------------------------------------ |
| `Editor`                      | Any editor, including text inputs          |
| `Editor && mode == full`      | Full editors                               |
| `ProjectPanel && not_editing` | The project tree outside its inline editor |
| `os == macos > Editor`        | An editor with a macOS ancestor            |
| `!Editor && !Terminal`        | Outside editors and terminals              |

Use `&&` for conditions on the same node, `>` to match an ancestor and a descendant, and parentheses to group conditions. For alternatives, use `||`. Modal editing adds attributes such as `vim_mode == insert`. See [Vim contexts](./vim.md#selecting-the-correct-context).

### Actions {#actions}

Right-click an action in the Keymap Editor and choose **Copy Action** to get its identifier. For actions with parameters, put the identifier and its argument in a two-element array. This example adds a key sequence that moves the caret down four lines.

```json [keymap]
[
  {
    "context": "Editor && mode == full",
    "bindings": {
      "ctrl-alt-shift-u d": ["workspace::SendKeystrokes", "down down down down"]
    }
  }
]
```

### Precedence {#precedence}

When two shortcuts match, the binding closest to the focused control takes priority. In the path above, an `Editor` binding takes priority over a `Workspace` binding. A global binding matches at the deepest level.

At the same depth, the later binding wins. Luma loads platform defaults, any enabled modal editing rules, and control-specific shortcuts before your personal keymap. A later group in your file can override an earlier group.

If one shortcut begins with another, Luma may wait for the next keystroke. A sequence that starts with a printable character can delay typing that character. Use a modifier for the first key to avoid delaying ordinary text input.

While a sequence is pending, hover over the status bar indicator or press {#kb which_key::ShowPendingBindings} to see possible next keys. Opening the list pauses the countdown. Vim and Helix use their own pending-key indicator.

In the Settings Editor, search for **Show Which-key Menu** to replace the indicator's preview with a larger menu. Adjust `which_key.delay_ms` to change when it opens. To hide the status bar indicator, turn off **Pending Keystrokes Indicator**.

### Non-QWERTY keyboards {#non-qwerty-keyboards}

Use **Search by Keystrokes** to check the key Luma receives with your current layout. If a shortcut requires a character your layout cannot produce, record a different shortcut.

On macOS, set `use_key_equivalents` to `true` in a group to use position-based equivalents for supported layouts. The setting applies to that group only.

```json [keymap]
[
  {
    "context": "os == macos > Editor && mode == full",
    "use_key_equivalents": true,
    "bindings": {
      "ctrl->": "editor::Indent"
    }
  }
]
```

## Disable or restore a shortcut {#disabling-a-binding}

In the Keymap Editor, right-click a binding and choose **Delete**. Deleting a personal binding removes that entry. Deleting a built-in binding adds an `unbind` entry to your personal file.

To move **Rename** to another key, disable its original shortcut for that action and add the replacement. This example leaves other uses of `Shift+F6` outside full editors alone.

```json [keymap]
[
  {
    "context": "Editor && mode == full",
    "unbind": {
      "shift-f6": "editor::Rename"
    },
    "bindings": {
      "ctrl-alt-shift-u r": "editor::Rename"
    }
  }
]
```

To suppress all lower-priority assignments for a key in a context, use `null`. For example, this group disables the shortcut in full editors regardless of the action assigned to it.

```json [keymap]
[
  {
    "context": "Editor && mode == full",
    "bindings": {
      "shift-f6": null
    }
  }
]
```

To restore one shortcut, choose **Edit in JSON**. Remove the personal binding and any matching `unbind` or `null` entry, then save. Changing the keys of a built-in binding in the Keymap Editor can create both a replacement and an `unbind` entry.

To restore all platform defaults, first keep a copy of `keymap.json`. Replacing the file contents with `[]` removes **all personal bindings and disabled shortcuts**. It leaves your Vim or Helix setting unchanged.

## More examples {#tips-and-tricks}

### Subword navigation {#subword-navigation}

Subword movements stop inside names such as `camelCase`, `PascalCase`, and `snake_case`. The following bindings use `Alt+Left` and `Alt+Right` in full editors. Hold Shift to extend the selection. These keys take priority over pane navigation while a full editor has focus.

```json [keymap]
[
  {
    "context": "Editor && mode == full",
    "bindings": {
      "alt-left": "editor::MoveToPreviousSubwordStart",
      "alt-right": "editor::MoveToNextSubwordEnd",
      "alt-shift-left": "editor::SelectToPreviousSubwordStart",
      "alt-shift-right": "editor::SelectToNextSubwordEnd"
    }
  }
]
```

### Remap a sequence {#remapping-keys}

In Vim insert mode, this binding sends Escape when you type `j` followed by `k`. It can delay the insertion of a literal `j`.

```json [keymap]
[
  {
    "context": "Editor && vim_mode == insert",
    "bindings": {
      "j k": ["workspace::SendKeystrokes", "escape"]
    }
  }
]
```

`workspace::SendKeystrokes` processes up to 100 simulated keystrokes. It does not wait for a file to open or a language server to respond. Use a direct action for commands that depend on the result of an earlier step.

### Forward a key to the terminal {#forward-keys-to-terminal}

To send `Ctrl+N` to a shell while the terminal has focus, add a `Terminal` binding.

```json [keymap]
[
  {
    "context": "Terminal",
    "bindings": {
      "ctrl-n": ["terminal::SendKeystroke", "ctrl-n"]
    }
  }
]
```

### Run a task {#task-key-bindings}

To start a named task from `tasks.json` with a shortcut, see [custom keybindings for tasks](./tasks.md#custom-keybindings-for-tasks).
