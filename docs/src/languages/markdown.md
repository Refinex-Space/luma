---
title: Markdown
description: "Configure Markdown language support in Zed, including language servers, formatting, and debugging."
---

# Markdown

Markdown support is available natively in Zed.

- Tree-sitter: [tree-sitter-markdown](https://github.com/tree-sitter-grammars/tree-sitter-markdown)
- Language Server: N/A

## Write in the document

Open a Markdown preview and choose **Write** in the document toolbar. Click a paragraph, heading, list or table to edit it in place. Choose **Source** for the complete Markdown text or **Preview** to read the rendered page. The preview and source editor use the same file buffer. Save with your usual editor shortcut.

- Type `/` or `、` on an empty line to find headings, lists, images, tables, diagrams and other blocks. Use the arrow keys to choose a command, Enter to insert it, or Escape to keep the text you typed.
- Select text in a writing block to show formatting actions. In **Preview**, the selection toolbar copies plain text or Markdown.
- Right-click in **Write** or **Preview** to format a selection, change the block type, insert content, or edit a table. These commands edit the same document even in **Preview**. Commands such as **Go to Definition** open the corresponding source position.
- Click a table cell to edit it. Use Tab and Shift+Tab to move between cells. Hover on a row or column and use its six-dot handle to insert, move, duplicate, remove or align content.
- Click inside a code card to edit its contents. Click its language label and type part of a language name. Use the arrow keys and Enter to choose a suggestion or Escape to cancel. Use **Source** on a Mermaid diagram to edit its definition and **Diagram** to return to the rendered view.
- Move over the heading marks at the right edge of the document, or run {#action markdown::ShowTableOfContents}. Select a heading to jump to it. The search button filters headings, including headings with the same title at different positions.
- Hover over an image and click the expand icon in its upper-right corner to inspect it. Use the zoom controls and scroll to inspect details. Press Escape to return to the document.
- Write inline math with `$x^2$` and display math with `$$\frac{a}{b}$$`. In **Write**, click a block equation to edit the LaTeX directly above its live result. Press Escape or click outside the block to return to the rendered equation. Click inline math to edit it in the surrounding paragraph. The preview also recognizes closed `math`, `latex`, `tex` and `katex` fences.

In **Settings → Markdown**, configure the opening mode, slash menu, selection toolbar, table of contents, fonts and reading width. **Image Location** defaults to `assert/` beside the document. The editor creates the folder when you insert an image. Choose `assets/`, the document folder, a folder named after the document, or **Link original file** to reference an existing image. **Custom folder** accepts relative paths such as `images/{stem}`. For `Guide.md`, that path becomes `images/Guide`. Enable **Open Markdown Files in Preview** and **Start in Writing Mode** to enter writing mode when you open a file. Open the preview to the side when you want source and rendering visible together.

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
