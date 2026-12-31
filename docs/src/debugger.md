---
title: Debugger - Luma
description: Debug code in Luma with the Debug Adapter Protocol (DAP). Breakpoints, stepping, variable inspection across multiple languages.
---

# Debugger

Use the **Debug** tool window to inspect the current thread, compare stack frames and watch variables change. Luma connects to each language's debugger through the [Debug Adapter Protocol (DAP)](https://microsoft.github.io/debug-adapter-protocol/). Available controls depend on the adapter and the selected process.

## Supported Languages

To debug code written in a specific language, Luma needs to find a debug adapter for that language. Some debug adapters are provided by Luma without additional setup, and some are provided by [language extensions](./extensions/debugger-extensions.md). The following languages currently have debug adapters available:

<!-- keep this sorted -->

- [C](./languages/c.md#debugging) (built-in)
- [C++](./languages/cpp.md#debugging) (built-in)
- [Go](./languages/go.md#debugging) (built-in)
- [Java](./languages/java.md#debugging) (built-in Java integration with separately installed debug tools)
- [JavaScript](./languages/javascript.md#debugging) (built-in)
- [PHP](./languages/php.md#debugging) (built-in)
- [Python](./languages/python.md#debugging) (built-in)
- [Ruby](./languages/ruby.md#debugging) (provided by extension)
- [Rust](./languages/rust.md#debugging) (built-in)
- [Swift](./languages/swift.md#debugging) (provided by extension)
- [TypeScript](./languages/typescript.md#debugging) (built-in)

> If your language isn't listed, you can contribute by adding a debug adapter for it. Check out our [debugger extensions](./extensions/debugger-extensions.md) documentation for more information.

Follow those links for language- and adapter-specific information and examples, or read on for more about Luma's general debugging features that apply to all adapters.

## Getting Started

Press {#kb debugger::ChooseDebugConfiguration} to choose a debug configuration for this project. Depending on language support, the picker can include tests and entry points such as `main`. To debug the selected configuration, press {#kb debugger::DebugSelectedConfiguration}. If there is no matching selection, Luma opens the picker.

For a Java application, open **Run → Java Application…** and check the module, JDK and main class. See the [Java debugging guide](./languages/java.md#debugging) for the one-time tools setup. For a custom launch, use the plus button in **Debug** ({#kb debug_panel::ToggleFocus}) and choose **Launch**.

Press {#kb editor::ToggleBreakpoint} on a line to toggle a breakpoint. When the program pauses, **Frames** shows the current call stack. Choose a frame to inspect its local variables. Use {#kb debugger::ShowExecutionPoint} to return to the top frame of the paused thread, even after opening another file.

| While paused                 | Shortcut                      |
| ---------------------------- | ----------------------------- |
| Step over the next statement | {#kb debugger::StepOver}      |
| Step into a call             | {#kb debugger::StepInto}      |
| Choose a particular call     | {#kb debugger::SmartStepInto} |
| Step out to the caller       | {#kb debugger::StepOut}       |
| Resume execution             | {#kb debugger::Continue}      |

On a line such as `debit(base) + credit(base)`, use **Smart Step Into** and the arrow keys to choose `credit`. Press `Enter` to step into that call or `Esc` to cancel. When the adapter supplies source ranges, Luma highlights the selected call. Resuming execution or changing the thread invalidates the choices. If the adapter lacks target selection, use ordinary **Step Into**.

Press {#kb debugger::StopActiveExecution} to stop the active session. Stopping an attached session disconnects the debugger. For a Java program launched here, **Console** shows program output. At a breakpoint the default layout brings **Variables** forward. A manual tab selection takes precedence.

### Advanced configuration files

For languages that don't provide preconfigured debug tasks (this includes C, C++, and some extension-supported languages), you can define debug configurations in the `.zed/debug.json` file in your project root. This file should be an array of configuration objects:

```json [debug]
[
  {
    "adapter": "CodeLLDB",
    "label": "First configuration"
    // ...
  },
  {
    "adapter": "Debugpy",
    "label": "Second configuration"
    // ...
  }
]
```

Check the documentation for your language for example configurations covering typical use-cases. Once you've added configurations to `.zed/debug.json`, they'll appear in the list in the new process modal.

Luma discovers project configurations in `.zed/debug.json`, including those in nested modules. When several configurations have the same label, check the project and directory before launching. Removing a configuration also removes its entry in the recent list. Files from other editors remain available as ordinary text.

#### Global debug configurations

To share a configuration across your projects, press {#kb search::FindAction} and run {#action zed::OpenDebugTasks}. Luma opens `debug.json` next to your personal `settings.json`. Both the personal and project files contain an array of configurations.

- **macOS** uses `~/.config/luma/debug.json`.
- **Linux and FreeBSD** use `$XDG_CONFIG_HOME/luma/debug.json`, falling back to `~/.config/luma/debug.json`.
- **Windows** uses `%APPDATA%\Luma\debug.json`.

### Launching & Attaching

You can _launch_ a new instance of your program or _attach_ to an existing process.

When launching a new instance, Luma (and the underlying debug adapter) can often do a better job at picking up the debug information compared to attaching to an existing process, since it controls the lifetime of a whole program.
Running unit tests or a debug build of your application is a good use case for launching.

Compared to launching, attaching to an existing process might seem inferior, but that's far from the truth; there are cases where you cannot afford to restart your program, because for example, the bug is not reproducible outside of a production environment or some other circumstances.

## Configuration

Luma requires the `adapter` and `label` fields for all debug tasks. In addition, Luma will use the `build` field to run any necessary setup steps before the debugger starts [(see below)](#build-tasks), and can accept a `tcp_connection` field to connect to an existing process.

All other fields are provided by the debug adapter and can contain [task variables](./tasks.md#variables). Most adapters support `request`, `program`, and `cwd`:

```json [debug]
[
  {
    // The label for the debug configuration and used to identify the debug session inside the debug panel & new process modal
    "label": "Example Start debugger config",
    // The debug adapter that Luma should use to debug the program
    "adapter": "Example adapter name",
    // Request:
    //  - launch: Luma will launch the program if specified, or show a debug terminal with the right configuration
    //  - attach: Luma will attach to a running program to debug it, or when the process_id is not specified, will show a process picker (only supported for node currently)
    "request": "launch",
    // The program to debug. This field supports path resolution with ~ or . symbols.
    "program": "path_to_program",
    // cwd: defaults to the current working directory of your project ($ZED_WORKTREE_ROOT)
    "cwd": "$ZED_WORKTREE_ROOT"
  }
]
```

Check your debug adapter's documentation for more information on the fields it supports.

### Build tasks

Luma allows embedding a Luma task in the `build` field that is run before the debugger starts. This is useful for setting up the environment or running any necessary setup steps before the debugger starts.

```json [debug]
[
  {
    "label": "Build Binary",
    "adapter": "CodeLLDB",
    "program": "path_to_program",
    "request": "launch",
    "build": {
      "command": "make",
      "args": ["build", "-j8"]
    }
  }
]
```

Build tasks can also refer to the existing tasks by unsubstituted label:

```json [debug]
[
  {
    "label": "Build Binary",
    "adapter": "CodeLLDB",
    "program": "path_to_program",
    "request": "launch",
    "build": "my build task" // Or "my build task for $ZED_FILE"
  }
]
```

### Automatic scenario creation

Given a Luma task, Luma can automatically create a scenario for you. Automatic scenario creation also powers our scenario creation from gutter.
Automatic scenario creation is currently supported for Rust, Go, Python, JavaScript, and TypeScript.

## Breakpoints

Click next to a line number or press {#kb editor::ToggleBreakpoint} to set a line breakpoint.
Right-click the marker to set a condition or a hit count. The debug adapter determines
the expression syntax. To record a value without stopping, set a logpoint on a separate line.

Open **Breakpoints** with {#kb debugger::FocusBreakpointList}. Select a row and press
`Space` to disable or re-enable it. The list also shows the exception filters supported
by the active debugger.

### Stop once in a loop

In a saved file in a local, unshared workspace, choose **Run → Toggle Temporary Line Breakpoint**
or press {#kb editor::ToggleTemporaryBreakpoint}. You can also hold `Option` on macOS or
`Alt` on Windows and Linux and click an empty spot in the gutter. A clock marks the line.
Repeat the action to cancel it. An existing regular breakpoint keeps its settings.

Setting the marker leaves execution where it is. Once the program stops at this line,
inspect the variables and press {#kb debugger::Continue}. The clock disappears and later
iterations pass through. Ending the session after a hit also removes the marker.
If the adapter cannot identify the hit unambiguously, the marker stays in place.

With **Save Breakpoints** enabled, Luma restores temporary breakpoints that have
yet to fire when you reopen the workspace. To resume a paused program immediately
and stop at the caret, use {#kb debugger::RunToCursor}.

## Working with Split Panes

When debugging with multiple split panes open, Luma shows the active debug line in one pane and preserves your layout in others. If you have the same file open in multiple panes, the debugger picks a pane where the file is already the active tab—it won't switch tabs in panes where the file is inactive.

Once the debugger picks a pane, it continues using that pane for subsequent breakpoints during the session. If you drag the tab with the active debug line to a different split, the debugger tracks the move and uses the new pane.

This ensures the debugger doesn't disrupt your workflow when stepping through code across different files.

## Settings

In the Settings Editor, open **Panels → Debugger Panel** to configure the panel's
dock position, default width, and default height.

The settings for the debugger are grouped under the `debugger` key in `settings.json`:

- `dock`: Determines the position of the debug panel in the UI.
- `default_width`: Default width in pixels when docked to the left or right (default: `300`).
- `default_height`: Default height in pixels when docked to the bottom (default: `300`).
- `stepping_granularity`: Determines the stepping granularity.
- `save_breakpoints`: Whether the breakpoints should be reused across Luma sessions.
- `button`: Whether to show the debug button in the status bar.
- `timeout`: Time in milliseconds until timeout error when connecting to a TCP debug adapter.
- `log_dap_communications`: Whether to log messages between active debug adapters and Luma.
- `format_dap_log_messages`: Whether to format DAP messages when adding them to the debug adapter logger.

### Dock

- Description: The position of the debug panel in the UI.
- Default: `bottom`
- Setting: debugger.dock

**Options**

1. `left` - The debug panel will be docked to the left side of the UI.
2. `right` - The debug panel will be docked to the right side of the UI.
3. `bottom` - The debug panel will be docked to the bottom of the UI.

```json [settings]
"debugger": {
  "dock": "bottom"
},
```

### Stepping granularity

- Description: The Step granularity that the debugger will use
- Default: `line`
- Setting: `debugger.stepping_granularity`

**Options**

1. Statement - The step should allow the program to run until the current statement has finished executing.
   The meaning of a statement is determined by the adapter and it may be considered equivalent to a line.
   For example `for(int i = 0; i < 10; i++)` could be considered to have 3 statements `int i = 0`, `i < 10`, and `i++`.

```json [settings]
{
  "debugger": {
    "stepping_granularity": "statement"
  }
}
```

2. Line - The step should allow the program to run until the current source line has executed.

```json [settings]
{
  "debugger": {
    "stepping_granularity": "line"
  }
}
```

3. Instruction - The step should allow one instruction to execute (e.g. one x86 instruction).

```json [settings]
{
  "debugger": {
    "stepping_granularity": "instruction"
  }
}
```

### Save Breakpoints

- Description: Whether the breakpoints should be saved across Luma sessions.
- Default: `true`
- Setting: `debugger.save_breakpoints`

**Options**

`boolean` values

```json [settings]
{
  "debugger": {
    "save_breakpoints": true
  }
}
```

### Button

- Description: Whether the button should be displayed in the debugger toolbar.
- Default: `true`
- Setting: `debugger.button`

**Options**

`boolean` values

```json [settings]
{
  "debugger": {
    "button": true
  }
}
```

### Timeout

- Description: Time in milliseconds until timeout error when connecting to a TCP debug adapter.
- Default: `2000`
- Setting: `debugger.timeout`

**Options**

`integer` values

```json [settings]
{
  "debugger": {
    "timeout": 3000
  }
}
```

### Inline Values

- Description: Whether to enable editor inlay hints showing the values of variables in your code during debugging sessions.
- Default: `true`
- Setting: `inlay_hints.show_value_hints`

**Options**

```json [settings]
{
  "inlay_hints": {
    "show_value_hints": false
  }
}
```

Inline value hints can also be toggled from the Editor Controls menu in the editor toolbar.

### Log Dap Communications

- Description: Whether to log messages between active debug adapters and Luma. (Used for DAP development)
- Default: false
- Setting: debugger.log_dap_communications

**Options**

`boolean` values

```json [settings]
{
  "debugger": {
    "log_dap_communications": true
  }
}
```

### Format Dap Log Messages

- Description: Whether to format DAP messages when adding them to the debug adapter logger. (Used for DAP development)
- Default: false
- Setting: debugger.format_dap_log_messages

**Options**

`boolean` values

```json [settings]
{
  "debugger": {
    "format_dap_log_messages": true
  }
}
```

### Customizing Debug Adapters

- Description: Custom program path and arguments to override how Luma launches a specific debug adapter.
- Default: Adapter-specific
- Setting: `dap.$ADAPTER.binary` and `dap.$ADAPTER.args`

You can pass `binary`, `args`, or both. `binary` should be a path to a _debug adapter_ (like `lldb-dap`) not a _debugger_ (like `lldb` itself). The `args` setting overrides any arguments that Luma would otherwise pass to the adapter.

```json [settings]
{
  "dap": {
    "CodeLLDB": {
      "binary": "/Users/name/bin/lldb-dap",
      "args": ["--wait-for-debugger"]
    }
  }
}
```

## Theme

The Debugger supports the following theme options:

- `debugger.accent`: Color used to accent breakpoint & breakpoint-related symbols
- `editor.debugger_active_line.background`: Background color of active debug line

## Troubleshooting

If you're running into problems with the debugger, please [open a GitHub issue](https://github.com/Refinex-Space/luma/issues), providing as much context as possible. There are also some features you can use to gather more information about the problem:

- When you have a session running in the debug panel, you can run the {#action dev::CopyDebugAdapterArguments} action to copy a JSON blob to the clipboard that describes how Luma initialized the session. This is especially useful when the session failed to start, and is great context to add if you open a GitHub issue.
- You can also use the {#action dev::OpenDebugAdapterLogs} action to see a trace of all of Luma's communications with debug adapters during the most recent debug sessions.
