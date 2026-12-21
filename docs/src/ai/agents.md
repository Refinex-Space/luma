---
title: AI Agents in Luma
description: Choose the built-in agent, a native runtime, an ACP agent or a terminal thread.
---

# Agents

Open **New Thread** and choose which agent should run your tools and manage context.

| Agent path                                | Runs in                                             | Uses                                                                                        | Best when                                                                              |
| ----------------------------------------- | --------------------------------------------------- | ------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------- |
| [Luma Agent](./zed-agent.md)              | [Agent Panel](./agent-panel.md) and Threads Sidebar | Luma-configured LLM providers, native tools, skills, [instructions](./instructions.md), MCP | You want Luma's native agent integration                                               |
| [Native runtimes](./native-runtimes.md)   | Agent Panel and Threads Sidebar                     | Provider authentication, tools and session history                                          | You want Codex App Server, Claude Agent SDK or OpenCode Server                         |
| [External Agents](./external-agents.md)   | Agent Panel and Threads Sidebar                     | ACP agent process and its own auth/config                                                   | You want Claude, Codex, OpenCode, Copilot, Cursor, Pi, or another ACP-integrated agent |
| [Terminal Threads](./terminal-threads.md) | Threads Sidebar and terminal                        | Native CLI/TUI auth/config                                                                  | You want the tool's command-line experience organized in Luma                          |

The agent harness manages the model loop, context, tools and permissions. Changing the model in Luma Agent keeps Luma in charge of those decisions.

## Agent Path vs. LLM Provider {#agent-path-vs-llm-provider}

| Question                                   | Start here                          |
| ------------------------------------------ | ----------------------------------- |
| Which agent or CLI should run the work?    | This page                           |
| Which model should power Luma AI features? | [LLM Providers](./llm-providers.md) |

The [Luma Agent](./zed-agent.md) uses models configured in Luma. [External Agents](./external-agents.md) and [Terminal Threads](./terminal-threads.md) may use their own model setup.

## Thread Types {#thread-types}

Threads are the units shown in the [Threads Sidebar](./parallel-agents.md#threads-sidebar). Thread types include:

- [Luma Agent](./zed-agent.md) threads
- [Native runtime](./native-runtimes.md) threads
- [External Agent](./external-agents.md) threads
- [Terminal Threads](./terminal-threads.md)

Use [Parallel Agents](./parallel-agents.md) to run and manage multiple threads at once.
