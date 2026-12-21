use super::*;
use crate::trusted_worktrees::{self, PathTrust};
use gpui::TestAppContext;
use serde_json::json;

#[test]
fn rejects_mutations_paths_and_unbounded_parameters() {
    for input in [
        json!({"operation":"execute","path":"app"}),
        json!({"operation":"refactoring_impact","path":"app","apply":true}),
        json!({"operation":"project","path":"app","approved":true}),
        json!({"operation":"project","path":"/app"}),
        json!({"operation":"beans","path":"app/../src"}),
        json!({"operation":"beans","path":"app/.env"}),
        json!({"operation":"beans","path":"app","limit":100000}),
        json!({"operation":"references","path":"app","column":3}),
        json!({"operation":"references","path":"app","cursor":"invalid"}),
    ] {
        assert!(!serde_json::from_value::<Query>(input).is_ok_and(|q| q.validate().is_ok()));
    }
}

#[gpui::test]
async fn permission_visibility_paging_and_revisions(cx: &mut TestAppContext) {
    run(cx).await.expect("context gates");
}

async fn run(cx: &mut TestAppContext) -> Result<()> {
    cx.executor().allow_parking();
    cx.update(|cx| {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        trusted_worktrees::init(Default::default(), cx);
    });
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?.join("reactor");
    std::fs::create_dir(&root)?;
    for name in ["Api.java", "Other.java", "Hidden.java"] {
        std::fs::write(root.join(name), "// class FakeBean implements Customer\n")?;
    }
    std::fs::write(root.join(".gitignore"), "Hidden.java\n")?;
    let project = Project::test_with_worktree_trust(
        fs::RealFs::new(None, cx.executor()),
        [root.as_path()],
        cx,
    )
    .await;
    let session = Session::new(&project);
    let (tree, store, trust) = project.read_with(cx, |p, cx| {
        (
            p.worktrees(cx).next().expect("tree").read(cx).id(),
            p.worktree_store(),
            TrustedWorktrees::try_get_global(cx).expect("trust"),
        )
    });
    let query = Query::new(Operation::Beans, "reactor".into());
    assert!(
        cx.update(|cx| session.query(query.clone(), cx))
            .await
            .is_err()
    );
    let selected = PathTrust::Worktree(tree);
    trust.update(cx, |trust, cx| {
        trust.trust(&store, [selected.clone()].into_iter().collect(), cx)
    });
    cx.run_until_parked();
    let missing = cx.update(|cx| session.query(query.clone(), cx)).await?;
    assert!(missing.records.is_empty() && !missing.complete);
    let scope = cx.update(|cx| session.capture("reactor", cx))?;
    let batch = |names: &[&str]| {
        let mut batch = Batch::default();
        for name in names {
            batch.push(Fact::new(
                "bean",
                *name,
                root.join("Api.java"),
                "test",
                "candidate",
            ));
        }
        batch
    };
    let mut denied = batch(&["safe"]);
    for path in [
        root.join("Hidden.java"),
        root.join("Missing.java"),
        root.join(".gitignore"),
        temp.path().join("Other.java"),
    ] {
        denied.push(Fact::new("bean", "hidden", path, "test", "candidate"));
    }
    let mut outside = Fact::new(
        "bean",
        "private relation",
        root.join("Api.java"),
        "test",
        "candidate",
    );
    outside.related = Some((root.join("Hidden.java"), lsp::Range::default()));
    denied.push(outside);
    let filtered = Snapshot::build(&scope, &query, denied)?;
    assert_eq!(filtered.records.len(), 1);
    assert!(filtered.reasons.contains("filtered_evidence"));
    let first = Arc::new(Snapshot::build(
        &scope,
        &query,
        batch(&["one", "two", "three"]),
    )?);
    let original = Selection::new(first.clone(), None);
    let page = original.page(0, 2)?;
    assert_eq!(page.records.len(), 2);
    assert_eq!(original.page(2, 2)?.records.len(), 1);
    let second = Arc::new(Snapshot::build(
        &scope,
        &query,
        batch(&["two", "four", "three"]),
    )?);
    let change = Selection::new(second.clone(), Some(&first)).page(0, 10)?;
    assert!(change.incremental && !change.unchanged);
    assert_eq!(change.records.first().context("new record")?.name, "four");
    assert_eq!(
        change.removed,
        vec![first.records.first().context("old record")?.id.clone()]
    );
    assert!(
        Selection::new(second.clone(), Some(&second))
            .page(0, 10)?
            .unchanged
    );
    let more = Query {
        cursor: page.next_cursor.clone(),
        ..query.clone()
    };
    session.history.lock().pages.push_back((
        page.next_cursor.context("cursor")?,
        Arc::new(original),
        2,
    ));
    let next = cx.update(|cx| session.query(more.clone(), cx)).await?;
    assert_eq!(next.records.len(), 1);
    for forged in [
        Query {
            operation: Operation::Modules,
            ..more.clone()
        },
        Query {
            name: Some("two".into()),
            ..more.clone()
        },
    ] {
        assert!(cx.update(|cx| session.query(forged, cx)).await.is_err());
    }
    assert!(
        cx.update(|cx| Session::new(&project).query(more.clone(), cx))
            .await
            .is_err()
    );
    trust.update(cx, |trust, cx| {
        trust.restrict(store.downgrade(), [selected].into_iter().collect(), cx)
    });
    assert!(!cx.update(|cx| session.current(&next, cx)));
    assert!(cx.update(|cx| session.query(more, cx)).await.is_err());
    Ok(())
}
