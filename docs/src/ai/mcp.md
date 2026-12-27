---
title: Model Context Protocol (MCP) in Zed
description: Install and configure MCP servers in Zed to extend your AI agent with external tools, data sources, and integrations.
---

# Model Context Protocol

Zed uses the [Model Context Protocol](https://modelcontextprotocol.io/) to interact with context servers.

> The Model Context Protocol (MCP) is an open protocol for connecting LLM applications to external tools and data sources through a standard interface.

## Supported Features

Luma supports MCP's [Tools](https://modelcontextprotocol.io/specification/2025-11-25/server/tools) and [Prompts](https://modelcontextprotocol.io/specification/2025-11-25/server/prompts) features.

Luma also handles the `notifications/tools/list_changed` notification from MCP servers. When a server adds, removes, or modifies its available tools at runtime, Luma automatically reloads the tool list without requiring a server restart.

## Agent Path Support {#agent-path-support}

| Agent path                                              | MCP behavior                                                                                       |
| ------------------------------------------------------- | -------------------------------------------------------------------------------------------------- |
| [Codex, Claude Code and OpenCode](./native-runtimes.md) | Check the runtime's own MCP configuration. Luma offers a separate connection for scoped IDE tools. |
| [ACP agents](./external-agents.md)                      | Luma can forward compatible servers over ACP. The agent may also load its own configuration.       |
| [Terminal Threads](./terminal-threads.md)               | The CLI reads its own MCP configuration. Explicit IDE pairing supports the project overview only.  |

## Installing MCP Servers

### As Extensions

One of the ways you can use MCP servers in Zed is by exposing them as an extension.
Check out the [MCP Server Extensions](../extensions/mcp-extensions.md) page to learn how to create your own.

Many MCP servers are available as extensions. Find them via:

1. [the Zed website](https://zed.dev/extensions?filter=context-servers)
2. in the app, open the Command Palette and run the {#action zed::Extensions} action
3. in the app, open **Settings → AI → MCP Servers**, click `Add Server`, and choose `Install from Extensions`

Popular servers available as an extension include:

- [Context7](https://zed.dev/extensions/mcp-server-context7)
- [GitHub](https://zed.dev/extensions/mcp-server-github)
- [Puppeteer](https://zed.dev/extensions/mcp-server-puppeteer)
- [Gem](https://zed.dev/extensions/gem)
- [Brave Search](https://zed.dev/extensions/mcp-server-brave-search)
- [Prisma](https://github.com/aqrln/prisma-mcp-zed)
- [Framelink Figma](https://zed.dev/extensions/mcp-server-figma)
- [Resend](https://zed.dev/extensions/mcp-server-resend)

### As Custom Servers

Creating an extension is not the only way to use MCP servers in Zed.
You can connect both local and remote MCP servers from **[Settings → AI → MCP Servers](./agent-settings.md)** (also accessible via the {#action agent::OpenSettings} action, then selecting `MCP Servers`). Click `Add Server` in the page header, then choose `Add Local Server` or `Add Remote Server`. Your specified configuration will create entries in your settings file (which you can open with {#action zed::OpenSettingsFile}) similar to the ones below:

```json [settings]
{
  "context_servers": {
    "local-mcp-server": {
      "command": "some-command",
      "args": ["arg-1", "arg-2"],
      "env": {}
    },
    "remote-mcp-server": {
      "url": "https://example.com/mcp",
      "headers": { "Authorization": "Bearer <token>" }
    },
    "remote-mcp-server-with-oauth": {
      "url": "https://mcp.example.com/mcp"
    }
  }
}
```

> Note: When a remote MCP server has no configured `"Authorization"` header, Zed will prompt you to authenticate yourself against the MCP server using the standard MCP OAuth flow.

## Using MCP Servers

### Configuration Check

Most MCP servers require configuration after installation.

In the case of an extension, after installing it, Zed will pop up a modal displaying what is required for you to properly set it up.
For example, the GitHub MCP extension requires you to add a [Personal Access Token](https://docs.github.com/en/authentication/keeping-your-account-and-data-secure/managing-your-personal-access-tokens).

In the case of custom servers, make sure you check the provider documentation to determine what type of command, arguments, and environment variables need to be added to the JSON.

To check if your MCP server is properly configured, open **Settings → AI → MCP Servers** and watch the indicator dot next to its name.
If it's running correctly, the indicator will be green and its tooltip will say "Server is active".
If not, other colors and tooltip messages will indicate what is happening.

### Agent Panel Usage

Check which tools the connected agent reports. A green server indicator in the Settings Editor shows the IDE's connection status. To check a chat, open **Session details → Tools** and look for the intended server or operation.

If you configured a server twice, check both the agent's configuration and the servers forwarded by Luma. Keep one source for each integration where possible. Reconnect after changing your configuration.

### Tool permissions

Check the requesting agent, tool name and target before granting access. The runtime and server can impose their own approvals. The [IDE tool rules](./tool-permissions.md) apply to Luma's shared operations. They don't grant a third-party server access to your agent.

### External agents

[ACP connections](./external-agents.md#configuration-boundaries) can differ in the server transports they accept. A server that works directly in Luma may be unavailable through an adapter. Check the active runtime's capabilities and whether it already loads that server.

### Error Handling

When an MCP server encounters an error while processing a tool call, the agent receives the error message directly and the operation fails.
Common error scenarios include:

- Invalid parameters passed to the tool
- Server-side failures (database connection issues, rate limits)
- Unsupported operations or missing resources

The error message from the context server will be shown in the agent's response, allowing you to diagnose and correct the issue.
Check the context server's logs or documentation for details about specific error codes.
