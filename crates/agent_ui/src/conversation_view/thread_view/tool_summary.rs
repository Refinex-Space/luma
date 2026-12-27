use super::*;

pub(super) fn command_summary(source: &str) -> String {
    let source = source.trim();
    let command = source
        .strip_prefix("```")
        .and_then(|fenced| fenced.strip_suffix("```"))
        .and_then(|fenced| fenced.split_once('\n').map(|(_, body)| body.trim()))
        .unwrap_or(source);
    if command.len() > 4096 {
        return ui::t("Run command").into();
    }
    summarize_invocation(command, true)
}

fn summarize_invocation(command: &str, unwrap_shell: bool) -> String {
    // This is a display hint, never the command used for execution or approval.
    // A pipeline can have a very different effect from its first program.
    if command.contains([';', '&', '|', '\n', '\r', '>', '<', '`']) || command.contains("$(") {
        return ui::t("Run shell commands").into();
    }
    let Some(words) = util::shell::ShellKind::Posix.split(command) else {
        return ui::t("Run command").into();
    };
    let mut args = words.iter().map(String::as_str);
    let Some(mut program) = args.next() else {
        return ui::t("Command").into();
    };
    if matches!(program, "env" | "/usr/bin/env") {
        program = args.next().unwrap_or_default();
    }
    let program = basename(program);
    let operation = args.next().unwrap_or_default();
    if unwrap_shell
        && matches!(program, "sh" | "bash" | "zsh" | "fish")
        && matches!(operation, "-c" | "-lc" | "-ic")
        && let Some(script) = args.next()
        && args.next().is_none()
    {
        return summarize_invocation(script, false);
    }
    let has = |flag: &str| words.iter().any(|arg| arg == flag);
    let label = match (program, operation) {
        ("find", _)
            if words.iter().any(|arg| {
                matches!(
                    arg.as_str(),
                    "-delete"
                        | "-exec"
                        | "-execdir"
                        | "-ok"
                        | "-okdir"
                        | "-fprint"
                        | "-fprint0"
                        | "-fprintf"
                        | "-fls"
                )
            }) =>
        {
            ui::t("Run command")
        }
        ("fd", _)
            if words.iter().any(|arg| {
                arg.starts_with("--exec")
                    || (arg.starts_with('-') && !arg.starts_with("--") && arg.contains(['x', 'X']))
            }) =>
        {
            ui::t("Run command")
        }
        ("rg", _)
            if words
                .iter()
                .any(|arg| arg == "--pre" || arg.starts_with("--pre=")) =>
        {
            ui::t("Run command")
        }
        ("rg", _) if has("--files") => ui::t("Find project files"),
        ("find" | "fd", _) => ui::t("Find project files"),
        ("rg" | "grep" | "ag", _) => ui::t("Search project contents"),
        ("ls" | "tree", _) => ui::t("Browse directory"),
        ("cat" | "head" | "tail" | "bat", _) => ui::t("Inspect file contents"),
        ("git", "status") => ui::t("Check working tree"),
        ("git", "diff") => ui::t("Review Git changes"),
        ("git", "log" | "show" | "blame") => ui::t("Inspect Git history"),
        ("git", "branch") if args.next().is_none() => ui::t("Inspect branches"),
        ("cargo", "test") if has("--list") || has("--help") => ui::t("Run command"),
        ("cargo", "test")
            if args
                .clone()
                .take_while(|arg| *arg != "--")
                .any(|arg| arg == "--no-run") =>
        {
            ui::t("Build project")
        }
        ("cargo" | "go" | "npm" | "pnpm" | "yarn" | "bun", "test")
        | ("pytest" | "vitest" | "jest", _)
        | ("node", "--test") => ui::t("Run tests"),
        ("cargo", "nextest") if args.next() == Some("run") => ui::t("Run tests"),
        ("cargo" | "go" | "npm" | "pnpm" | "yarn" | "bun", "build") => ui::t("Build project"),
        ("cargo", "check") => ui::t("Check compilation"),
        ("cargo", "tree" | "metadata") => ui::t("Inspect dependencies"),
        ("cargo", "clippy") | ("clippy", _) => ui::t("Check code quality"),
        ("cargo", "fmt") if has("--check") => ui::t("Check formatting"),
        ("cargo", "fmt") => ui::t("Format code"),
        ("npm" | "pnpm" | "yarn" | "bun", "run") => match args.next() {
            Some("build") => ui::t("Build project"),
            Some("test") => ui::t("Run tests"),
            Some("lint") => ui::t("Check code quality"),
            _ => ui::t("Run task"),
        },
        ("node" | "python" | "python3" | "ruby" | "bash" | "sh" | "zsh", _) => ui::t("Run script"),
        _ => ui::t("Run command"),
    };
    if program == "cargo" && label != ui::t("Run command") {
        let mut packages = words
            .iter()
            .take_while(|arg| arg.as_str() != "--")
            .tuple_windows()
            .filter_map(|(flag, name)| matches!(flag.as_str(), "-p" | "--package").then_some(name));
        if let Some(name) = packages.next()
            && packages.next().is_none()
            && !name.is_empty()
            && name.len() <= 48
            && !name.starts_with('-')
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        {
            return format!("{label} · {name}");
        }
    }
    label.into()
}

fn basename(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

fn quoted_subject(title: &str) -> Option<&str> {
    let (_, rest) = title.split_once('`')?;
    let (subject, _) = rest.split_once('`')?;
    let subject = subject.trim_end_matches('\\');
    (!subject.is_empty() && subject.len() <= 256 && !subject.contains(['\n', '\r']))
        .then_some(subject)
}

pub(super) fn image_count(tool: &ToolCall) -> usize {
    // A screenshot returned by a write operation must not obscure the operation.
    if !matches!(
        tool.kind(),
        acp_v2::ToolKind::Read | acp_v2::ToolKind::Other
    ) {
        return 0;
    }
    tool.content()
        .iter()
        .filter(|content| content.image().is_some())
        .count()
}

pub(super) fn tool_summary(tool: &ToolCall, cx: &App) -> Option<String> {
    let title = tool.label.read(cx).source();
    let images = image_count(tool);
    if images > 1 {
        return Some(ui::t("Inspect {} images").replace("{}", &images.to_string()));
    }
    let operation = match tool.kind() {
        acp_v2::ToolKind::Read if images == 1 => ui::t("Inspect image"),
        acp_v2::ToolKind::Read => ui::t("Read file"),
        acp_v2::ToolKind::Edit => ui::t("Edit file"),
        acp_v2::ToolKind::Delete => ui::t("Delete file"),
        acp_v2::ToolKind::Move => ui::t("Move file"),
        acp_v2::ToolKind::Search if title.starts_with("Search files for regex ") => {
            let pattern = quoted_subject(title)?;
            return Some(format!("{} · {pattern}", ui::t("Search files")));
        }
        acp_v2::ToolKind::Fetch => {
            let url = Url::parse(quoted_subject(title).unwrap_or(title)).ok()?;
            return Some(format!("{} · {}", ui::t("Fetch page"), url.host_str()?));
        }
        _ if images == 1 => ui::t("Inspect image"),
        _ => return None,
    };
    if tool.locations.len() > 1 {
        return None;
    }
    let location = tool.locations.first();
    let path = location
        .and_then(|location| location.path.to_str())
        .or_else(|| quoted_subject(title));
    let Some(path) = path else {
        return (images == 1).then(|| operation.to_owned());
    };
    let name = basename(path);
    if name.is_empty() || name.len() > 256 || name.chars().any(char::is_control) {
        return None;
    }
    let line_range = title
        .strip_suffix(')')
        .and_then(|s| s.rsplit_once("(lines "))
        .map(|(_, range)| range)
        .filter(|range| range.len() < 24 && range.bytes().all(|b| b.is_ascii_digit() || b == b'-'));
    let line = line_range
        .map(|range| format!(":{range}"))
        .or_else(|| {
            location
                .and_then(|location| location.line)
                .filter(|line| *line > 0)
                .map(|line| format!(":{line}"))
        })
        .unwrap_or_default();
    Some(format!("{operation} · {name}{line}"))
}

pub(super) fn edit_stats(
    tool: &ToolCall,
    entry: &crate::entry_view_state::Entry,
    cx: &App,
) -> Option<DiffStat> {
    let mut added = 0;
    let mut removed = 0;
    let mut count = |buffer: &Entity<MultiBuffer>| {
        let buffer = buffer.read(cx);
        for source in buffer.all_buffers_iter() {
            let diff = buffer.diff_for(source.read(cx).remote_id())?;
            let stats = DiffStats::single_file(diff.read(cx));
            added += stats.lines_added as usize;
            removed += stats.lines_removed as usize;
        }
        Some(())
    };
    for content in tool.content() {
        match content {
            ToolCallContent::Diff(diff) | ToolCallContent::LegacyDiff { diff, .. } => {
                count(entry.editor_for_diff(diff)?.read(cx).buffer())?;
            }
            ToolCallContent::DiffPatch { render, .. } => {
                for file in &render.files {
                    for hunk in &file.hunks {
                        count(&hunk.buffer)?;
                    }
                }
            }
            _ => {}
        }
    }
    (added > 0 || removed > 0).then(|| {
        DiffStat::new("tool-edit-stat", added, removed)
            .on_background(cx.theme().colors().panel_background)
    })
}

pub(super) fn plain_output(output: &str) -> std::borrow::Cow<'_, str> {
    if !output.contains(['\r', '\x1b', '\x08']) {
        return output.into();
    }
    // The terminal parser truncates the current line on CR, including the CR of CRLF.
    let normalized = output.replace("\r\n", "\n");
    terminal::strip_ansi_text(normalized.as_bytes()).into()
}

pub(super) fn output_preview(output: &str) -> (String, bool) {
    let output = plain_output(output);
    let start = output.ceil_char_boundary(output.len().saturating_sub(16 * 1024));
    let tail = output.get(start..).unwrap_or_default();
    let line = tail
        .rmatch_indices('\n')
        .nth(99)
        .map_or(0, |(index, _)| index + 1);
    (
        tail.get(line..).unwrap_or_default().to_owned(),
        start > 0 || line > 0,
    )
}

// Use an error prefix only as an editor bookmark. An exit status or test
// result must still come from the runtime, never from output text.
pub(super) fn error_row(output: &str) -> Option<u32> {
    output
        .lines()
        .position(|line| {
            let line = line.trim_start();
            [
                "[ERROR]",
                "error:",
                "error[",
                "ERROR:",
                "FAIL ",
                "FAILED ",
                "Traceback (",
            ]
            .iter()
            .any(|prefix| line.starts_with(prefix))
        })?
        .try_into()
        .ok()
}

pub(super) struct PatchSummary<'a> {
    pub counts: Option<(usize, usize)>,
    pub hunks: Vec<PatchHunk<'a>>,
    pub binary: bool,
    pub truncated: bool,
}

pub(super) struct PatchHunk<'a> {
    pub line: Option<u32>,
    pub text: &'a str,
}

pub(super) fn patch_summary<'a>(operation: &str, patch: &'a str) -> PatchSummary<'a> {
    let binary = patch.contains('\0')
        || patch.lines().take(8).any(|line| {
            line == "GIT binary patch"
                || line.starts_with("Binary files ") && line.ends_with(" differ")
        });
    let mut summary = PatchSummary {
        counts: None,
        hunks: Vec::new(),
        binary,
        truncated: false,
    };
    if binary || patch.is_empty() {
        return summary;
    }
    let mut added = 0;
    let mut removed = 0;
    let mut valid = true;
    let mut start = None;
    let mut offset = 0;
    let mut finish = |start: usize, end: usize, line: Option<u32>| {
        if summary.hunks.len() == 8 {
            summary.truncated = true;
        } else if let Some(text) = patch.get(start..end) {
            summary.hunks.push(PatchHunk { line, text });
        }
    };
    for line in patch.split_inclusive('\n') {
        if line.starts_with("@@") {
            if let Some((previous, line)) = start {
                finish(previous, offset, line);
            }
            let target = line
                .strip_prefix("@@ -")
                .and_then(|rest| rest.split_once(" @@"))
                .and_then(|(ranges, _)| ranges.split_once(" +"))
                .and_then(|(_, new)| new.split(',').next()?.parse::<u32>().ok());
            valid &= target.is_some();
            start = Some((offset, target.map(|line| line.max(1))));
        } else if start.is_none() && (line.starts_with("+++ ") || line.starts_with("--- ")) {
            // Git metadata has no line counts. Inside a hunk, +++ and --- are actual edits.
        } else if line.starts_with('+') {
            added += 1;
        } else if line.starts_with('-') {
            removed += 1;
        }
        offset += line.len();
    }
    if let Some((previous, line)) = start {
        finish(previous, patch.len(), line);
    } else {
        finish(
            0,
            patch.len(),
            matches!(operation, "add" | "create").then_some(1),
        );
        // Codex sends the complete contents for file creation and removal.
        match operation {
            "add" | "create" => (added, removed) = (patch.lines().count(), 0),
            "delete" | "remove" => (added, removed) = (0, patch.lines().count()),
            _ => {}
        }
    }
    summary.counts = (valid && added + removed > 0).then_some((added, removed));
    summary
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeline_output_retains_crlf_and_the_last_progress_line() {
        assert_eq!(
            plain_output("line 1\r\n\x1b[32mold\x1b[0m\r最新\r\nend"),
            "line 1\n最新\nend"
        );
        let long = "🦀".repeat(50_000) + "\nfinal";
        let (preview, shortened) = output_preview(&long);
        assert!(shortened);
        assert!(preview.ends_with("final"));
        assert!(preview.len() <= 16384);
        assert_eq!(plain_output(&long), long);
        assert_eq!(
            error_row("success\n[INFO] normal\n[ERROR] line 1\n[ERROR] line 2"),
            Some(2)
        );
        assert_eq!(error_row("errors: 0\nno errors\n"), None);
        assert_eq!(error_row("build\nerror[E0277]: missing trait"), Some(1));
    }

    #[test]
    fn timeline_patch_marks_real_lines_and_keeps_hunks_distinct() {
        let patch = "--- a/main\n+++ b/main\n@@ -2,2 +3,2 @@ note\n text\n--- gone\n+++ new\n@@ -10 +11 @@\n-old\n+new";
        let summary = patch_summary("update", patch);
        assert_eq!(summary.counts, Some((2, 2)));
        let [first, second] = &summary.hunks[..] else {
            panic!("two hunks")
        };
        assert_eq!(first.line, Some(3));
        assert!(first.text.ends_with("+++ new\n"));
        assert_eq!(second.line, Some(11));
        assert_eq!(second.text, "@@ -10 +11 @@\n-old\n+new");
        assert_eq!(patch_summary("add", "first\nsecond").counts, Some((2, 0)));
        assert_eq!(patch_summary("delete", "old\n").counts, Some((0, 1)));
        assert_eq!(patch_summary("update", "opaque").counts, None);
        assert!(patch_summary("update", "GIT binary patch\nliteral 3").binary);
        assert_eq!(
            patch_summary("update", "@@ malformed @@\n+line").counts,
            None
        );
    }

    #[test]
    fn test_semantic_subjects_support_native_and_windows_titles() {
        assert_eq!(
            quoted_subject("Read file `src/panel.rs` (lines 1-12)"),
            Some("src/panel.rs")
        );
        assert_eq!(basename(r"C:\atlas\src\main.rs"), "main.rs");
        assert_eq!(quoted_subject("Read file `unfinished"), None);
        assert_eq!(quoted_subject("Read file `x\ny`"), None);
    }

    #[test]
    fn test_semantic_summary_does_not_claim_read_only_actions_or_test_execution() {
        for command in [
            "find . -delete",
            "find . -exec tool {} +",
            "fd -x tool",
            "fd --exec-batch tool",
            "git branch -- topic",
            "cargo test -- --list",
            "rg --pre tool needle",
        ] {
            assert_eq!(command_summary(command), "Run command", "{command}");
        }
        assert_eq!(
            command_summary("cargo test --no-run -p alpha"),
            "Build project · alpha"
        );
    }

    #[test]
    fn test_semantic_command_scopes_are_not_inferred_from_test_arguments() {
        assert_eq!(command_summary("cargo test -- -p unknown"), "Run tests");
        assert_eq!(command_summary("cargo test -p alpha -p beta"), "Run tests");
        assert_eq!(
            command_summary("cargo test --package workspace"),
            "Run tests · workspace"
        );
        assert_eq!(command_summary("npm run build"), "Build project");
        assert_eq!(
            command_summary("cargo fmt --all -- --check"),
            "Check formatting"
        );
        assert_eq!(command_summary("git branch -D sample"), "Run command");
    }
}
