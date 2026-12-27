# agent_skills

Luma reads [Agent Skills](https://agentskills.io/specification) for the Skills settings page and user-selected context. Each connected agent controls discovery and activation on its side. Treat an IDE listing as evidence that Luma found a file. Use the agent's own status to verify what it loaded.

## Discovery and identity

The scanner reads `SKILL.md` in direct children of `.agents/skills` at a trusted worktree root and in the user's global skills directory. A remote workspace uses its remote home. A project may have multiple visible worktrees, so always carry the scope and path with the name. Do not choose between two sources by display name alone.

[agent_skills.rs](agent_skills.rs) parses frontmatter and returns warnings or per-file errors. The `name` and `description` fields identify the skill. The loader caps a file at 100 KiB. The optional Markdown body can reference supporting files relative to the skill's own directory.

## Project lifecycle

[IDE discovery](../ide_ai/src/global_skills.rs) maintains the index as workspaces open and content changes. [Remote operations](../remote_server/src/global_skills.rs) read and manage server-side entries. Updating the settings page does not require opening a chat.

A listed skill grants no file access, execution rights or model permissions. Use the [settings UI](../settings_ui/src/pages/skills_setup.rs) to inspect the scope and manage the files. Explicit attachments use the same project, trust and sensitive-content checks as the rest of the [composer](../agent_ui/src/message_editor/context.rs). Runtime discovery can differ across providers. Avoid adding the same instructions twice.

## Verification

Run `cargo test --locked -p agent_skills --lib` to check parsing and size limits. Run `cargo test --locked -p ide_ai --lib global_skills::` for project indexing and `cargo test --locked -p remote_server --lib remote_editing_tests::` for remote operations.
