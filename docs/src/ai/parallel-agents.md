---
title: Parallel Agents - Zed
description: Run multiple agent threads and Terminal Threads concurrently using the Threads Sidebar, manage them across projects, and isolate work using Git worktrees.
---

# Parallel Agents

Parallel Agents lets you run multiple agent threads and Terminal Threads at once from the Threads Sidebar. Each thread works independently with its own agent, context window, and conversation history. Terminal Threads appear alongside agent threads in the same sidebar, so you can switch between them without leaving the Agent Panel.

Open the Threads Sidebar with {#kb multi_workspace::ToggleWorkspaceSidebar}.

## Thread actions

Right-click a thread in the sidebar or open the arrow beside its title. Pin a frequently used thread to its project or mark it unread to find it later. Luma saves these two choices with the sidebar in this window.

The **Copy** submenu offers the title, the working directory and, when available, a Markdown copy of the conversation. Open a saved external thread first to access actions that require its live session. Depending on the runtime, you can fork a thread, create an editable handoff draft, open the conversation as Markdown or close the session. Check pending work and unsent drafts before archiving.

## Agentic workspace {#agentic-workspace}

Choose **Layout → Agentic** in the title bar or run {#action workspace::UseAgenticLayout}. The left sidebar lists projects and threads. Beside **Projects**, use the folder, magnifier and clock to add a project, filter threads and open history. Press Escape to return from history. A nonempty filter remains visible when you move focus away.

Choose **Show tool area** to open the right side. Select a tool on the empty page or open **+** (**Tool Windows**) to add another tab. The Agentic layout leaves the full height available for conversation and tools, with no bottom status bar. The same group can hold Files, Git, Outline, databases, servers, terminals, the Git log, code quality, debugging and [browser tabs](../browser.md). Available tools depend on your project and settings.

1. Select a thread or choose **New Thread**. Use the arrow beside it to choose Luma Agent, a terminal, a [native runtime](./native-runtimes.md) or an ACP agent. To start in a specific project, click the compose icon on its row or right-click it and choose **New Thread**. The shortcuts below the composer add to your draft. You decide when to send it.
2. Choose **Files** to replace the empty page with the file tree. Open a document and use the tabs to switch back to the tree. Drag a tab beside another tab to reorder it or to the edge of the pane to split the view. Drag a divider to resize the panes. Close a tool tab to remove it from the group.
3. Choose **Review Changes** to inspect edits tracked in the conversation. Changes may include manual edits. **Mark as viewed** records reading progress in the open review without accepting or rejecting edits. Editing a file clears its viewed status.
4. Use **Hide tool area** to keep the tabs and return to the conversation. In narrow windows the sidebar collapses first, then the tools take the full width. Choose **Back to Conversation** to return.

Choose **Layout → Classic** or run {#action workspace::UseClassicLayout} to restore the previous editor layout. Both modes share open documents, including unsaved edits. Switching modes keeps your draft and restores the selected tabs that are still open. Classic keeps its own panel placement settings. The bottom status bar uses compact tool icons. Hover to see a tool's name and shortcut.

## Threads Sidebar {#threads-sidebar}

The sidebar shows your threads grouped by project. Each project gets its own section with a header. Threads appear below with their title, status indicator, and which agent is running them. Threads running in linked Git worktrees appear under the same project as their main worktree. See [Worktree Isolation](#worktree-isolation).

Terminal Threads also appear as entries in the sidebar alongside agent threads, identified by a terminal icon. Click one to switch to it.

To focus the sidebar without toggling it, use {#kb multi_workspace::FocusWorkspaceSidebar}. To search your threads, press {#kb agents_sidebar::FocusSidebarFilter} while the sidebar is focused.

To change the sidebar’s position, open the Settings Editor and search for “Threads Sidebar Position”, which writes `agent.threads_sidebar.position`. To change its default width, search for “Threads Sidebar Default Width”. See [`agent.threads_sidebar.default_width`](../reference/all-settings.md#agent-threads-sidebar-default-width) for values and a configuration example.

Drag the divider to resize the sidebar. Changing the default width updates even a manually resized sidebar. Double-click the divider to return to the configured width.

The “Threads Sidebar Auto Open” setting controls whether opening a folder in an existing window opens the sidebar. Its JSON key is `agent.threads_sidebar.auto_open`.

### Switching Threads {#switching-threads}

Click any thread in the sidebar to switch to it. The Agent Panel updates to show that thread's conversation.

For quick switching without opening the sidebar, use the thread switcher: press {#kb agents_sidebar::ToggleThreadSwitcher} to cycle forward through recent threads, or hold `Shift` while pressing that binding to go backward. While the switcher is open, `Ctrl+Down` and `Ctrl+Up` also move the selection one thread at a time, as do the arrow keys when no modifier is held. This works from both the Agent Panel and the Threads Sidebar.

### Thread History {#threads-history}

To remove a thread from the sidebar, you can archive it by hovering over it and clicking the archive icon that appears. You can also select a thread and press {#kb agent::ArchiveSelectedThread}. Running threads cannot be moved to history until they finish.

The Thread History view holds all your threads, including ones that you have archived. Toggle it with {#kb agents_sidebar::ToggleThreadHistory}. The clock icon appears next to **Projects** in Agentic and at the bottom of the sidebar in Classic.

To restore a thread, open Thread History and click the thread you want to bring back. Zed moves it back to the thread list and opens it in the Agent Panel. If the thread was running in a Git worktree that was removed, Zed restores the worktree automatically.

To permanently delete a thread, open Thread History, hover over the thread, and click the trash icon. This removes the thread's conversation history and cleans up any associated worktree data. Deleted threads cannot be recovered.

You can search your threads in history; search will fuzzy match on thread titles.

### Importing External Agent Threads {#importing-threads}

If you have External Agents installed, Zed will detect whether you have existing threads and invite you to import them into Zed. Once you open Thread History, you'll find an import icon button in the Thread History toolbar that lets you import threads at any time. Clicking on it opens a modal where you can select the agents whose threads you want to import.

> **Note:** Thread import is subject to agent support. Some agents (such as Cursor and Gemini CLI) are not currently supported.

## Running Multiple Threads {#running-multiple-threads}

Each thread runs independently, so you can send a prompt, open a second thread, and give it a different task while the first continues working. To scope a new thread to a specific project, hover over the project in the Threads Sidebar and click its new thread button, or use {#action agents_sidebar::NewThreadInGroup} from the keyboard. See [Creating New Threads](./agent-panel.md#new-thread) for the other entry points.

Each thread can use a different agent, so you can run Zed's built-in agent in one thread and an [External Agent](./external-agents.md) like Claude Code or Codex in another.

### Thread Types {#thread-types}

The Threads Sidebar can hold different thread types:

| Thread type                                   | Configuration                                                                          |
| --------------------------------------------- | -------------------------------------------------------------------------------------- |
| [Zed Agent thread](./zed-agent.md)            | Uses Zed Agent settings, profiles, tools, [Skills](./skills.md), Instructions, and MCP |
| [External Agent thread](./external-agents.md) | Uses the ACP integration and the agent's native configuration                          |
| [Terminal Thread](./terminal-threads.md)      | Runs a CLI/TUI in a terminal-backed thread; the CLI owns auth and configuration        |

## Multiple Projects {#multiple-projects}

The Threads Sidebar can hold multiple projects at once. Each project gets its own group with its own threads and conversation history. This mirrors how Zed handles projects in general — see [Windows & Projects](../windows-and-projects.md) for more on how projects open and how to manage them.

To add another project to the sidebar, click the **Add Project** button (open-folder icon) in the sidebar bottom bar. The popover that opens lists your recent projects and also provides **Add Local Folders** and **Add Remote Folder** buttons at the bottom.

### Multi-Root Folder Projects {#multi-root-folder-projects}

A single project can contain multiple folders (a multi-root folder project). Agents can then read and write across all of those folders in a single thread. There are multiple ways to set one up:

- **From the sidebar:** Click the **Add Project** button, choose **Add Local Folders**, and select multiple folders in the file picker. They open together as one multi-root project.
- **From the title bar:** Click the project picker (the leftmost project name). For any local entry in the recent projects list, hover it and click the folder-with-plus icon (**Add Folder to this Project**) to merge that project's folders into the current project.
- **From the Project panel:** Right-click a root folder or any empty space in the Project panel and choose **Add Folders to Project** to add more folders to the current project.

## Worktree Isolation {#worktree-isolation}

If two threads might edit the same files, start one in a new [Git worktree](../git.md#git-worktrees) to give it an isolated checkout.

Worktrees are managed from the title bar. Click the worktree picker (to the right of the project picker) to switch between existing worktrees or create a new one. New worktrees are created in a detached HEAD state, so you won't accidentally share a branch between worktrees.

Once you're in a new worktree, use the branch picker next to the worktree picker to create a new branch or check out an existing one. If the branch you pick is already checked out in another worktree, the current worktree stays in detached HEAD until you choose a different branch.

To automate setup steps whenever a new worktree is created, use a [Task hook](../tasks.md#hooks). The `create_worktree` hook runs automatically after Zed creates a linked worktree, with `ZED_WORKTREE_ROOT` pointing at the new worktree and `ZED_MAIN_GIT_WORKTREE` pointing at the original repository.

After the agent finishes, review the diff and merge the changes through your normal Git workflow. If the thread was running in a linked worktree and no other active threads use it, moving the thread to Thread History saves the worktree's Git state and removes it from disk. Restoring the thread from history restores the worktree.

## See Also {#see-also}

- [Agent Panel](./agent-panel.md): Manage individual threads and configure the agent
- [External Agents](./external-agents.md): Use ACP-integrated External Agents
- [Terminal Threads](./terminal-threads.md): Run agent CLIs and TUIs directly in Zed
- [Tools](./tools.md): Built-in tools available in each thread
