---
title: Moving from WebStorm to Luma
description: Open a JavaScript or TypeScript project in Luma, set up your tools, and run package scripts.
---

# Moving from WebStorm to Luma

[Install Luma](../installation.md#releases-and-updates) and start the desktop app. If Luma restores a previous project, choose **Help → Show Welcome** to return to the [welcome page](../getting-started.md#welcome-page).

## Open or Create a Project

Under **Projects**, choose **Open Project** or press {#kb workspace::Open}. The button reads **Open** above the recent projects list.

Choose the folder containing `package.json`. For a monorepo, open the root to work across packages.

For a new package, choose **Projects → New Project**, enter a **Name**, select an existing local parent folder in **Location**, and check the path before choosing **Create**. Run `npm init` from the empty folder to create a package manifest. If you already created a folder with `pnpm create` or a framework CLI, open that folder directly.

If Luma cannot create or open the folder, follow the [recovery steps](../getting-started.md#create-a-local-project).

Press {#kb search::SearchEverywhere} to search across files, classes, symbols, and actions. To go straight to one category, use {#kb search::FindClass} for a class, {#kb search::FindFile} for a file, or {#kb search::FindSymbol} for a symbol. Press {#kb project_panel::ToggleFocus} to browse the project tree.

## Set Up Editor Preferences

On the welcome page, choose **Customize → Open Settings** or press {#kb zed::OpenSettings}. To change settings for one project, open the project and choose **File → Project Settings…**.

| Luma setting            | What it does                                                        |
| ----------------------- | ------------------------------------------------------------------- |
| `format_on_save`        | Auto-format when saving. Set to `"on"` to enable.                   |
| `soft_wrap`             | Wrap long lines. Choose `"none"`, `"editor_width"`, or `"bounded"`. |
| `preferred_line_length` | Column width for wrapping and rulers. Default is 80.                |
| `inlay_hints`           | Show parameter names and type hints inline, like WebStorm's hints.  |
| `relative_line_numbers` | Useful if you're coming from IdeaVim.                               |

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
- For project-wide checks, run `tsc --noEmit` or `eslint .` in the terminal.

### LSP vs. Native Language Intelligence

WebStorm has its own JavaScript and TypeScript analysis engine built by JetBrains. This engine understands your code deeply: it resolves types, tracks data flow, knows about framework-specific patterns, and offers specialized refactorings.

Luma uses the Language Server Protocol (LSP) for code intelligence. For JavaScript and TypeScript, Luma supports:

- **vtsls** (default) — Fast TypeScript language server with excellent performance
- **typescript-language-server** — The standard TypeScript LSP implementation
- **ESLint** — Linting integration
- **Prettier** — Code formatting (built-in)

The TypeScript LSP experience is well-supported. You get accurate completions, type checking, go-to-definition, and find-references. The experience is comparable to VS Code, which uses the same underlying TypeScript services.

Where you might notice differences:

- Framework-specific intelligence (Angular templates, Vue SFCs) may be less integrated
- Some complex refactorings (extract component with proper imports) may be less sophisticated
- Auto-import suggestions depend on what the language server knows about your project

**How to adapt:**

- Use {#kb editor::ToggleCodeActions} for available code actions—the list will vary by language server
- Ensure your `tsconfig.json` is properly configured so the language server understands your project structure
- Use Prettier for consistent formatting (it's enabled by default for JS/TS)
- For code inspection similar to WebStorm's "Inspect Code," check the Problems tool window ({#kb diagnostics::ToggleProblems})—ESLint and TypeScript together catch many of the same issues

### Project configuration

Keep WebStorm's `.idea` files for that IDE. In Luma, put project preferences in `.zed/settings.json`, reusable commands in [`.zed/tasks.json`](../tasks.md), and debug configurations in [`.zed/debug.json`](../debugger.md).

Run package scripts such as `npm run dev`, `pnpm build`, or `yarn test` in the terminal. Use your framework's CLI for project setup.

Run {#action zed::OpenProjectTasks} in a trusted local project to edit its tasks. The following examples run commands from the project.

```json
[
  {
    "label": "dev",
    "command": "npm run dev"
  },
  {
    "label": "build",
    "command": "npm run build"
  },
  {
    "label": "test",
    "command": "npm test"
  },
  {
    "label": "test current file",
    "command": "npm test -- $ZED_FILE"
  }
]
```

- Press {#kb debugger::ChooseRunConfiguration} to choose a task to run
- Lean on your terminal ({#kb terminal_panel::Toggle}) for anything tasks don't cover

### Framework navigation

WebStorm's value for web development comes largely from its framework integration. React components get special treatment. Angular has dedicated tooling. Vue single-file components are fully understood. The npm tool window shows all your scripts.

TypeScript references may miss links between a component and its template. Check your framework's extension and use project search to find references in templates.

**How to adapt:**

- Use grep and file search liberally. {#kb search::FindInFiles} with a regex can find component definitions, route configurations, or API endpoints.
- Rely on your language server's "find references" ({#kb editor::FindAllReferences}) for navigation—it works, just without framework context
- Consider using framework-specific CLI tools (`ng`, `next`, `vite`) from Luma's terminal
- For React, JSX/TSX syntax and TypeScript types still provide good intelligence

> **Tip:** For projects with complex configurations, keep your framework's documentation handy. Luma's speed comes with less hand-holding for framework-specific features.

### Tool Windows vs. Docks

In the Classic layout, open a panel from its toolbar button or use its shortcut.

| WebStorm Tool Window | Panel          | Luma shortcut                     |
| -------------------- | -------------- | --------------------------------- |
| Project              | Project Panel  | {#kb project_panel::ToggleFocus}  |
| Git                  | Git Panel      | {#kb git_panel::ToggleFocus}      |
| Terminal             | Terminal Panel | {#kb terminal_panel::Toggle}      |
| Structure            | Outline Panel  | {#kb outline_panel::ToggleFocus}  |
| Problems             | Problems       | {#kb diagnostics::ToggleProblems} |
| Debug                | Debug Panel    | {#kb debug_panel::ToggleFocus}    |

To move a panel, right-click its button and choose a dock position. See [panel layout](../getting-started.md#panel-layout).

Note that there's no dedicated npm tool window in Luma. Use the terminal or define tasks for your common npm scripts.

### Debugging

Both WebStorm and Luma offer integrated debugging for JavaScript and TypeScript:

- Luma uses `vscode-js-debug` (the same debug adapter that VS Code uses)
- Set breakpoints with {#kb editor::ToggleBreakpoint}
- Press {#kb debugger::ChooseDebugConfiguration} and select a debug target
- Step through code with {#kb debugger::StepInto} (step into), {#kb debugger::StepOver} (step over), {#kb debugger::StepOut} (step out)
- Continue execution with {#kb debugger::Continue}

Luma can debug:

- Node.js applications and scripts
- Chrome/browser JavaScript
- Jest, Mocha, Vitest, and other test frameworks
- Next.js (both server and client-side)

For more control, create a `.zed/debug.json` file:

```json
[
  {
    "label": "Debug Current File",
    "adapter": "JavaScript",
    "program": "$ZED_FILE",
    "request": "launch"
  },
  {
    "label": "Debug Node Server",
    "adapter": "JavaScript",
    "request": "launch",
    "program": "${workspaceFolder}/src/server.js"
  },
  {
    "label": "Attach to Chrome",
    "adapter": "JavaScript",
    "request": "attach",
    "port": 9222
  }
]
```

Zed also recognizes `.vscode/launch.json` configurations, so existing VS Code debug setups often work out of the box.

### Running Tests

WebStorm has a dedicated test runner with a visual interface showing pass/fail status for each test. Luma provides test running through:

- **Gutter icons** — Click the play button next to test functions or describe blocks
- **Tasks** — Define test commands in `tasks.json`
- **Terminal** — Run `npm test`, `jest`, `vitest`, etc. directly

Luma supports auto-detection for common test frameworks:

- Jest
- Mocha
- Vitest
- Jasmine
- Bun test
- Node.js test runner

The test output appears in the terminal panel. For Jest, use `--verbose` for detailed output or `--watch` for continuous testing during development.

### Extensions vs. Plugins

Choose **Plugins** on the welcome page or run {#action zed::Extensions} to [browse extensions](../extensions.md).

WebStorm has a plugin catalog covering additional language support, themes, and tool integrations.

In Luma, search for an extension by name or purpose.

- Language support and syntax highlighting
- Themes
- Context servers

Several features that require plugins in WebStorm are built into Luma:

- Real-time collaboration with voice chat
- AI coding assistance
- Built-in terminal
- Task runner
- LSP-based code intelligence
- Prettier formatting
- ESLint integration

### Other development tools

- **npm tool window** — Use the terminal or tasks instead
- **HTTP Client** — Use tools like Postman, Insomnia, or curl
- **Database tools** — Open the [database workbench](../database.md) in a local project.
- **Framework-specific tooling** (Angular schematics, React refactorings) — Use CLI tools
- **Visual package.json editor** — Edit the file directly
- **Built-in REST client** — Use external tools or extensions
- **Profiler integration** — Use Chrome DevTools or Node.js profiling tools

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

**Configure Prettier as the default formatter** (requires manual JSON editing):

```json
{
  "formatter": {
    "external": {
      "command": "prettier",
      "arguments": ["--stdin-filepath", "{buffer_path}"]
    }
  }
}
```

**Enable ESLint code actions** (requires manual JSON editing):

```json
{
  "lsp": {
    "eslint": {
      "settings": {
        "codeActionOnSave": {
          "rules": ["import/order"]
        }
      }
    }
  }
}
```

**Configure TypeScript strict mode hints:**

In your `tsconfig.json`, enable strict mode for better type checking:

```json
{
  "compilerOptions": {
    "strict": true,
    "noUncheckedIndexedAccess": true
  }
}
```

**Enable direnv support**

```json [settings]
{
  "load_direnv": "shell_hook"
}
```

## Next Steps

- [All Settings](../reference/all-settings.md) — Customize settings, themes, and editor behavior
- [Key Bindings](../key-bindings.md) — Learn how to customize and extend your keymap
- [Tasks](../tasks.md) — Set up build and run commands for your projects
- [AI Features](../ai/overview.md) — Explore Luma's AI capabilities beyond code completion
- [Collaboration](../collaboration/overview.md) — Share your projects and code together in real time
- [JavaScript in Luma](../languages/javascript.md) — JavaScript-specific setup and configuration
- [TypeScript in Luma](../languages/typescript.md) — TypeScript-specific setup and configuration
