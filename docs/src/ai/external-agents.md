---
title: ACP agents in Luma
description: Install an Agent Client Protocol adapter or add your own command and check its connection.
---

# ACP agents

Use the [Agent Client Protocol (ACP)](https://agentclientprotocol.com) to connect an additional agent or keep using a saved adapter. Luma displays the conversation in the [Agent Panel](./agent-panel.md). The agent process controls its own sign-in, model, tools and history.

For Codex App Server, Claude Agent SDK or OpenCode 2 Server, choose the [direct connection](./native-runtimes.md). For a recognized ACP adapter of the same product, expand its **Advanced connections**. Existing ACP threads reopen with their original adapters. A separately configured connection can have the same display name and different credentials.

For a CLI or TUI, open a [Terminal Thread](./terminal-threads.md). Review the provider's terms and [request paths](./privacy-and-security.md#ai-request-paths) for data handling and charges.

## Install from the ACP Registry {#registry}

The ACP Registry is the primary way to install common ACP agents in Luma.

Open the registry with {#action zed::AcpRegistry}, or open [Agent Settings](./agent-settings.md) with {#action agent::OpenSettings}, go to the **External Agents** page, click `Add Agent`, and choose `Install from Registry`.

After installation, the agent appears in the new-thread menu in the Agent Panel and Threads Sidebar.

## Remove an External Agent {#remove-agent}

Open [Agent Settings](./agent-settings.md) with {#action agent::OpenSettings} and select **External Agents**. Click the trash icon beside the agent. Its tooltip is `Remove Registry Agent` or `Remove Custom Agent`, depending on how the agent was added.

This removes the agent's entry from `agent_servers` in your Luma settings. It does not uninstall the agent's own tools or sign you out of its provider. Downloaded packages can remain on disk after removal.

## Common Agents {#common-agents}

Common External Agents include:

- Claude
- Codex
- OpenCode
- Copilot
- Cursor
- Pi Coding Agent

This list is curated, not exhaustive. Open the ACP Registry in Luma for the current list of available agents.

For company-specific setup paths, including Claude, Codex, Gemini, OpenCode, Copilot, Cursor, Pi, and Poolside, see [AI by Company](./by-company.md).

## Claude Agent {#claude-agent}

Use Claude Agent when you want Claude running as an ACP agent in Luma.

Install Claude Agent from the [ACP Registry](#registry), then choose the Claude ACP adapter under **Advanced connections**. Claude Agent owns its own authentication and billing. An Anthropic API key configured for [IDE assistance](./agent-settings.md#feature-specific-models) does not automatically configure Claude Agent.

To choose your billing method, open a Claude Agent thread, run `/login`, and authenticate with an API key or with Claude Code where supported. Claude-specific files such as `CLAUDE.md` may be read by Claude Agent directly.

## Codex {#codex-cli}

Use Codex when you want Codex running as an ACP agent in Luma.

Install Codex from the [ACP Registry](#registry), then select its adapter under **Advanced connections** in the new-thread menu. Codex owns its own authentication and billing. An OpenAI API key configured for [IDE assistance](./agent-settings.md#feature-specific-models) does not automatically configure Codex.

Codex may support ChatGPT login, Codex API keys, OpenAI API keys, or Codex-native configuration depending on the installed version and environment. To change authentication, use the Codex thread's native login/logout flow.

## Gemini CLI {#gemini-cli}

Use Gemini CLI when you want Gemini running as an ACP agent in Luma.

Install Gemini CLI from the [ACP Registry](#registry), then start a Gemini CLI thread from the Agent Panel or Threads Sidebar. Gemini CLI owns its own authentication and may prompt you to log in with Google, Vertex AI, or another Gemini-supported flow.

Configure authentication in Gemini CLI or its connection environment. Check `GEMINI_API_KEY` or `GOOGLE_AI_API_KEY` there if you use API access. Luma does not inject the Google AI credentials saved for IDE assistance into Gemini CLI.

## OpenCode {#opencode}

Use OpenCode when you want OpenCode running as an ACP agent in Luma.

Install OpenCode from the [ACP Registry](#registry), then select its adapter under **Advanced connections**. OpenCode owns its own auth, model selection, and subscription behavior. To use OpenCode models for IDE assistance, configure [OpenCode API access](./use-api-access.md#opencode).

## Copilot {#copilot}

Use Copilot External Agents where available when you want Copilot running as an ACP agent in Luma.

Copilot agent auth is owned by the Copilot integration. To use Copilot Chat models for IDE assistance or Copilot for edit prediction, see [Use an Existing Subscription](./use-an-existing-subscription.md#github-copilot).

## Cursor {#cursor}

Use Cursor External Agents where available when you want Cursor running as an ACP agent in Luma.

Cursor subscriptions do not configure the IDE's LLM provider settings. Use Cursor's external-agent or CLI/TUI setup where available.

## Pi Coding Agent {#pi}

Use Pi Coding Agent when you want Pi running as an ACP agent in Luma.

Pi is an agent harness, not a Zed LLM subscription. Configure any provider auth, subscriptions, tools, or model choices in Pi.

## Poolside {#poolside}

Use Poolside when you want Poolside running as an ACP agent in Luma.

Install Poolside from the [ACP Registry](#registry), then start a Poolside thread from the Agent Panel or Threads Sidebar. If you haven't authenticated yet, the thread offers `Log in to Poolside`, which runs `pool login` in a terminal. Authentication and model selection are configured through Poolside, not Zed.

The upstream `pool acp setup --editor zed` command targets Zed's settings. Use the registry or open Luma's settings file for a custom connection.

To configure it manually, install the [Poolside Agent CLI](https://github.com/poolsideai/pool), make sure `pool` is on your `PATH`, then add it as a [Custom Agent](#custom-agents):

```json [settings]
{
  "agent_servers": {
    "Poolside": {
      "command": "pool",
      "args": ["acp"],
      "type": "custom"
    }
  }
}
```

See [Poolside's Zed documentation](https://docs.poolside.ai/tools/zed) for more setup details.

## Start an External Agent Thread {#start-thread}

Open the [Agent Panel](./agent-panel.md), then use the agent selector or the new-thread menu to start a thread with an installed External Agent.

You can also create keybindings for specific agents with {#action agent::NewExternalAgentThread}.

## Configuration Boundaries {#configuration-boundaries}

Each ACP process reports its own capabilities. The model list, sign-in, subscription, skills and permission modes can differ from the direct connection for the same product.

- Open [Agent Settings](./agent-settings.md#external-agents) to manage the adapter.
- Check both the agent's configuration and any [MCP servers](./mcp.md#agent-path-support) forwarded over ACP.
- Review [IDE tools](./tools.md) to see what can be shared with this session. The adapter must identify the requesting session for access.
- Check the agent's own catalog for [commands and skills](./native-runtimes.md#commands). An IDE skill file alone doesn't make the agent load it.

## Agent-Specific Auth and Config {#agent-auth-config}

When an agent offers model selection, mode, thinking effort, or a Fast Mode toggle, those controls appear in the message composer. Open **Agent Options** for the agent's other settings.

External Agents may have their own sign-in flow, API key setup, subscription behavior, environment variables, and config files.

Examples:

- Claude Agent may use Claude Code auth and Claude-native config.
- Codex may use ChatGPT login, Codex API keys, OpenAI API keys, or Codex-native config.
- Cursor subscriptions do not configure the IDE's LLM provider settings; use Cursor's agent or CLI setup where available.
- Pi Coding Agent is an agent harness. Configure provider auth in Pi.

If an External Agent supports subscription-backed behavior, configure that in the agent unless the agent's Zed integration says otherwise.

## Remote Projects {#remote-projects}

External Agents may read credentials locally, remotely, or through their own sign-in flow. Check the specific agent's setup path when using SSH, dev containers, or other remote projects.

Configure credentials for the ACP process on the host where it runs. A saved IDE provider key doesn't configure a remote agent.

## Custom Agents {#custom-agents}

Use custom agents when you are developing an ACP-compatible agent or need to run an agent that is not in the registry.

Open [Agent Settings](./agent-settings.md), go to the **External Agents** page, click `Add Agent`, and choose `Add Custom Agent`. Luma opens your settings file with an `agent_servers` entry.

```json [settings]
{
  "agent_servers": {
    "my-agent": {
      "type": "custom",
      "command": "node",
      "args": ["~/projects/agent/index.js", "--acp"],
      "env": {}
    }
  }
}
```

Registry-installed agents can also have per-agent settings under `agent_servers.<agent-id>`.

## Extension-Provided Agents {#extension-agents}

Extension-provided agents are deprecated. The [ACP Registry](#registry) is now the way to install agents, and previously installed extension agents are automatically migrated to their registry equivalents.

For details, see [Agent Server Extensions](../extensions/agent-servers.md).

## Importing Threads {#importing-threads}

Luma can import existing threads from configured External Agents so they appear in your [Thread History](./agent-panel.md#multiple-threads) alongside the rest of your threads.

Open the Threads Sidebar with {#kb multi_workspace::ToggleWorkspaceSidebar}, then open Thread History by clicking the sidebar clock icon or running {#action agents_sidebar::ToggleThreadHistory} from the Command Palette. Click **Import Threads**, choose the agents you want to import from, then click **Import Threads** again.

Luma connects to each selected agent over ACP and adds sessions that are not already in your history. Imported threads are archived entries; open one to restore it and continue where you left off.

Only configured External Agents appear in the import dialog. Sessions without an associated working directory are skipped, and re-importing is safe because threads already in your history are skipped.

When Codex reports a model mismatch while loading an idle thread, Luma checks whether that session still offers its original model. If it does, Luma asks Codex to restore it for that thread only. If Codex cannot confirm the change, the warning stays visible. Your default model for new threads stays the same.

### Close an imported thread

To resume the thread in another app, open **… → Close Thread** in the Agent Panel or right-click the open thread in the sidebar and choose **Close Thread**. Luma keeps it in history. Finish or stop any running work first and save unsent text elsewhere. Some agents, including Codex, can stop background terminals when closing the session. If the agent cannot close sessions individually, you may need to close its other threads as well.

### 关闭导入的会话

要在其他应用接着使用会话，点击智能体面板右上角的 **… → 关闭会话**，或在侧栏右键点击已打开的会话，选择 **关闭会话**。历史记录会保留。请先结束进行中的任务并另存未发送的内容。Codex 等智能体可能会停止此会话的后台终端。如果智能体不支持单独关闭会话，可能还需要关闭它的其他会话。

## MCP {#mcp}

Luma-configured [MCP servers](./mcp.md) may be forwarded to External Agents over ACP. External Agents may also read their own native MCP configuration.

If an MCP tool does not appear in an External Agent, check both Luma's MCP server configuration and the agent's native MCP configuration.

## Debugging {#debugging-agents}

Use {#action dev::OpenAcpLogs} from the Command Palette to inspect messages between Zed and an External Agent.

Include ACP logs when reporting issues with External Agents.
