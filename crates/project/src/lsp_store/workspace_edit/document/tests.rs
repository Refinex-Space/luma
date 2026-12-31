use super::DocumentPlan;
use anyhow::Result;
use lsp::{Edit, Position, Range, TextEdit};

fn range(start: (u32, u32), end: (u32, u32)) -> Range {
    Range::new(Position::new(start.0, start.1), Position::new(end.0, end.1))
}

fn plain(start: (u32, u32), end: (u32, u32), text: &str) -> Edit {
    Edit::Plain(TextEdit::new(range(start, end), text.into()))
}

fn snippet(start: (u32, u32), end: (u32, u32), value: &str) -> Edit {
    Edit::Snippet(lsp::SnippetTextEdit {
        range: range(start, end),
        snippet: lsp::StringValue {
            kind: lsp::StringValueKind::Snippet,
            value: value.into(),
        },
        annotation_id: None,
    })
}

fn check_replay(original: &str, plan: &DocumentPlan) {
    let mut buffer = text::Buffer::new(
        text::ReplicaId::LOCAL,
        text::BufferId::new(1).expect("nonzero buffer id"),
        original,
    );
    for batch in plan.batches() {
        if batch.is_empty() {
            continue;
        }
        let before = buffer.text();
        let mut previous_end = 0;
        for (range, replacement) in batch {
            assert!(previous_end <= range.start && range.start <= range.end);
            let replaced = before.get(range.clone()).expect("valid UTF-8 range");
            assert_ne!(replaced, replacement.as_ref());
            previous_end = range.end;
        }
        buffer.edit(batch.iter().cloned());
    }
    let text = buffer.text();
    assert_eq!(text, plan.text().to_string());
    for (range, snippet) in plan.snippets() {
        assert_eq!(text.get(range.clone()), Some(snippet.text.as_str()));
    }
}

#[test]
fn workspace_edit_orders_inserts_and_deduplicates_only_replacements() -> Result<()> {
    let original = "🍵a\nz";
    let mut plan = DocumentPlan::new(original.into());
    plan.stage(vec![
        plain((0, 2), (0, 3), "!"),
        plain((1, 1), (1, 1), "?"),
        plain((0, 2), (0, 2), "+"),
        snippet((0, 2), (0, 2), "\r\n${1|中,和|}🙂$0"),
        plain((0, 0), (0, 0), "首"),
        plain((0, 2), (0, 2), "+"),
        Edit::Annotated(lsp::AnnotatedTextEdit {
            text_edit: TextEdit::new(range((0, 2), (0, 3)), "!".into()),
            annotation_id: "rename".into(),
        }),
    ])?;
    assert_eq!(plan.text().to_string(), "首🍵+\n中🙂+!\nz?");
    let [(location, parsed)] = plan.snippets() else {
        anyhow::bail!("expected a single snippet");
    };
    assert_eq!(*location, 8..16);
    let [choice, exit] = parsed.tabstops.as_slice() else {
        anyhow::bail!("expected choice and final tabstops");
    };
    assert_eq!(choice.ranges.as_slice(), std::slice::from_ref(&(1..4)));
    assert_eq!(choice.choices, Some(vec!["中".into(), "和".into()]));
    assert_eq!(exit.ranges.as_slice(), std::slice::from_ref(&(8..8)));
    check_replay(original, &plan);
    Ok(())
}

#[test]
fn workspace_edit_rebases_snippets_across_batches_until_overwritten() -> Result<()> {
    let original = "x!";
    let mut plan = DocumentPlan::new(original.into());
    plan.stage(vec![snippet((0, 1), (0, 1), "${1:🚀}")])?;
    plan.stage(vec![
        plain((0, 0), (0, 1), "é"),
        plain((0, 1), (0, 1), "中"),
        plain((0, 3), (0, 3), "+"),
    ])?;
    assert_eq!(plan.text().to_string(), "é中🚀+!");
    assert_eq!(plan.snippets().first().map(|entry| &entry.0), Some(&(5..9)));
    check_replay(original, &plan);

    plan.stage(vec![plain((0, 2), (0, 4), "z")])?;
    assert_eq!(plan.text().to_string(), "é中z+!");
    assert!(plan.snippets().is_empty());
    assert_eq!(plan.batches().len(), 3);
    check_replay(original, &plan);
    Ok(())
}

#[test]
fn workspace_edit_unchanged_replacements_keep_snippets_between_inserts() -> Result<()> {
    let original = "xabc!";
    let mut plan = DocumentPlan::new(original.into());
    plan.stage(vec![
        plain((0, 1), (0, 4), "abc"),
        snippet((0, 1), (0, 4), "${1|abc,def|}"),
    ])?;
    plan.stage(vec![
        plain((0, 1), (0, 4), "abc"),
        plain((0, 1), (0, 1), "["),
        plain((0, 4), (0, 4), "]"),
    ])?;
    assert_eq!(plan.text().to_string(), "x[abc]!");
    assert_eq!(plan.snippets().first().map(|entry| &entry.0), Some(&(2..5)));
    plan.stage(vec![snippet((0, 2), (0, 5), "${1|abc,xyz|}")])?;
    assert_eq!(
        plan.snippets(),
        &[(2..5, snippet::Snippet::parse("${1|abc,xyz|}")?)]
    );
    plan.stage(vec![plain((0, 3), (0, 3), "中")])?;
    assert!(plan.snippets().is_empty());
    check_replay(original, &plan);
    Ok(())
}

#[test]
fn workspace_edit_rejects_invalid_batch_without_changing_previous_state() -> Result<()> {
    let mut plan = DocumentPlan::new("a🚀b\n".into());
    plan.stage(vec![snippet((1, 0), (1, 0), "${1:值}")])?;
    let batches = plan.batches().to_owned();
    let snippets = plan.snippets().to_owned();
    for invalid in [
        plain((0, 2), (0, 3), "surrogate"),
        plain((0, 1), (0, 2), "surrogate"),
        plain((0, 4), (0, 1), "reversed"),
        plain((0, 4), (0, 5), "past line"),
        plain((2, 0), (2, 0), "past file"),
        snippet((1, 0), (1, 1), "${1:unclosed"),
        plain((0, 0), (0, 1), "conflict"),
        plain((0, 0), (0, 3), "overlap"),
    ] {
        assert!(
            plan.stage(vec![plain((0, 0), (0, 1), "A"), invalid])
                .is_err()
        );
        assert_eq!(plan.text().to_string(), "a🚀b\n值");
        assert_eq!(plan.batches(), batches);
        assert_eq!(plan.snippets(), snippets);
    }
    assert!(
        plan.stage(vec![
            plain((0, 0), (0, 4), "all"),
            plain((0, 1), (0, 1), "inside"),
        ])
        .is_err()
    );
    plan.stage(vec![plain((0, 0), (1, 1), "")])?;
    assert!(plan.stage(vec![plain((0, 1), (0, 1), "stale")]).is_err());
    assert_eq!(plan.text().to_string(), "");
    check_replay("a🚀b\n", &plan);
    Ok(())
}

#[test]
fn workspace_edit_multiline_diff_preserves_unchanged_lines_and_snippets() -> Result<()> {
    let original = "a\nkeep\nb\n";
    let mut plan = DocumentPlan::new(original.into());
    let edit = snippet((1, 0), (1, 4), "${1:keep}");
    plan.stage(vec![edit.clone(), edit])?;
    plan.stage(vec![plain((0, 0), (3, 0), "a\r\nkeep\r\nb\r\n")])?;
    assert!(plan.batches().iter().all(Vec::is_empty));
    plan.stage(vec![plain((0, 0), (3, 0), "start\r\nkeep\rend\n")])?;
    assert_eq!(plan.text().to_string(), "start\nkeep\nend\n");
    assert_eq!(plan.snippets().len(), 1);
    assert_eq!(
        plan.snippets().first().map(|entry| &entry.0),
        Some(&(6..10))
    );
    assert!(plan.batches().last().is_some_and(|edits| {
        edits
            .iter()
            .all(|(range, _)| range.end <= 2 || range.start >= 6)
    }));
    check_replay(original, &plan);
    Ok(())
}

#[test]
fn workspace_edit_combines_rewrites_split_across_newlines_before_diffing() -> Result<()> {
    let original = "first\nremove\nkeep\n";
    let mut plan = DocumentPlan::new(original.into());
    plan.stage(vec![
        plain((0, 5), (0, 5), "\r\nkeep"),
        plain((1, 0), (3, 0), ""),
    ])?;
    assert_eq!(plan.text().to_string(), "first\nkeep\n");
    assert_eq!(plan.batches(), &[vec![(6..13, "".into())]]);
    check_replay(original, &plan);
    Ok(())
}

#[test]
fn workspace_edit_coalesces_large_runs_of_inserts_at_an_empty_file() -> Result<()> {
    let mut plan = DocumentPlan::default();
    plan.stage(vec![plain((0, 0), (0, 0), "a"); 4096])?;
    assert_eq!(plan.text().to_string(), "a".repeat(4096));
    assert!(plan.batches().first().is_some_and(|batch| batch.len() == 1));
    check_replay("", &plan);
    Ok(())
}

#[test]
fn workspace_edit_resolves_unsorted_utf16_ranges_across_rope_chunks() -> Result<()> {
    let original = "a🚀e\u{301}中".repeat(512);
    let mut plan = DocumentPlan::new(original.clone().into());
    let edits = (0..512)
        .rev()
        .map(|index| plain((0, index * 6 + 1), (0, index * 6 + 3), "β"))
        .collect();
    plan.stage(edits)?;
    assert_eq!(plan.text().to_string(), original.replace('🚀', "β"));
    check_replay(&original, &plan);
    Ok(())
}
