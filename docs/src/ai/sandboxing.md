---
title: Runtime sandbox and approval settings in Luma
description: Check the active runtime's permissions, review escalation requests and revoke IDE access.
---

# Runtime sandbox and approvals

Before sending a task that runs commands, check the agent, project and permission mode in the composer. The connected runtime decides which operations its sandbox permits. Luma separately checks access to [shared IDE tools](./tools.md).

## Which restrictions apply? {#sandboxed-tools}

| Connection                                 | Where to check                                                                                              |
| ------------------------------------------ | ----------------------------------------------------------------------------------------------------------- |
| [Codex](./native-runtimes.md#codex)        | Review the session's access mode and any managed policy. Full access permits operations beyond the project. |
| [Claude Code](./native-runtimes.md#claude) | Check the permission mode and SDK configuration for this chat.                                              |
| [OpenCode](./native-runtimes.md#opencode)  | Review the selected agent and its permissions.                                                              |
| [Other ACP agents](./external-agents.md)   | Check the capabilities and settings reported by your adapter.                                               |
| [Terminal](./terminal-threads.md)          | Check the CLI and shell configuration on the machine where the process runs.                                |

## Before running a task {#requirements}

Check [project trust](../worktree-trust.md) before enabling tools. Inspect project configuration, hooks and scripts before authorizing them. A worktree separates files for concurrent work. It doesn't isolate your credentials, network or operating system.

## Approval prompts {#approval-prompts}

Read the command, target host and paths in the current request. Check both a displayed path and its resolved destination when shown. If a domain or path contains visually similar or invisible characters, inspect the warning before proceeding.

Prefer a one-time approval for a specific target when available. If the command, account or destination is unexpected, deny the request and check the project. A reply to a question grants no tool access.

## Saved permissions after an upgrade {#persistent-sandbox-permissions}

Old built-in sandbox exceptions for network hosts, writable folders and unrestricted execution don't grant access to new sessions. The `agent.sandbox_permissions.warn_confusable_unicode` warning remains enabled by default.

To narrow access, select a more restrictive mode offered by your runtime and stop sharing IDE resources you no longer need. [Tool Permissions](./tool-permissions.md) can block IDE operations. It cannot restrict an independent shell or replace the runtime's sandbox.

## After an interruption {#choosing-what-to-approve}

Check the working tree, remote host or database before retrying an operation. A lost connection doesn't establish whether the command ran. Revoking a grant blocks further access through that share and leaves completed changes in place.
