---
title: Run and Test Code in Luma
description: Run and test code in Luma with Terminal, Tasks, REPL, and debugger workflows without leaving the editor.
---

# Running & Testing

Choose a run or debug configuration, run a task, or open a terminal in Luma.

## What's here

- **[Terminal](./terminal.md)**: Luma's built-in terminal emulator. Open multiple terminals, customize your shell, and integrate with the editor. Tasks and commands run here.

- **[Tasks](./tasks.md)**: Define and run shell commands with access to editor context like the current file, selection, or symbol. Use tasks to build, lint, run scripts, or execute any repeatable workflow.

- **[Debugger](./debugger.md)**: Set breakpoints, step through code, and inspect variables using Luma's built-in debugger. Works with C, C++, Go, JavaScript, Python, Rust, TypeScript, and more through the Debug Adapter Protocol.

- **[REPL](./repl.md)**: Run code interactively using Jupyter kernels. Execute selections or cells and see results inline—useful for Python, TypeScript (Deno), R, Julia, and other supported languages.

## Quick start

| Task                                     | Shortcut                                   |
| ---------------------------------------- | ------------------------------------------ |
| Show or hide the terminal                | {#kb terminal_panel::Toggle}               |
| Choose a task to run                     | {#kb debugger::ChooseRunConfiguration}     |
| Run the selected task                    | {#kb debugger::RunSelectedConfiguration}   |
| Run the task at the caret                | {#kb debugger::RunContextConfiguration}    |
| Choose a debug configuration             | {#kb debugger::ChooseDebugConfiguration}   |
| Debug the selected configuration         | {#kb debugger::DebugSelectedConfiguration} |
| Check task output in the Run tool window | {#kb terminal_panel::ShowRun}              |
| Show the Debug Panel                     | {#kb debug_panel::ToggleFocus}             |
| Stop the active task or debug session    | {#kb debugger::StopActiveExecution}        |

If the selected configuration has the wrong type, Luma opens the corresponding picker. The context shortcut runs a task directly only when it can identify a single target at the caret.

**View → Tool Windows → Run** shows active and completed task consoles in the current workspace. Select an entry and press `Enter` to open its original output. If a console was closed, the selection cannot start another task. Opening the Run window alone does not start a shell.

Press {#kb task::Spawn} or choose **Run → Run Anything…**. Type a command or search for an existing task. Check the target and confirm to start it. To run a block or selection interactively in a supported file, use {#action repl::Run}.
