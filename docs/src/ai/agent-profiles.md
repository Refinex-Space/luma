---
title: Migrating agent profiles in Luma
description: Check which restrictions survive an upgrade and where to choose a runtime, model and tool permissions.
---

# Migrating agent profiles

If you used Write, Ask, Minimal or a custom profile, choose an [agent](./agents.md) in **New Thread**. The connected runtime supplies its own modes. Check its permissions before sending a request.

## Previous modes {#built-in-profiles}

The former built-in profiles belonged to [read-only conversations](./zed-agent.md). Selecting a model or signing in to a provider cannot reactivate a profile.

## Choose a mode {#switch-profiles}

Open the permission menu in a connected chat. The available choices depend on the runtime, account and project. For example, a Codex session can require a separate confirmation before you grant full access. Check the mode again after changing sessions.

## Configure tools {#configure-profiles}

Use **Settings → AI → Tool Permissions** for [IDE tool rules](./tool-permissions.md). Use the runtime's own settings for its tools, model and [MCP servers](./mcp.md). Select an [IDE assistance model](./agent-settings.md#feature-specific-models) separately.

## Reading old settings {#settings}

Luma reads explicit restrictions from the old `agent.profiles` entry selected by `agent.default_profile`. If the selection was omitted, the historical default was `write`. If a named entry is missing, Luma doesn't substitute another profile.

Luma leaves the saved profile in your settings file. You can inspect it with {#action zed::OpenSettingsFile}. The old profile editor is no longer available.

## How restrictions apply {#profiles-vs-tool-permissions}

A disabled tool or a deny default in that entry still blocks the corresponding IDE operation. This applies to `browser`, `database`, `java_context`, `ssh` and `terminal`. Terminal rules also restrict commands on shared SSH servers.

For example, if you disabled `browser` in the selected profile, an allow pattern for `open` cannot override that restriction. Check the original file if a rule appears to have no effect. Enabling a tool in an old profile never grants access.

## Session boundaries {#agent-path-boundaries}

Profile model choices, automatic approvals, saved sandbox exceptions and permissions to use MCP servers don't transfer. A new chat needs its own [resource shares](./native-runtimes.md#resources). A [terminal session](./terminal-threads.md) uses its CLI's configuration.
