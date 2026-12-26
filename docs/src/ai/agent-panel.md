---
title: Luma Agent Panel
description: Use Luma's AI coding agent to generate, refactor, and debug code with tool calling and multi-model support.
---

# Agent Panel

The Agent Panel is where you interact with AI agents that can read, write, and run code in your project.
It's the core of Zed's AI code editing experience — use it for code generation, refactoring, debugging, documentation, and general questions.

Open it with {#action agent::NewThread} from [the Command Palette](../command-palette.md) or click the ✨ icon in the status bar.

## Getting Started {#getting-started}

If you're using the Agent Panel for the first time, configure either a model for the [Zed Agent](./zed-agent.md) or an [External Agent](./external-agents.md).

- Use [LLM Providers](./llm-providers.md) for Zed-hosted models, API access, subscriptions, gateways, and local models.
- Use [External Agents](./external-agents.md) for ACP-integrated agents.
- Use [AI Quick Start](./quick-start.md) if you are not sure which path to choose.

Choose [Enhance Prompt](./prompt-enhancer.md) beside the attachment button to revise a draft before you send it.

## Session details and local actions

In the Agentic layout, select the list icon beside **Show tool area** in the upper-right corner. Select the same icon again to hide session details. In the Classic layout, use **Session details** below the composer.

Drag the left edge of the inspector to resize it. Double-click the divider to restore the default width. Luma remembers the split while the thread view stays open. In a narrow pane the inspector moves above the composer. Press Escape to dismiss it without clearing your draft.

- **Overview** shows the agent, model, workspace and quick actions. Select a recent tool call, image or linked resource to jump back to its message. When the agent exposes child threads, select one to open it.
- **Context** lets you filter skills, commands and tools. Choose a skill or command to add it to the draft. Select a tool name to copy it. In a built-in agent thread, open **Project memory** to edit `.luma/memory.md`. Saved notes can be included in future requests.
- **Usage** shows context occupancy, reported token counts and cost when available. Expand **Usage breakdown** for input and output. When multiple native turns have usage data, select a bar to revisit the corresponding prompt. Each bar represents the last reported request for that turn. A fresh conversation can show the model's capacity before it reports consumption.

Hover over the context indicator below the composer to see the percentage used and token counts. Click it to open **Usage** directly. In the model picker, click outside the menu or press Escape to dismiss it without changing models.

With the ChatGPT subscription provider in **Luma Agent**, opening **Usage** queries the account for its plan, quota windows and local reset times. Use **Refresh quota** for a new reading. A failed quota check leaves chat available. **Codex · App Server** reads ChatGPT limits on connection and lets you refresh the available buckets from App Server. Other external agents can report quota through ACP. For supported five-hour and weekly windows, switch between **Remaining** and **Used** without refreshing. Other reported limits and balances appear below.

Open the permissions menu in the built-in agent's composer to review the current mode or change the tool rules. **Full Access** requires confirmation. Choose **Default Permissions** to restore the configured rules for future tool calls.

The built-in agent runs Luma tools with the provider you choose. Selecting a ChatGPT subscription here leaves Codex sessions separate. For the Codex runtime and ChatGPT sign-in, choose **Codex · App Server** under **Native runtimes**. See [Native agent runtimes](./native-runtimes.md) for Claude Code, OpenCode, approvals and editable handoff drafts. You can also use an installed ACP adapter or a terminal thread.

When an agent is waiting for web sign-in, choose **Cancel** or press Escape in the panel to stop waiting. You can choose a sign-in method again later. For a login running in a terminal, stop it in that terminal.

If an ACP connection drops, choose **Retry**. For agents that report submissions, Luma can recreate a new, empty session and restore its unsent draft. Threads with history keep their original session ID. If a message was sent without a receipt, check the agent's work before deciding whether to send it again.

Type `/` in either composer size to search commands and skills. An agent command or skill takes precedence over a local shortcut with the same name. The details panel keeps local actions accessible in that case.

| Action      | Result                                                                                                                                  |
| ----------- | --------------------------------------------------------------------------------------------------------------------------------------- |
| `/status`   | Toggle session details to check activity, context, tools and usage.                                                                     |
| `/review`   | Compare the session's edited files with existing changes. Files with mixed edits need manual review.                                    |
| `/test`     | Inspect terminal task results or open the task picker.                                                                                  |
| `/debug`    | Preview the current paused frame's project location without variable values.                                                            |
| `/quality`  | Inspect local code quality findings. After asking the agent to fix an issue, use **Recheck Fix** to rerun analysis.                     |
| `/database` | Open the database panel. Use the database icon if a skill owns the command. Only explicitly shared sources are available to Luma Agent. |
| `/verify`   | Check a local web page and inspect a screenshot.                                                                                        |

**Add to draft** inserts a summary for you to review before sending. Use the editor's selection and diagnostics context actions to add more detail.

### Plans and goals

In a Luma Agent thread choose `/plan` before describing a change, or `/goal` to keep the objective in context across turns. Inspect the proposed checklist and edit dependencies before starting a batch. Planning keeps the parent thread read-only. Execution requires a trusted workspace, a model and a profile that permits subagents.

Steps run in order by default. Up to four independent steps can run together in the same workspace. Use separate worktrees if changes could overlap. Review each result and enter verification notes to release dependent steps. If execution was interrupted, check the files and side effects before specifying the remaining work. Reopening the thread will not restart unfinished writes.

Project memory lives in `.luma/memory.md` under the trusted project root. Saved text can go to the model with future prompts. Keep secrets out of this file. Clear the contents and save to remove the notes.

### Browser checks

This local check requires Node.js on the application PATH and Chrome or Chromium. Start a local test server, choose **Browser check**, enter a loopback HTTP address with a port of 1024 or higher, and specify the text you expect. Optionally enter a CSS selector for one click. When several steps await review, select the step being checked.

The check uses a fresh profile and a local proxy that allows GET requests to the chosen origin. Redirects, external resources and services that require authentication or form submission can prevent verification. Use a local fixture without private data. A successful check saves a PNG under the application's temporary directory. Inspect it before attaching evidence. Repeat the check after the project or inputs change.

## Overview {#overview}

With an LLM provider or External Agent configured, type in the message editor and press `enter` to submit.
Expand the editor with {#kb agent::ExpandMessageEditor} if you need more room.

Responses stream in with indicators showing [which tools](./tools.md) the model is using.
The sections below cover what you can do from here.

> Note that some Agent Panel features may not be available for every External Agent. Restoring threads from history, token usage display, and similar features depend on the agent integration.
> Their availability varies depending on the agent.

### Creating New Threads {#new-thread}

By default, the Agent Panel uses Zed's first-party agent.

Start a new thread with {#kb agent::NewThread}. In the Agentic layout, hover over a project and select the compose icon, or right-click the project and choose **New Thread**. In the Classic layout, use the `+` icon on the panel toolbar. You can also open the menu with {#kb agent::ToggleNewThreadMenu}.

From the "New Thread…" menu you can:

- Pick **Luma Agent**, a [native runtime](./native-runtimes.md) or an installed [ACP agent](./external-agents.md).
- Choose **New From Summary** to start a fresh Zed Agent thread seeded with a summary of the current conversation — useful for compacting long threads as you approach the context window limit.
- Choose **Terminal** to open a terminal thread directly in the Agent Panel — see [Terminal Threads](#terminal-threads) for details.

{#action agent::NewExternalAgentThread} creates a new thread with the specified External Agent id.

You can also start a new thread from the [Threads Sidebar](./parallel-agents.md#threads-sidebar), scoped to a specific project — see [Running Multiple Threads](./parallel-agents.md#running-multiple-threads).

### Managing Multiple Threads {#multiple-threads}

You can run multiple agent threads at once, each working independently with its own agent, context window, and conversation history. In Classic layout, click the history icon beside **New Thread** in the Agent Panel or press {#kb multi_workspace::ToggleWorkspaceSidebar}. The list replaces the conversation in the same panel. Select a thread to open it, or use the back arrow to return to your draft. Use the thread switcher ({#kb agents_sidebar::ToggleThreadSwitcher}) to cycle between recent threads without opening the list.

Threads you're no longer working on can be archived by hovering over them in the sidebar and clicking the archive icon, or selecting them and pressing {#kb agent::ArchiveSelectedThread}. The Thread History holds all your threads across all projects, sorted chronologically, and you can restore them at any time.

If two threads might edit the same files, you can isolate one in a new Git worktree. Use the worktree picker in the title bar to pick which worktree the agent runs in, or create a new one. See [Worktree Isolation](./parallel-agents.md#worktree-isolation) for details.

For more details on the Threads Sidebar and managing multiple projects, see [Parallel Agents](./parallel-agents.md).

### Editing Messages {#editing-messages}

Any message that you send to the model is editable.
You can click on the card that contains your message and re-submit it with an adjusted prompt and/or new pieces of context.

### Composer Predictions {#composer-predictions}

Turn on **Settings → AI → Composer Predictions → Enable Prompt Suggestions** to try this feature. It starts off because providers may charge for background requests. Reconnect Claude Code or an ACP agent after enabling the feature so the new connection can request suggestions.

After a reply, a short suggestion may appear in gray in the empty composer. Press **Tab** or **Right Arrow** to put it in the draft. Edit it and send it when you're ready. Press **Escape** to dismiss it or type your own message. Leaving the suggestion untouched never sends it or saves it as a draft.

For example, if the agent fixed a photo import bug and mentioned an untested format, you might see “Test the same file with a corrupt header.” If the task is complete, the composer can stay empty. Luma skips short or sensitive exchanges, attachments, automated queue dispatches, failed turns, and conversations waiting for approval. Editing, changing threads, or starting another turn clears the suggestion. **Suggest Less When Ignored** reduces the frequency after three dismissals. Accepting one restores the normal rate.

| Agent                                            | How Luma gets the suggestion                                                                                                    |
| ------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------- |
| Luma Agent                                       | Uses the current model for a separate text request. **Prediction Model** overrides it for predictions only.                     |
| Codex · App Server                                  | Asks a compatible App Server for an experimental sample on the last completed turn. The main thread keeps its model and effort. |
| Claude Code · SDK                                | Listens for the SDK's optional follow-up after the result. Claude controls when to generate one.                                |
| Claude Code via ACP and other ACP agents         | Offers experimental ACP support on connection. The agent can send, replace or withdraw suggestions.                             |
| OpenCode · Server and other unsupported runtimes | Uses **External Prediction Fallback** only when you turn it on and choose a prediction model.                                   |

**Where text goes.** A separate Luma request includes excerpts of your latest prompt, the reply, a short list of tool categories and outcomes, and, when available, the preceding exchange. It excludes raw tool output, files, attachments and private reasoning. The selected provider receives this text and may be different from your main agent's provider. Use a model and account you trust. Clearing the prediction model disables external fallback. The native Codex, Claude and ACP routes keep prediction inside the active provider.

**Costs.** A sample or separate model request may consume credits, API tokens or plan allowance even if you ignore it. **Session details → Usage** shows reported prediction tokens for the open view separately from the main context. Providers can omit usage and a canceled request can still incur charges. Check the provider's billing page for the actual amount. **Prediction Reasoning Effort** defaults to low where the model supports it.

Use the user settings file to disable individual agents. This example keeps Luma Agent and Codex enabled, disables Claude SDK and routes a known ACP agent without suggestions to the fallback model you choose in Settings.

```json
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

Use the exact agent ID. Built-in IDs are `Zed Agent` for Luma Agent, `luma.native.codex`, `luma.native.claude` and `luma.native.opencode`. Reconnect after changing ACP negotiation. An agent that sometimes skips suggestions keeps its native route. Luma never retries a silent native prediction on a second model.

### Queueing Messages

Messages sent while the agent is in the generating state get, by default, queued.

By default, queued messages get sent once the agent finishes generating. If you want a queued message to reach the Zed Agent sooner—interrupting it at its next step (usually between a tool call and a response) rather than waiting for it to finish—toggle "Steer" on that message. Steering is only available for the Zed Agent, since Zed can't detect turn boundaries for external agents.

You can edit or remove (an individual or all) queued messages.
You can also still interrupt the agent immediately if you want by either clicking on the stop button or by clicking the "Send Now" (double-enter) on a queued message.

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

Thread titles are auto-generated based on the content of the conversation.
But you can also edit them manually by clicking the title and typing, or regenerate them by clicking the "Regenerate Thread Title" button in the ellipsis menu in the top right of the panel.
To stop Zed Agent thread titles from being generated automatically, set `agent.auto_generate_thread_titles` to `false`. Threads then use the first line of your first message as their title.

### Following the Agent {#following-the-agent}

Follow the agent as it reads and edits files by clicking the crosshair icon at the bottom left of the panel.
Your editor will jump to each file the agent touches.

You can also hold `cmd`/`ctrl` when submitting a message to automatically follow.

### Keeping the System Awake {#prevent-idle-sleep}

While an agent thread is running, Zed asks the operating system not to idle-sleep, so long-running turns are not interrupted when you step away.
The display can still turn off and the screen can still lock; only system sleep is held back, and only while a thread is generating, not while it waits for your confirmation.

Turn this off with the `agent.prevent_idle_sleep` setting.
If the operating system rejects the request, Zed logs the reason and continues without it.

### Get Notified {#get-notified}

If you send a prompt to the Agent and then put Zed in the background, you can choose to be notified when its generation wraps up via:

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

When you paste multi-line code selections copied from a buffer, Zed automatically formats them as @-mentions with the file context.
To paste content without this automatic formatting, use {#kb agent::PasteRaw} to paste raw text directly.

### Selection as Context

Additionally, you can also select text in a buffer or terminal and add it as context by using the {#kb agent::AddSelectionToThread} keybinding, running the {#action agent::AddSelectionToThread} action, or choosing the "Selection" item in the `+` menu in the message editor.

### Images as Context

It's also possible to attach images in your prompt for providers that support vision models.
OpenAI GPT-4o and later, Anthropic Claude 3 and later, Google Gemini 1.5 and 2.0, and Bedrock vision models (Claude 3+, Amazon Nova Pro and Lite, Meta Llama 3.2 Vision, Mistral Pixtral) all support image inputs.

To add an image, you can either search in your project's folder by @-mentioning it, or drag it from your file system directly into the Agent Panel message editor.
You can also paste an image or choose **Add screenshot to Agent draft** in [Luma Browser](../browser.md). The composer waits for pasted images to load before sending. If you switch to a text-only model, remove the image or select a model with image support to continue. A filename pasted as ordinary text does not attach the file.

## Token Usage and Compaction {#token-usage}

Zed surfaces how many tokens you are consuming for your currently active thread near the profile selector in the panel's message editor.

Luma automatically compacts long threads near the configured token threshold. Eligible models can provide their own compacted context. Other configurations use a text summary. Changing models may require the original history. You can compact manually by typing `/compact` in the message editor.

If the selected model's context window is too small for automatic compaction (less than 80000 tokens), a banner appears above the message editor as you approach the token limit. Use **Start New Thread** from that banner, or choose **New From Summary** from the New Thread menu, to continue in a new thread seeded with a summary. You can also @-mention a past thread in a new one.

Configure automatic compaction with `agent.auto_compact`. See [Agent Settings](./agent-settings.md#automatic-compaction) for options.

## Changing Models {#changing-models}

After you've configured your LLM providers—either via [API access](./use-api-access.md) or through [Zed-hosted models](../account/zed-hosted-models.md)—you can switch between their models by clicking on the model selector on the message editor or by using the {#kb agent::ToggleModelSelector} keybinding.

Picking a model in the Zed Agent also saves it as `agent.default_model`, so new threads start with it. Thinking, effort, and fast mode changes are saved too when the thread is on your default model.

To change the model, profile, or thinking effort for the current thread only, pick it with {#kb menu::SecondaryConfirm} instead of `Enter`, or hold `Cmd` on macOS (`Ctrl` on Linux and Windows) while you click it. The thread is then thread-only: nothing you change in it is saved as a default, and a dot appears next to the selectors. To leave thread-only mode, click the dot and choose Reset to Defaults ({#action agent::ResetThreadToDefaults}) to go back to your defaults, or Save as Default ({#action agent::SaveThreadAsDefaults}) to make what the thread is on your new defaults.

> The same model can be offered via multiple providers - for example, Claude Sonnet 4.5 is available via Zed Pro, OpenRouter, Anthropic directly, and more.
> Make sure you've selected the correct model **_provider_** for the model you'd like to use, delineated by the logo to the left of the model in the model selector.

### Favoriting Models

You can mark specific models as favorites either through the model selector, by clicking on the star icon button that appears as you hover the model, or through your settings via the `agent.favorite_models` settings key.

Cycle through your favorites with {#kb agent::CycleFavoriteModels} without opening the model selector. This also saves the model as your default, unless the thread is thread-only.

## Using Tools and Profiles {#using-tools}

The Agent Panel supports tool calling, which enables agentic editing. Zed includes [built-in tools](./tools.md) for searching your codebase, editing files, running terminal commands, and more.

Use [Agent Profiles](./agent-profiles.md) to choose which built-in tools and MCP tools are available in a Zed Agent thread. Use [Tool Permissions](./tool-permissions.md) to control whether permission-gated tool calls are allowed, denied, or confirmed.

You can add external tools with [MCP Servers](./mcp.md).

### Model Support {#model-support}

Tool calling needs to be individually supported by each model and model provider.
Therefore, despite the presence of built-in tools, some models may not have the ability to pick them up.
You should see a "No tools" label if you select a model that falls into this case.

All [Zed-hosted models](../account/zed-hosted-models.md) support tool calling out-of-the-box.

### MCP Servers {#mcp-servers}

Similarly to the built-in tools, some models may not support all tools included in a given MCP Server.
Zed's UI will inform you about this via a warning icon that appears close to the model selector.

## Errors and Debugging {#errors-and-debugging}

If you hit an error or unusual LLM behavior, open the thread as Markdown with {#action agent::OpenActiveThreadAsMarkdown} and attach it to your GitHub issue.

You can also open threads as Markdown by clicking on the file icon button, to the right of the thumbs down button, when focused on the panel's editor.

## Feedback {#feedback}

When local feedback is enabled, you can mark a response as helpful or add a private note. Luma keeps the mark and note in the current view until the next message. This action does not upload the conversation. Sending a prompt or sharing a transcript is a separate action.
