---
title: Agent Settings in Luma
description: Choose an agent connection, configure independent IDE models and review tool permissions.
---

# Agent Settings

Open {#action agent::OpenSettings} or select **AI** in the Settings Editor. Choose **Agent Connections** to set up a chat runtime. Use **AI Assistance** to configure prompt enhancement, summaries and Git messages.

You can edit the underlying JSON with {#action zed::OpenSettingsFile}. See [All Settings](../reference/all-settings.md) for the settings reference.

## Chat appearance {#chat-appearance}

Open **Chat Appearance** from the agent panel’s **…** menu or go to **Settings → AI → Chat Appearance**.

- **Reply Font** and **Reply Font Size** control the conversation text. **IDE Reply Size** overrides the size in the IDE panel only. With both sizes unset, IDE replies use 87.5% of the interface size (14 px at the default 16 px). The agent workspace uses the interface size.
- **Message and Code Font** and **Message and Code Size** apply to your input, sent messages and code. By default, messages use the reply font and code uses the editor font.
- **Limit Content Width** centers conversations. Set **IDE Chat Width** for the IDE panel, including when expanded, and **Agent Workspace Width** for the full-screen workspace. Turn off the limit to fill the available space. Tables expand with the reply and scroll horizontally when their columns need more room.
- **Agent Panel Flexible Sizing** controls the side panel itself. Turn it off to set a fixed default width. Double-click the panel divider to reset the panel to its default.

Or add this to your settings.json:

```json [settings]
{
  "agent_ui_font_size": 16,
  "agent_panel_font_size": 14,
  "agent_buffer_font_size": 14,
  "agent": {
    "limit_content_width": true,
    "max_content_width": 850,
    "workspace_content_width": 1000
  }
}
```

## Agent Connections {#native-runtimes}

Check Codex, Claude Code and OpenCode under **Agent Connections**. **Test Connection** checks availability and the model catalog without sending a prompt. Finding an executable on `PATH` doesn't establish that the account can use a particular model.

Choose the agent in **New Thread**. Your chat uses that runtime's account and model options. A new terminal session runs the agent's CLI with its own configuration. See [Native runtimes](./native-runtimes.md).

## LLM Providers {#llm-providers}

Under **AI Assistance**, open **LLM Providers**. Connect a provider, sign in where supported or configure a compatible local endpoint. You still need to select a model. Luma won't infer the choice from a signed-in chat or from the first provider in the list.

See [LLM Providers](./llm-providers.md) for provider-specific instructions.

## Feature settings {#feature-specific-settings}

A new installation has no default model for IDE assistance. Select the provider and model that should receive each request. Your provider may charge for requests, including requests you cancel.

### Assistance models {#feature-specific-models}

| Setting                  | JSON key                      | If unset                                           |
| ------------------------ | ----------------------------- | -------------------------------------------------- |
| IDE Assistance Model     | `agent.default_model`         | No shared IDE default                              |
| Prompt Enhancement Model | `agent.prompt_enhancer_model` | The draft stays unchanged until you choose a model |
| Context Summary Model    | `agent.thread_summary_model`  | Uses your explicit IDE default, if set             |
| Git Commit Message Model | `agent.commit_message_model`  | Uses your explicit IDE default, if set             |

To use a local model only for [Enhance Prompt](./prompt-enhancer.md), select it under **Prompt Enhancement Model**. The equivalent settings file looks like this for a configured Ollama model.

```json [settings]
{
  "agent": {
    "prompt_enhancer_model": {
      "provider": "ollama",
      "model": "qwen3:4b-instruct"
    }
  }
}
```

Under **Composer Predictions**, turn on **Enable Prompt Suggestions** to request an editable follow-up. For a separate prediction model, select **Prediction Model** and enable **External Prediction Fallback**. This can send recent conversation text to another provider. Review [composer prediction settings](./agent-panel.md#composer-predictions) before enabling it.

### Commit instructions {#commit-instructions}

Use `agent.commit_message_instructions` for guidance that applies only to generated commit messages.

```json [settings]
{
  "agent": {
    "commit_message_instructions": "Use Conventional Commits and describe the reason for the change."
  }
}
```

Choose the output language and check whether to include project rules in [Git AI Generation](../git.md#ai-support-in-git).

## Context limits {#automatic-compaction}

The runtime decides when to shorten its history. Use the [runtime's compaction command](./native-runtimes.md#commands) if offered. Old automatic compaction thresholds have no effect on new chats.

### Context summaries {#compaction-model}

Choose **Summarize last exchange…** from an active chat's menu. Review the visible text and recipient before confirming. You can cancel the request or copy the result. This action leaves the chat history intact. See [Context usage and summaries](./agent-panel.md#token-usage).

### Delegated work {#subagent-models}

If a runtime offers subagents, it controls their models and delegation. The IDE assistance model cannot schedule work. Use a [manual plan](./agent-panel.md#plans-and-goals) to track dependencies and verification yourself.

## External Agents {#external-agents}

On **External Agents**, choose **Add Agent**. Select **Install from Registry** or **Add Custom Agent**. See [ACP connections](./external-agents.md) for authentication and project restrictions.

## MCP Servers {#mcp-servers}

On **MCP Servers**, choose **Add Server** to add a local or remote server or install one from an extension. Use the server row to configure, enable, disable or remove it. Check [MCP support](./mcp.md#agent-path-support) for the connection you intend to use.

## Related configuration {#related-configuration}

- [Migrating agent profiles](./agent-profiles.md) explains which restrictions survive an upgrade.
- [Tool Permissions](./tool-permissions.md) controls local policy for shared IDE operations.
- [Edit Prediction](./edit-prediction.md) has a separate provider for editor completions.
- [Turn AI off](./quick-start.md#turn-ai-off) to disable the AI features.

## Model temperature {#model-temperature}

For Git generation requests that support temperature, `agent.model_parameters` can specify a provider, a model or both. The last matching entry wins.

```json [settings]
{
  "agent": {
    "model_parameters": [
      {
        "provider": "anthropic",
        "model": "claude-sonnet-4-5",
        "temperature": 0.2
      }
    ]
  }
}
```

## Rules, skills and instructions {#rules-skills-instructions}

Manage reusable [Skills](./skills.md) and check [project instructions](./instructions.md). Each runtime decides which files it discovers. Check for duplicates before attaching the same text to a draft.
