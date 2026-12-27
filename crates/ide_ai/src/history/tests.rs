use super::*;
use serde_json::json;

fn create_legacy_database(path: &Path) -> Result<Connection> {
    let connection = Connection::open_file(path.to_str().context("fixture path")?);
    anyhow::ensure!(connection.persistent());
    connection.exec(
        "CREATE TABLE threads (
            id TEXT PRIMARY KEY, summary TEXT NOT NULL, updated_at TEXT NOT NULL,
            data_type TEXT NOT NULL, data BLOB NOT NULL
        )",
    )?()?;
    Ok(connection)
}

#[test]
fn no_database_or_empty_database_never_creates_tables_or_files() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("threads.db");
    assert!(read_index(&path)?.is_empty());
    assert!(!path.exists());
    std::fs::write(&path, [])?;
    assert!(read_index(&path)?.is_empty());
    assert_eq!(std::fs::metadata(&path)?.len(), 0);
    std::fs::write(&path, b"malformed")?;
    assert!(read_index(&path).is_err());
    assert_eq!(std::fs::read(path)?, b"malformed");
    Ok(())
}

#[test]
fn original_schema_is_read_without_upgrades_on_a_copy() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let source = directory.path().join("source.db");
    let path = directory.path().join("threads.db");
    let connection = create_legacy_database(&source)?;
    let data = serde_json::to_vec(&json!({
        "summary": "Old thread", "updated_at": "2020-01-01T00:00:00Z",
        "messages": [{"role":"user","text":"First question"}, {"role":"assistant","text":"Answer"}]
    }))?;
    connection.exec_bound::<Vec<u8>>(
        "INSERT INTO threads VALUES ('old', 'Old thread', '2020-01-01T00:00:00Z', 'json', ?)",
    )?(data)?;
    drop(connection);
    std::fs::copy(&source, &path)?;
    let read_only = open_history(&path)?;
    assert!(!read_only.can_write());
    assert!(read_only.exec("UPDATE threads SET summary = ''").is_err());
    for _ in 0..2 {
        let entries = read_index(&path)?;
        assert_eq!(entries.len(), 1);
        let entry = entries.first().context("legacy row")?;
        assert!(entry.created_at.is_none() && entry.folder_paths.is_empty());
        let thread = read_thread(&path, entry)?.context("legacy thread")?;
        assert_eq!(thread.messages.len(), 2);
        assert_eq!(
            thread.messages.first().context("user")?.text,
            "First question"
        );
        assert_eq!(thread.messages.last().context("assistant")?.text, "Answer");
    }
    assert_eq!(std::fs::read(source)?, std::fs::read(path)?);
    Ok(())
}

#[test]
fn mixed_database_keeps_order_parent_worktree_and_damaged_rows() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let source = directory.path().join("source.db");
    let path = directory.path().join("threads.db");
    let connection = create_legacy_database(&source)?;
    connection.exec(
        "ALTER TABLE threads ADD COLUMN parent_id TEXT;
         ALTER TABLE threads ADD COLUMN folder_paths TEXT;
         ALTER TABLE threads ADD COLUMN folder_paths_order TEXT;
         ALTER TABLE threads ADD COLUMN created_at TEXT;",
    )?()?;
    let child = "  session/雪:\"quoted\"\\opaque  ";
    let compressed = zstd::encode_all(
        serde_json::to_vec(&json!({
            "version":"0.3.0", "title":"Child", "updated_at":"2024-01-01T00:00:00Z",
            "messages": [{"User": {"content":[{"Text":"Hello"}]}}],
            "subagent_context":{"parent_thread_id":"root", "depth":1}
        }))?
        .as_slice(),
        1,
    )?;
    connection.exec_bound::<(&str, Vec<u8>)>(
        "INSERT INTO threads VALUES
         ('root','Root','2024-01-01T00:00:00Z','json',X'7B',NULL,NULL,NULL,'2023-01-01T00:00:00Z'),
         ('bad','Bad','invalid','json',X'00',NULL,NULL,NULL,NULL),
         ('future','Future','2020-01-01T00:00:00Z','unknown',X'00',NULL,NULL,NULL,NULL),
         (?1,'Child','2024-01-01T00:00:00Z','zstd',?2,'root','/a\n/b','1,0','2024-01-01T00:00:00Z')",
    )?((child, compressed))?;
    drop(connection);
    std::fs::copy(&source, &path)?;
    let entries = read_index(&path)?;
    assert_eq!(entries.len(), 3);
    let entry = entries.first().context("child")?;
    assert_eq!(entry.id.0.as_ref(), child);
    assert_eq!(entry.parent_session_id, Some(acp::SessionId::new("root")));
    assert_eq!(
        entry
            .folder_paths
            .ordered_paths()
            .next()
            .map(|p| p.as_path()),
        Some(Path::new("/b"))
    );
    assert_eq!(
        read_thread(&path, entry)?.context("child")?.title.as_ref(),
        "Child"
    );
    for broken in entries.iter().skip(1) {
        assert!(read_thread(&path, broken).is_err());
    }
    let mut wrong_project = entry.clone();
    wrong_project.folder_paths = PathList::new(&["/different"]);
    assert!(read_thread(&path, &wrong_project).is_err());
    assert_eq!(std::fs::read(source)?, std::fs::read(path)?);
    Ok(())
}

#[test]
fn mixed_message_versions_retain_only_displayable_data() -> Result<()> {
    for version in ["0.1.0", "0.2.0"] {
        let data = json!({
            "summary":"History", "updated_at":"2020-01-01T00:00:00Z", "version":version,
            "messages":[
                {"role":"system","segments":[{"type":"text","text":"private system"}]},
                {"role":"user","segments":[{"type":"text","text":"question"}],"context":"private snapshot"},
                {"role":"assistant","segments":[{"type":"thinking","text":"private thinking"},{"type":"text","text":"answer"}],
                 "tool_uses":[{"name":"lookup","id":"tool","input":"private input"}]},
                {"role":"user","tool_results":[{"tool_use_id":"tool","content":{"Text":"result"},"output":"private output"}]},
                {"role":"assistant","is_hidden":true,"segments":[{"type":"text","text":"private hidden"}]}
            ]
        });
        let thread = DbThread::from_json(&serde_json::to_vec(&data)?)?;
        assert_eq!(
            thread
                .messages
                .iter()
                .map(|m| m.text.as_str())
                .collect::<Vec<_>>(),
            ["question", "answer", "result"]
        );
        assert!(
            matches!(&thread.messages.last().context("last")?.role, HistoryRole::Tool { name, .. } if name == "lookup")
        );
    }
    let data = json!({
        "version":"0.3.0","title":"History","updated_at":"2020-01-01T00:00:00Z",
        "messages":[
            {"User":{"content":[{"Text":"Question"},{"Image":{"source":"aW1hZ2U="}},{"Mention":{"uri":{"File":{"abs_path":"/main.rs"}},"content":"saved bytes"}}]}},
            {"Agent":{"content":[{"Thinking":{"text":"private"}},{"Text":"Answer"},{"RedactedThinking":"private"}],
               "reasoning_details":"private","tool_results":{"read":{"tool_name":"read","content":[{"Text":"Result"}],"output":"private"}}}},
            "Resume", {"Compaction":{"Summary":"private"}}
        ],
        "draft_prompt":[{"type":"text","text":"Unsent"},{"type":"resource_link","uri":"file:///a.md","name":"attached"}],
        "work_plan":{"objective":"Goal","steps":["first","second"],"progress":[{"dependencies":[], "attempts":[{"state":"Verified","evidence":"checked"}]}, {"dependencies":[0],"attempts":[{"state":"Running"}],"remaining":"finish"}]},
        "sandbox_grants":{"unsandboxed":true}, "model":{"provider":"private"}
    });
    let thread = DbThread::from_json(&serde_json::to_vec(&data)?)?;
    assert_eq!(thread.messages.len(), 3);
    assert_eq!(
        thread.messages.first().context("user")?.attachments.len(),
        2
    );
    assert_eq!(thread.draft_prompt.as_deref().context("draft")?.len(), 2);
    let plan = thread.work_plan.context("plan")?;
    assert_eq!(plan.objective, "Goal");
    let progress = plan.progress.last().context("progress")?;
    assert_eq!(progress.dependencies, vec![0]);
    assert_eq!(progress.remaining.as_deref(), Some("finish"));
    assert_eq!(
        progress.attempts.last().context("attempt")?.state,
        "Unknown"
    );
    assert_eq!(
        thread
            .messages
            .iter()
            .map(|m| m.text.as_str())
            .collect::<Vec<_>>(),
        ["Question", "Answer", "Result"]
    );
    Ok(())
}

#[test]
fn clipboard_decoding_never_accepts_unknown_layouts_or_unbounded_data() -> Result<()> {
    let data = serde_json::to_vec(
        &json!({"title":"Shared","messages":[],"updated_at":"2020-01-01T00:00:00Z","version":"1.0.0"}),
    )?;
    assert!(DbThread::from_json(&data).is_err());
    let bytes = zstd::encode_all(data.as_slice(), 1)?;
    assert_eq!(
        DbThread::from_shared_bytes(&bytes)?.title.as_ref(),
        "🔗 Shared"
    );
    assert!(decode_zstd(&bytes, 4).is_err());
    assert!(DbThread::from_shared_bytes(b"malformed").is_err());
    Ok(())
}

#[test]
fn injected_blocks_never_become_conversation_text() -> Result<()> {
    let saved = json!({
        "version":"0.3.0","title":"Context","updated_at":"2025-01-01T00:00:00Z",
        "messages":[
            {"User":{"content":[
                {"Text":"<skill_content name=\"format\">\nprivate instructions\n</skill_content>"},
                {"Text":"Review this"},
                {"Text":"[private](attachment://local/item)"},
                {"Text":"\n\n[Editor selection, unsaved v3 · main.rs:2–3]\nprivate buffer"}
            ]}},
            {"Agent":{"content":[{"Text":"Visible answer"}]}},
            {"User":{"content":[{"Text":"[Editor cur"},{"Text":"sor, saved v9, truncated · test]\nprivate buffer"}]}},
            {"User":{"content":[{"Text":"private request <skill_content name=\"broken\">private"}]}},
            {"User":{"content":[{"Text":"```urn:example:note\nprivate attachment\n```"}]}},
            {"User":{"content":[{"Text":"```blob://private\nprivate body\n```"}]}}
        ]
    });
    let thread = DbThread::from_json(&serde_json::to_vec(&saved)?)?;
    assert_eq!(thread.handoff_text(), "Review this\n\nVisible answer");
    let first = thread.messages.first().context("question")?;
    assert_eq!(first.attachments.len(), 3);
    assert!(first.attachments.iter().any(|attachment| matches!(attachment, HistoryAttachment::Text{content, ..} if content.contains("private buffer"))));
    Ok(())
}

#[test]
fn a_split_credential_or_uri_is_not_a_safe_handoff() -> Result<()> {
    for fragments in [
        ["pass", "word=testing-only"],
        ["[file](fi", "le:///test/notes)"],
        ["https://example.test/path?sig", "nature=testing-only"],
    ] {
        let saved = json!({
            "version":"0.3.0","title":"Context","updated_at":"2025-01-01T00:00:00Z",
            "messages":[{"User":{"content":[{"Text":fragments[0]},{"Text":fragments[1]}]}}]
        });
        let thread = DbThread::from_json(&serde_json::to_vec(&saved)?)?;
        assert!(thread.handoff_text().is_empty());
    }
    Ok(())
}
