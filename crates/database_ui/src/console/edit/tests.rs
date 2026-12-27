use super::*;

#[test]
fn editing_retains_all_original_columns_and_requires_an_intact_row() {
    let mut page = Page::new(&["id", "tag", "note"]);
    page.push(vec![
        Some("1234567890123456789".into()),
        None,
        Some("".into()),
    ]);
    assert_eq!(original_row(&page, 0), None);
    page.editable = true;
    assert_eq!(
        original_row(&page, 0),
        Some(vec![
            ("id".into(), Some("1234567890123456789".into())),
            ("tag".into(), None),
            ("note".into(), Some(String::new()))
        ])
    );
    assert_eq!(original_row(&page, 1), None);
    page.truncated = true;
    assert_eq!(original_row(&page, 0), None);
    page.next = Some(1);
    assert_eq!(original_row(&page, 0), None);
    page.truncated = false;
    assert!(original_row(&page, 0).is_some());
    page.editable = false;
    assert_eq!(original_row(&page, 0), None);
    page.next = None;
    page.editable = true;
    page.columns.push("other".into());
    assert_eq!(original_row(&page, 0), None);
}

use super::super::execution::tests::{sqlite_console, wait};
use database_core::Grant;
use gpui::VisualTestContext;

fn query(console: &Entity<Console>, cx: &mut VisualTestContext, statement: &str) {
    console.update_in(cx, |view, window, cx| {
        view.run_script(statement.to_owned(), window, cx)
    });
    wait(console, cx, Some((statement, "Apply once")));
    wait(console, cx, None);
    console.read_with(cx, |view, _| {
        assert!(view.error.is_none(), "{:?}", view.error)
    });
}

fn browse(console: &Entity<Console>, cx: &mut VisualTestContext) {
    console.update_in(cx, |view, window, cx| {
        view.object = Some("orders".into());
        view.execute(
            Operation::Browse {
                object: "orders".into(),
                offset: 0,
            },
            window,
            cx,
        );
    });
    wait(console, cx, None);
    console.read_with(cx, |view, _| assert!(view.can_edit(), "{:?}", view.error));
}

fn edit(
    view: &mut Console,
    row: usize,
    column: usize,
    text: &str,
    window: &mut Window,
    cx: &mut Context<Console>,
) {
    view.selection = Some(Selection::Cell(row, column));
    view.edit_cell(window, cx);
    view.stage_visual_edit(text, window, cx);
}

impl Console {
    pub(in crate::console) fn stage_visual_edit(
        &mut self,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let draft = self.edit.as_mut().expect("cell editor");
        draft.null = false;
        draft
            .value
            .update(cx, |value, cx| value.set_text(text.to_owned(), window, cx));
        self.submit_edit(false, window, cx);
        assert!(self.edit.is_none(), "{:?}", self.error);
    }
}

fn review(console: &Entity<Console>, cx: &mut VisualTestContext) -> Uuid {
    console.update_in(cx, |view, window, cx| view.review_edits(window, cx));
    wait(console, cx, None);
    console.read_with(cx, |view, cx| {
        let panel = view.pending.panel.as_ref().expect("review");
        let Preview::Changes(batch) = &panel.preview else {
            panic!("Expected grid changes")
        };
        let text = panel.editor.read(cx).text(cx);
        assert!(text.contains("PK") && text.contains("orders"));
        batch.id()
    })
}

fn submit(console: &Entity<Console>, cx: &mut VisualTestContext, id: Uuid, choice: &str) {
    console.update_in(cx, |view, window, cx| {
        view.accept_preview(window, cx);
        assert!(view.pending.busy());
        view.stop(window, cx);
        view.accept_preview(window, cx);
        assert_eq!(view.pending.submitting, Some(id));
    });
    wait(console, cx, Some((&id.to_string(), choice)));
    wait(console, cx, None);
}

#[gpui::test]
async fn composite_conflict_keeps_drafts_and_rebases_only_after_comparison(
    cx: &mut gpui::TestAppContext,
) {
    let directory = tempfile::tempdir().expect("test db");
    let (console, cx) = sqlite_console(cx, &directory, Grant::None).await;
    query(
        &console,
        cx,
        "CREATE TABLE orders(tenant INTEGER, id INTEGER, title TEXT, note TEXT, PRIMARY KEY(tenant,id))",
    );
    query(
        &console,
        cx,
        "INSERT INTO orders VALUES (1,1,'first',NULL),(1,2,'second',NULL)",
    );
    browse(&console, cx);
    console.update_in(cx, |view, window, cx| {
        edit(view, 0, 2, "local-a", window, cx);
        edit(view, 0, 3, "typed", window, cx);
        edit(view, 1, 2, "local-b", window, cx);
        assert_eq!(view.pending.rows.0.len(), 2);
        let page = view.page.clone().expect("page");
        let (_, text) = view
            .pending
            .rows
            .preview(page, 26)
            .expect("preview on second page");
        assert!(text.starts_with("#26  UPDATE") && text.contains("#27  UPDATE"));
        assert!(view.has_drafts());
        view.refresh_rows(window, cx);
        assert!(view.running.is_none());
        view.undo_edit(window, cx);
        assert_eq!(view.pending.rows.0.len(), 1);
        view.move_edit(true, window, cx);
        assert_eq!(view.pending.rows.0.len(), 2);
    });
    let id = review(&console, cx);
    submit(&console, cx, id, "Cancel");
    console.read_with(cx, |view, _| {
        assert!(view.has_drafts() && view.pending.unknown.is_none())
    });
    let id = review(&console, cx);
    let other = cx.update(|window, cx| {
        let view = console.read(cx);
        DatabasePanel::run(
            view.panel.clone(),
            view.source.clone(),
            Operation::Query("UPDATE orders SET note='other' WHERE id=2".into()),
            window,
            cx,
        )
    });
    let deadline = Instant::now() + std::time::Duration::from_secs(10);
    while !cx.has_pending_prompt() {
        cx.run_until_parked();
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    cx.simulate_prompt_answer("Apply once");
    assert_eq!(other.await.expect("other write").affected, 1);
    submit(&console, cx, id, "Apply once");
    console.update_in(cx, |view, window, cx| {
        assert_eq!(view.pending.conflict, Some(1), "{:?}", view.error);
        assert_eq!(view.pending.rows.0.len(), 2);
        assert!(view.can_edit());
        view.reload_edits(window, cx);
    });
    wait(&console, cx, None);
    console.update_in(cx, |view, window, cx| {
        let panel = view.pending.panel.as_ref().expect("reloaded");
        let text = panel.editor.read(cx).text(cx);
        assert!(text.contains("other") && text.contains("local-b"));
        view.accept_preview(window, cx);
        assert_eq!(view.pending.rows.0.len(), 2);
        let page = view.page.as_ref().expect("live page");
        assert_eq!(page.rows[0][2].as_deref(), Some("first"));
        assert_eq!(page.rows[1][3].as_deref(), Some("other"));
    });
    let id = review(&console, cx);
    submit(&console, cx, id, "Apply once");
    console.read_with(cx, |view, _| {
        assert!(!view.has_drafts() && view.can_edit(), "{:?}", view.error);
        let page = view.page.as_ref().expect("committed page");
        assert_eq!(page.rows[0][2].as_deref(), Some("local-a"));
        assert_eq!(page.rows[1][2].as_deref(), Some("local-b"));
        assert_eq!(page.rows[1][3].as_deref(), Some("other"));
    });
    let audit = std::fs::read_to_string(directory.path().join("audit.log")).expect("audit");
    assert_eq!(
        audit
            .lines()
            .filter(|line| line.contains(&id.to_string()) && line.ends_with("approved-dispatch"))
            .count(),
        1
    );
    assert!(!audit.contains("local-b"));
}

#[gpui::test]
async fn paste_is_reviewed_locally_and_unknown_results_cannot_be_reissued(
    cx: &mut gpui::TestAppContext,
) {
    let directory = tempfile::tempdir().expect("test db");
    let (console, cx) = sqlite_console(cx, &directory, Grant::None).await;
    query(
        &console,
        cx,
        "CREATE TABLE orders (id INTEGER PRIMARY KEY, label TEXT, note TEXT DEFAULT 'default')",
    );
    browse(&console, cx);
    console.update_in(cx, |view, window, cx| {
        view.add_row(false, window, cx);
        assert_eq!(view.draft_value(0, 0, None), Some("DEFAULT"));
        edit(view, 0, 1, "first", window, cx);
        view.add_row(true, window, cx);
        assert_eq!(view.draft_value(1, 1, None), Some("first"));
        assert_eq!(view.draft_value(1, 0, None), Some("DEFAULT"));
        view.submit_edit(true, window, cx);
        assert_eq!(view.pending.rows.0.len(), 1);
        view.undo_edit(window, cx);
        assert_eq!(view.pending.rows.0.len(), 2);
        view.discard_edits(cx);
        view.selection = None;
        cx.write_to_clipboard(ClipboardItem::new_string("label\tid\nfirst\tbad".into()));
        view.paste_cells(window, cx);
    });
    wait(&console, cx, None);
    console.update_in(cx, |view, window, cx| {
        let panel = view.pending.panel.as_ref().expect("paste review");
        assert!(matches!(&panel.preview, Preview::Paste(None)));
        assert!(panel.editor.read(cx).text(cx).contains("Invalid value"));
        view.cancel_edit(window, cx);
        assert!(!view.has_drafts());
        cx.write_to_clipboard(ClipboardItem::new_string(
            "label\tnote\n\"图\n表\t\"\"引号\"\"\"\t\\N\nNULL\t\"\"".into(),
        ));
        view.paste_cells(window, cx);
    });
    wait(&console, cx, None);
    console.update_in(cx, |view, window, cx| {
        assert!(view.pending.rows.0.is_empty());
        view.accept_preview(window, cx);
        assert_eq!(view.pending.rows.0.len(), 2);
        assert_eq!(view.draft_value(0, 1, None), Some("图\n表\t\"引号\""));
        assert_eq!(view.draft_value(0, 2, None), None);
        assert_eq!(view.draft_value(1, 1, None), Some("NULL"));
        assert_eq!(view.draft_value(1, 2, None), Some(""));
        assert!(view.page.as_ref().is_some_and(|page| page.rows.is_empty()));
    });
    let id = review(&console, cx);
    submit(&console, cx, id, "Apply once");
    console.update_in(cx, |view, window, cx| {
        assert!(view.page.as_ref().is_some_and(|page| page.rows.len() == 2));
        view.selection = Some(Selection::Row(0));
        view.submit_edit(true, window, cx);
        assert_eq!(view.draft_marker(0, None), Some("− "));
        let page = view.page.clone().expect("rows");
        let batch = view.pending.rows.batch(page).expect("review");
        let id = batch.id();
        // An unexpected receipt cannot prove that a write is safe to repeat.
        view.finish_batch(batch, Ok(Page::default()), window, cx);
        assert_eq!(view.pending.unknown_id(), Some(id));
        assert!(!view.can_edit());
        view.undo_edit(window, cx);
        view.review_edits(window, cx);
        assert!(view.running.is_none() && view.has_drafts());
        view.reload_edits(window, cx);
    });
    wait(&console, cx, None);
    console.update_in(cx, |view, window, cx| {
        assert!(matches!(
            view.pending.panel.as_ref().map(|panel| &panel.preview),
            Some(Preview::Reload {
                corrected: None,
                ..
            })
        ));
        view.accept_preview(window, cx);
        assert!(!view.has_drafts() && view.can_edit());
    });
}

#[gpui::test]
async fn preview_promotes_on_edit_and_closing_requires_explicit_discard(
    cx: &mut gpui::TestAppContext,
) {
    let directory = tempfile::tempdir().expect("database");
    let (query_view, cx) = sqlite_console(cx, &directory, Grant::None).await;
    query(
        &query_view,
        cx,
        "CREATE TABLE orders (id INTEGER PRIMARY KEY, title TEXT)",
    );
    query(&query_view, cx, "INSERT INTO orders VALUES (1,'initial')");
    let (workspace, panel, source) = query_view.read_with(cx, |view, cx| {
        (
            view.panel.read(cx).workspace.upgrade().expect("workspace"),
            view.panel.clone(),
            view.source.clone(),
        )
    });
    cx.update(|window, cx| {
        preview_table(panel.clone(), source.clone(), "orders".into(), window, cx)
    });
    cx.run_until_parked();
    let table = workspace
        .read_with(cx, |workspace, cx| workspace.active_item_as::<Console>(cx))
        .expect("preview");
    assert_ne!(table, query_view);
    wait(&table, cx, None);
    table.update_in(cx, |view, window, cx| {
        edit(view, 0, 1, "unsent", window, cx);
        assert!(view.has_drafts());
    });
    cx.run_until_parked();
    let id = table.entity_id();
    let pane = workspace
        .read_with(cx, |workspace, _| workspace.pane_for_item_id(id))
        .expect("open pane");
    assert_ne!(
        pane.read_with(cx, |pane, _| pane.preview_item_id()),
        Some(id)
    );
    let attempt = workspace.update_in(cx, |workspace, window, cx| {
        workspace.prepare_to_close(workspace::CloseIntent::CloseWindow, window, cx)
    });
    crate::tests::wait_for_prompt(cx, "orders");
    cx.simulate_prompt_answer("Cancel");
    assert!(!attempt.await.expect("workspace close decision"));
    for answer in ["Cancel", "Discard"] {
        let attempt = pane.update_in(cx, |pane, window, cx| {
            pane.close_item_by_id(id, workspace::SaveIntent::Close, window, cx)
        });
        crate::tests::wait_for_prompt(cx, "orders");
        cx.simulate_prompt_answer(answer);
        attempt.await.expect("close decision");
        cx.run_until_parked();
        assert_eq!(
            workspace.read_with(cx, |workspace, _| workspace.pane_for_item_id(id).is_some()),
            answer == "Cancel"
        );
    }
    browse(&query_view, cx);
    query_view.read_with(cx, |view, _| {
        assert_eq!(
            view.page
                .as_ref()
                .and_then(|page| page.rows.first()?.get(1)?.as_deref()),
            Some("initial")
        )
    });
}
