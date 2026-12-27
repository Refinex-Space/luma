---
title: Markdown
description: "Choose how Luma opens Markdown files, edit the rendered page, and configure formatting."
---

# Markdown

Luma opens Markdown files in **Preview** by default. Use the three icons at the upper right to switch between the source text, in-place writing and the rendered page.

- Tree-sitter: [tree-sitter-markdown](https://github.com/tree-sitter-grammars/tree-sitter-markdown)
- Language Server: N/A

## Write in the document

Choose **Settings → Markdown → Default Mode** to change how new documents open. Switching the current tab leaves this preference unchanged. When Luma restores a document tab or splits it into another pane, it keeps the tab’s mode.

| Mode                            | What you can do                                                                                                     |
| ------------------------------- | ------------------------------------------------------------------------------------------------------------------- |
| **Source code** (code brackets) | Work with the full Markdown text and editor commands.                                                               |
| **Writing** (pencil)            | Click a paragraph, heading, list item or table cell to edit it in place. Read-only files disable this mode.         |
| **Preview** (book)              | Read the rendered page. Select text to copy it as plain text or Markdown, or to reveal the selection in the source. |

All three modes share the file buffer and undo history. Use **Reveal Active File** in the project panel to locate the document in any mode. To see the source and the rendered page together, use {#action markdown::OpenPreviewToTheSide}.

- In **Writing** or **Source code**, type `/`, `／` or `、` on a blank line. Search by name or abbreviation, for example `/h2`, `/标题2` or `/bt2`. Use the arrow keys to choose a command, Enter to insert it, or Escape to keep the text you typed.
- Select text for formatting actions. Hover over a button for an example and its assigned shortcut. Select the same format again to remove it. You can turn off **Selection Toolbar** and **Slash Commands** independently in **Settings → Markdown**.
- Right-click in **Writing** or **Preview** to format a selection, change the block type, insert content, or edit a table. These commands edit the same document even in **Preview**. Commands such as **Go to Definition** open the corresponding source position. **More actions** contains additional navigation and file commands.
- Click a table cell to edit it. Use Tab and Shift+Tab to move between cells. Hover on a row or column and use its six-dot handle to insert, move, duplicate, remove or align content.
- Click inside a code card to edit its contents. Click its language label and type part of a language name. Use the arrow keys and Enter to choose a suggestion or Escape to cancel. Use **Source** on a Mermaid diagram to edit its definition and **Diagram** to return to the rendered view.
- When your document has headings, its table of contents appears at the right edge. Hover over the heading marks or run {#action markdown::ShowTableOfContents}. The outline panel shortcut opens this same table of contents. Select a heading to jump to it. The search button filters headings, including headings with the same title at different positions.
- Hover over an image and click the expand icon in its upper-right corner to inspect it. Use the zoom controls and scroll to inspect details. Press Escape to return to the document.
- Write inline math with `$x^2$` and display math with `$$\frac{a}{b}$$`. In **Writing**, click a block equation to edit the LaTeX directly above its live result. Press Escape or click outside the block to return to the rendered equation. Click inline math to edit it in the surrounding paragraph. The preview also recognizes closed `math`, `latex`, `tex` and `katex` fences.

In **Settings → Markdown**, configure the opening mode, slash menu, selection toolbar, fonts and reading width. **Image Location** defaults to `assert/` beside the document. The editor creates the folder when you insert an image. Choose `assets/`, the document folder, a folder named after the document, or **Link original file** to reference an existing image. **Custom folder** accepts relative paths such as `images/{stem}`. For `Guide.md`, that path becomes `images/Guide`. Luma loads linked images only when it can verify the document’s project is trusted. Embedded images do not need a file or network request.

To start new documents in **Writing**, choose it in **Default Mode** or add this setting to your settings file.

```json [settings]
{
  "markdown_preview": {
    "default_mode": "write"
  }
}
```

The other values are `"source"` and `"preview"`. An explicit `default_mode` takes precedence over the older `open_markdown_files_in_preview` and `start_in_writing_mode` switches. Choosing or resetting **Default Mode** in Settings clears those switches.

Use the arrow at the lower right of a scrolled document to return to the top.

## Syntax Highlighting Code Blocks

Zed supports language-specific syntax highlighting of markdown code blocks by leveraging [tree-sitter language grammars](../extensions/languages.md#grammar). All [Zed supported languages](../languages.md), including those provided by official or community extensions, are available for use in markdown code blocks. All you need to do is provide a language name after the opening <kbd>```</kbd> code fence like so:

````python
```python
import functools as ft

@ft.lru_cache(maxsize=500)
def fib(n):
    return n if n < 2 else fib(n - 1) + fib(n - 2)
```
````

## Configuration

### Format

Zed supports using Prettier to automatically re-format Markdown documents. You can trigger this manually via the {#action editor::Format} action or via the {#kb editor::Format} keyboard shortcut. Alternately, you can enable format on save.

Configure formatting in Settings ({#kb zed::OpenSettings}) under Languages > Markdown, or add to your settings file:

```json [settings]
  "languages": {
    "Markdown": {
      "format_on_save": "on"
    }
  },
```

### List Continuation

Zed automatically continues lists when you press Enter at the end of a list item. Supported list types:

- Unordered lists (`-`, `*`, or `+` markers)
- Ordered lists (numbers are auto-incremented)
- Task lists (`- [ ]` and `- [x]`)

Pressing Enter on an empty list item removes the marker and exits the list.

To disable this behavior, configure in Settings ({#kb zed::OpenSettings}) under Languages > Markdown, or add to your settings file:

```json [settings]
  "languages": {
    "Markdown": {
      "extend_list_on_newline": false
    }
  },
```

### List Indentation

Zed indents list items when you press Tab while the cursor is on a line containing only a list marker. This allows you to quickly create nested lists.

To disable this behavior, configure in Settings ({#kb zed::OpenSettings}) under Languages > Markdown, or add to your settings file:

```json [settings]
  "languages": {
    "Markdown": {
      "indent_list_on_tab": false
    }
  },
```

### Trailing Whitespace

By default Zed will remove trailing whitespace on save. If you rely on invisible trailing whitespace being converted to `<br />` in Markdown files you can disable this behavior.

Configure in Settings ({#kb zed::OpenSettings}) under Languages > Markdown, or add to your settings file:

```json [settings]
  "languages": {
    "Markdown": {
      "remove_trailing_whitespace_on_save": false
    }
  },
```
