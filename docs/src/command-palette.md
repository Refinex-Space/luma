---
title: Find Action - Luma
description: Find an action by name, run it in the current editor or tool window, and change its shortcut.
---

# Find Action

Press {#kb search::FindAction} or choose **Help → Find Action**. Luma opens the **Actions** tab of [Search Everywhere](./finding-navigating.md#search-everywhere).

Type part of the action name. Use the arrow keys to select a result and press `Enter` to run it. For example, search for `new file` and run {#action workspace::NewFile} to open an untitled file. Press `Escape` to return without running anything.

The available actions depend on what has focus. If you can't find a Java refactoring, open the Java file and place the caret on its declaration before searching again.

Before you type, Luma lists actions you recently ran in this workspace first. To forget this order, open the history menu and choose **Clear history**. Turn off **Use Command History** in Settings to disable ranking.

To edit the shortcut for the selected action, choose **Add Keybinding…** or **Change Keybinding…**. Use the [Keymap Editor](./key-bindings.md#keymap-editor) to check conflicts or restore the default.
