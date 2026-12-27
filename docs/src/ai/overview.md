---
title: AI in Luma
description: Start a chat or terminal session, choose a model for IDE assistance and review earlier conversations.
---

# AI in Luma

To ask an agent to work on your project, open **New Thread**. For a prompt rewrite, a summary or a commit message, configure [AI Assistance](./agent-settings.md#feature-specific-models). You can use either without setting up the other.

## Agents {#agent-paths}

- [Codex, Claude Code and OpenCode](./native-runtimes.md) run through their own runtimes. Choose **Chat** for the Agent Panel or **New terminal session** for the agent's CLI.
- [ACP agents](./external-agents.md) connect through the Agent Client Protocol. Install one from the registry or add a custom command.
- [Terminal Threads](./terminal-threads.md) also support a regular interactive shell.

Use the [Threads Sidebar](./parallel-agents.md#threads-sidebar) to switch projects and conversations. Earlier built-in conversations open as [read-only history](./zed-agent.md). You can copy them, export them or prepare a draft for a different agent.

## Model access {#model-access}

[LLM Providers](./llm-providers.md) configures independent IDE requests. A new installation has no default assistance model. Your chat keeps the account and model you select in the connected runtime. See [AI by Company](./by-company.md) to find the right setup for your provider.

## Features {#ai-features}

| Task                                                                | Where to start                                |
| ------------------------------------------------------------------- | --------------------------------------------- |
| Send a request, review changes or summarize the last exchange       | [Agent Panel](./agent-panel.md)               |
| Improve a draft and compare it with the original                    | [Enhance Prompt](./prompt-enhancer.md)        |
| Share an editor selection, a database, a server or a local web page | [IDE tools](./tools.md)                       |
| Run separate tasks in different worktrees                           | [Parallel Agents](./parallel-agents.md)       |
| Accept code completions while you type                              | [Edit Prediction](./edit-prediction.md)       |
| Draft a commit message from a diff                                  | [Git assistance](../git.md#ai-support-in-git) |

## Configuration and privacy {#configure-ai}

[AI Quick Start](./quick-start.md) covers the first connection and how to turn AI off. Review [AI Privacy](./privacy-and-security.md) and [Feedback and Training Data](./ai-improvement.md) before sharing project information.
