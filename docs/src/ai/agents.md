---
title: Agents in Luma
description: Choose a chat runtime, an ACP connection or a terminal session for your project.
---

# Agents

Open **New Thread** and choose the agent that should receive your request. New chats start in **Chat**. Choose **New terminal session** to use the agent's command line in the project folder.

| Agent                                      | Chat connection             | Terminal command                            |
| ------------------------------------------ | --------------------------- | ------------------------------------------- |
| [Codex](./native-runtimes.md#codex)        | Codex App Server            | `codex`                                     |
| [Claude Code](./native-runtimes.md#claude) | Claude Agent SDK            | `claude`                                    |
| [OpenCode](./native-runtimes.md#opencode)  | OpenCode 2 Server           | `opencode`                                  |
| [Other agents](./external-agents.md)       | Agent Client Protocol (ACP) | Use the agent's CLI separately if available |

A known ACP adapter for the same product appears under **Advanced connections**. A custom connection keeps its identity even if its name matches another agent. Reopen existing threads with their original connection.

## Agent or model provider? {#agent-path-vs-llm-provider}

The agent runs the conversation, chooses tools and maintains the history it supports. Each connection has its own model options and sign-in. You can use an agent without configuring an IDE model.

For a [Git commit message](../git.md#ai-support-in-git), a [prompt rewrite](./prompt-enhancer.md) or a [context summary](./agent-panel.md#token-usage), choose a model under [AI Assistance](./agent-settings.md#feature-specific-models). These requests run separately from the agent.

## Thread types {#thread-types}

The [Threads Sidebar](./parallel-agents.md#threads-sidebar) groups chats and [terminal sessions](./terminal-threads.md) by project. A new terminal session starts separately. To pass selected text to another agent, create a [handoff draft](./native-runtimes.md#handoff) and review it before sending.

Previous built-in conversations appear in [read-only history](./zed-agent.md). No agent receives their contents automatically.
