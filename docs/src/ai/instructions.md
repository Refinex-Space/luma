---
title: Project instructions and memory in Luma
description: Keep rules and project notes, check which runtime reads them and share a reviewed draft.
---

# Instructions and project memory

Keep project conventions in version-controlled instruction files such as [`AGENTS.md`](https://agents.md/). The selected agent discovers the files it supports. For reusable task instructions, see [Skills](./skills.md).

## Personal instructions {#personal-instructions}

Luma keeps personal `AGENTS.md` in its configuration folder. Use `~/.config/luma/AGENTS.md` on macOS, `$XDG_CONFIG_HOME/luma/AGENTS.md` on Linux (normally `~/.config/luma/AGENTS.md`), or `%APPDATA%\Luma\AGENTS.md` on Windows. A custom user data folder uses `config/AGENTS.md` under that folder.

Check the [Git generation settings](../git.md#ai-support-in-git) before including rules in a request. An external runtime can have a separate location for personal instructions.

## Project instructions {#project-instructions}

IDE features that include project rules can recognize the following files. The Git commit generator checks for the first eligible project rules file in this order.

- `.rules`
- `.cursorrules`
- `.windsurfrules`
- `.clinerules`
- `.github/copilot-instructions.md`
- `AGENT.md`
- `AGENTS.md`
- `CLAUDE.md`
- `GEMINI.md`

## Project memory {#project-memory}

Open **Session details → Context → Project memory** in a trusted project. Edit `.luma/memory.md` and save your changes. For projects with several roots, make sure the active file belongs to the intended root.

Choose **Preview project memory** to review the text and recipient. For a file over 8 KiB, open it and select the passage to share. Confirm to attach it to an editable draft. Check the draft before sending. If the file or draft changes during review, preview it again. Saving a note in Luma doesn't send it to an agent.

Keep secrets out of the file. A runtime with independent permission to read your project can access files under its own policy.

## Which files reach an agent? {#support}

A [chat runtime](./native-runtimes.md), [ACP agent](./external-agents.md) or [terminal CLI](./terminal-threads.md) uses its own discovery rules. Check the runtime's reported context before attaching a file it already loads. If two instructions conflict, resolve the conflict in the source files or specify which guidance to follow in your draft.

## Instructions and skills {#instructions-vs-skills}

Put general guidance in an instruction file. For a named workflow such as reviewing a migration, use a `SKILL.md` file and check whether the runtime lists it.

## Migrating from Rules {#migrating-from-rules}

Look for migrated reusable instructions in [Skills](./skills.md) and personal guidance in `AGENTS.md`. Project `.rules` files remain available for IDE features that support them. See [Rules migration](./rules.md#migrating-to-skills).
