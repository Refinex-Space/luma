---
title: Moving from RustRover to Luma
description: Open a Cargo project in Luma and configure rust-analyzer, tasks, and tests.
---

# Moving from RustRover to Luma

[Install Luma](../installation.md#releases-and-updates) and start the desktop app. If Luma restores a previous project, choose **Help → Show Welcome** to return to the [welcome page](../getting-started.md#welcome-page).

## Open or Create a Project

Under **Projects**, choose **Open Project** or press {#kb workspace::Open}. The button reads **Open** above the recent projects list.

Open the folder containing `Cargo.toml`. For a Cargo workspace, open the root manifest's folder to work across member crates.

For a new local folder, choose **Projects → New Project**, enter a **Name**, select its parent in **Location**, and choose **Create**. Run `cargo init` in the empty folder to initialize a binary crate, or `cargo init --lib` for a library.

You can also create the crate with Cargo first. If the Luma CLI is on your path, open the resulting folder from the terminal.

```sh
cargo new my_project
cd my_project
luma .
```

For a library, use `cargo new --lib my_library`, then open `my_library` in Luma.

If Luma cannot create or open the folder, follow the [recovery steps](../getting-started.md#create-a-local-project).

Press {#kb search::SearchEverywhere} to search across files, classes, symbols, and actions. To go straight to one category, use {#kb search::FindClass} for a class, {#kb search::FindFile} for a file, or {#kb search::FindSymbol} for a symbol. Press {#kb project_panel::ToggleFocus} to browse the project tree.

## Set Up Editor Preferences

On the welcome page, choose **Customize → Open Settings** or press {#kb zed::OpenSettings}. To change settings for one project, open the project and choose **File → Project Settings…**.

| Luma setting            | What it does                                                                |
| ----------------------- | --------------------------------------------------------------------------- |
| `format_on_save`        | Auto-format when saving. Set to `"on"` to enable (uses rustfmt by default). |
| `soft_wrap`             | Wrap long lines. Choose `"none"`, `"editor_width"`, or `"bounded"`.         |
| `preferred_line_length` | Column width for wrapping and rulers. Rust convention is 100.               |
| `inlay_hints`           | Show type hints, parameter names, and chaining hints inline.                |
| `relative_line_numbers` | Useful if you're coming from IdeaVim.                                       |

Run {#action zed::OpenSettingsFile} to edit your personal `settings.json`. Run {#action zed::OpenProjectSettingsFile} to edit `.zed/settings.json` in the project root. See [personal and project settings](../getting-started.md#personal-and-project-settings) for platform paths.

Check `format_on_save` before editing an existing project to avoid reformatting an entire file when you change one line.

## Keyboard shortcuts {#differences-in-keybindings}

Luma uses JetBrains-style shortcuts for your platform. Press {#kb search::FindAction} to find a command, then choose **Change Keybinding…** or **Add Keybinding…**. To browse or reset individual shortcuts, run {#action zed::OpenKeymap} and open the [Keymap Editor](../key-bindings.md#keymap-editor).

| Task                                  | Luma shortcut                              |
| ------------------------------------- | ------------------------------------------ |
| Show recent files                     | {#kb file_finder::RecentFiles}             |
| Show recent locations                 | {#kb file_finder::RecentLocations}         |
| Show the current file's structure     | {#kb outline::Toggle}                      |
| Go to definition                      | {#kb editor::GoToDefinition}               |
| Find usages                           | {#kb editor::FindAllReferences}            |
| Go to the next diagnostic             | {#kb editor::GoToDiagnostic}               |
| Choose a task to run                  | {#kb debugger::ChooseRunConfiguration}     |
| Run the selected task                 | {#kb debugger::RunSelectedConfiguration}   |
| Choose a debug configuration          | {#kb debugger::ChooseDebugConfiguration}   |
| Debug the selected configuration      | {#kb debugger::DebugSelectedConfiguration} |
| Stop the active task or debug session | {#kb debugger::StopActiveExecution}        |
| Toggle all docks                      | {#kb workspace::ToggleAllDocks}            |

To toggle only the right dock, run {#action workspace::ToggleRightDock}. To split an editor, run {#action pane::SplitRight}.

For more shortcuts, see [editing](../key-bindings.md#editing-shortcuts), [subword navigation](../key-bindings.md#subword-navigation), and [finding files and symbols](../finding-navigating.md#quick-reference).

## Differences in User Interfaces

### Different Analysis Engines

RustRover uses its own proprietary code analysis engine for Rust intelligence. Luma uses rust-analyzer via the Language Server Protocol (LSP).

What this means for you:

- **Completions, go-to-definition, find usages, type inference** — All available in Luma via rust-analyzer
- **Macro expansion** — Run {#action editor::ExpandMacroRecursively} from the command palette
- **Inlay hints** — Both support type hints, parameter hints, and chaining hints

Where you might notice differences:

- Some refactorings available in RustRover may not have rust-analyzer equivalents
- RustRover-specific inspections (beyond Clippy) won't exist in Luma
- rust-analyzer is configured via JSON in Luma, not through a GUI

**How to adapt:**

- Use {#kb editor::ToggleCodeActions} for available code actions—rust-analyzer provides many
- Configure rust-analyzer settings in `.zed/settings.json` for project-specific needs
- Run `cargo clippy` for linting (it integrates with rust-analyzer diagnostics)

### Project Configuration

Both editors store per-project configuration in a hidden folder. RustRover uses `.idea` (with XML files), Luma uses `.zed` (with JSON files).

**Run configurations don't transfer.** RustRover stores run/debug configurations in `.idea`. These have no automatic migration path. You'll recreate them as Luma [tasks](../tasks.md) in `.zed/tasks.json` and debug configurations in `.zed/debug.json`.

**No Cargo tool window.** RustRover provides a visual tree of your workspace members, targets, features, and dependencies. Luma doesn't have this. You work with `Cargo.toml` and the Cargo CLI directly.

**Toolchain management is external.** RustRover lets you select and switch toolchains in its settings UI. In Luma, you manage toolchains through `rustup`.

**Project files are optional.** Create `.zed/settings.json`, `.zed/tasks.json`, and `.zed/debug.json` as needed.

**How to adapt:**

- Create a `.zed/settings.json` in your project root for project-specific settings
- Run {#action zed::OpenProjectTasks} to edit `.zed/tasks.json`. For example, you can define these Cargo tasks.

```json
[
  {
    "label": "cargo run",
    "command": "cargo run"
  },
  {
    "label": "cargo build",
    "command": "cargo build"
  },
  {
    "label": "cargo test",
    "command": "cargo test"
  },
  {
    "label": "cargo clippy",
    "command": "cargo clippy"
  },
  {
    "label": "cargo run --release",
    "command": "cargo run --release"
  }
]
```

- Press {#kb debugger::ChooseRunConfiguration} to choose a task to run
- Lean on your terminal ({#kb terminal_panel::Toggle}) for anything tasks don't cover

### No Cargo Integration UI

RustRover's Cargo tool window provides visual access to your project's targets, dependencies, and common Cargo commands. You can run builds, tests, and benchmarks with a click.

Luma doesn't have a Cargo GUI. You work with Cargo through:

- **Terminal** — Run any Cargo command directly
- **Tasks** — Define shortcuts for common commands
- **Gutter icons** — Run tests and binaries with clickable icons

**How to adapt:**

- Get comfortable with Cargo CLI commands: `cargo build`, `cargo run`, `cargo test`, `cargo clippy`, `cargo doc`
- Use tasks for commands you run frequently
- For dependency management, edit `Cargo.toml` directly (rust-analyzer provides completions for crate names and versions)

### Tool Windows vs. Docks

In the Classic layout, open a panel from its toolbar button or use its shortcut.

| RustRover Tool Window | Panel          | Luma shortcut                     |
| --------------------- | -------------- | --------------------------------- |
| Project               | Project Panel  | {#kb project_panel::ToggleFocus}  |
| Git                   | Git Panel      | {#kb git_panel::ToggleFocus}      |
| Terminal              | Terminal Panel | {#kb terminal_panel::Toggle}      |
| Structure             | Outline Panel  | {#kb outline_panel::ToggleFocus}  |
| Problems              | Problems       | {#kb diagnostics::ToggleProblems} |
| Debug                 | Debug Panel    | {#kb debug_panel::ToggleFocus}    |

To move a panel, right-click its button and choose a dock position. See [panel layout](../getting-started.md#panel-layout).

Note that there's no dedicated Cargo tool window in Luma. Use the terminal or define tasks for your common Cargo commands.

### Debugging

Both RustRover and Luma offer integrated debugging for Rust, but using different backends:

- RustRover uses its own debugger integration
- Luma uses **CodeLLDB** (the same debug adapter popular in VS Code)

To debug Rust code in Luma:

- Set breakpoints with {#kb editor::ToggleBreakpoint}
- Press {#kb debugger::ChooseDebugConfiguration} and select a debug target
- Step through code with {#kb debugger::StepInto} (step into), {#kb debugger::StepOver} (step over), {#kb debugger::StepOut} (step out)
- Continue execution with {#kb debugger::Continue}

Luma can automatically detect debuggable targets in your Cargo project. Press {#kb debugger::ChooseDebugConfiguration} to see available options.

For more control, create a `.zed/debug.json` file:

```json
[
  {
    "label": "Debug Binary",
    "adapter": "CodeLLDB",
    "request": "launch",
    "program": "${workspaceFolder}/target/debug/my_project"
  },
  {
    "label": "Debug Tests",
    "adapter": "CodeLLDB",
    "request": "launch",
    "cargo": {
      "args": ["test", "--no-run"],
      "filter": {
        "kind": "test"
      }
    }
  },
  {
    "label": "Debug with Arguments",
    "adapter": "CodeLLDB",
    "request": "launch",
    "program": "${workspaceFolder}/target/debug/my_project",
    "args": ["--config", "dev.toml"]
  }
]
```

### Running Tests

RustRover has a dedicated test runner with a visual interface showing pass/fail status for each test. Luma provides test running through:

- **Gutter icons** — Click the play button next to `#[test]` functions or test modules
- **Tasks** — Define `cargo test` commands in `tasks.json`
- **Terminal** — Run `cargo test` directly

The test output appears in the terminal panel. For more detailed output, use:

- `cargo test -- --nocapture` to see println! output
- `cargo test -- --test-threads=1` for sequential test execution
- `cargo test specific_test_name` to run a single test

### Extensions vs. Plugins

Choose **Plugins** on the welcome page or run {#action zed::Extensions} to [browse extensions](../extensions.md).

RustRover has a full JetBrains plugin catalog.

In Luma, search for an extension by name or purpose.

- Language support and syntax highlighting
- Themes
- Context servers

Several features that might require plugins in other editors are built into Luma:

- Real-time collaboration with voice chat
- AI coding assistance
- Built-in terminal
- Task runner
- rust-analyzer integration
- rustfmt formatting

### Other development tools

- **Profiler integration** — Use `cargo flamegraph`, `perf`, or external profiling tools
- **Database tools** — Open the [database workbench](../database.md) in a local project.
- **HTTP Client** — Use tools like `curl`, `httpie`, or Postman
- **Coverage visualization** — Use `cargo tarpaulin` or `cargo llvm-cov` externally

## A Note on Licensing and Telemetry

On licensing and telemetry:

- **Upstream Zed is open source** (primarily GPL-licensed, with Apache-licensed components)
- Luma leaves usage metrics and crash reporting off by default. You can change each option in [Telemetry settings](../telemetry.md).

## Collaboration in Luma

[Team collaboration](../collaboration/overview.md) uses Zed services and is off by default. To share a project, enable **Settings → Collaboration → General → Enable Team Collaboration**. Open the Collaboration Panel with {#kb collab_panel::ToggleFocus} and sign in to Zed.

- Create a channel and [invite collaborators](https://zed.dev/docs/collaboration#inviting-a-collaborator).
- [Share your screen or project](https://zed.dev/docs/collaboration#share-a-project) with people you trust. Project sharing gives them access to files in that project.

## Using AI in Luma

For a chat, run {#action agent::ToggleFocus} to open the Agent Panel and choose **New Thread**. Select a [native runtime or ACP connection](../ai/agents.md).

### Configuring GitHub Copilot

1. Open Settings with {#kb zed::OpenSettings}
2. Navigate to **AI → Edit Predictions**
3. Click **Configure** next to "Configure Providers"
4. Under **GitHub Copilot**, click **Sign in to GitHub**

After signing in, start typing to see inline suggestions.

### Additional AI Options

For prompt rewrites, summaries, or commit messages, [choose an AI Assistance model](../ai/agent-settings.md#feature-specific-models) separately. See [model providers](../ai/llm-providers.md) for account and API access options.

If you use upstream Zed services, see the Zed documentation for [sign-in](https://zed.dev/docs/authentication), [hosted models](https://zed.dev/docs/account/zed-hosted-models.html), [API access](https://zed.dev/docs/ai/use-api-access.html), and [external agents](https://zed.dev/docs/ai/external-agents.html).

## Advanced Config and Productivity Tweaks

Run {#action zed::OpenSettingsFile} to edit your personal settings. Merge the options you need into the existing JSON object.

**Format on save with rustfmt**

```json [settings]
{
  "format_on_save": "on"
}
```

**Configure inlay hints for Rust:**

```json
{
  "inlay_hints": {
    "enabled": true,
    "show_type_hints": true,
    "show_parameter_hints": true,
    "show_other_hints": true
  }
}
```

**Configure rust-analyzer settings** (requires manual JSON editing):

```json
{
  "lsp": {
    "rust-analyzer": {
      "initialization_options": {
        "checkOnSave": {
          "command": "clippy"
        },
        "cargo": {
          "allFeatures": true
        },
        "procMacro": {
          "enable": true
        }
      }
    }
  }
}
```

**Use a separate target directory for rust-analyzer (faster builds):**

```json
{
  "lsp": {
    "rust-analyzer": {
      "initialization_options": {
        "rust-analyzer.cargo.targetDir": true
      }
    }
  }
}
```

This tells rust-analyzer to use `target/rust-analyzer` instead of `target`, so IDE analysis doesn't conflict with your manual `cargo build` commands.

**Enable direnv support**

```json [settings]
{
  "load_direnv": "shell_hook"
}
```

**Configure linked projects for workspaces:**

If you work with multiple Cargo projects that aren't in a workspace, you can tell rust-analyzer about them:

```json
{
  "lsp": {
    "rust-analyzer": {
      "initialization_options": {
        "linkedProjects": ["./project-a/Cargo.toml", "./project-b/Cargo.toml"]
      }
    }
  }
}
```

## Next Steps

- [All Settings](../reference/all-settings.md) — Customize settings, themes, and editor behavior
- [Key Bindings](../key-bindings.md) — Learn how to customize and extend your keymap
- [Tasks](../tasks.md) — Set up build and run commands for your projects
- [AI Features](../ai/overview.md) — Explore Luma's AI capabilities beyond code completion
- [Collaboration](../collaboration/overview.md) — Share your projects and code together in real time
- [Rust in Luma](../languages/rust.md) — Rust-specific setup and configuration
