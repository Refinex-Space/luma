---
title: Windows & Projects
description: Open, create, and switch projects in Luma. Choose which projects share a window and which folders belong to the same project.
---

# Windows & Projects

Choose **Help → Show Welcome** and select **Projects** to open or create a project. To keep two projects visible side by side, [open a separate window](#opening-in-a-new-window).

## How Projects Open

| Task                             | Where to start                                                                                                                             |
| -------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------ |
| Create an empty local folder     | **New Project** on the welcome page or **File → New Project…**. [Choose a name and location](./getting-started.md#create-a-local-project). |
| Open an existing folder          | **Open Project** on the welcome page, shortened to **Open** above recent projects. You can also drag the folder into Luma.                 |
| Open a Git repository from a URL | **Clone Repository** on the welcome page.                                                                                                  |
| Reopen a project                 | Select a recent project on the welcome page or choose **File → Open Recent…**.                                                             |
| Open a remote folder             | **File → Open Remote…**                                                                                                                    |

A recent local project can contain several folders. If a folder is missing or inaccessible, check each path and restore access before reopening the project. Choose **Refresh recent projects** to check again. If you moved the project, use **Open** to select its new location.

Luma opens projects in the current window by default. When you create a project or reopen a recent local project from the welcome page, Luma can reuse an empty window with no unsaved edits even if you prefer new windows.

## Working with Multiple Projects

Each project has its own file tree, Git state, search scope, tabs, and panel layout. The [Threads Sidebar](./ai/parallel-agents.md#threads-sidebar) groups conversations by project.

Choose **Layout → Agentic** in the title bar to see the projects and threads on the left. Select **Add Project** to choose a recent project or open a local or remote folder. Select a project name to return to its last active workspace. Select the folder icon to collapse or expand its threads.

With a project header selected, press `Enter` to switch or use the left and right arrow keys to collapse and expand.

Choose **Files** to browse the active project alongside your [conversation](./ai/parallel-agents.md#agentic-workspace). Choose **Layout → Classic** to return to the editor layout.

## Opening in a New Window

### From Open Recent

Choose **File → Open Recent…** or run {#action projects::OpenRecent}. For a project that is not already open, press `Enter` to use your [opening preference](#via-settings). To open it in a different window, use the window button on the row. Its tooltip tells you which window Luma will use.

### From the CLI

If the Luma CLI is on your path, use `-n` for a new window.

```sh
luma -n ~/projects/other-project
```

| Flag               | Behavior                                                |
| ------------------ | ------------------------------------------------------- |
| `-n`, `--new`      | Open in a new window, even if the path is already open. |
| `-e`, `--existing` | Open in an existing Luma window when available.         |
| `-a`, `--add`      | Add paths to an existing project.                       |
| `-r`, `--reuse`    | Replace the active project in an existing window.       |

An explicit opening flag overrides the CLI preference. The [CLI Reference](./reference/cli.md) uses the upstream command name `zed`. Use `luma` with the Luma CLI.

### Via Settings

Open the Settings Editor with {#kb zed::OpenSettings}. Search for **Default Open Behavior** (`default_open_behavior`) for the editor and external open requests. **CLI Default Open Behavior** (`cli_default_open_behavior`) controls terminal commands.

Both settings default to `existing_window`. Choose `new_window` to open folders in separate windows. A request from another app or the CLI can still open a file in an existing project when it belongs to that project.

To set both preferences in your [personal settings](./getting-started.md#personal-and-project-settings), use the following values.

```json [settings]
{
  "default_open_behavior": "new_window",
  "cli_default_open_behavior": "new_window"
}
```

## Adding Folders to a Project

To add another root to the current project’s file tree, use any of these actions.

- Choose **File → Add Folder to Project…**.
- Right-click a root folder in the [Project Panel](./project-panel.md) and choose **Add Folders to Project…**.
- In **Open Recent**, hover over a local entry and choose **Add Folder to this Project**.

## See Also

- [Manage threads across projects](./ai/parallel-agents.md#threads-sidebar)
- [Get started with Luma](./getting-started.md)
