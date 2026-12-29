---
title: Code Completion - Luma
description: Choose a language completion, filter by the expected type, or finish the current statement in Luma.
---

# Completions

## Language Server Code Completions {#code-completions}

Press {#kb editor::ShowCompletions} to see suggestions for the current position. A [language server](./configuring-languages.md) can provide symbols, signatures and imports. The list can also include snippets and words from your buffers.

- Press {#kb editor::ConfirmCompletion} to accept the selected suggestion.
- Press {#kb editor::ConfirmCompletionReplace} to replace the rest of the word.
- Press {#kb editor::ShowSignatureHelp} to see parameter information while editing a call.
- Press {#kb editor::Hover} to read quick documentation.

To request suggestions only when you need them, set the following preference in your personal settings.

```json [settings]
"show_completions_on_input": false
```

If macOS uses the same shortcut to switch input sources, [assign a different shortcut](./key-bindings.md#keymap-editor) to {#action editor::ShowCompletions}.

## Match the expected type

Press {#kb editor::SmartComplete} to request language completions without adding words or local snippets. In a Java method that returns `String`, typing `return get` can narrow the list to `getTitle()` when the other methods return `int` and `void`.

Luma checks direct return expressions and typed initializers in Java, Rust and TypeScript. It keeps candidates whose types are uncertain. A nested argument, a lambda or incomplete syntax can prevent Luma from determining the expected type. Press {#kb editor::ShowCompletions} to return to the ordinary list.

## Finish the current statement

Press {#kb editor::CompleteStatement} to complete a supported expression. In Java, the first press can close a call and add the missing semicolon. Press again to move to the next line. In an unfinished condition, the caret stays where you need to enter the condition. One undo restores the original text and caret.

The command uses the syntax tree for the current document. For ambiguous input or a parser that is still loading, it leaves the syntax alone and uses the regular new-line action.

## Edit Predictions {#edit-predictions}

[Edit predictions](./ai/edit-prediction.md) use the prediction provider you configured. They can suggest changes across several lines. You can enable or disable them independently of language server completions.
