---
title: Rules (Replaced by Skills)
description: Rules have been replaced by Skills and Instructions in Zed.
---

# Rules {#rules}

Rules have been replaced by [Skills](./skills.md) and [Instructions](./instructions.md).

> **Note:** Starting in Zed v1.4.0, on-demand Rules and the Rules Library have been replaced by [Skills](./skills.md). Skills are the recommended way to package reusable agent instructions.

Use [Skills](./skills.md) for reusable workflows and [Instructions](./instructions.md) for project conventions. Each runtime determines which files it reads.

## `.rules` Files {#rules-files}

Git generation can still include a project's `.rules` file when project rules are enabled. See [Instructions](./instructions.md#project-instructions).

Other instruction filenames are also supported for compatibility with other agents. The first matching file is used:

- `.rules`
- `.cursorrules`
- `.windsurfrules`
- `.clinerules`
- `.github/copilot-instructions.md`
- `AGENT.md`
- `AGENTS.md`
- `CLAUDE.md`
- `GEMINI.md`

## Migrating to Skills {#migrating-to-skills}

Existing Rules migrate automatically:

- Non-default Rules become global Skills in `~/.agents/skills/`, each with `disable-model-invocation: true`. Check the connected runtime's command list before invoking them.
- Default Rules are appended to your global `AGENTS.md` file (see [personal instructions](./instructions.md#personal-instructions) for the platform-specific path).
- Git commit prompt customizations are also appended to the global `AGENTS.md` file.

Rules Library content is not deleted, so downgrading to an earlier version of Zed leaves your Rules intact.
