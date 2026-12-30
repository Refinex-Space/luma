---
description: Zed is a text editor that supports lots of Git features
title: Zed Editor Git integration documentation
---

# Git

Zed has built-in Git support that lets you manage version control without leaving the editor. The Git Panel shows your working tree state, staging area, and branch information. Changes you make on the command line are reflected immediately in Zed.

For operations that Zed doesn't support natively, you can use the integrated terminal.

## Repository Activation

When a project is rooted at a git repository, or at a subdirectory of one, all repositories in it are active immediately.

When a project is not rooted at a repository (a home directory, a folder of projects), repositories directly inside the project root are also active immediately, and deeper ones activate when a file inside them is opened, in local and remote projects alike.

Inactive repositories are fully indexed and searchable; only git features (status, diffs, branches) wait for activation.

This behavior is tied to the [`file_scan_depth`](./reference/all-settings.md#file-scan-depth) setting, but not to its value: any non-zero `file_scan_depth` defers activation for repositories that are not directly inside a project root folder, and repositories rooted at or deeper than the limit are not even discovered until their directories are indexed on demand.
In multi-folder projects, depth and activation are measured from each root folder separately.

Setting `file_scan_depth` to `0` turns deferred activation off: every discovered repository activates immediately.

## Git Panel

The Git Panel shows the state of your working tree and Git's staging area.

You can open the Git Panel using {#action git_panel::ToggleFocus}, or by clicking the Git icon in the status bar.

In the panel you can see the state of your project at a glance: which repository and branch are active, what files have changed and the current staging state of each file.

Zed monitors your repository so that changes you make on the command line are instantly reflected.

### Configuration

Open the Settings Editor with {#kb zed::OpenSettings} to customize Git behavior. Two pages contain Git settings.

- **Panels > Git Panel**: Panel position, tree vs flat view, status display style
- **Version Control**: Gutter indicators, inline blame, hunk styles

#### Moving the Git Panel

The Git Panel docks on the left by default. To move it to the right, change **Git Panel Dock** in **Panels > Git Panel**.

#### Reviewing the Git Log

Press {#kb git_log::ToggleFocus} or choose **Git Log** in the Git Panel to open the log. The branch tree groups local branches, remote branches and tags by their slash-separated names. For example, expand **Local** → **feature** to find `feature/editor`. Searching reveals matching paths. Clearing the search restores the previous expansion state.

Select a branch to filter the log without switching your working tree. Mark a branch as a favorite to move it up in its group. Use **+** to keep a second log open with different filters. Switching repositories closes additional logs.

For local repositories, combine a message or hash with branch, author, date and path filters. Press Enter to apply the text. Enable **Regular Expression** for Git extended regular expressions. You can select several files or directories and enter a path that no longer exists. Choose **Exclude Merge Commits** to hide merges.

Select a commit to see its files and message. Drag either divider or double-click it to reset the layout. Select a file to compare its two revisions. Double-click a commit or press Enter to open its full diff. The details pane hides on narrow screens.

**Worktrees** lists the checkouts associated with the repository. **Console** shows recent Git tasks, queue times and running times. A finished task may have failed. Check the operation's notification for its result.

#### Searching across repositories

Open **All Repositories** when your project has several local Git repositories. Type a repository name, author, commit subject or part of a hash. Each word must match somewhere in the same row. For example, `inventory ada [v2.0]` can match the repository, author and subject separately. Matching ignores case and treats punctuation literally.

The search covers the history reachable from HEAD, branches and tags available locally. The first page shows up to 150 **matches** per repository. Select **Load Older Commits** to continue. A plus sign after the count indicates more results. If a repository fails, Luma names it above the results. Select **Retry** after the repository becomes available again.

Use the arrow keys to select a commit. Press Enter or double-click to open its diff. Tab moves between the filter and the list. With the list focused, press {#kb git_graph::OpenCommitView} to open the selected diff. **Show in Repository Log** locates the commit in its own repository without checking out a branch. Press Escape to clear the filter.

Luma reuses a temporary search index while you browse this tab. Refresh to reread Git after an external history change. Leaving the tab releases the temporary index.

To compare any two local revisions, select the starting commit and `Shift+click` the target. You can also right-click the target and choose **Compare**. The tab shows the two commit IDs in order. Use the file arrows to inspect the net changes, including files added or deleted between the revisions.

To locate a commit from **History**, select the commit and choose **Git Log**. The log clears its commit search and switches to **All Branches** to reveal the selected commit.

#### Branch and commit actions

Right-click a branch in the Git Log tree to switch branches, create a branch from its tip, compare changes since the merge base, or copy its name. Local branches also support renaming and safe deletion. **Tracked Branch** opens the corresponding remote-tracking branch's menu when available.

- **Merge into…** merges the selected branch into the checked-out branch.
- **Cherry-Pick Tip…** applies the latest commit on that branch. To apply a different commit, right-click its row in **Git Log** or **History** and choose **Cherry-Pick into…**.

These write operations require a trusted, writable local repository. Commit or stash changes to tracked files before merging or cherry-picking. If Git reports conflicts, resolve them and stage the affected files, then run `git merge --continue` or `git cherry-pick --continue`. To cancel the operation, use the corresponding `--abort` command.

#### Reordering unpublished commits

Save your edits and start with a clean working tree on a local topic branch. Right-click the oldest commit you want to change and choose **Interactive Rebase from Here…**. The preview includes that commit through HEAD, up to 32 linear commits. Root commits, merges and protected branches are excluded. Luma checks local remote-tracking references. Fetch first if they may be out of date.

Use the arrow keys to select a commit and `Alt+Up` or `Alt+Down` to move it. Press `F` to combine it with the preceding retained commit and discard its message, or `D` to drop its changes. Press the same key again to restore **Pick**. Escape cancels the preview.

Review the order and the changes you will discard before confirming. Luma saves the original tip under `refs/luma/rebase/` and shows the backup reference. You can inspect it with `git log` or create a branch from it. Rewriting can change commit IDs. It leaves the remote untouched.

If a conflict interrupts the operation, resolve and stage the affected files. Right-click a log entry to continue or abort the rebase. Aborting discards your resolutions. Luma only resumes sessions it started.

#### Switching to Tree View

The Git Panel shows a flat list of changed files by default. Use **Toggle Tree View** in the Changes toolbar or enable **Tree View** in **Panels > Git Panel** to group files by folder.

#### Inline Blame

Zed shows Git blame information on the current line. To turn this off or add a delay before it appears, go to **Version Control > Inline Git Blame**.

#### Hiding the Gutter Indicators

The colored bars in the gutter that show added, modified, and deleted lines can be hidden. Go to **Version Control > Git Gutter** and set **Visibility** to "Hide".

#### Commit Message Line Length

Zed wraps commit messages at 72 characters (a Git convention). To change this, search for "Git Commit" in Settings and adjust **Preferred Line Length**.

## File Diff

Click a file in the Git panel to preview its changes. Press Enter to focus the comparison. The default for `git_panel.entry_primary_click_action` is `file_diff`. Choose `project_diff` to open the full list of changes or `view_file` to open the source directly.

| Comparison  | Left                     | Right           |
| ----------- | ------------------------ | --------------- |
| Uncommitted | HEAD                     | Working tree    |
| Staged      | HEAD                     | Staging area    |
| Unstaged    | Staging area             | Working tree    |
| Commit      | First parent, if present | Selected commit |

The side-by-side view places line numbers and change actions between the two versions. Blue marks replacements, green marks additions and gray marks deletions. Open the arrow beside a change to see the actions available for that block. The staging area and historical revisions are read-only. Editing the working tree changes the source buffer.

- Press {#kb editor::GoToHunk} or {#kb editor::GoToPreviousHunk} to move between changes.
- Press {#kb git::NextDiffFile} or {#kb git::PreviousDiffFile} to move between files in the comparison.
- In a working tree diff, press {#kb git::OpenDiffSource} to open the source file when available.
- Use the toolbar to collapse unchanged sections or switch between side-by-side and unified views. Narrow windows use a unified view automatically.
- Open **Comparison Settings** in a working tree diff to choose a comparison, lock editing, wrap long lines or stage a file.

### Ignoring whitespace

Use **Whitespace** in a single-file comparison to ignore leading and trailing spaces or all whitespace within lines. Luma recalculates change highlights and navigation while preserving line breaks and the original text. This preview is read-only. Choose **Do Not Ignore Whitespace** to edit, stage or restore changes. Check the exact diff before committing changes in whitespace-sensitive languages.

## Project Diff

With the Git Panel focused, press {#kb git::Diff} to review changes across files. You can edit working tree excerpts directly. The revision labels tell you which versions you are comparing.

You can stage or unstage each hunk as well as a whole file by hitting the buttons on the tab bar or their corresponding keybindings.

### Word Diff Highlighting

By default, Zed highlights changed words within modified lines to make it easier to spot exactly what changed. To disable this globally, open the Settings Editor and go to **Languages & Tools > Miscellaneous**, then turn off **Word Diff Enabled**.

To disable word diff for specific languages only, add this to your settings.json:

```json
{
  "languages": {
    "Markdown": {
      "word_diff_enabled": false
    }
  }
}
```

### Diff View Styles

Zed displays diffs in two modes: **split** (side-by-side comparison) or **unified** (inline changes). Split view is the default.

#### Changing the diff view

Open the Settings Editor ({#kb zed::OpenSettings}) and search for "diff view style". Select either **Split** or **Unified**.

To change the default, add this to your `settings.json`:

```json
{
  "diff_view_style": "unified"
}
```

See [All Settings](./reference/all-settings.md) for the Settings Editor reference.

#### Split vs unified

- **Split**: Shows the original and modified versions side by side. Useful for comparing file structure or reviewing large changes.
- **Unified**: Shows changes inline with additions and deletions in a single view. Useful for focusing on specific line changes.

Your default also applies to [Project Diff](#project-diff), [File History](#file-history), and [Stash Diff View](#stash-diff-view). The toolbar in a single-file comparison switches the current view.

## File History

File History shows the commit history for an individual file. Each entry displays the commit's author, timestamp, and message. Selecting a commit opens a diff view filtered to show only the changes made to that file in that commit.

To view File History:

- Right-click on a file in the Project Panel and select "View File History"
- Right-click on a file in the Git Panel and select "View File History"
- Right-click on an editor tab and select "View File History"
- Use **Find Action** and search for "file history"

## Tags

To create a lightweight tag at `HEAD`, use {#action git::CreateTagAtHead} from **Find Action**. Tags are created locally and are not pushed automatically.

## Fetch, Push, and Pull

Use the Git Panel buttons or open **Find Action** and choose {#action git::Fetch}, {#action git::Push}, or {#action git::Pull}.

### Push Configuration

Zed respects Git's push configuration. When pushing, Zed checks the following in order:

1. `pushRemote` configured for the current branch
2. `remote.pushDefault` in your Git config
3. The branch's tracking remote

This matches Git's standard behavior, so if you've configured `pushRemote` or `pushDefault` in your `.gitconfig` or via `git config`, Zed will use those settings.

## Remotes

When your repository has multiple remotes, Zed shows a remote selector in the Git Panel. Click the remote button next to push/pull to choose which remote to use for that operation.

## Staging Workflow

Zed has two primary staging workflows, using either the Project Diff or the panel directly.

### Using the Project Diff

In Project Diff, focus a hunk and use the tab bar buttons to stage it. Run {#action git::StageAndNext} to stage the current hunk and move to the next one.

Similarly, stage all hunks at the same time with the {#action git::StageAll} ({#kb git::StageAll}) keybinding and then immediately commit with {#action git::Commit} ({#kb git::Commit}).

### Using the Git Panel

Click a file name to review its diff. The checkbox beside it stages or unstages the file. A dash indicates partial staging. Click the staged count above the message editor to review the staged diff before committing.

When the index has staged changes, **Commit** includes only those changes. **Unstaging the last file changes the scope.** With an empty index, **Commit Tracked** stages and commits all modified or deleted tracked files. Untracked files require explicit staging.

Entries can be staged using each individual entry's checkbox. All changes can be staged using the button at the top of the panel, or {#action git::StageAll}.

Entries are grouped into sections (**Tracked** and **Untracked** by default), and each section can be staged on its own without touching the others. Click the checkbox on a section header, or use {#action git::StageSection} / {#action git::UnstageSection}, which act on the section containing the selected entry. These are also available by right-clicking an entry. Neither is bound by default; bind them in your keymap under the `GitPanel` context if you use them often.

To open a changed file in the editor without a diff view, right-click on the file in the Git Panel and select **View File**. Use **Open Diff** ({#kb menu::Confirm}) or **Open Diff (File)** to review changes in a diff view instead.

<!-- Add media -->

### Organizing work in changelists

In a trusted local worktree, select changed files and choose **Move to Changelist** → **New Changelist…**. Each file belongs to at most one named list. Luma stores the grouping locally for this worktree. Deleting a list keeps your files and staged changes.

Select a list to select its files. Use **Stage Changelist** to stage their full contents, or stage individual changes in the exact diff. When a named list exists, stage your changes explicitly before committing. If a file outside the selected list is staged, unstage it first.

To put work aside, save the files and choose **Shelve Selected Changes…**. Review the file list before confirming. The stash includes staged and unstaged changes in those files, including selected untracked files. Unstage unrelated files first. Use [Managing Stashes](#managing-stashes) to inspect or restore the result.

## Committing

Use **Recent Commit Messages** to reuse a message. Luma asks before replacing a draft. **Commit Options** includes amend, signoff and hook settings.

Enable **Check Whitespace and Conflict Markers** in **Commit Options** to run `git diff --cached --check` against the staged changes. On failure, your draft and staged changes remain available for correction. The check is off by default and resets when you switch repositories.

For Java work, select **Run Commit Checks** in **Commit Options**. Expand the result to see which staged additions have current diagnostics and links to passing tests. The revision numbers identify the original HEAD blob and the staged blob. Hover over a file to see the full object IDs and the diagnostic document version when available.

When Git detects a rename, Luma compares the old path in HEAD with the new path in the index. A rename alone adds no lines to verify. A partial stage, an unsaved edit or a stale report leaves verification incomplete. Stage the intended changes and run the checks again. The checks leave the index and commit draft intact.

**Commit and Push…** creates a local commit first. Review the repository, branch, commit and destination before you confirm the push. Cancelling leaves the local commit in place. The combined action requires a writable local repository and a single push destination. It does not set the upstream. Use **Publish** to set one.

You can enter a commit message in either place.

1. The first one is available right at the bottom of the Git Panel. Hitting {#kb git::Commit} immediately commits all of your staged changes.
2. Focus the commit message field in the Git Panel and run {#action git::ExpandCommitEditor} to open the larger editor.

### Undoing a Commit

As soon as you commit in Zed, in the Git Panel, you'll see a bar right under the commit textarea, which will show the recently submitted commit.
In there, you can use the "Uncommit" button, which performs the `git reset HEADˆ--soft` command.

### Configuring Commit Line Length

By default, Zed sets the commit line length to `72` but it can be configured in your local `settings.json` file.

Find more information about setting the `preferred-line-length` in the [Configuration](#configuration) section.

## Branch Management

### Creating and Switching Branches

Create a new branch using {#action git::Branch} or switch to an existing branch using {#action git::Switch} or {#action git::CheckoutBranch}.

When you are working in a [Git worktree](#git-worktrees), use the branch picker after switching to the worktree to create or check out the branch you want to use there.

### Deleting Branches

To delete a branch, open the branch switcher with {#action git::Switch}, find the branch you want to delete, and use the delete option. Zed will confirm before deleting to prevent accidental data loss.

> **Note:** You cannot delete the branch you currently have checked out. Switch to a different branch first.

## Git Worktrees

Git worktrees let you keep multiple checkouts of the same repository on disk at the same time.
This is useful when you want to work on more than one branch or task without stashing, rebuilding, or disturbing the files in your main checkout.

Open the worktree picker from the title bar, next to the project picker, or by running {#action git::Worktree}.
Search by worktree name or checked-out branch name to find an existing worktree.
From the picker, you can:

- Create a new linked worktree either from the current branch or default branch
- Type a name to create a named worktree or let Zed automatically pick one for you
- Switch the current workspace to an existing worktree
- Open an existing worktree in a new window
- Delete linked worktrees that are not currently open in the project

### Worktree Management

New worktrees are created in detached HEAD state.
After switching to the new worktree, use the branch picker next to the worktree picker to create a new branch or check out an existing, unused branch.
This keeps Zed from accidentally checking out the same branch in multiple worktrees.

The directory used for new worktrees is controlled by the `git.worktree_directory` setting.
By default, Zed creates worktrees under `../worktrees` relative to the repository's working directory.

See [All Settings](./reference/all-settings.md#git-worktree-directory) for examples.

### Init Setup

To run setup steps after Zed creates a linked worktree, use the [`create_worktree` task hook](./tasks.md#hooks).
For agent-specific workflows, see [Worktree Isolation](./ai/parallel-agents.md#worktree-isolation).

### Multi-root Workspaces

If your project contains multiple Git repositories (i.e., multi-root folders), Zed creates a linked worktree for each repository when creating a new worktree from the picker.
Non-Git folders in the same project are included in the new workspace as-is.

## Merge Conflicts

Select a conflicted file in the Git panel to open the three-way editor. For inline resolution, open the source file directly.

### Using the three-way editor

The two sides show the versions from Git's index. Edit the result in the center. **Show Merge Base** switches the left pane to the common ancestor when one exists. During a rebase, the current side is the branch being built and the incoming side is the commit being replayed.

1. Use {#kb git::NextConflict} or {#kb git::PreviousConflict} to navigate conflicts. Choose **Accept Left**, **Accept Right** or **Accept Both**. Accepting both places the current version first.
2. For a manual resolution, edit the result and choose **Mark Resolved**. Editing a resolved block can reopen it. **Reset Conflict** restores the initial draft for that block.
3. Once every conflict is resolved, choose **Apply** and confirm. This replaces the contents of the open source buffer. Review, save and stage the file separately.

If the source or index changes during review, copy any edits you want to retain before reopening the merge editor. This editor requires a trusted, writable local project, both text versions, recognizable markers and UTF-8 files of at most 8 MiB each. For deleted files, choose whether to keep or remove the file, then stage that choice.

### Viewing Conflicts

Conflicting files appear in the Git Panel with a warning icon. You can also see conflicts in the Project Diff view, where each conflict region is highlighted:

- Changes from your current branch are highlighted in green
- Changes from the incoming branch are highlighted in blue

### Resolving Conflicts

Each conflict shows three buttons:

- **Use [branch-name]**: Keep the changes from one branch (shows the actual branch name, like "main")
- **Use [other-branch]**: Keep the changes from the other branch (like "feature-branch")
- **Use Both**: Keep both sets of changes, with your branch's changes first

Click a button to resolve that conflict. The conflict markers are removed and replaced with your chosen content. After resolving all conflicts in a file, stage it and commit to complete the merge.

> **Tip:** For complex conflicts that need manual editing, you can edit the file directly. Remove the conflict markers (`<<<<<<<`, `=======`, `>>>>>>>`) and keep the content you want.

## Stashing

Git stash allows you to temporarily save your uncommitted changes and revert your working directory to a clean state. This is particularly useful when you need to quickly switch branches or pull updates without committing incomplete work.

### Creating Stashes

To stash all your current changes, use the {#action git::StashAll} action. This will save both staged and unstaged changes, including untracked files, to a new stash entry and clean your working directory.

To stash only tracked changes and leave untracked files in place, use the {#action git::StashTracked} action. To stash only staged changes and leave unstaged changes in place, use the {#action git::StashStaged} action; this requires git 2.35 or newer.

The Git Panel's overflow menu offers whichever of these matches the current **Group By** mode: **Stash Tracked** when grouping by Tracked & Untracked, and **Stash Staged** when grouping by Staged & Unstaged. **Stash All** is always available.

Each of these actions first prompts for an optional stash name. Confirming with an empty prompt lets git generate its usual `WIP on ...` description.

### Managing Stashes

Zed provides a stash picker accessible via {#action git::ViewStash} or from the Git Panel's overflow menu. From the stash picker, you can:

- **View stash list**: Browse all your saved stashes with their descriptions and timestamps
- **Open diffs**: See exactly what changes are stored in each stash
- **Apply stashes**: Apply stash changes to your working directory while keeping the stash entry
- **Pop stashes**: Apply stash changes and remove the stash entry from the list
- **Drop stashes**: Delete unwanted stash entries without applying them

### Quick Stash Operations

For faster workflows, Zed provides direct actions to work with the most recent stash:

- **Apply latest stash**: Use {#action git::StashApply} to apply the most recent stash without removing it
- **Pop latest stash**: Use {#action git::StashPop} to apply and remove the most recent stash

### Stash Diff View

To view a stash's contents, select it in the stash picker and press {#kb stash_picker::ShowStashItem}. From the diff view, you can use these keybindings:

| Action                               | Keybinding                   |
| ------------------------------------ | ---------------------------- |
| Apply stash                          | {#kb git::ApplyCurrentStash} |
| Pop stash (apply and remove)         | {#kb git::PopCurrentStash}   |
| Drop stash (remove without applying) | {#kb git::DropCurrentStash}  |

## AI Support in Git

In **Settings → Version Control → Git AI Generation**, open **Commit Message** or **Pull Request**. Each page has its own model, output language, project rules switch and editable prompt. Configure a [model provider](./ai/llm-providers.md) for IDE assistance. You can generate a draft without an agent connection.

The built-in prompts follow the display language when Luma starts. **Output Language** can follow the interface or use English or Simplified Chinese independently. Choose **Save** to keep a custom prompt across language changes. **Restore Default** removes only that prompt override. Other settings stay in place.

### Commit messages

Choose **Git Commit Message Model** in [AI Assistance](./ai/agent-settings.md#feature-specific-models) or set an explicit **IDE Assistance Model** as the default. With neither set, select a model before generating. A chat login doesn't supply one.

Click the generation icon in the Git panel or use {#action git::GenerateCommitMessage}. Luma uses the staged diff when available and otherwise uses tracked changes. The built-in template requests Conventional Commits. The editor offers variables for the subject, recent commits and diff. Unused context is included automatically.

### Pull request drafts

In a trusted local project, open the Git panel’s remote menu and choose **Draft Pull Request…**. Pick a base branch and review the committed changes. **Generate Draft** sends branch names, commit subjects, change statistics, the available pull request template from the base revision and enabled rules to the selected model. Select **Include code diff** to send a bounded patch as well. Uncommitted changes stay out of this comparison.

Edit the title and description, then use **Copy Draft**. For supported GitHub and GitLab branches that match their remote revisions, **Open PR Page** opens the branch comparison or creation page after confirmation. Paste the draft there and review it before publishing. Luma does not put draft text in the URL or push either branch.

### User settings

The template keys are `agent.commit_message_prompt` and `agent.pull_request_prompt`. Omit a language key to follow the display language. The existing `commit_message_instructions` field still supplies additional guidance to the commit generator.

```json [settings]
{
  "agent": {
    "commit_message_language": "zh-CN",
    "pull_request_language": "en",
    "commit_message_include_project_rules": true,
    "pull_request_include_project_rules": false,
    "commit_message_instructions": "Include a scope when one module owns the change."
  }
}
```

## Git Integrations

Zed integrates with popular Git hosting services to ensure that Git commit hashes and references to Issues, Pull Requests, and Merge Requests become clickable links.

Zed currently supports links to the hosted versions of
[GitHub](https://github.com),
[GitLab](https://gitlab.com),
[Bitbucket](https://bitbucket.org),
[SourceHut](https://sr.ht),
[Tangled](https://tangled.org) and
[Codeberg](https://codeberg.org).

### Self-Hosted Instances

Zed automatically identifies Git hosting providers by checking for keywords in your Git remote URL. For example, if your self-hosted URL contains `gitlab`, `gitea`, or other recognized provider names, Zed will automatically register that hosting provider without any configuration needed.

However, if your self-hosted Git instance URL doesn't contain identifying keywords, you can manually configure Zed to create clickable links to your instance by adding a `git_hosting_providers` setting so commit hashes and permalinks resolve to your domain:

```json [settings]
{
  "git_hosting_providers": [
    {
      "provider": "gitlab",
      "name": "Corp GitLab",
      "base_url": "https://git.example.corp"
    }
  ]
}
```

The `provider` field specifies which type of hosting service you're using. Supported `provider` values are `github`, `gitlab`, `bitbucket`, `gitea`, `forgejo`, `sourcehut`, `tangled`, and `gitiles`. The `name` is optional and used as a display name for your instance, and `base_url` is the root URL of your self-hosted server. For the `gitiles` provider, set `base_url` to the Gitiles browse root (e.g. `https://android.googlesource.com` or `https://git.example.com/plugins/gitiles`).

You can configure multiple custom providers if you work with several self-hosted instances.

### Permalinks

Zed can open or copy a permanent link to a file or code selection on your Git hosting service.
These links are useful for sharing a specific line or range of lines in a file at a specific commit.

For the current selection in the editor, use {#action editor::CopyPermalinkToLine} or
{#action editor::OpenPermalinkToLine} from [Find Action](./command-palette.md)
(search for `permalink`), via [custom key bindings](./key-bindings.md#keymap-editor),
or by right-clicking and selecting **Copy Permalink to Line**.

From a file tab or the Project Panel, you can also **Open File Permalink** or **Copy File Permalink**
for the whole file (without a line selection).

### Commit Links

Zed opens a commit from a link of the format `zed://git/commit/<revision>?repo=<path>`.
`<revision>` is a commit SHA or another Git revision, such as `HEAD`, `HEAD~1`, or a branch name.
`<path>` is the path to the repository.

```sh
zed "zed://git/commit/HEAD?repo=/path/to/repo"
```

## Diff Hunk Keyboard Shortcuts

When viewing files with changes, Zed displays diff hunks that can be expanded or collapsed for detailed review:

- **Expand all diff hunks**: {#action editor::ExpandAllDiffHunks} ({#kb editor::ExpandAllDiffHunks})
- **Collapse all diff hunks**: Press `Escape` (bound to {#action editor::Cancel})
- **Toggle selected diff hunks**: {#action editor::ToggleSelectedDiffHunks} ({#kb editor::ToggleSelectedDiffHunks})
- **Navigate between hunks**: {#action editor::GoToHunk} and {#action editor::GoToPreviousHunk}

> **Tip:** The `Escape` key is the quickest way to collapse all expanded diff hunks and return to an overview of your changes.

## Action Reference

| Action                                    | Keybinding                            |
| ----------------------------------------- | ------------------------------------- |
| {#action git::Add}                        | —                                     |
| {#action git::StageAll}                   | {#kb git::StageAll}                   |
| {#action git::UnstageAll}                 | {#kb git::UnstageAll}                 |
| {#action git::StageSection}               | —                                     |
| {#action git::UnstageSection}             | —                                     |
| {#action git::ToggleStaged}               | {#kb git::ToggleStaged}               |
| {#action git::StageAndNext}               | {#kb git::StageAndNext}               |
| {#action git::UnstageAndNext}             | {#kb git::UnstageAndNext}             |
| {#action git::Commit}                     | {#kb git::Commit}                     |
| {#action git::ExpandCommitEditor}         | —                                     |
| {#action git::Push}                       | {#kb git::Push}                       |
| {#action git::ForcePush}                  | {#kb git::ForcePush}                  |
| {#action git::Pull}                       | {#kb git::Pull}                       |
| {#action git::PullRebase}                 | {#kb git::PullRebase}                 |
| {#action git::Fetch}                      | {#kb git::Fetch}                      |
| {#action git::Diff}                       | {#kb git::Diff}                       |
| {#action git::Restore}                    | {#kb git::Restore}                    |
| {#action git::RestoreFile}                | {#kb git::RestoreFile}                |
| {#action git::Branch}                     | —                                     |
| {#action git::Switch}                     | —                                     |
| {#action git::CheckoutBranch}             | —                                     |
| {#action git::Worktree}                   | {#kb git::Worktree}                   |
| {#action git::Blame}                      | {#kb git::Blame}                      |
| {#action git::StashAll}                   | —                                     |
| {#action git::StashTracked}               | —                                     |
| {#action git::StashStaged}                | —                                     |
| {#action git::StashPop}                   | —                                     |
| {#action git::StashApply}                 | —                                     |
| {#action git::ViewStash}                  | —                                     |
| {#action editor::ToggleGitBlameInline}    | —                                     |
| {#action editor::ExpandAllDiffHunks}      | {#kb editor::ExpandAllDiffHunks}      |
| {#action editor::ToggleSelectedDiffHunks} | {#kb editor::ToggleSelectedDiffHunks} |

> A dash means the action has no default shortcut. Run the action by name or [assign a shortcut](./key-bindings.md#keymap-editor).

## Git CLI Configuration

If you would like to also use Zed for your [git commit message editor](https://git-scm.com/book/en/v2/Customizing-Git-Git-Configuration#_core_editor) when committing from the command line you can use `zed --wait`:

```sh
git config --global core.editor "zed --wait"
```

Or add the following to your shell environment (in `~/.zshrc`, `~/.bashrc`, etc):

```sh
export GIT_EDITOR="zed --wait"
```
