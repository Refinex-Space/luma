---
title: Native agent runtimes in Luma
description: Run Codex, Claude Code or OpenCode in a local project and hand off work between agents.
---

# Native agent runtimes

Open one trusted local folder. In the Agent Panel or Threads Sidebar, choose **New Thread**, select an agent, then choose **Chat** or **New terminal session**. Chat uses the message editor. A new terminal session starts the agent's CLI in the project folder and has its own history.

| Agent                                     | Chat                                               | Terminal                                                                      |
| ----------------------------------------- | -------------------------------------------------- | ----------------------------------------------------------------------------- |
| Codex                                     | Codex App Server with ChatGPT or a managed API key | `codex`                                                                       |
| Claude Code                               | Claude Agent SDK with Anthropic API access         | `claude` with the CLI's own sign-in                                           |
| OpenCode                                  | OpenCode 2 Server with your OpenCode provider      | `opencode`                                                                    |
| [Additional agents](./external-agents.md) | An installed ACP connection                        | Use a separately configured CLI in a [terminal thread](./terminal-threads.md) |

For a known ACP connection to the same product, expand the agent's menu and check **Advanced connections**. Custom connections retain their own identities. Older built-in conversations open as [read-only history](./zed-agent.md). You can edit a local draft before signing in. Connecting does not submit the draft.

A project with several root folders, a shared project or a remote connection can't start these local runtimes. Open each folder or worktree as a separate project to run them side by side. Review the project's configuration before granting trust. Native tools, plugins and hooks may run code with your local permissions.

In the Settings Editor, open **AI → Agent Connections**. Choose **Test Connection** to check the installed runtime and its model catalog without sending a prompt. The connection still uses the runtime's configured identity. In a chat, open **Session details → Tools** for version, capabilities, IDE access and runtime settings.

## Compose and review a request {#composer}

Use **+** or type `@` to add context. Turn on **Editor context** to share the selected text or a short excerpt around the cursor. Expand the file row to check the recipient, range, saved or unsaved version and size. Pin the snapshot, send only the path or remove it. A queued message keeps its snapshot. If a file becomes restricted, review the attachment before retrying.

Choose the model name to search the catalog. Reasoning, response speed and variants appear when the connected agent offers them. **Usage** distinguishes the context window from account limits. Use **Changes** to inspect the last command and review changes. A successful exit code describes that command alone.

## Codex with ChatGPT or API access {#codex}

1. Install [Codex CLI](https://developers.openai.com/codex/cli/) and check that Luma can find `codex` on `PATH`. This path uses the installed executable. The ACP adapter can have its own bundled version.
2. Choose **Codex → Chat**. The session uses the identity managed by Codex CLI. If prompted, sign in with ChatGPT in a browser, use a device code where supported, or check the API key already configured in Codex CLI. Signing in or out affects other clients sharing the same Codex home. Confirm the change before continuing.
3. Check the model and reasoning effort. Select a speed from the model catalog. You can inherit the current setting, choose standard speed, reset the session override or select an offered tier. On compatible versions, choose an override for the next turn only. Check **Usage** for the latest server confirmation and ChatGPT quota windows. Faster tiers can cost more.
4. Use the permission menu beside the attachment button. New, resumed and forked Codex sessions start in **Read-only** mode. Wait for the current turn and queue to finish before changing permissions.

| Mode             | What Codex can do                                                                                                                |
| ---------------- | -------------------------------------------------------------------------------------------------------------------------------- |
| Read-only        | Read files and request approval for changes or network access.                                                                   |
| Ask for approval | Edit the workspace and ask you before writing elsewhere or going online.                                                         |
| Approve for me   | Edit the workspace and route approval requests to the Codex reviewer for risk assessment.                                        |
| Full access      | Run commands, change files outside the workspace and access the network. You must confirm the warning before enabling this mode. |

Availability depends on the installed server and managed policies. A change applies to new turns in this session. Select **Read-only** to return to the initial policy. Claude Code has a separate permission menu. OpenCode shows who manages its permissions. Review their individual approval requests in the conversation.

When you reopen or fork a Codex thread, Luma restores the model and reasoning effort saved by Codex if the current model catalog supports them. If either value is unavailable, check the notice and the selections in the composer before sending. Permission changes apply only to the open session.

If Codex rejects a request before starting the turn, the conversation stays open. Check your model, reasoning effort and permissions, then retry. If the connection drops, reopen the thread and check what ran before resending.

Use **AI Assistance** to configure separate [model providers](./llm-providers.md) for IDE features. Codex uses its own sign-in and bills API usage separately.

Open **Session details → Context → Session actions** on a compatible App Server to browse history, preview the last turn, manage threads, inspect MCP servers and plugins or start a read-only review. History operations require a verified ChatGPT account, project and provider. API key sessions cannot prove ownership of saved threads. Removing the last turn from a paginated history leaves files on disk unchanged. Reopen the session to load the updated history. Saved goals start paused.

Use `/plan` followed by a request on a compatible session to plan the next turn. When the experimental **IDE project overview** tool is available, Codex can request the indexed file count. Each read needs your approval. Choose **Revoke access** under **Tools** to withdraw outstanding reads and block further requests in this session. **Ask again** only enables new requests. Reopening a thread never restores a previous approval.

A final answer can appear before Codex finishes a hook or starts a follow-up step. **Finalizing** means the answer has arrived and the turn is still open. **Reconnecting** means Codex is retrying its connection. You can queue another message or select **Interrupt turn**. Luma waits for the native result before starting another turn.

## Claude Code {#claude}

Start Luma with `ANTHROPIC_API_KEY` available in its environment. Keep the value out of project files and terminal history. Choose **Claude Code → Chat**. If you have a personal subscription, choose **New terminal session** to use your Claude CLI login. The first connection uses Luma's managed Node and npm setup to install the pinned [Claude Agent SDK](https://code.claude.com/docs/en/agent-sdk/overview). The SDK runs its own Claude Code process. This integration requires an API key and does not offer Claude subscription sign-in.

Open **Settings → AI → Agent Connections → Claude Code → SDK configuration**. **Isolated** is the default. **Dedicated user settings** lets new connections load the rules, skills, plugins, hooks, MCP servers and subagents configured for this API profile. Hooks and plugins can execute commands. Enable this option only for configuration you trust. Project and local settings stay excluded. The user setting is `agent.claude_sdk_user_config`.

Each API key gets a separate folder under `external_agents/native/claude-config` in Luma’s application data. Changing keys starts a new profile. Earlier histories without verified ownership stay in their original folders. To resume or fork a chat, use the original profile and project folder.

Pick a model and an available effort or speed in the composer. The permission menu applies to the next turn. Review a rejected choice before resending. **Session details → Usage** separates the latest main loop from cumulative model usage, cache counts and reported cost. Rate notifications describe observed limits. They cannot tell you how much personal subscription usage remains.

Claude can request **IDE project overview** through its SDK MCP connection. Each approved overview request returns only the indexed file count. [Editor tools](#editor-tools) and [shared resources](#resources) require separate shares. An SDK approval alone grants no IDE access. Choose **Revoke access** under **Tools** to withdraw pending requests and end sharing.

On macOS or Linux with a compatible `/usr/bin/nc` and a CLI that supports `--mcp-config` and `--session-id`, choose **New terminal with IDE pairing** to pair a fresh terminal session. Confirm each read separately. Choose **Revoke pairing** or close the terminal to end the connection. A regular **New terminal session** starts the CLI without pairing.

## OpenCode {#opencode}

Check `opencode --version` and configure a working provider in OpenCode. Choose **OpenCode → Chat**. This build pairs OpenCode 2.4.4, 2.6.4 and 2.6.7 with the same version of the [official client](https://opencode.ai/docs/build/client/). Each chat runs a private server in the selected project. If the version is unavailable, install a supported CLI, use a compatible ACP agent or start a [terminal thread](./terminal-threads.md).

Use the model menu to choose an Agent and an enabled model from a provider. **Variant** lists the provider’s names. **Model default** clears the override. A separately listed variant named `default` is an explicit choice. **Response speed** appears when OpenCode links different speeds to the same base model from that provider. Changing speed can change the model and its cost. Wait for the turn to end before changing the selection. If OpenCode cannot confirm it, check the draft and the last reported values before sending again.

**Session details → Usage** shows reported step tokens, cache counts, cost and the context limit when available. The Go windows and Console budgets describe the OpenCode workspace. Third-party subscription limits are outside this view. Missing data appears as unavailable.

A queued message is still waiting for delivery. If the connection drops, Luma checks the inbox, history, running session and pending requests before continuing. Review the current request if an approval reappears. When delivery remains uncertain, inspect the original session before retrying a command or edit.

The IDE project overview shares the indexed file count after your approval. Revoke access under **Tools** to block new calls and withdraw pending ones. The MCP connection can stay listed after revocation.

Choose **New terminal session** to use the CLI separately. On compatible macOS or Linux systems, **New terminal with IDE pairing** starts a private OpenCode instance with a fresh session ID. Match the short pairing label before approving a read. Choose **Revoke pairing** to close the tool connection. If the environment already supplies `OPENCODE_CONFIG_CONTENT`, use an unpaired terminal to keep that configuration.

## Images in history

Select an image in a message or tool result to open it. Use **+** and **−** to zoom, drag to pan, **0** to fit, and **Escape** to close.

In a trusted local project, Luma automatically previews public HTTPS image links in new assistant replies. The website receives a request and can see your IP address. To load these images only when you choose, turn off **Auto-Load Reply Images** under **Settings → AI → Agent Configuration** or set `agent.auto_load_images` to `false`.

Luma can preview images through your configured HTTPS proxy. If Luma cannot confirm the proxy route, or the site is on your proxy bypass list, choose **Load image**. Links in older messages and links with query parameters also require a click. If the site returns a page instead of a picture, or the link returns HTTP 404, open the separate source link or request another image. Choose **Retry** after a temporary connection failure.

When Codex inspects an image, expand **Activity** to see the inspection. Viewing a file in a tool does not attach the file to the reply.

Luma restores supported inline images from the native history. The runtime might omit the original bytes, retain only a local path or file ID, or return a file that exceeds the preview limits. Luma shows an explanation in those cases. Reopening a thread never authorizes fetching an arbitrary file from your computer.

## Commands and skills {#commands}

Type `/` to see the commands the connected runtime reported. Codex and OpenCode supply their skill catalogs. Claude supplies the SDK's supported commands. If a name appears twice, choose the source you intend to run. The provider loads and executes the skill. Reopen the thread after changing the provider's skill configuration.

In Codex, send `/compact` on its own after the current turn finishes. Wait for the compaction entry before continuing. Claude can expose its own `/compact` command. In OpenCode, choose the session compaction action from the slash menu. If a command and a skill share a name, choose the entry with the explicit `command:` or `skill:` prefix.

## Steer a running agent {#steering}

Queue a message during a response and choose **Steer now**. You can still answer questions, review permissions or stop the agent while the message is waiting. The runtime controls when it reads the new input.

| Runtime     | When Luma removes the message from the queue                                                      |
| ----------- | ------------------------------------------------------------------------------------------------- |
| Codex       | App Server confirms the targeted turn.                                                            |
| Claude Code | Claude reports that it started or consumed the matching message. A running tool may finish first. |
| OpenCode    | OpenCode accepts the request and confirms delivery of that inbox item.                            |

If you see **Delivery unconfirmed**, check the thread before sending again. **Stop** interrupts the current work. If Claude still has an unread message, Luma closes that query to prevent the SDK from starting the queued message after the interruption. Reconnect to the original thread to continue.

## Answer a question or review a tool {#questions}

The sidebar shows **Needs input** when the agent has a question. Review the choices, select one or more options, or enter a custom answer when offered. Required choices with no default start unselected. Submit only information you want to send to that provider. The provider may use it in the next model request and retain it in its own history.

- **Codex** preserves option descriptions and allows a custom answer when the question permits it. Network approvals show the protocol and host. If a proposed patch changes while you review it, check the replacement request before deciding.
- **Claude Code** can ask several questions in one card. The SDK receives each answer under the original question text. Supported MCP servers can request typed form values. A resume dialog may offer to compact the session or keep the full history.
- **OpenCode** supports text, single and multiple choices, numbers, integers and checkboxes. Conditional fields can appear in a later step. Declining or cancelling discards the partial answers.

A separate **Needs approval** prompt controls tool execution. Answering a question never grants that permission. When both are pending, the sidebar shows the approval first. If the provider withdraws a question, the card can no longer submit a reply.

Keep passwords, private keys and one-time codes out of the conversation. Luma rejects unsupported or explicitly sensitive forms. Use the provider's own trusted client for authentication, external URL prompts and dialogs that have no supported renderer. OpenCode global forms are outside an individual session.

## Other agents and IDE access {#acp-ide-tools}

Choose an installed agent from **New Thread**. For a second connection to Codex, Claude Code or OpenCode, check **Advanced connections** or **Custom connections**. A shared name does not link two connections' sign-ins or history.

In **Settings → AI → External Agents**, choose **Test Connection** to check the protocol version, history and transport capabilities. The check does not create a thread or call a model. The agent supplies the available models, speed and other options. If a change fails or times out, select again or choose **Use current settings**. Your draft stays in the editor.

In a trusted local folder, open **Session details → Tools**. An agent that discovers **IDE project overview** can ask for the indexed file count. Each read needs your approval. Discovery alone grants no access. The connection must identify the requesting session. If the agent omits that information or cannot connect, preview and attach the context yourself. **Revoke access** withdraws pending requests. **Ask again** lets the agent request a new approval.

On supported macOS and Linux installations, **New terminal with IDE pairing** starts a separate Codex, Claude Code or OpenCode process. Check the project and pairing label before approving a read. Codex pairs with the first verified root thread, OpenCode with the new session, and Claude with the paired CLI process. Revoke the pairing before switching accounts. A regular shell and a new unpaired terminal have no access through this channel.

## Review an editor change in Chat {#editor-tools}

1. Select up to 8 KiB in one open file in a trusted local project with a single working folder. Wait for the current turn to finish.
2. Open **Session details → Tools → Editor tools**. Choose **Share read-only** for questions or **Review edits** to allow proposed changes. Check the file and position. The selection can include unsaved text.
3. Ask the agent to use `luma_code_v1` to find a definition, inspect diagnostics or propose an edit. Check the recipient and preview before choosing **Allow once** or **Deny**. A provider may also require its own permission.
4. Open **Editor tools** to jump to a result, add the latest result to your draft or open the Git diff. Review each file and save the changes you want to keep. **Undo IDE edit** is available while Luma can still identify the exact editor transactions.

If the document changes during review, compare your current text with the proposal and share the new selection. An unavailable index means the IDE cannot answer yet. Diagnostics reflect the latest published results and may lag your edits.

**Allow task requests** is separate. It requires a runtime with verified unrestricted execution. In Codex Chat, review the implications of **Full access** before enabling it. Maven and TypeScript tasks run local project code against saved files. Review the program, arguments and working directory each time. On other connections, run the test yourself from the workspace and attach only the result you want to share.

Choose **Stop sharing** to withdraw the selection. A new, forked or reopened session needs a new selection. Stopping sharing leaves existing changes and previously delivered messages in place. Terminal pairing covers the project overview only.

## Share a resource with one chat {#resources}

Open **Session details → Tools → Shared resources**. The list shows the current chat's grants, their remaining time and recent operations. A new grant lasts up to 30 minutes. Use **Stop sharing** to revoke one resource. **Revoke access** ends the connection's IDE access, including the editor selection.

- In [Database](../database.md#agent), select a source and choose metadata or data access. Review every proposed change.
- In [Servers](../servers.md), share a connected account. Review the complete command or upload list in Luma.
- In [Browser](../browser.md#sharing), share one local page or approve an isolated preview. Review captures before attaching them.

The agent can list only what you have shared with that chat. Read-only and plan modes restrict changes. Codex also requires full access for remote commands, uploads, database changes and browser interactions that can change the page. The provider may require its own confirmation. If a connection drops during an operation, inspect the target before retrying.

## Work across agents {#handoff}

- In the thread menu choose **Create handoff draft**, then select a project and agent. Check the recipient and folder in the draft header. Edit or remove text before connecting. Send only when you are ready. The draft includes up to about 16 KiB of the latest user message and visible assistant reply. It excludes tool output, reasoning, attachments, pending permissions and unsent input. Restored input that combines text with attachments is omitted. Add any missing instructions before you send.
- Choose **Fork Thread** where available. Check the fork point and folder. The same agent creates the branch. Reopen a saved thread from the sidebar to load its provider history. Moving or deleting that history can prevent recovery. Closing the thread ends the local runtime without signing you out.
- After a disconnect, reconnect to the original provider, project and thread. The reconnect view keeps the draft and queued messages in memory until you leave it. Check any unconfirmed item against the provider history before retrying. Luma never automatically retries an interrupted tool call. Review the project before restoring lost trust.

[Runtime internals](../development/agent-runtimes.md) describes the protocol boundaries and offline checks.
