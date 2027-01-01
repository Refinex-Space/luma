---
title: Moving from IntelliJ IDEA to Luma
description: Open a Java project, choose a JDK, and inspect Maven or Gradle modules in Luma.
---

# Moving from IntelliJ IDEA to Luma

[Install Luma](../installation.md#releases-and-updates) and start the desktop app. If Luma restores a previous project, choose **Help → Show Welcome** to return to the [welcome page](../getting-started.md#welcome-page).

## Open or Create a Project

Under **Projects**, choose **Open Project** or press {#kb workspace::Open}. The button reads **Open** above the recent projects list.

Open the top-level folder containing `pom.xml`, `settings.gradle`, or `settings.gradle.kts` to include sibling modules. For plain Java sources, open the folder containing your source tree.

To start a new project in a local, unshared window, follow these steps.

1. Choose **Projects → New Project** or **File → New Project…**.
2. Enter one folder name in **Name**. In **Location**, enter the full path to an existing parent folder or select it with **Browse**.
3. Check the path preview and select **Create**. Luma opens the empty folder. Add your Java sources and any Maven or Gradle build files separately.

Luma leaves existing files and folders intact. If the name is taken, open the existing project or change the name. Check write access to the parent folder if creation fails.

If Luma creates the folder but cannot open it, the folder stays on disk. Choose **Open** in the dialog to retry or [select the folder again](../getting-started.md#create-a-local-project).

### Check the Java environment

1. Review the repository, its build scripts, and any Maven or Gradle wrapper before [trusting the project](../worktree-trust.md). Build scripts can run project code.
2. Select **Plugins** on the welcome page or run {#action zed::Extensions}. Check that the Java extension is installed.
3. Press {#kb workspace::OpenProjectStructure}. Choose the correct folder and check **Project SDK**. Use **Installed JDKs → Add JDK…** to add an installation. Use **Modules → SDK** for a module override.
4. Choose **Load Java project** or open a Java file. If the language server fails, click **Check JDK** and [repair the import](../languages/java.md#recover-java-import). In **Build tools**, check the Maven or Gradle root and the launcher JVM before reloading.

For Maven, Gradle, Spring, and Java navigation, see [Luma workflows for IntelliJ users](#luma-workflows).

Press {#kb search::SearchEverywhere} to search across files, classes, symbols, and actions. To go straight to one category, use {#kb search::FindClass} for a class, {#kb search::FindFile} for a file, or {#kb search::FindSymbol} for a symbol. Press {#kb project_panel::ToggleFocus} to browse the project tree.

## Set Up Editor Preferences

On the welcome page, choose **Customize → Open Settings** or press {#kb zed::OpenSettings}. To change settings for one project, open the project and choose **File → Project Settings…**.

| Luma setting            | What it does                                                        |
| ----------------------- | ------------------------------------------------------------------- |
| `format_on_save`        | Auto-format when saving. Set to `"on"` to enable.                   |
| `soft_wrap`             | Wrap long lines. Choose `"none"`, `"editor_width"`, or `"bounded"`. |
| `preferred_line_length` | Column width for wrapping and rulers. Default is 80.                |
| `inlay_hints`           | Show parameter names and type hints inline, like IntelliJ's hints.  |
| `relative_line_numbers` | Useful if you're coming from IdeaVim.                               |

Run {#action zed::OpenSettingsFile} to edit your personal `settings.json`. Run {#action zed::OpenProjectSettingsFile} to edit `.zed/settings.json` in the project root. If you launch Luma with `--user-data-dir <dir>`, personal settings and keybindings live in `<dir>/config/`. This leaves your project settings and IntelliJ’s `.idea` files in place. See [personal and project settings](../getting-started.md#personal-and-project-settings) for platform paths.

Check `format_on_save` before editing an existing project to avoid reformatting an entire file when you change one line.

## Keyboard shortcuts {#differences-in-keybindings}

Luma uses JetBrains-style shortcuts for your platform. Press {#kb search::FindAction} to find a command, then choose **Change Keybinding…** or **Add Keybinding…**. To browse or reset individual shortcuts, run {#action zed::OpenKeymap} and open the [Keymap Editor](../key-bindings.md#keymap-editor).

| Task                                                   | Luma shortcut                              |
| ------------------------------------------------------ | ------------------------------------------ |
| Show recent files                                      | {#kb file_finder::RecentFiles}             |
| Show recent locations                                  | {#kb file_finder::RecentLocations}         |
| [Paste from history](../key-bindings.md#paste-history) | {#kb editor::PasteFromHistory}             |
| Paste as plain text                                    | {#kb editor::PastePlainText}               |
| Show the current file's structure                      | {#kb outline::Toggle}                      |
| Go to definition                                       | {#kb editor::GoToDefinition}               |
| Find usages                                            | {#kb editor::FindAllReferences}            |
| Go to the next diagnostic                              | {#kb editor::GoToDiagnostic}               |
| Choose a task to run                                   | {#kb debugger::ChooseRunConfiguration}     |
| Run the selected task                                  | {#kb debugger::RunSelectedConfiguration}   |
| Choose a debug configuration                           | {#kb debugger::ChooseDebugConfiguration}   |
| Debug the selected configuration                       | {#kb debugger::DebugSelectedConfiguration} |
| Stop the active task or debug session                  | {#kb debugger::StopActiveExecution}        |
| Toggle all docks                                       | {#kb workspace::ToggleAllDocks}            |

To toggle only the right dock, run {#action workspace::ToggleRightDock}. To split an editor, run {#action pane::SplitRight}.

For more shortcuts, see [editing](../key-bindings.md#editing-shortcuts), [subword navigation](../key-bindings.md#subword-navigation), and [finding files and symbols](../finding-navigating.md#quick-reference).

## Luma workflows for IntelliJ users {#luma-workflows}

### Finding files, declarations and usages

You can [search for files](../finding-navigating.md) while Luma builds a local declaration index. Use Find Class or Find Symbol to locate a declaration. The Java language server resolves type bindings, references and implementations. A dependency change can invalidate those results even when the open document stays unchanged.

From a Java method body, use {#kb java::GoToSuper} to go to its parent
declaration. Open [Method Hierarchy](../languages/java.md#java-method-hierarchy)
with {#kb java::ShowMethodHierarchy} to inspect overrides across modules.

For a Java method, open [Find Java Usages](../languages/java.md#inspect-java-usages). Switch between references and implementations, filter production or test sources, and inspect the preview. A partial result may omit callers. After an import finishes, review the refreshed results before changing a public API.

To [trace a value](../finding-navigating.md#trace-values-inside-a-method), select a local variable or parameter. **Value Sources** follows incoming assignments and **Value Uses** follows outgoing reads. For supported direct calls, the trace crosses files in the same trusted local worktree and shows the matching call site. Java static calls can cross imported module dependencies. Filter by path or method and preview each step before you open it.

### Moving Java code

Use {#kb editor::MoveStatementUp} or {#kb editor::MoveStatementDown} for
[complete statements and declarations](../languages/java.md#java-structured-editing).
The **Code** menu also has separate actions for moving lines. Use
{#kb editor::ToggleCase} to switch case across selections.

### Project structure and framework navigation

In [Project Structure](../languages/java.md#project-structure), check the path at the top before changing module settings. Use the [Maven](../languages/java.md#maven-projects) or [Gradle](../languages/java.md#gradle-projects) tool window to inspect the imported build. The [Java guide](../languages/java.md) covers runtime selection and import failures.

For [Spring projects](../languages/java.md#spring-tools), use **Spring Beans**, **Spring Bean Graph**, **Spring Configuration** and **REST Endpoint Explorer**. **Java Persistence** shows local mappings. To inspect tables and run queries, open the [database workbench](../database.md). Dynamic registrations can require runtime information. A missing static edge cannot rule out a runtime dependency.

### Running a configuration

Use the selector in the classic title bar to pin a task or debug configuration for this workspace. Selecting a row leaves the process stopped. Run or debug starts it. Choose **Current File** to return to context-dependent tasks. A target that changed or became ambiguous must be selected again.

Define project tasks in `.zed/tasks.json` and debug configurations in `.zed/debug.json`. The task and debugger pickers remain available from **Find Action**. For a Gradle test, use **Tests** in the Gradle window and review the source set, class or method before running it.

### Reviewing and recovering changes

- **Analyze Impact and Related Tests** follows direct and indirect callers. **Review in Java Tests** checks the selected method against test discovery before you confirm a run.
- **Local History** tracks saves, renames, moves, and deletions in trusted, unshared local projects. Right-click a file in the editor or a folder in the Project panel. Press {#kb workspace::RecentChanges} to open **Recent Changes** for the worktree. Search by path or earlier content with `Cmd+F` (macOS) or `Ctrl+F` (Linux and Windows).
- To recover a deleted file, open **Local History** on its parent folder. Select a revision and press `R` to review the affected paths. **Restore and save** applies the whole operation. For ordinary file operations, use **Undo restore** to inspect the inverse. Java refactorings also restore as a group. Multi-file replacements and approved Agent edits restore the selected buffers and need a separate save.
- **Clear worktree history** removes all revisions for the worktree, including those outside your filter. Keep long-term versions in Git. Luma skips private, ignored, generated, and oversized files. It also skips versions that may contain credentials, including some source files that resemble credential assignments.
- **Commit Options** in the Git panel includes **Run Commit Checks**. Strict verification requires staging explicitly. An unsaved buffer, a partially staged file, a missing diagnostic report or an unverified line keeps the check incomplete. A static relationship to a passing test gives no guarantee that the test executed every branch.

## Tool windows and docks

In the Classic layout, open a panel from its toolbar button or use its shortcut.

| IntelliJ Tool Window | Panel          | Luma shortcut                     |
| -------------------- | -------------- | --------------------------------- |
| Project              | Project Panel  | {#kb project_panel::ToggleFocus}  |
| Git                  | Git Panel      | {#kb git_panel::ToggleFocus}      |
| Terminal             | Terminal Panel | {#kb terminal_panel::Toggle}      |
| Structure            | Outline Panel  | {#kb outline_panel::ToggleFocus}  |
| Problems             | Problems       | {#kb diagnostics::ToggleProblems} |
| Debug                | Debug Panel    | {#kb debug_panel::ToggleFocus}    |

To move a panel, right-click its button and choose a dock position. See [panel layout](../getting-started.md#panel-layout).

> **Tip:** IntelliJ has an "Override IDE shortcuts" setting that lets terminal shortcuts like `Ctrl+Left/Right` work normally. In Luma, terminal keybindings are separate—check your keymap if familiar shortcuts aren't working in the terminal panel.

### Debugging

Open **Run → Java Application…** to choose a module, main class and JDK. Use **Run** ({#kb terminal_panel::ShowRun}) to inspect the output or restart the selected instance. See [Java debugging](../languages/java.md#debugging) for tool setup.

- Set breakpoints with {#kb editor::ToggleBreakpoint} and debug the selected configuration with {#kb debugger::DebugSelectedConfiguration}.
- To stop once, press {#kb editor::ToggleTemporaryBreakpoint} on an executable line without a breakpoint. The clock disappears when you resume after the hit. See [Breakpoints](../debugger.md#breakpoints).
- Use {#kb debugger::StepInto} to step into a call, {#kb debugger::StepOver} to step over it, or {#kb debugger::StepOut} to return to the caller.
- On a line with several calls, press {#kb debugger::SmartStepInto} to choose a target if the adapter supports it. Press {#kb debugger::ShowExecutionPoint} to return to the suspended instruction.
- Open **Debug** with {#kb debug_panel::ToggleFocus} to inspect variables, frames and breakpoints. Continue with {#kb debugger::Continue}.

### Extensions vs. Plugins

Choose **Plugins** on the welcome page or run {#action zed::Extensions} to [browse extensions](../extensions.md).

IntelliJ has a large plugin catalog covering everything from language support to database tools to deployment integrations.

In Luma, search for an extension by name or purpose.

- Language support and syntax highlighting
- Themes
- Context servers

The editor also includes these tools.

- Real-time collaboration with voice chat
- AI coding assistance
- Built-in terminal
- Task runner
- LSP-based code intelligence

Check the built-in [Spring tools](../languages/java.md#spring-tools) and [database workbench](../database.md) before installing additional tools. Some application server integrations require external tools.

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

**Choose a JDT LS runtime**

Open [Project Structure](../languages/java.md#project-structure) and select **Build tools → Language services**. Choose a full JDK 25 for **JDT LS**. Use **Apply and restart** to activate it in the selected project. The project SDK, module SDKs and build JVMs have [separate controls](../languages/java.md#assign-java-tools).

## Next Steps

- [All Settings](../reference/all-settings.md) — Customize settings, themes, and editor behavior
- [Key Bindings](../key-bindings.md) — Learn how to customize and extend your keymap
- [Tasks](../tasks.md) — Set up build and run commands for your projects
- [AI Features](../ai/overview.md) — Explore Luma's AI capabilities beyond code completion
- [Collaboration](../collaboration/overview.md) — Share your projects and code together in real time
- [Languages](../languages.md) — Language-specific setup guides, including Java and Kotlin
