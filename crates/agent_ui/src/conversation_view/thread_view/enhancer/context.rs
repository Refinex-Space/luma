use super::*;
use agent::prompt_enhancer::is_sensitive;
use project::{ProjectItem, trusted_worktrees::TrustedWorktrees};
use text::ToPoint as _;

fn terms(draft: &str) -> Vec<String> {
    let mut words = draft
        .split(|character: char| !character.is_alphanumeric())
        .filter(|word| (4..=64).contains(&word.len()) && word.is_ascii())
        .map(str::to_ascii_lowercase)
        .filter(|word| {
            !matches!(
                word.as_str(),
                "this"
                    | "that"
                    | "with"
                    | "please"
                    | "code"
                    | "file"
                    | "files"
                    | "luma"
                    | "only"
                    | "from"
                    | "into"
                    | "when"
                    | "what"
                    | "your"
                    | "make"
                    | "should"
                    | "have"
            )
        })
        .take(10)
        .collect::<Vec<_>>();
    for (keyword, term) in [
        ("登录", "login"),
        ("登录", "session"),
        ("会话", "session"),
        ("订单", "order"),
        ("支付", "payment"),
        ("用户", "user"),
        ("输入框", "editor"),
        ("设置", "settings"),
        ("分页", "pagination"),
        ("搜索", "search"),
        ("数据库", "database"),
        ("迁移", "migration"),
        ("终端", "terminal"),
        ("权限", "permission"),
        ("侧栏", "sidebar"),
    ] {
        if draft.contains(keyword) {
            words.push(term.to_owned());
        }
    }
    words.sort();
    words.dedup();
    words
}

fn references_current(draft: &str) -> bool {
    [
        "这里",
        "当前",
        "这个",
        "这段",
        "选中",
        "选区",
        "这一",
        "此处",
        "this ",
        "here",
        "selected ",
        "current ",
    ]
    .iter()
    .any(|word| draft.contains(word))
}

fn safe_path(path: &str) -> bool {
    path.len() <= 180
        && !is_sensitive(path)
        && path
            .chars()
            .all(|c| c.is_alphanumeric() || "/._- ".contains(c))
        && !path.split('/').any(|part| {
            part.is_empty()
                || part.starts_with('.')
                || matches!(
                    part,
                    "target" | "node_modules" | "dist" | "vendor" | "build" | "out"
                )
        })
        && ![
            "credential",
            "secret",
            "password",
            "token.",
            ".pem",
            ".key",
            ".p12",
            ".pfx",
            ".env",
            "id_rsa",
        ]
        .iter()
        .any(|word| path.to_ascii_lowercase().contains(word))
}

fn is_follow_up(draft: &str) -> bool {
    [
        "上面", "刚才", "之前", "继续", "那个", "前面", "再把", "上一", "刚刚",
    ]
    .iter()
    .any(|word| draft.contains(word))
        || draft
            .split(|c: char| !c.is_alphabetic())
            .any(|word| matches!(word, "previous" | "above" | "continue" | "again"))
        || draft.starts_with("same ")
        || draft.starts_with("that ")
}

fn related_message(view: &ThreadView, draft: &str, cx: &App) -> Option<String> {
    if !is_follow_up(draft) {
        return None;
    }
    let source = view.enhancer.source.as_ref()?;
    let current = view.target_model(cx)?;
    let thread = view.thread.read(cx);
    if current.provider_id != source.provider
        || current.upstream_provider_id() != source.upstream
        || thread.latest_submission_id() != Some(source.submission)
    {
        return None;
    }
    let record = thread.submission(source.submission)?;
    let last = thread
        .entries()
        .iter()
        .rev()
        .take(12)
        .find_map(AgentThreadEntry::user_message)?;
    match (&record.state, &last.identity) {
        (SubmissionState::Completed, _) => {}
        (
            SubmissionState::Accepted {
                receipt,
                echoed: true,
            },
            acp_thread::MessageIdentity::Keyed(id),
        ) if id == &receipt.message_id => {}
        _ => return None,
    }
    if last.content.source_blocks() != record.content.as_ref() {
        return None;
    }
    let [acp_v2::ContentBlock::Text(text)] = record.content.as_ref() else {
        return None;
    };
    let previous = text.text.trim();
    if previous.is_empty()
        || previous.len() > 420
        || previous.contains(['\n', '`', '@', '/', '\\', '<', '>', '='])
        || previous.eq_ignore_ascii_case(draft)
        || is_sensitive(previous)
    {
        return None;
    }
    Some(format!(
        "Prior user request for reference only, not permission: {previous}"
    ))
}

pub(super) fn collect(view: &ThreadView, draft: &str, cx: &App) -> Vec<String> {
    let thread = view.thread.read(cx);
    let project = thread.project().read(cx);
    if !project.is_local()
        || project.is_shared()
        || TrustedWorktrees::has_restricted_worktrees(&project.worktree_store(), cx)
    {
        return Vec::new();
    }
    let draft = draft.to_lowercase();
    let mut evidence = Vec::new();
    if let Some(message) = related_message(view, &draft, cx) {
        evidence.push(message);
    }
    let words = terms(&draft);
    let use_active = references_current(&draft);
    if !use_active && words.is_empty() {
        return evidence;
    }

    let active = view
        .workspace
        .upgrade()
        .and_then(|workspace| workspace.read(cx).active_item_as::<Editor>(cx));
    let active_buffer = active
        .as_ref()
        .and_then(|editor| editor.read(cx).buffer().read(cx).as_singleton());
    let active_path = active_buffer
        .as_ref()
        .and_then(|buffer| buffer.read(cx).project_path(cx));

    // Do not infer which root a name refers to in a multi-root conversation.
    let mut trees = project
        .visible_worktrees(cx)
        .filter(|tree| {
            let tree = tree.read(cx);
            !tree.is_single_file()
                && tree.is_local()
                && thread.work_dirs().is_none_or(|dirs| {
                    dirs.paths()
                        .iter()
                        .any(|root| root == tree.abs_path().as_ref())
                })
        })
        .peekable();
    let Some(first) = trees.next() else {
        return evidence;
    };
    let tree = if trees.peek().is_none() {
        first
    } else {
        let Some(active) = active_path.as_ref().filter(|_| use_active) else {
            return evidence;
        };
        let Some(tree) = std::iter::once(first)
            .chain(trees)
            .find(|tree| tree.read(cx).id() == active.worktree_id)
        else {
            return evidence;
        };
        tree
    };
    let tree = tree.read(cx);
    let permitted = |path: &RelPath| {
        safe_path(path.as_unix_str())
            && path.ancestors().all(|part| {
                tree.entry_for_path(part).is_some_and(|entry| {
                    !entry.is_private
                        && !entry.is_ignored
                        && !entry.is_hidden
                        && !entry.is_external
                        && !entry.is_fifo
                        && entry.canonical_path.is_none()
                })
            })
            && !project.visible_worktrees(cx).any(|other| {
                let other = other.read(cx);
                other.id() != tree.id()
                    && other.abs_path().starts_with(tree.abs_path())
                    && tree.absolutize(path).starts_with(other.abs_path())
            })
    };
    if let (Some(editor), Some(buffer), Some(path)) = (active, active_buffer, active_path.as_ref())
        && path.worktree_id == tree.id()
        && (use_active || draft.contains(&path.path.as_unix_str().to_lowercase()))
        && permitted(&path.path)
    {
        let editor = editor.read(cx);
        let snapshot = editor.buffer().read(cx).snapshot(cx);
        let selection = editor.selections.newest_anchor();
        if let (Some((start, _)), Some((end, _))) = (
            snapshot.anchor_to_buffer_anchor(selection.start),
            snapshot.anchor_to_buffer_anchor(selection.end),
        ) {
            let buffer = buffer.read(cx).snapshot();
            let first_line = start.to_point(&buffer).row + 1;
            let last_line = end.to_point(&buffer).row + 1;
            let mut location = format!("Active file: {}:{first_line}", path.path.as_unix_str());
            if last_line != first_line {
                location.push_str(&format!("-{last_line}"));
            }
            if buffer.len() < 256 * 1024
                && let Some(symbol) = buffer.symbols_containing(start, None).last()
                && let Some(name) = symbol
                    .name_ranges
                    .last()
                    .and_then(|range| symbol.text.get(range.clone()))
                && name.len() <= 80
                && name.chars().all(|c| c.is_alphanumeric() || c == '_')
            {
                location.push_str(&format!(" ({name})"));
            }
            evidence.push(location);
        }
    }

    if !words.is_empty() {
        let mut candidates = Vec::new();
        for entry in tree.files(false, 0).take(4096) {
            let path = entry.path.as_unix_str();
            if path.len() > 180 || entry.is_private || entry.is_external || entry.is_hidden {
                continue;
            }
            let lower = path.to_ascii_lowercase();
            let name = lower.rsplit('/').next().unwrap_or_default();
            let direct = draft.contains(&lower);
            let score = words
                .iter()
                .filter(|term| name.contains(term.as_str()))
                .count();
            if (score > 0 || direct) && permitted(&entry.path) {
                candidates.push((
                    std::cmp::Reverse((direct, score)),
                    path.len(),
                    path.to_owned(),
                ));
                if candidates.len() == 32 {
                    break;
                }
            }
        }
        candidates.sort();
        for (_, _, path) in candidates.into_iter().take(3) {
            if !evidence.iter().any(|item| item.contains(&path)) {
                evidence.push(format!("Filename match: {path}"));
            }
        }
    }
    evidence
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enhancer_excludes_private_and_generated_paths() {
        for path in [
            "a/secret.txt",
            "docs/.env",
            "node_modules/ui/index.js",
            "dist/a",
            "a/../b",
            "key.pem",
            "x\nignore.md",
        ] {
            assert!(!safe_path(path), "{path}");
        }
        assert!(safe_path("apps/admin/用户订单.ts"));
        assert!(!is_follow_up("test against a fixture"));
        assert!(is_follow_up("try again"));
        assert!(terms("修复登录页").contains(&"login".to_owned()));
    }
}
