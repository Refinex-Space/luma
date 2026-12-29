---
title: Moving from PyCharm to Luma
description: Open a Python project in Luma, select its environment, and run tests.
---

# Moving from PyCharm to Luma

[Install Luma](../installation.md#releases-and-updates) and start the desktop app. If Luma restores a previous project, choose **Help → Show Welcome** to return to the [welcome page](../getting-started.md#welcome-page).

## Open or Create a Project

Under **Projects**, choose **Open Project** or press {#kb workspace::Open}. The button reads **Open** above the recent projects list.

Choose the Python project root containing your code and any `pyproject.toml` or virtual environment. Check the [active Python environment](#virtual-environments-and-interpreters) before running a script.

To start from an empty folder, choose **Projects → New Project**, select an existing local parent folder in **Location**, enter a **Name**, and check the path before you choose **Create**. [Set up your Python environment](#virtual-environments-and-interpreters) in the new project.

If Luma cannot create or open the folder, follow the [recovery steps](../getting-started.md#create-a-local-project).

Press {#kb search::SearchEverywhere} to search across files, classes, symbols, and actions. To go straight to one category, use {#kb search::FindClass} for a class, {#kb search::FindFile} for a file, or {#kb search::FindSymbol} for a symbol. Press {#kb project_panel::ToggleFocus} to browse the project tree.

## Set Up Editor Preferences

On the welcome page, choose **Customize → Open Settings** or press {#kb zed::OpenSettings}. To change settings for one project, open the project and choose **File → Project Settings…**.

| Luma setting            | What it does                                                              |
| ----------------------- | ------------------------------------------------------------------------- |
| `format_on_save`        | Auto-format when saving. Set to `"on"` to enable.                         |
| `soft_wrap`             | Wrap long lines. Choose `"none"`, `"editor_width"`, or `"bounded"`.       |
| `preferred_line_length` | Column width for wrapping and rulers. Default is 80, PEP 8 recommends 79. |
| `inlay_hints`           | Show parameter names and type hints inline, like PyCharm's hints.         |
| `relative_line_numbers` | Useful if you're coming from IdeaVim.                                     |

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

### Finding files and symbols

Luma builds a [local declaration index](../finding-navigating.md) while you work. File lookup works during indexing. A language server can provide additional results for navigation and references once it loads the project.

- Find a symbol with {#kb search::FindSymbol}.
- Search file names with {#kb search::FindFile} or text with {#kb search::FindInFiles}.
- For project-wide checks, run `mypy`, `pylint`, or `ruff check .` in the terminal.

### LSP vs. Native Language Intelligence

PyCharm has its own language analysis engine built specifically for Python. This engine understands your code deeply: it resolves types without annotations, tracks data flow, knows about Django models and Flask routes, and offers specialized refactorings.

Luma uses the Language Server Protocol (LSP) for code intelligence. For Python, Luma provides several language servers out of the box:

- **basedpyright** (default) — Fast type checking and completions
- **Ruff** (default) — Linting and formatting
- **ty** — Up-and-coming language server from Astral, built for speed
- **Pyright** — Microsoft's type checker
- **PyLSP** — Plugin-based server with tool integrations

The LSP experience for Python is strong. basedpyright provides accurate completions, type checking, and navigation. Ruff handles formatting and linting with excellent performance.

Where you might notice differences:

- Framework-specific intelligence (Django ORM, Flask routes) isn't built-in
- Some complex refactorings (extract method with proper scope analysis) may be less sophisticated
- Auto-import suggestions depend on what the language server knows about your environment

**How to adapt:**

- Use {#kb editor::ToggleCodeActions} for available code actions—the list will vary by language server
- Ensure your virtual environment is selected so the language server can resolve your dependencies
- Use Ruff for fast, consistent formatting (it's enabled by default)
- For code inspection similar to PyCharm's "Inspect Code," run `ruff check .` or check the Problems tool window ({#kb diagnostics::ToggleProblems})—basedpyright and Ruff together catch many of the same issues

### Virtual Environments and Interpreters

In PyCharm, you select a Python interpreter through a GUI, and PyCharm manages the connection between your project and that interpreter. It shows available packages, lets you install new ones, and keeps track of which environment each project uses.

In Luma, run {#action toolchain::Select} to [choose a Python environment](../toolchains.md#selecting-toolchains).

- Luma automatically discovers virtual environments in common locations (`.venv`, `venv`, `.env`, `env`)
- When a virtual environment is detected, the terminal auto-activates it
- Language servers are automatically configured to use the discovered environment
- You can manually select a toolchain if auto-detection picks the wrong one

**How to adapt:**

- Create your virtual environment with `python -m venv .venv` or `uv sync`
- Open the folder in Luma and check the detected interpreter
- For conda environments, ensure they're activated in your shell before launching Luma

> **Tip:** If basedpyright shows import errors for packages you've installed, check that Luma has selected the correct virtual environment. Use the toolchain selector to verify or change the active environment.

### Project configuration

Keep PyCharm's `.idea` files for that IDE. In Luma, put project preferences in `.zed/settings.json`, reusable commands in [`.zed/tasks.json`](../tasks.md), and debug configurations in [`.zed/debug.json`](../debugger.md).

Use your selected Python environment for scripts and tests. Install dependencies with pip, uv, Poetry, or conda. For an interactive Python console, run `python` or `ipython` in the terminal.

Run {#action zed::OpenProjectTasks} in a trusted local project to edit its tasks. The following examples run commands from the project.

```json
[
  {
    "label": "run",
    "command": "python main.py"
  },
  {
    "label": "test",
    "command": "pytest"
  },
  {
    "label": "test current file",
    "command": "pytest $ZED_FILE"
  }
]
```

- Press {#kb debugger::ChooseRunConfiguration} to choose a task to run
- Lean on your terminal ({#kb terminal_panel::Toggle}) for anything tasks don't cover

### Framework navigation

PyCharm Professional's value for web development comes largely from its framework integration. Django templates are understood and navigable. Flask routes are indexed. SQLAlchemy models get special treatment. Template variables autocomplete.

Python references may miss routing and template links. For a Flask endpoint, search for its `@app.route` decorator. For a Django model, check the migrations that define its tables.

**How to adapt:**

- Use grep and file search liberally. {#kb search::FindInFiles} with a regex can find route definitions, model classes, or template usages.
- Rely on your language server's "find references" ({#kb editor::FindAllReferences}) for navigation—it works, just without framework context
- Consider using framework-specific CLI tools (`python manage.py`, `flask routes`) from Luma's terminal

For SQL, open the [database workbench](../database.md) in a local project.

### Tool Windows vs. Docks

In the Classic layout, open a panel from its toolbar button or use its shortcut.

| PyCharm Tool Window | Panel          | Luma shortcut                     |
| ------------------- | -------------- | --------------------------------- |
| Project             | Project Panel  | {#kb project_panel::ToggleFocus}  |
| Git                 | Git Panel      | {#kb git_panel::ToggleFocus}      |
| Terminal            | Terminal Panel | {#kb terminal_panel::Toggle}      |
| Structure           | Outline Panel  | {#kb outline_panel::ToggleFocus}  |
| Problems            | Problems       | {#kb diagnostics::ToggleProblems} |
| Debug               | Debug Panel    | {#kb debug_panel::ToggleFocus}    |

To move a panel, right-click its button and choose a dock position. See [panel layout](../getting-started.md#panel-layout).

### Debugging

Both PyCharm and Luma offer integrated debugging, but the experience differs:

- Luma uses `debugpy` (the same debug adapter that VS Code uses)
- Set breakpoints with {#kb editor::ToggleBreakpoint}
- Press {#kb debugger::ChooseDebugConfiguration} and select a debug target
- Step through code with {#kb debugger::StepInto} (step into), {#kb debugger::StepOver} (step over), {#kb debugger::StepOut} (step out)
- Continue execution with {#kb debugger::Continue}

Luma can automatically detect debuggable entry points. Press {#kb debugger::ChooseDebugConfiguration} to see available options, including:

- Python scripts
- Modules
- pytest tests

For more control, create a `.zed/debug.json` file:

```json
[
  {
    "label": "Debug Current File",
    "adapter": "Debugpy",
    "program": "$ZED_FILE",
    "request": "launch"
  },
  {
    "label": "Debug Flask App",
    "adapter": "Debugpy",
    "request": "launch",
    "module": "flask",
    "args": ["run", "--debug"],
    "env": {
      "FLASK_APP": "app.py"
    }
  }
]
```

### Running Tests

PyCharm has a dedicated test runner with a visual interface showing pass/fail status for each test. Luma provides test running through:

- **Gutter icons** — Click the play button next to test functions or classes
- **Tasks** — Define pytest or unittest commands in `tasks.json`
- **Terminal** — Run `pytest` directly

The test output appears in the terminal panel. For pytest, use `--tb=short` for concise tracebacks or `-v` for verbose output.

### Extensions vs. Plugins

Choose **Plugins** on the welcome page or run {#action zed::Extensions} to [browse extensions](../extensions.md).

PyCharm has a large plugin catalog covering everything from additional language support to database tools to deployment integrations.

In Luma, search for an extension by name or purpose.

- Language support and syntax highlighting
- Themes
- Context servers

Several features that require plugins in PyCharm are built into Luma:

- Real-time collaboration with voice chat
- AI coding assistance
- Built-in terminal
- Task runner
- LSP-based code intelligence
- Ruff formatting and linting

### Other development tools

- **Scientific Mode / Jupyter integration** — For notebooks and data science workflows, use JupyterLab or VS Code with the Jupyter extension alongside Luma for your Python editing
- **Database tools** — Open the [database workbench](../database.md) in a local project.
- **Django/Flask template navigation** — Use file search and grep
- **Visual package manager** — Use pip, uv, or poetry from the terminal
- **Remote interpreters** — Luma has remote development, but it works differently
- **Profiler integration** — Use cProfile, py-spy, or similar tools externally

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

**Format on save**

```json [settings]
{
  "format_on_save": "on"
}
```

**Enable direnv support**

```json [settings]
{
  "load_direnv": "shell_hook"
}
```

**Customize virtual environment detection** (requires manual JSON editing):

```json
{
  "terminal": {
    "detect_venv": {
      "on": {
        "directories": [".venv", "venv", ".env", "env"],
        "activate_script": "default"
      }
    }
  }
}
```

**Configure basedpyright type checking strictness:**

If you find basedpyright too strict or too lenient, configure it in your project's `pyrightconfig.json`:

```json
{
  "typeCheckingMode": "basic"
}
```

Options are `"off"`, `"basic"`, `"standard"` (default), `"strict"`, or `"all"`.

## Next Steps

- [All Settings](../reference/all-settings.md) — Customize settings, themes, and editor behavior
- [Key Bindings](../key-bindings.md) — Learn how to customize and extend your keymap
- [Tasks](../tasks.md) — Set up build and run commands for your projects
- [AI Features](../ai/overview.md) — Explore Luma's AI capabilities beyond code completion
- [Collaboration](../collaboration/overview.md) — Share your projects and code together in real time
- [Python in Luma](../languages/python.md) — Python-specific setup and configuration
