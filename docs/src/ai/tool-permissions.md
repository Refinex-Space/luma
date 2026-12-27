---
title: IDE Tool Permissions in Luma
description: Set limits for browser, database, SSH and Java operations and test rules against example input.
---

# Tool Permissions

Open **Settings → AI → Tool Permissions**. Choose a tool to see its default and test a pattern against sample input. These settings limit [shared IDE tools](./tools.md). The connected agent controls its own tools and [sandbox](./sandboxing.md).

A rule cannot share a resource, authorize a different session or skip a required change review. To withdraw a share, open **Session details → Tools** and select **Stop sharing**.

## Supported tools {#supported-tools}

| Key            | What the rules check                                                  |
| -------------- | --------------------------------------------------------------------- |
| `browser`      | A browser action such as `snapshot`, or `open` followed by the origin |
| `database`     | Operation and data source identifier                                  |
| `ssh`          | Server operation, paths, commands and parsed subcommands              |
| `terminal`     | Command restrictions that also apply to shared SSH commands           |
| `java_context` | Operation and worktree path, including discovered targets             |

For example, a [Java context](../languages/java.md#java-agent-context) request can match `references orders/src/Service.java`. Luma checks returned sources and related locations before releasing the page. A denied target blocks the response. A project-wide query can also require access to the worktree root.

## Configuration {#configuration}

Use **Test Your Rules** on the tool's settings page first. To edit JSON, open {#action zed::OpenSettingsFile}. This example blocks new browser previews while leaving the usual confirmation policy in place for other actions.

```json [settings]
{
  "agent": {
    "tool_permissions": {
      "default": "confirm",
      "tools": {
        "browser": {
          "always_deny": [{ "pattern": "^open " }]
        },
        "ssh": {
          "always_confirm": [{ "pattern": "^systemctl\\s+" }]
        }
      }
    }
  }
}
```

Test `open http://localhost:5173` and `snapshot` separately. The first matches the browser rule. The second still requires a shared tab. Neither test runs the browser operation.

### Pattern syntax {#pattern-syntax}

Patterns use Rust regular expressions. Matching is case-insensitive unless you set `"case_sensitive": true`. Use `^` for the beginning of the input and `$` for the end. In JSON, write `\\s` for a whitespace match. An invalid pattern blocks that tool until you fix the rule.

### Rule precedence {#rule-precedence}

1. Built-in protections and [disabled tools from an old profile](./agent-profiles.md#settings) block the operation.
2. A matching `always_deny` blocks the request, including a request with several targets.
3. A matching `always_confirm` takes precedence over `always_allow` in the permission check.
4. An `always_allow` match applies only when all checked inputs qualify.
5. Otherwise the tool's `default` applies, followed by the global `default`. The choices are `deny`, `confirm` and `allow`. New installations use `confirm`.

The runtime and resource can impose further restrictions. Luma can run fixed, read-only checks under a matching [project SSH authorization](../servers.md). Review the account, folder and full command each time the agent requests a shell command, including one used for diagnosis. Uploads, configuration changes and database changes also require separate approval.

## Shell commands {#shell-compatibility}

SSH checks the full command and its parsed parts. A deny rule for one part can block a chain or pipeline. Built-in checks reject dangerous recursive removal of the filesystem root, home, current or parent folder. These checks apply to the IDE integration. They don't inspect commands typed into an ordinary [Terminal Thread](./terminal-threads.md).

## File edits {#file-edits-inside-the-project}

For an IDE edit, choose [Review edits](./native-runtimes.md#editor-tools) and inspect the proposed changes. Other file operations follow your agent's own policy. To keep an IDE selection read-only, choose **Share read-only**.

## Troubleshooting {#examples}

If an operation fails, check the recipient and whether the share has expired. Then test the exact action and target against your rules. For a tool supplied by an [MCP server](./mcp.md), check the server's connection and the agent's own permissions.
