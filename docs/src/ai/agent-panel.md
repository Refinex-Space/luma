---
title: Agent Panel in Luma
description: Start a chat, review tool requests and changes, manage a plan and summarize an exchange.
---

# Agent Panel

Open {#action agent::NewThread} from the [command palette](../command-palette.md) or choose **New Thread** in the Threads Sidebar. Check the project and select the agent that should receive your message.

## Getting started {#getting-started}

Choose [Codex, Claude Code or OpenCode](./native-runtimes.md) or an installed [ACP agent](./external-agents.md). In **Chat**, type a request and add context with `@`. If the connection isn't ready, you can still prepare a local draft. Signing in or opening a connection doesn't send it.

You can use [Enhance Prompt](./prompt-enhancer.md) to revise a draft before sending. This optional feature requires a separate model. Earlier built-in conversations open as [read-only history](./zed-agent.md).

## Session details and local actions

In the Agentic layout, select the list icon beside **Show tool area** in the upper-right corner. Select the same icon again to hide session details. In the Classic layout, use **Session details** below the composer.

Drag the left edge of the inspector to resize it. Double-click the divider to restore the default width. Luma remembers the split while the thread view stays open. In a narrow pane the inspector moves above the composer. Press Escape to dismiss it without clearing your draft.

- **Overview** shows the agent, model, workspace and quick actions. Select a recent tool call, image or linked resource to jump back to its message. When the agent exposes child threads, select one to open it.
- **Context** lets you filter skills, commands and tools. Choose a skill or command to add it to the draft. Select a tool name to copy it. Use [Project memory](./instructions.md#project-memory) to edit `.luma/memory.md` and preview a note before attaching it.
- **Usage** shows context occupancy, reported token counts and cost when available. Expand **Usage breakdown** for input and output. When multiple native turns have usage data, select a bar to revisit the corresponding prompt. Each bar represents the last reported request for that turn. A fresh conversation can show the model's capacity before it reports consumption.

Hover over the context indicator below the composer to see the percentage used and token counts. Click it to open **Usage** directly. In the model picker, click outside the menu or press Escape to dismiss it without changing models.

Codex can report ChatGPT usage windows and limits through App Server. Use **Refresh quota** for a new reading when available. Other connections may report limits through ACP. For supported windows, switch between **Remaining** and **Used** without refreshing.

The composer lists the permission modes offered by the connected runtime. A change of mode doesn't grant access to a database, server or browser tab. Review [resource sharing](./native-runtimes.md#resources) separately.

When an agent is waiting for web sign-in, choose **Cancel** or press Escape in the panel to stop waiting. You can choose a sign-in method again later. For a login running in a terminal, stop it in that terminal.

If an ACP connection drops, choose **Retry**. For agents that report submissions, Luma can recreate a new, empty session and restore its unsent draft. Threads with history keep their original session ID. If a message was sent without a receipt, check the agent's work before deciding whether to send it again.

Type `/` in either composer size to search commands and skills. An agent command or skill takes precedence over a local shortcut with the same name. The details panel keeps local actions accessible in that case.

| Action      | Result                                                                                                                             |
| ----------- | ---------------------------------------------------------------------------------------------------------------------------------- |
| `/status`   | Toggle session details to check activity, context, tools and usage.                                                                |
| `/review`   | Compare the session's edited files with existing changes. Files with mixed edits need manual review.                               |
| `/test`     | Inspect terminal task results or open the task picker.                                                                             |
| `/debug`    | Preview the current paused frame's project location without variable values.                                                       |
| `/quality`  | Inspect local code quality findings. After asking the agent to fix an issue, use **Recheck Fix** to rerun analysis.                |
| `/database` | Open the database panel. Use the database icon if a skill owns the command. The chat can access only sources you explicitly share. |
| `/verify`   | Check a local web page and inspect a screenshot.                                                                                   |

**Add to draft** inserts a summary for you to review before sending. Use the editor's selection and diagnostics context actions to add more detail.

### Plans and goals {#plans-and-goals}

Use the local **Plan first** or **Set a goal** action to keep a checklist for the current conversation. If the runtime owns `/plan` or `/goal`, select the local action in session details. Runtime commands can have different effects.

1. Set the goal, add steps and choose prerequisites under **Depends on**. A blocked step waits for its dependencies.
2. On a ready step, choose **Create draft** to prepare a request. Review it before sending. The checklist doesn't schedule tasks or grant tool access.
3. Check the evidence. Choose **Verify** to record what you checked, or **Revise** to describe unfinished work.

After an interruption, inspect the actual files and command results before continuing. Reopening the plan never restarts a command.

### Browser checks

This local check requires Node.js on the application PATH and Chrome or Chromium. Start a local test server, choose **Browser check**, enter a loopback HTTP address with a port of 1024 or higher, and specify the text you expect. Optionally enter a CSS selector for one click. When several steps await review, select the step being checked.

The check uses a fresh profile and a local proxy that allows GET requests to the chosen origin. Redirects, external resources and services that require authentication or form submission can prevent verification. Use a local fixture without private data. A successful check saves a PNG under the application's temporary directory. Inspect it before attaching evidence. Repeat the check after the project or inputs change.

## Overview {#overview}

With an agent connected, use the message editor to send your prompt. Expand the editor with {#kb agent::ExpandMessageEditor} if you need more room. Tool activity appears alongside the reply. Available controls, usage reports and history depend on the runtime.

### Creating New Threads {#new-thread}

Start a new thread with {#kb agent::NewThread}. In the Agentic layout, hover over a project and select the compose icon, or right-click the project and choose **New Thread**. In the Classic layout, use the `+` icon on the panel toolbar. You can also open the menu with {#kb agent::ToggleNewThreadMenu}.

Choose **Chat** for a conversation or **New terminal session** for the selected agent's CLI. Choose **Terminal** to open a regular shell. See [Terminal Threads](#terminal-threads) for details.

To continue with a different agent, choose **Create handoff draft**. Review the new recipient and the text before sending. [Fork Thread](./native-runtimes.md#handoff), when offered, stays with the original agent.

{#action agent::NewExternalAgentThread} creates a new thread with the specified External Agent id.

You can also start a new thread from the [Threads Sidebar](./parallel-agents.md#threads-sidebar), scoped to a specific project — see [Running Multiple Threads](./parallel-agents.md#running-multiple-threads).

### Managing Multiple Threads {#multiple-threads}

You can run multiple agent threads at once, each working independently with its own agent, context window, and conversation history. In Classic layout, click the history icon beside **New Thread** in the Agent Panel or press {#kb multi_workspace::ToggleWorkspaceSidebar}. The list replaces the conversation in the same panel. Select a thread to open it, or use the back arrow to return to your draft. Use the thread switcher ({#kb agents_sidebar::ToggleThreadSwitcher}) to cycle between recent threads without opening the list.

Threads you're no longer working on can be archived by hovering over them in the sidebar and clicking the archive icon, or selecting them and pressing {#kb agent::ArchiveSelectedThread}. Thread History lists saved conversations across projects. Recovery depends on the original runtime, worktree and history. Legacy sessions open read-only.

If two threads might edit the same files, you can isolate one in a new Git worktree. Use the worktree picker in the title bar to pick which worktree the agent runs in, or create a new one. See [Worktree Isolation](./parallel-agents.md#worktree-isolation) for details.

For more details on the Threads Sidebar and managing multiple projects, see [Parallel Agents](./parallel-agents.md).

### Editing Messages {#editing-messages}

When the runtime supports editing, select a message to revise and resubmit it. Check the affected conversation and attachments before resending. A read-only record can only supply text for a new draft.

### Composer Predictions {#composer-predictions}

Turn on **Settings → AI → Composer Predictions → Enable Prompt Suggestions** to try this feature. It starts off because providers may charge for background requests. Reconnect Claude Code or an ACP agent after enabling the feature so the new connection can request suggestions.

After a reply, a short suggestion may appear in gray in the empty composer. Press **Tab** or **Right Arrow** to put it in the draft. Edit it and send it when you're ready. Press **Escape** to dismiss it or type your own message. Leaving the suggestion untouched never sends it or saves it as a draft.

For example, if the agent fixed a photo import bug and mentioned an untested format, you might see “Test the same file with a corrupt header.” If the task is complete, the composer can stay empty. Luma skips short or sensitive exchanges, attachments, automated queue dispatches, failed turns, and conversations waiting for approval. Editing, changing threads, or starting another turn clears the suggestion. **Suggest Less When Ignored** reduces the frequency after three dismissals. Accepting one restores the normal rate.

| Agent                                    | How Luma gets the suggestion                                                                                                    |
| ---------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------- |
| Codex                                    | Asks a compatible App Server for an experimental sample on the last completed turn. The main thread keeps its model and effort. |
| Claude Code                              | Listens for the SDK's optional follow-up after the result. Claude controls when to generate one.                                |
| Claude Code via ACP and other ACP agents | Offers experimental ACP support on connection. The agent can send, replace or withdraw suggestions.                             |
| OpenCode and other unsupported runtimes  | Uses **External Prediction Fallback** only when you turn it on and choose a prediction model.                                   |

**Where text goes.** A separate Luma request includes excerpts of your latest prompt, the reply, a short list of tool categories and outcomes, and, when available, the preceding exchange. It excludes raw tool output, files, attachments and private reasoning. The selected provider receives this text and may be different from your main agent's provider. Use a model and account you trust. Clearing the prediction model disables external fallback. The native Codex, Claude and ACP routes keep prediction inside the active provider.

**Costs.** A sample or separate model request may consume credits, API tokens or plan allowance even if you ignore it. **Session details → Usage** shows reported prediction tokens for the open view separately from the main context. Providers can omit usage and a canceled request can still incur charges. Check the provider's billing page for the actual amount. **Prediction Reasoning Effort** defaults to low where the model supports it.

Use the user settings file to disable individual agents. This example leaves Codex enabled, disables Claude Code predictions and routes a known ACP agent without suggestions to the fallback model you choose in Settings.

```json [settings]
{
  "agent": {
    "prompt_predictions": {
      "enabled": true,
      "effort": "low",
      "providers": { "luma.native.claude": false },
      "acp": true,
      "fallback": true,
      "fallback_agents": ["my-acp-agent"],
      "reduce_on_ignore": true
    }
  }
}
```

Use the exact agent ID. The three direct connections use `luma.native.codex`, `luma.native.claude` and `luma.native.opencode`. Reconnect after changing ACP negotiation. An agent that sometimes skips suggestions keeps its native route. Luma never retries a silent native prediction on a second model.

### Queueing Messages

When a response is in progress, a new message can wait in the queue. Edit or remove it before delivery. Choose [Steer now](./native-runtimes.md#steering) when available to ask the runtime to read it during the current turn. Wait for confirmation before retrying a message after a disconnect.

### Context Menu {#context-menu}

Right-click on any agent response in the thread view to access a context menu with the following actions:

- **Copy**: Copies the currently selected text as plain text (available when text is selected).
- **Copy as Markdown**: Copies the currently selected text as Markdown (available when text is selected).
- **Copy This Agent Response**: Copies the full text of the agent response you right-clicked on.
- **Scroll to Top / Scroll to Bottom**: Scrolls to the beginning or end of the thread, depending on your current position.
- **Open Thread as Markdown**: Opens the entire thread as a Markdown file in a new tab.

### Navigating the Thread {#navigating-the-thread}

While the agent works, consecutive completed tools can share a summary. Once the answer is ready, select the activity row above it to review the steps. Failed actions, permission requests, moves, and deletions stay visible. A command label describes the task. Expand it to check the exact command and its output before drawing conclusions about the result.

Scroll inside a long result to read it. Open a tool before searching its output. Thread search temporarily reveals grouped steps and restores your groups when you close it. Select **View Raw Input** to inspect arguments when the agent provides them.

New edit and terminal cards start collapsed. To open them automatically, search Settings for **Expand Edit Card** or **Expand Terminal Card**. **Reduce Motion** disables the streaming cursor and shows incoming text immediately.

In long conversations, use the scroll arrow buttons at the bottom of the panel to jump to your most recent prompt or to the very beginning of the thread. You can also scroll the thread using arrow keys, Page Up/Down, Home/End, and Shift+Page Up/Down to jump between messages, when the thread pane is focused.

When focus is in the message editor, you can also use {#kb agent::ScrollOutputPageUp}, {#kb agent::ScrollOutputPageDown}, {#kb agent::ScrollOutputToTop}, {#kb agent::ScrollOutputToBottom}, {#kb agent::ScrollOutputLineUp}, and {#kb agent::ScrollOutputLineDown} to navigate the thread, or {#kb agent::ScrollOutputToPreviousMessage} and {#kb agent::ScrollOutputToNextMessage} to jump between your prompts.

### Thread titles {#thread-titles}

A runtime can supply the thread title. Use **Rename Title** where available to make a conversation easier to find. To summarize the latest exchange without changing the title, see [Context usage and summaries](#token-usage).

### Following the Agent {#following-the-agent}

Follow the agent as it reads and edits files by clicking the crosshair icon at the bottom left of the panel.
Your editor will jump to each file the agent touches.

You can also hold `cmd`/`ctrl` when submitting a message to automatically follow.

### Keeping the System Awake {#prevent-idle-sleep}

While an agent thread is running, Luma asks the operating system not to idle-sleep, so long-running turns are not interrupted when you step away.
The display can still turn off and the screen can still lock; only system sleep is held back, and only while a thread is generating, not while it waits for your confirmation.

Turn this off with the `agent.prevent_idle_sleep` setting.
If the operating system rejects the request, Luma logs the reason and continues without it.

### Get Notified {#get-notified}

If you send a prompt to the Agent and then put Luma in the background, you can choose to be notified when its generation wraps up via:

- a visual desktop notification from your operating system
- a sound notification

These notifications can be used together or individually, and you can use the `agent.notify_when_agent_waiting` and `agent.play_sound_when_agent_done` settings keys to customize that, including turning both off entirely.

In the Settings Editor, set **Notify When Agent Waiting** to **Always** or **Never**.
Notifications appear only when the agent's status is not visible in the active window.
Your operating system controls their placement and whether they are allowed to appear.
The older `primary_screen` and `all_screens` values still enable notifications, but no longer control which screen displays them.

### Reviewing Changes {#reviewing-changes}

Once the agent has made changes to your project, the panel will surface which files, how many of them, and how many lines have been edited.

To see which files specifically have been edited, expand the accordion bar that shows up right above the message editor or click the `Review Changes` button ({#kb agent::OpenAgentDiff}), which opens a special multi-buffer tab with all changes.

You can accept or reject each individual change hunk, or the whole set of changes made by the agent.

Edit diffs can also appear inline in individual files with the same
keep/reject hunk controls as the multi-buffer review pane. This temporarily overrides the buffer's git diff while review is active. Enable it by setting `agent.single_file_review` to `true` in your settings.

## Terminal Threads {#terminal-threads}

The Agent Panel can host Terminal Threads alongside your agent threads. For opening, closing, notifications, terminal titles, and CLI/TUI-specific setup, see [Terminal Threads](./terminal-threads.md).

## Adding Context {#adding-context}

The agent can search your codebase to find relevant context, but providing it explicitly improves response quality and reduces latency.

Add context by typing `@` in the message editor.
You can mention files, directories, symbols, previous threads, [skills](./skills.md), diagnostics, branch diffs, and URLs to fetch.

When you paste multi-line code selections copied from a buffer, Luma automatically formats them as @-mentions with the file context.
To paste content without this automatic formatting, use {#kb agent::PasteRaw} to paste raw text directly.

### Selection as Context

Additionally, you can also select text in a buffer or terminal and add it as context by using the {#kb agent::AddSelectionToThread} keybinding, running the {#action agent::AddSelectionToThread} action, or choosing the "Selection" item in the `+` menu in the message editor.

### Images as Context

Check that the current connection and model support images before attaching one.

To add an image, you can either search in your project's folder by @-mentioning it, or drag it from your file system directly into the Agent Panel message editor.
You can also paste an image or choose **Add screenshot to Agent draft** in [Luma Browser](../browser.md). The composer waits for pasted images to load before sending. If you switch to a text-only model, remove the image or select a model with image support to continue. A filename pasted as ordinary text does not attach the file.

## Context usage and summaries {#token-usage}

Check **Session details → Usage** for the context limit and the latest reported token counts. Some runtimes offer a [compaction command](./native-runtimes.md#commands) to reduce the context of the current chat.

To get a separate summary, open the active chat's menu and choose **Summarize last exchange…**. Check the text and the selected provider and model. Only the previewed plain text from the latest visible exchange goes to the summary model. Tool output, attachments, private reasoning and unsent input stay out of the request.

Choose **Cancel** to keep the text local or **Summarize** to send it. While waiting, choose **Cancel summary** to stop. The provider can charge for a request it has already received. Copy the result if useful. Luma leaves the conversation and draft unchanged.

Set **Context Summary Model** or an explicit **IDE Assistance Model** under [AI Assistance](./agent-settings.md#feature-specific-models). If the configured model is unavailable, check its provider and sign-in before retrying.

## Changing models {#changing-models}

Open the model picker with {#kb agent::ToggleModelSelector} or select the model name in the composer. Choose from the connected agent's catalog. Check the reported model and any reasoning or speed options before sending. A change here leaves your IDE assistance model unchanged.

### Favorite models

For independent model requests, use the star in the model picker where available or configure `agent.favorite_models`. A provider can offer different models to the IDE and to its agent.

## Using tools {#using-tools}

Check **Session details → Tools** to review [IDE access](./tools.md). The runtime decides which of its own tools to offer. Review each approval in context, especially when a command or target changes.

### Model support {#model-support}

A tool can be unavailable because of the agent, model, current mode or project. If a connection lacks an IDE operation, attach the relevant text or reviewed result to a draft.

### MCP servers {#mcp-servers}

See [MCP servers](./mcp.md) to check which configuration reaches a connection. A running server in the Settings Editor doesn't guarantee the agent has loaded its tools.

## Errors and debugging {#errors-and-debugging}

Use {#action agent::OpenActiveThreadAsMarkdown} where available to inspect a conversation. Before sharing a report, remove secrets, private code, paths and account details. If delivery is uncertain, check the provider's history and any changes on disk before retrying.

## Feedback {#feedback}

When local feedback is enabled, you can mark a response as helpful or add a private note. Luma keeps the mark and note in the current view until the next message. This action does not upload the conversation. Sending a prompt or sharing a transcript is a separate action.
