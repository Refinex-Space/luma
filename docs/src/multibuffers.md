---
title: Multibuffers - Edit Multiple Files at Once in Luma
description: Edit multiple files simultaneously in Luma using multibuffers. Combine with multi-cursor for fast cross-file refactoring.
---

# Multibuffers

A multibuffer shows excerpts from several files in one tab. Edits to an excerpt change the corresponding source file.

## Editing in a multibuffer

<div class="video" style="position: relative; padding-top: 71.71314741035857%;">
  <iframe
    src="https://customer-snccc0j9v3kfzkif.cloudflarestream.com/bda0a6584c19f4b39e58a263c0ae4358/iframe?muted=true&preload=true&loop=true&autoplay=true&poster=https%3A%2F%2Fcustomer-snccc0j9v3kfzkif.cloudflarestream.com%2Fbda0a6584c19f4b39e58a263c0ae4358%2Fthumbnails%2Fthumbnail.jpg%3Ftime%3D%26height%3D600&controls=false"
    style="border: none; position: absolute; top: 0; left: 0; height: 100%; width: 100%;"
    allow="accelerometer; gyroscope; autoplay; encrypted-media; picture-in-picture;"
    allowfullscreen="true"
  ></iframe>
</div>

Changes in a multibuffer also appear in the open source files. Press {#kb workspace::SaveAll} to save all modified files. In Vim mode, `:w` saves the current buffer.

To select the next occurrence of the word under the caret, press {#kb editor::SelectNext} (`g l` in Vim mode). To add cursors with the mouse, use `Option+Click` on macOS or `Alt+Click` on Windows and Linux.

Press {#kb editor::SelectAllMatches} (`g a` in Vim mode) to select all matches.

## Navigating to the Source File

While you can easily edit files in a multibuffer, navigating directly to the source file is often beneficial. You can accomplish this by clicking on any of the divider lines between excerpts or by placing your cursor in an excerpt and executing the {#action editor::OpenExcerpts} command. It’s key to note that if multiple cursors are being used, the command will open the source file positioned under each cursor within the multibuffer.

Additionally, if you prefer to use the mouse and would like to double-click on an excerpt to open it, you can enable this functionality with the setting: `"double_click_in_multibuffer": "open"`.

## Project search

Press {#kb search::FindInFiles} and enter your query. Choose **Open Results in Editor** to review a read-only tab, or press {#kb search::OpenResults} to keep results in the Find panel. To edit matching excerpts in a project search multibuffer, run {#action pane::DeploySearch} (`g /` in Vim mode).

## Diagnostics

Run {#action diagnostics::Deploy} (`:clist` in Vim mode) to review project diagnostics in a multibuffer. To navigate a list of reports by file, press {#kb diagnostics::ToggleProblems} to open [Problems](./diagnostics.md#problems).

## Find References

With a language server available, press {#kb editor::FindAllReferences} (`g A` in Vim mode) to find references to the symbol under the caret.

Depending on your language server, commands like {#action editor::GoToDefinition} and {#action editor::GoToTypeDefinition} will also open a multibuffer if there are multiple possible definitions.
