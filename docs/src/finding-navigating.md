---
title: Finding and Navigating Code - Luma
description: Find a file, class, symbol, action, or string in Luma. Preview replacements, exclude matches, and return to saved results.
---

# Finding & Navigating

## Search Everywhere

Choose **Navigate → Search Everywhere** or press {#kb search::SearchEverywhere}. Start with recent files, or type to search files, classes, symbols, actions, and text together.

- Use `Tab` and `Shift+Tab` to switch categories without losing your query. Type `/` to search actions.
- Type a path and a position, such as `src/lib.rs:42:5`. Use the arrow keys to pick a file or symbol. Press `Enter` to open it or choose **Open in Right Split**.
- Press {#kb search::FindAction} to search actions directly. Select **Run** to execute one, or **Add Keybinding…** or **Change Keybinding…** to [edit its shortcut](./key-bindings.md#keymap-editor).
- Use the filter to choose which categories appear together. Repeat {#kb search::SearchEverywhere} to toggle the wider search scope. This includes ignored files and external symbols where available.

### Find classes and symbols

Press {#kb search::FindClass} to search **Classes** for a type. Press {#kb search::FindSymbol} to search **Symbols** for functions, methods, fields, and other declarations.

- Type an abbreviation such as `BSB` for `BufferSearchBar`.
- Type `Project::open_buffer` to limit matches to a container. Java names also accept forms such as `app.Order$Item` and `Order#refund`.
- Turn on **Preview** to check the declaration before opening it. If the declaration changes, run the query again.

Luma indexes local source files in the background, including files you have never opened. You can use results as they arrive. Unsaved edits take precedence over the saved file. Language servers contribute additional symbols when available.

The local index follows the files visible in your project. It skips private files, symbolic links, and files over 8 MiB. It uses supported language outlines and can recognize common Java type and member declarations before the Java extension loads. Trusted local projects can reuse a cache of saved declarations across sessions. Remote projects use open documents and language server results.

### Trace symbol origins

Place the caret on a symbol and run **Trace Symbol Origins**. Review definitions, implementations and references before opening a result. The picker reports any missing sources. A result expires if its document, language server, worktree access or provider changes. Opening the picker does not execute code actions.

Remote tracing requires compatible versions on both ends. Only open buffers shared with that host and carrying matching document versions are eligible. If the host cannot verify them, use **Go to Definition** for ordinary navigation.

### Trace values through direct calls {#trace-values-inside-a-method}

In a trusted, unshared local project, place the caret on a variable or parameter. Run **Value Sources** to find which assignments can reach it. Use **Value Uses** to follow reads, arguments and returns.

1. Type a relative path, method name or expression to filter the list.
2. Select a row to preview the corresponding file. The header shows the path. A narrow window puts the preview below the results.
3. Press `Enter` to select the expression in its file. Open it in a split to keep the caller visible, or press `Esc` to return without navigating.

Luma connects an argument to its parameter and the return value to that specific call. In the same local worktree it can follow direct Rust functions, named TypeScript imports and Java static methods when a language server identifies a unique target. For Java, wait for project import to finish. Each step across modules needs a visible dependency in the direction of the call.

If a language server cannot confirm the next step, you can still inspect the local path. **Partial results** can indicate an ambiguous call, dynamic dispatch, recursion, a hidden source file or an analysis limit. After an edit, project reimport or access change, start a new trace.

### Structural search and replace

Open a trusted local source file with a syntax grammar. Choose **Structural Search** or **Structural Replace** in the command palette, or use the context filter in **Find in Files**. The active language determines which syntax tree to use. File masks and the project, directory, open files and current file scopes still apply.

To reverse a comparison in Rust, search for `self.available < $limit:identifier$` and preview `$limit$ > self.available`. The capture keeps the identifier from each match. Repeat a name in the pattern to require the same subtree. Use a fixed identifier in the pattern so Luma can locate candidate files. Text inside a comment or string does not count as a code match.

Verify the replacement preview and exclude any unwanted matches. **Replace all** requires confirmation and creates an undoable editor transaction. Overlapping ranges, unknown captures, invalid syntax, stale results and read-only targets stop the whole change. Run the project's compiler and tests to verify types and behavior.

## Find and replace in a file

Press {#kb buffer_search::Deploy} to find text or {#kb buffer_search::DeployReplace} to replace it. Select text first to start with that selection. Use the selection filter to limit changes to a block.

Check the match count and move between occurrences with the arrows. In the replacement row, choose **Exclude** to skip an occurrence. **Preserve case** applies to literal replacements.

## Command Palette

Choose **Help → Find Action** and run {#action command_palette::Toggle}. In the Command Palette, type a few characters to filter commands, then press `Enter` to run one.

[Learn more about the Command Palette →](./command-palette.md)

## Project Panel

The Project Panel ({#kb project_panel::ToggleFocus}) shows a tree view of your workspace's files and directories. Browse, create, rename, move, and delete files without leaving the editor. It also surfaces git status and diagnostics at a glance.

[Learn more about the Project Panel →](./project-panel.md)

## File Finder

Press {#kb search::FindFile} to open **Files** in Search Everywhere. Type part of the filename or path to narrow results. To open the separate File Finder, run {#action file_finder::Toggle}.

## Recent files and locations {#recent-files-and-locations}

In a local, unshared project, press {#kb file_finder::RecentFiles} to see files you visited in this window. Press {#kb file_finder::RecentLocations} to return to a specific position. Several positions in the same file can appear in the list.

Type to filter the history. Repeat the shortcut to toggle **Edited in open files**. Press `Enter` to open the selected result or `Esc` to cancel. Use {#kb pane::GoBack} to return to your previous position and {#kb pane::GoForward} to go forward again.

## Text Finder

Run {#action text_finder::Toggle} to search project text and open a matching file. From the in-file search bar, press {#kb text_finder::Toggle} to switch to the Text Finder. From the project search view, use {#kb project_search::OpenTextFinder}.

## Project Search

Open **Find in Files** with {#kb search::FindInFiles} or **Replace in Files** with {#kb search::ReplaceInFiles}. From the project tree, the selected directory sets the initial scope.

1. Choose the project, a directory, open files, or the current file. To search Rust files and skip tests, enable **File mask** and enter `*.rs, !*_test.rs`.
2. Type your query. The list groups hits on the same line. Select a result to preview its context. Press `Enter` in the query field to jump to the match.
3. To keep the results open while you work, press {#kb search::OpenResults}. The Find tool window groups matches by file. You can also open a read-only results tab.
4. In replace mode, review individual occurrences and clear the checkboxes for matches to skip. Choose **Replace** for one match or **Replace all** to review the file and occurrence counts. Confirm to apply the edits.

You can undo the batch in the resulting [multibuffer](./multibuffers.md). If a file changes before confirmation, refresh your search. Narrow the scope if you hit a result limit. For remote searches with unverified results, use **Open Files** to replace text.

## Go to Definition

Jump to where a symbol is defined with {#kb editor::GoToDefinition} (or `Cmd+Click` / `Ctrl+Click`). If there are multiple definitions, they open in a multibuffer.

### Preview a definition or usage

Press {#kb editor::QuickDefinition} to inspect a definition without leaving the current editor. The preview opens even for a single result. Press `Esc` to keep your current position or `Enter` to jump. Use {#kb editor::ShowUsages} to review references, or {#kb editor::FindUsagesInFile} to stay within the current file.

## Problems

Open **View → Tool Windows → Problems** with {#kb diagnostics::ToggleProblems}. Choose **Current File** to check the active editor or **Project** to review published errors and warnings grouped by path. Use the arrow keys to select an entry and press `Enter` to go to its location. Luma opens a closed file only when you follow its result.

## Go to Symbol

- **Current file:** {#kb outline::Toggle} opens an outline of symbols in the active file
- **Entire project:** {#kb search::FindSymbol} searches symbols across all files

## Project Bookmarks {#project-bookmarks}

Press {#kb project_bookmarks::Toggle} to browse bookmarks across your project. Type to search their labels. Bookmarks without a label use the bookmarked line's text. Each result shows the file path and line number. Click the Preview button to toggle the code preview, then confirm a result to jump to its location.

## Call Hierarchy

With the cursor on a function, {#action call_hierarchy::ShowIncomingCalls} ({#kb call_hierarchy::ShowIncomingCalls}) lists the functions that call it, and {#action call_hierarchy::ShowOutgoingCalls} lists the functions it calls.
Both open a picker; selecting an entry jumps to the call site, and the secondary confirm opens it in an adjacent pane.
While the picker is open, {#action call_hierarchy::ToggleDirection} switches between callers and callees, {#action menu::SelectChild} re-roots the hierarchy at the selected function to explore one level deeper, and {#action menu::SelectParent} steps back up; the picker's footer shows the corresponding key bindings.
Both actions are also available in the editor's right-click menu.
The modal's width can be changed via the `call_hierarchy.modal_max_width` setting.
This requires the language server to support call hierarchy.

## Outline Panel

The Outline Panel ({#kb outline_panel::ToggleFocus}) shows a persistent tree view of symbols in the current file. It's especially useful with [multibuffers](./multibuffers.md) for navigating search results or diagnostics.

[Learn more about the Outline Panel →](./outline-panel.md)

## Tab Switcher

Quickly switch between open tabs with {#kb tab_switcher::Toggle}. Tabs are sorted by recent use—keep holding Ctrl and press Tab to cycle through them.

[Learn more about the Tab Switcher →](./tab-switcher.md)

## Quick Reference

| Task                            | Keybinding                         |
| ------------------------------- | ---------------------------------- |
| Find action                     | {#kb search::FindAction}           |
| Find class                      | {#kb search::FindClass}            |
| Find file                       | {#kb search::FindFile}             |
| Recent files                    | {#kb file_finder::RecentFiles}     |
| Recent locations                | {#kb file_finder::RecentLocations} |
| Search Everywhere               | {#kb search::SearchEverywhere}     |
| Find in file                    | {#kb buffer_search::Deploy}        |
| Replace in file                 | {#kb buffer_search::DeployReplace} |
| Find in Files                   | {#kb search::FindInFiles}          |
| Replace in Files                | {#kb search::ReplaceInFiles}       |
| Text Finder from the search bar | {#kb text_finder::Toggle}          |
| Go to definition                | {#kb editor::GoToDefinition}       |
| Find references                 | {#kb editor::FindAllReferences}    |
| Symbol in file                  | {#kb outline::Toggle}              |
| Symbol in project               | {#kb search::FindSymbol}           |
| Outline Panel                   | {#kb outline_panel::ToggleFocus}   |
| Tab Switcher                    | {#kb tab_switcher::Toggle}         |
| Project Panel                   | {#kb project_panel::ToggleFocus}   |
