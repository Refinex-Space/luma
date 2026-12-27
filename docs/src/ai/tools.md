---
title: IDE tools in Luma
description: Share a selection or resource with a chat and review requests from the connected runtime.
---

# IDE tools

Open **Session details → Tools** in a connected chat. Check the project and recipient before sharing. For IDE access, use a trusted local project with one worktree and no active collaboration. Availability depends on the connection.

The agent supplies its own tools. The IDE exposes specific operations to compatible sessions. A listed tool still needs access to its target. A [model configured for IDE assistance](./agent-settings.md#feature-specific-models) cannot run these operations.

## Project and editor access {#read-search-tools}

The **IDE project overview** reports the indexed file count after you approve a read. It doesn't send file contents.

For code questions, select text in the editor and choose **Editor tools → Share read-only**. The selection can include unsaved changes. Review the file and position before approving a request. The `luma_code_v1` tool can use supported IDE services such as symbol lookup and diagnostics. See [Review an editor change in Chat](./native-runtimes.md#editor-tools).

### Java context {#java_context}

Use {#action agent::ShowJavaContext} to inspect Java symbols, Maven dependencies, Spring beans, HTTP routes, configuration bindings and persistence mappings. Check the sources, confidence and coverage gaps. Attach a reviewed record to an editable draft or use a separately approved connection for `java_context`. See [Java project context](../languages/java.md#java-agent-context).

### Diagnostics {#diagnostics}

Check the file version and language server status before relying on a result. Refresh diagnostics after changing the code. If the runtime cannot use the IDE tool, select the relevant result and add it to a draft.

## Changes and tasks {#edit-tools}

Choose **Review edits** to let the agent propose editor changes. Review the diff and decide whether to apply it. A changed file can invalidate a proposal. Share the updated selection before requesting another edit.

Only Codex Chat with **Full access** can request IDE builds and tests. This mode also lets Codex run its own commands outside the project. Enable **Allow task requests** separately and review the executable, arguments and folder for each request. Other agents can run their own tools under their [permission and sandbox policies](./sandboxing.md).

## Shared resources {#shared-resources}

Choose **Session details → Tools → Shared resources**. The `luma_resources_v1` tool uses grants for the current chat. A grant lasts up to 30 minutes.

| Resource                         | What to check                                                                                     |
| -------------------------------- | ------------------------------------------------------------------------------------------------- |
| [Database](../database.md#agent) | Select the source and choose metadata or data access. Review proposed changes separately.         |
| [SSH](../servers.md)             | Name a host for scoped diagnostics or share a live connection. Review each command or upload.      |
| [Browser](../browser.md#sharing) | Share one loopback page or approve an isolated preview. Review screenshots before attaching them. |

Use **Stop sharing** to revoke a resource or **Revoke access** to end the session's IDE access. Earlier disclosures and completed changes remain. New, forked and reopened sessions require fresh references. A valid project SSH authorization can issue one after you name the host in the new chat.

## Other tools {#other-tools}

- [Terminal pairing](./native-runtimes.md#acp-ide-tools) covers only the project overview. A regular shell has no pairing.
- [Skills](./skills.md), web search, file operations and delegation depend on the runtime. The former built-in tools don't run in a new chat.
- For additional integrations, check [MCP servers](./mcp.md) and [Tool Permissions](./tool-permissions.md).
