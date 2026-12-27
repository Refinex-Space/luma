---
title: AI Quick Start in Luma
description: Choose an agent, prepare a local draft and configure optional models for IDE features.
---

# AI Quick Start

Open a project and run {#action agent::NewThread} in the command palette. You can write a local draft before an agent is ready. Connecting or signing in leaves the draft unsent.

## Start a chat {#zed-agent}

1. Open **New Thread** and choose **Codex**, **Claude Code**, **OpenCode** or an installed [ACP agent](./external-agents.md).
2. Choose **Chat**. Follow the actions shown for installation, sign-in, version compatibility or project access. The [three direct connections](./native-runtimes.md) require a trusted, unshared local project with one root.
3. Check the account, model and permission mode. Add context with `@` or **+**. Review the draft and send it.

If your previous default was the built-in agent, choose a replacement. A suggested agent still needs your selection. You can open [previous sessions](./zed-agent.md) without signing in.

### Configure the connection {#configure-zed-agent}

Under **Settings → AI**, open **Agent Connections** for the direct runtimes or **External Agents** to install an ACP adapter. A known adapter for the same product can appear under **Advanced connections**. Choose the same connection when reopening its threads.

For resource access, read [IDE tools](./tools.md) and [Tool Permissions](./tool-permissions.md). Your runtime can also load its own [skills](./skills.md), [instructions](./instructions.md) and [MCP servers](./mcp.md).

## Use a command-line agent {#agent-cli}

Choose **New terminal session** under the desired agent to start its CLI in the project folder. For an ordinary shell, choose **Terminal**. See [Terminal Threads](./terminal-threads.md) for configuration and restoration.

## Choose models for IDE assistance {#model-access}

1. Open {#action agent::OpenSettings}. In **AI Assistance**, configure [LLM Providers](./llm-providers.md).
2. Select a model for [the feature you want](./agent-settings.md#feature-specific-models). For example, choose **Prompt Enhancement Model** to rewrite a draft. To generate a Git message, select **Git Commit Message Model** or an **IDE Assistance Model**.
3. Review the recipient before requesting a rewrite, summary or commit message. The provider may charge for each request.

You can leave all these models unset and still use Chat, Terminal and the IDE tools available to your agent. [AI by Company](./by-company.md) lists provider and account options.

## Change AI settings {#ai-settings}

Use {#action agent::OpenSettings} for the [AI pages](./agent-settings.md), {#action zed::OpenSettings} for the Settings Editor or {#action zed::OpenSettingsFile} for JSON. See [All Settings](../reference/all-settings.md).

## Choose a feature {#features}

- [Agent Panel](./agent-panel.md) for context, messages and change review
- [Parallel Agents](./parallel-agents.md) for multiple threads and worktrees
- [Edit Prediction](./edit-prediction.md) for code completions
- [Git assistance](../git.md#ai-support-in-git) for commit messages and pull request drafts

## Privacy and billing {#learn-more}

Check [AI Privacy](./privacy-and-security.md) and [Feedback and Training Data](./ai-improvement.md). For Zed-hosted services, see [Plans & Pricing](../account/plans-and-pricing.md), [Zed-Hosted Models](../account/zed-hosted-models.md) and [Billing](../account/billing.md). Other agents and providers use their own accounts.

## Turn AI off {#turn-ai-off}

Open {#action zed::OpenSettings}, search for **Disable AI** and enable it. This disables AI features including the Threads Sidebar, Agent Panel and Edit Prediction.

The corresponding setting is available in `settings.json`.

```json [settings]
{
  "disable_ai": true
}
```
