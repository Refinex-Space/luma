---
title: How to Migrate from IntelliJ IDEA to Zed
description: "Guide for migrating from IntelliJ IDEA to Zed, including settings and keybindings."
---

# How to Migrate from IntelliJ IDEA to Zed

> **Using Luma?** The installation and keymap sections below describe upstream Zed. See [Luma workflows](#luma-workflows) for the
> [declaration index and Search Everywhere](../finding-navigating.md),
> [Java project model, JDK manager and build tools](../languages/java.md#project-structure),
> [Java Usages](../languages/java.md#inspect-java-usages),
> [Spring navigation](../languages/java.md#spring-tools) and
> [database workbench](../database.md). Use those guides for the Luma workflows.

This guide covers how to set up Zed if you're coming from IntelliJ IDEA, including keybindings, settings, and the differences you should expect.

## Install Zed

Zed is available on macOS, Windows, and Linux.

For macOS, you can download it from zed.dev/download, or install via Homebrew:

```sh
brew install --cask zed
```

For Windows, download the installer from zed.dev/download, or install via winget:

```sh
winget install Zed.Zed
```

For most Linux users, the easiest way to install Zed is through our installation script:

```sh
curl -f https://zed.dev/install.sh | sh
```

After installation, you can launch Zed from your Applications folder (macOS), Start menu (Windows), or directly from the terminal using:
`zed .`
This opens the current directory in Zed.

## Set Up the JetBrains Keymap

If you're coming from IntelliJ, the fastest way to feel at home is to use the JetBrains keymap. During onboarding, you can select it as your base keymap. If you missed that step, you can change it anytime:

1. Open Settings with `Cmd+,` (macOS) or `Ctrl+,` (Linux/Windows)
2. Search for `Base Keymap`
3. Select `JetBrains`

This maps familiar shortcuts like `Shift Shift` for Search Everywhere, `Cmd+O` for Go to Class, and `Cmd+Shift+A` for Find Action.

In editors, the JetBrains keymap also makes `Alt+Left` / `Alt+Right` and `Shift+Alt+Left` / `Shift+Alt+Right` move and select by subword, so identifiers like `camelCase` and `snake_case` behave like IntelliJ's CamelHumps navigation.

## Set Up Editor Preferences

You can configure most settings in the Settings Editor ({#kb zed::OpenSettings}). For advanced settings, run {#action zed::OpenSettingsFile} from the Command Palette to edit your settings file directly.

Settings IntelliJ users typically configure first:

| Zed Setting             | What it does                                                                    |
| ----------------------- | ------------------------------------------------------------------------------- |
| `format_on_save`        | Auto-format when saving. Set to `"on"` to enable.                               |
| `soft_wrap`             | Wrap long lines. Options: `"none"`, `"editor_width"`, `"preferred_line_length"` |
| `preferred_line_length` | Column width for wrapping and rulers. Default is 80.                            |
| `inlay_hints`           | Show parameter names and type hints inline, like IntelliJ's hints.              |
| `relative_line_numbers` | Useful if you're coming from IdeaVim.                                           |

Zed also supports per-project settings. Create a `.zed/settings.json` file in your project root to override global settings for that project, similar to how you might use `.idea` folders in IntelliJ.

> **Tip:** If you're joining an existing project, check `format_on_save` before making your first commit. Otherwise you might accidentally reformat an entire file when you only meant to change one line.

## Open or Create a Project

After setup, press `Cmd+Shift+O` (with JetBrains keymap) to open a folder. This becomes your workspace in Zed. Unlike IntelliJ, there's no project configuration wizard, no `.iml` files, and no SDK setup required.

To start a new project, create a directory using your terminal or file manager, then open it in Zed. The editor will treat that folder as the root of your project.

You can also launch Zed from the terminal inside any folder with:
`zed .`

Once inside a project:

- Use `Cmd+Shift+O` or `Cmd+E` to jump between files quickly (like IntelliJ's "Recent Files")
- Use `Cmd+Shift+A` or `Shift Shift` to open the Command Palette (like IntelliJ's "Search Everywhere")
- Use `Cmd+O` to search for symbols (like IntelliJ's "Go to Class")

Open buffers appear as tabs across the top. The Project Panel shows your file tree and Git status. Toggle it with `Cmd+1` (just like IntelliJ's Project tool window).

To [trace a value](../finding-navigating.md#trace-values-inside-a-method), select a local variable or parameter. **Value Sources** follows incoming assignments and **Value Uses** follows outgoing reads. For supported direct calls, the trace crosses files in the same trusted local worktree and shows the matching call site. Java static calls can cross imported module dependencies. Filter by path or method and preview each step before you open it.

## Differences in Keybindings

If you chose the JetBrains keymap during onboarding, most of your shortcuts should already feel familiar. Here's a quick reference for how Zed compares to IntelliJ.

### Common Shared Keybindings (Zed with JetBrains keymap ↔ IntelliJ)

| Action                        | Shortcut                   |
| ----------------------------- | -------------------------- |
| Search Everywhere             | `Shift Shift`              |
| Find Action / Command Palette | `Cmd + Shift + A`          |
| Go to File                    | `Cmd + Shift + O`          |
| Go to Symbol / Class          | `Cmd + O`                  |
| Recent Files                  | `Cmd + E`                  |
| Go to Definition              | `Cmd + B`                  |
| Find Usages                   | `Alt + F7`                 |
| Rename Symbol                 | `Shift + F6`               |
| Reformat Code                 | `Cmd + Alt + L`            |
| Toggle Project Panel          | `Cmd + 1`                  |
| Toggle Terminal               | `Alt + F12`                |
| Duplicate Line                | `Cmd + D`                  |
| Delete Line                   | `Cmd + Backspace`          |
| Move Line Up/Down             | `Shift + Alt + Up/Down`    |
| Expand/Shrink Selection       | `Alt + Up/Down`            |
| Move by subword               | `Alt + Left/Right`         |
| Select by subword             | `Shift + Alt + Left/Right` |
| Comment Line                  | `Cmd + /`                  |
| Go Back / Forward             | `Cmd + [` / `Cmd + ]`      |
| Toggle Breakpoint             | `Ctrl + F8`                |

### Different Keybindings (IntelliJ → Zed)

| Action                 | IntelliJ    | Zed (JetBrains keymap)   |
| ---------------------- | ----------- | ------------------------ |
| File Structure         | `Cmd + F12` | `Cmd + F12` (outline)    |
| Navigate to Next Error | `F2`        | `F2`                     |
| Run                    | `Ctrl + R`  | `Ctrl + Alt + R` (tasks) |
| Debug                  | `Ctrl + D`  | `Alt + Shift + F9`       |
| Stop                   | `Cmd + F2`  | `Ctrl + F2`              |

### Unique to Zed

| Action            | Shortcut                   | Notes                          |
| ----------------- | -------------------------- | ------------------------------ |
| Toggle Right Dock | `Cmd + R`                  | Agent panel, notifications     |
| Split Panes       | `Cmd + K`, then arrow keys | Create splits in any direction |

### How to Customize Keybindings

- Open the Command Palette (`Cmd+Shift+A` or `Shift Shift`)
- Run {#action zed::OpenKeymap}

This opens a list of all available bindings. You can override individual shortcuts or remove conflicts.

Zed also supports key sequences (multi-key shortcuts).

## Luma workflows for IntelliJ users {#luma-workflows}

### Finding files, declarations and usages

Open the repository root. File lookup works while Luma builds a local declaration index. Use Find Class or Find Symbol to locate a declaration. The Java language server resolves type bindings, references and implementations. A dependency change can invalidate those results even when the open document stays unchanged.

For a Java method, open **Find Java Usages**. Switch between references and implementations, filter production or test sources, and inspect the preview. A partial result may omit callers. After an import finishes, review the refreshed results before changing a public API.

### Project structure and framework navigation

Open **Project Structure** to review source roots, module dependencies and JDKs. Use the Maven or Gradle tool window to inspect the imported build. Build scripts can execute project code, so first review the repository and its wrapper. The [Java guide](../languages/java.md) explains runtime selection and import failures.

For Spring projects, use **Spring Beans**, **Spring Bean Graph**, **Spring Configuration** and **REST Endpoint Explorer**. **Java Persistence** shows local mappings. Dynamic registrations can require runtime information. A missing static edge cannot rule out a runtime dependency.

### Running a configuration

Use the selector in the classic title bar to pin a task or debug configuration for this workspace. Selecting a row leaves the process stopped. Run or debug starts it. Choose **Current File** to return to context-dependent tasks. A target that changed or became ambiguous must be selected again.

Define project tasks in `.zed/tasks.json` and debug configurations in `.zed/debug.json`. The task and debugger pickers remain available from the command palette. For a Gradle test, use **Tests** in the Gradle window and review the source set, class or method before running it.

### Reviewing and recovering changes

- **Analyze Impact and Related Tests** follows direct and indirect callers. **Review in Java Tests** checks the selected method against test discovery before you confirm a run.
- **Local History** lists recorded multi-file replacements, approved Agent edits and Java refactorings in a trusted local worktree. Select an operation, then inspect the highlighted changes. A text restore updates the chosen editors and supports undo. Restoring a Java refactoring also saves the entire file operation, including moves.
- **Commit Options** in the Git panel includes **Run Commit Checks**. Strict verification requires staging explicitly. An unsaved buffer, a partially staged file, a missing diagnostic report or an unverified line keeps the check incomplete. A static relationship to a passing test gives no guarantee that the test executed every branch.

## Tool windows and docks in upstream Zed

IntelliJ organizes auxiliary views into numbered tool windows (Project = 1, Git = 9, Terminal = Alt+F12, etc.). Zed uses a similar concept called "docks":

| IntelliJ Tool Window | Zed Equivalent | Shortcut (JetBrains keymap) |
| -------------------- | -------------- | --------------------------- |
| Project (1)          | Project Panel  | `Cmd + 1`                   |
| Git (9 or Cmd+0)     | Git Panel      | `Cmd + 0`                   |
| Terminal (Alt+F12)   | Terminal Panel | `Alt + F12`                 |
| Structure (7)        | Outline Panel  | `Cmd + 7`                   |
| Problems (6)         | Diagnostics    | `Cmd + 6`                   |
| Debug (5)            | Debug Panel    | `Cmd + 5`                   |

Zed has three dock positions: left, bottom, and right. Panels can be moved between docks by dragging or through settings.

> **Tip:** IntelliJ has an "Override IDE shortcuts" setting that lets terminal shortcuts like `Ctrl+Left/Right` work normally. In Zed, terminal keybindings are separate—check your keymap if familiar shortcuts aren't working in the terminal panel.

### Debugging

Both IntelliJ and Zed offer integrated debugging, but the experience differs:

- Zed's [debugger](../debugger.md) uses the Debug Adapter Protocol (DAP), supporting multiple languages
- Set breakpoints with `Ctrl+F8`
- Start debugging with `Alt+Shift+F9`
- Step through code with `F7` (step into), `F8` (step over), `Shift+F8` (step out)
- Continue execution with `F9`

The Debug Panel (`Cmd+5`) shows variables, call stack, and breakpoints—similar to IntelliJ's Debug tool window.

### Extensions vs. Plugins

IntelliJ has a large plugin catalog covering everything from language support to database tools to deployment integrations.

Zed's extension catalog is smaller and more focused:

- Language support and syntax highlighting
- Themes
- Context servers

Several features that require plugins in other editors are built into Zed:

- Real-time collaboration with voice chat
- AI coding assistance
- Built-in terminal
- Task runner
- LSP-based code intelligence

You won't find one-to-one replacements for every IntelliJ plugin, especially for framework-specific tools, database clients, or application server integrations. For those workflows, you may need to use external tools alongside Zed.

## Collaboration in Zed vs. IntelliJ

IntelliJ offers Code With Me as a separate plugin for collaboration. Zed has collaboration built into the core experience.

- Open the Collab Panel in the left dock
- Create a channel and [invite your collaborators](https://zed.dev/docs/collaboration#inviting-a-collaborator) to join
- [Share your screen or your codebase](https://zed.dev/docs/collaboration#share-a-project) directly

Once connected, you'll see each other's cursors, selections, and edits in real time. Voice chat is included. There's no need for separate tools or third-party logins.

## Using AI in Zed

If you're used to AI assistants in IntelliJ (like GitHub Copilot or JetBrains AI), Zed offers similar capabilities with more flexibility.

### Configuring GitHub Copilot

1. Open Settings with `Cmd+,` (macOS) or `Ctrl+,` (Linux/Windows)
2. Navigate to **AI → Edit Predictions**
3. Click **Configure** next to "Configure Providers"
4. Under **GitHub Copilot**, click **Sign in to GitHub**

Once signed in, just start typing. Zed will offer suggestions inline for you to accept.

### Additional AI Options

To use other AI models in Zed, you have several options:

- Use Zed's hosted models, with higher rate limits. Requires [authentication](https://zed.dev/docs/authentication) and access through [Zed Pro](https://zed.dev/docs/account/zed-hosted-models.html).
- Bring your own [API keys](https://zed.dev/docs/ai/use-api-access.html), no authentication needed
- Use [External Agents like Claude Agent](https://zed.dev/docs/ai/external-agents.html)

## Advanced Config and Productivity Tweaks

Zed exposes advanced settings for power users who want to fine-tune their environment.

Here are a few useful tweaks:

**Format on Save:**

```json
"format_on_save": "on"
```

**Enable direnv support:**

```json
"load_direnv": "shell_hook"
```

**Configure language servers** (requires manual JSON editing): For Java development, you may want to configure the Java language server in your settings:

```json
{
  "lsp": {
    "jdtls": {
      "settings": {
        "java_home": "/path/to/jdk"
      }
    }
  }
}
```

## Next Steps

Now that you're set up, here are some resources to help you get the most out of Zed:

- [All Settings](../reference/all-settings.md) — Customize settings, themes, and editor behavior
- [Key Bindings](../key-bindings.md) — Learn how to customize and extend your keymap
- [Tasks](../tasks.md) — Set up build and run commands for your projects
- [AI Features](../ai/overview.md) — Explore Zed's AI capabilities beyond code completion
- [Collaboration](../collaboration/overview.md) — Share your projects and code together in real time
- [Languages](../languages.md) — Language-specific setup guides, including Java and Kotlin
