---
title: Diagnostics - Errors and Warnings in Luma
description: View and navigate errors, warnings, and code diagnostics from language servers in Luma.
---

# Diagnostics

Luma displays diagnostics published by language servers and can also request updates from servers that support pull diagnostics.

## Problems

Choose **View → Tool Windows → Problems** or press {#kb diagnostics::ToggleProblems}. Switch between **Current File** and **Project** to change the scope. Select a report with the arrow keys and press `Enter` to jump to the reported range. Use {#kb pane::GoBack} to return.

The list reflects reports received so far. A language server may report only open files. To inspect several excerpts in an editor tab, choose **Project Diagnostics**. Use {#kb editor::GoToDiagnostic} and {#kb editor::GoToPreviousDiagnostic} to move between problems in the editor.

# Regular diagnostics

By default, Luma displays all diagnostics as underlined text in the editor and the scrollbar.

Editor diagnostics could be filtered with the

```json [settings]
"diagnostics_max_severity": null
```

editor setting (possible values: `"off"`, `"error"`, `"warning"`, `"info"`, `"hint"`, `null` (default, all diagnostics)).

The scrollbar ones are configured with the

```json [settings]
"scrollbar": {
  "diagnostics": "all",
}
```

configuration (possible values: `"none"`, `"error"`, `"warning"`, `"information"`, `"all"` (default))

The diagnostics could be hovered to display a tooltip with a full, rendered diagnostic message.
Or, `editor::GoToDiagnostic` and `editor::GoToPreviousDiagnostic` could be used to navigate between diagnostics in the editor, showing a popover for the currently active diagnostic.

# Inline diagnostics (Error lens)

Luma supports showing diagnostics as a lens to the right of the code.
This is disabled by default, but can either be temporarily turned on (or off) using the editor menu, or permanently, using the

```json [settings]
"diagnostics": {
  "inline": {
    "enabled": true,
    "max_severity": null, // same values as the `diagnostics_max_severity` from the editor settings
  }
}
```

# Other UI places

## Project Panel

[Project panel](./project-panel.md) can have its entries coloured based on the severity of the diagnostics in the file.

To configure, use

```json [settings]
"project_panel": {
  "show_diagnostics": "all",
}
```

configuration (possible values: `"off"`, `"errors"`, `"all"` (default))

## Editor tabs

Similar to the project panel, editor tabs can be colorized with the

```json [settings]
"tabs": {
  "show_diagnostics": "off",
}
```

configuration (possible values: `"off"` (default), `"errors"`, `"all"`)
