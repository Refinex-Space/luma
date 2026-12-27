---
title: Skills in Luma
description: Manage local and remote skill files and check which skills a chat runtime supports.
---

# Skills {#skills}

A skill is a folder containing a `SKILL.md` file with metadata and reusable instructions. Manage these files in **Settings → AI → Skills**. A chat runtime decides which skills it loads. A file in the Settings Editor can be absent from a particular agent's catalog.

## Adding skills {#adding-skills}

### Create your own {#create-your-own}

Select **Create Skill** or run {#action agent::OpenSkillCreator}. Enter the name, description and body. Use the **User** tab for a global skill or a **Project** tab for a project-local skill. Check the destination before saving.

To import a GitHub Markdown file, use {#action agent::CreateSkillFromUrl}. Luma can prefill and fetch a supported GitHub `.md` URL from your clipboard. Review the instructions and any linked resources before installing.

See [Skill format](#skill-format) for the file layout.

### From the skills.sh Registry {#from-the-registry}

[skills.sh](https://skills.sh) is a community registry of open-source skills. You'll find skills for popular frameworks, tools, workflows, and more:

- [`find-skills`](https://skills.sh/vercel-labs/skills/find-skills): discover and install skills from the open ecosystem
- [`frontend-design`](https://skills.sh/anthropics/skills/frontend-design): production-grade frontend interfaces with design polish
- [`pdf`](https://skills.sh/anthropics/skills/pdf): PDF text extraction, merging, splitting, form filling, and OCR

To install a skill, copy the skill's folder into `~/.agents/skills/` for global use, or into your project's `.agents/skills/` folder for project-local use.

## Managing Skills {#managing-skills}

Open {#action agent::OpenSettings} and choose **Skills**.

The **User** tab shows your global skills, and each **Project** tab shows the skills for that project.

For each skill you can:

- **Copy Share Link** — copies a `zed://skill` link that embeds the skill, ready to send to someone else (see [Sharing Skills](#sharing-skills))
- **Open** — opens the skill's `SKILL.md` file in the editor
- **Delete** — removes the skill folder from disk

In the skills page, you'll see a **Create Skill** button that opens the settings window, providing the ability to create a skill directly through the UI.

## Sharing Skills {#sharing-skills}

You can hand a skill to a teammate without hosting it anywhere. In the Skills settings page, click the **link** icon on a skill row to copy a `zed://skill?data=…` link to your clipboard.
The link is self-contained: it embeds the full `SKILL.md` contents (base64url-encoded), so the recipient doesn't need access to your project or any registry.

When someone opens that link (for example by pasting it into their browser or clicking it in a chat), Luma opens the "Create Skill" page in the settings window, pre-filled with the shared skill.
The recipient can review the name, description, and full body, choose a scope by selecting the **User** tab (global) or a **Project** tab, and click **Save** to install it.
Nothing is written to disk until they explicitly save, so a shared link can never silently install instructions into someone's agent.

## Using Skills {#using-skills}

Open the [runtime's command list](./native-runtimes.md#commands) to see what the current agent offers. Codex and OpenCode can supply skill catalogs. Claude Code reports its SDK commands. Other [ACP agents](./external-agents.md) and [terminal clients](./terminal-threads.md) have their own discovery rules.

### Manual invocation {#manual-invocation}

Type `/` and choose a skill or command from the intended source. If you only need a passage, open the file and add reviewed text to your draft. Check whether the runtime already loaded it before sending a duplicate.

### Manual-only skills {#disable-model-invocation}

Set `disable-model-invocation: true` in the frontmatter to mark a skill for manual use. Check whether your runtime honors the flag before relying on it. Use separate permissions for commands that can change a system.

```yaml
---
name: deploy
description: Deploy the current branch to production.
disable-model-invocation: true
---
```

## Skill Format {#skill-format}

### Folder Structure {#folder-structure}

A skill is a named folder containing a `SKILL.md` file:

```
my-skill/
├── SKILL.md          # Required: metadata and instructions
├── scripts/          # Optional: scripts the agent can run
├── references/       # Optional: additional documentation
└── assets/           # Optional: templates and static files
```

By convention, the folder name should match the `name` field in `SKILL.md`.

### SKILL.md format {#skill-md-format}

`SKILL.md` starts with YAML frontmatter, followed by Markdown instructions.

**Minimal example:**

```markdown
---
name: my-skill
description: What this skill does and when to use it.
---

## Instructions

Step-by-step instructions for the agent...
```

#### Frontmatter Fields {#frontmatter-fields}

| Field                      | Required | Description                                                                                                                              |
| -------------------------- | -------- | ---------------------------------------------------------------------------------------------------------------------------------------- |
| `name`                     | Yes      | Lowercase letters, numbers, and hyphens only. Max 64 characters. Should match the folder name.                                           |
| `description`              | Yes      | What the skill does and when to use it. Keep it at most 1024 characters; skills with longer descriptions still load, but with a warning. |
| `disable-model-invocation` | No       | Set to `true` to indicate manual use. Enforcement depends on the runtime.                                                                |

> **Tip:** Write descriptions that help the agent recognize when a skill is relevant. Include specific task types and trigger phrases: "Use when handling PDFs, extracting text, or filling forms" is better than "Helps with PDFs."

#### Name Validation {#name-validation}

The `name` field must:

- Contain only lowercase letters (`a-z`), numbers, and hyphens
- Not start or end with a hyphen
- Not contain consecutive hyphens (`--`)
- Be 1 to 64 characters

Skills with invalid names fail to load and surface an error in the UI.

### Bundled Resources {#bundled-resources}

Keep the body of `SKILL.md` under 500 lines. Move detailed material to reference files and link to them from the body:

```markdown
See [reference guide](references/REFERENCE.md) for complete API details.

Run the extraction script:
scripts/extract.py
```

Check how the runtime resolves relative paths and whether it can read those files before relying on a bundled reference.

### Writing Effective Instructions {#writing-instructions}

Skills use [progressive disclosure](https://agentskills.io/specification#progressive-disclosure): the agent sees only the name and description until it activates a skill, then loads the full body. Structure your skill to take advantage of this:

- Put the most important instructions near the top of the body
- Keep `SKILL.md` under 500 lines; move detailed references to `references/`
- Scripts that the agent needs to run go in `scripts/`

See the [Agent Skills specification](https://agentskills.io/specification) for the full format reference.

## Where Skills Live {#where-skills-live}

The Settings Editor indexes two locations.

| Scope         | Path                         | When it applies          |
| ------------- | ---------------------------- | ------------------------ |
| Global        | `~/.agents/skills/`          | Every project            |
| Project-local | `<worktree>/.agents/skills/` | Only the current project |

Each skill is a direct child of the skills root. Nesting skills inside subfolders is not supported.

### Remote Projects {#remote-projects}

In a remote project (SSH, WSL, or a dev container), global skills come from `~/.agents/skills/` on the remote machine, not your local one. The **User** tab of the skills page lists, creates, and deletes skills on the remote machine.

Skills [migrated from Rules](./instructions.md#migrating-from-rules) live on your local machine, so they aren't available in remote projects. Copy them to the remote's `~/.agents/skills/` to use them there.

### Project-local Skills and Trust {#project-local-trust}

Luma indexes project-local skills only in [trusted worktrees](../worktree-trust.md). Losing trust removes those entries from the IDE list. Check the selected agent's own trust policy as well.

### Override behavior {#override-behavior}

Global and project-local entries can share a name. Check the source and folder before opening or sharing one. The runtime controls name resolution for its own catalog.

### Editing skill files {#editing-skill-files}

Open `SKILL.md` in the editor to review and edit it. Treat changes to a skill like changes to any other project instructions. Check the file and bundled scripts before using them.

## Agent path boundaries {#agent-path-boundaries}

The Settings Editor manages skill files. The [runtime](./native-runtimes.md#commands) chooses when to load them. A model used for independent IDE assistance cannot invoke skills.

## Limitations {#limitations}

- Put each skill directly under the skills root. Nested folders such as `~/.agents/skills/group/my-skill/` aren't indexed.
- A `SKILL.md` file larger than 100 KiB exceeds the IDE's discovery limit.
- A change to the IDE list doesn't refresh a running provider's catalog. Reopen the thread if necessary.

## See also

- [Agent Panel](./agent-panel.md)
- [Tool Permissions](./tool-permissions.md)
- [Agent Skills specification](https://agentskills.io/specification)
