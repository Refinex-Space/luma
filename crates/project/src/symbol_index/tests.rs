use super::*;
use fs::FakeFs;
use gpui::TestAppContext;
use serde_json::json;
use settings::SettingsStore;
use util::path;

async fn setup(cx: &mut TestAppContext) -> (Arc<FakeFs>, Entity<Project>) {
    cx.update(|cx| {
        let settings = SettingsStore::test(cx);
        cx.set_global(settings);
        release_channel::init(semver::Version::new(0, 0, 0), cx);
    });
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        path!("/alpha"),
        json!({
            ".git":{}, ".gitignore":"ignored.rs",
            "types.rs":"pub struct UserStore; impl UserStore { pub fn init(&self) {} }",
            "ignored.rs":"struct ShouldStayHidden;",
            "inner":{"data.rs":"struct Data;"}
        }),
    )
    .await;
    fs.insert_tree(path!("/beta"), json!({"types.rs":"pub struct UserStore;"}))
        .await;
    fs.insert_symlink(path!("/alpha/alias"), path!("/alpha/inner").into())
        .await;
    let project = Project::test(
        fs.clone(),
        [path!("/alpha").as_ref(), path!("/beta").as_ref()],
        cx,
    )
    .await;
    project.read_with(cx, |project, _| {
        project.languages().add(language::rust_lang())
    });
    (fs, project)
}

fn wait(cx: &mut TestAppContext) {
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_millis(400));
    cx.run_until_parked();
}

fn find(index: &Entity<SymbolIndex>, name: &str, cx: &TestAppContext) -> Vec<IndexedSymbol> {
    let snapshot = index.read_with(cx, |index, _| {
        assert!(!index.progress.building);
        index.snapshot()
    });
    snapshot
        .search(
            SymbolQuery {
                text: name,
                types: true,
                members: true,
                include_ignored: false,
                limit: 300,
                excluded: &HashSet::default(),
            },
            &AtomicBool::new(false),
        )
        .into_iter()
        .map(|item| item.symbol)
        .collect()
}

#[gpui::test]
async fn updates_and_removals_maintain_worktree_identity(cx: &mut TestAppContext) {
    let (fs, project) = setup(cx).await;
    let index = cx.new(|cx| SymbolIndex::new(project.clone(), cx));
    wait(cx);
    let results = find(&index, "UserStore", cx);
    assert_eq!(results.len(), 2);
    assert_ne!(
        results.first().expect("alpha").path.worktree_id,
        results.last().expect("beta").path.worktree_id
    );
    assert_eq!(find(&index, "UserStore::init", cx).len(), 1);
    assert_eq!(find(&index, "Data", cx).len(), 1);
    assert!(find(&index, "ShouldStayHidden", cx).is_empty());
    fs.insert_file(path!("/alpha/types.rs"), b"struct Replaced;".to_vec())
        .await;
    wait(cx);
    assert_eq!(find(&index, "UserStore", cx).len(), 1);
    let replaced = find(&index, "Replaced", cx);
    assert_eq!(replaced.len(), 1);
    index.read_with(cx, |index, _| {
        assert_eq!(index.progress.parsed, 1);
        assert!(index.progress.reused >= 2);
    });
    let id = replaced.first().expect("changed root").path.worktree_id;
    project.update(cx, |project, cx| project.remove_worktree(id, cx));
    wait(cx);
    assert!(find(&index, "Replaced", cx).is_empty());
    assert_eq!(find(&index, "UserStore", cx).len(), 1);
}

#[gpui::test]
async fn persistent_records_verify_file_contents_and_recover_from_corruption(
    cx: &mut TestAppContext,
) {
    let (fs, project) = setup(cx).await;
    let cache_dir = tempfile::tempdir().expect("cache directory");
    let new_index = |cx: &mut TestAppContext| {
        cx.new(|cx| SymbolIndex::test_with_cache(project.clone(), cache_dir.path().to_owned(), cx))
    };
    let first = new_index(cx);
    wait(cx);
    assert_eq!(find(&first, "UserStore", cx).len(), 2);
    let path = cache::path(cache_dir.path(), path!("/alpha").as_ref());
    let content = std::fs::read_to_string(&path).expect("cache");
    assert!(!content.contains("ShouldStayHidden") && !content.contains("impl UserStore"));
    drop(first);
    let warm = new_index(cx);
    wait(cx);
    assert_eq!(warm.read_with(cx, |index, _| index.progress.parsed), 0);
    drop(warm);
    let wrong_row = content.replacen("\"row\":0", "\"row\":1", 1);
    assert_ne!(wrong_row, content);
    std::fs::write(&path, wrong_row).expect("cache with plausible but wrong coordinate");
    let repaired = new_index(cx);
    wait(cx);
    assert_eq!(repaired.read_with(cx, |index, _| index.progress.parsed), 1);
    for symbol in find(&repaired, "Data", cx)
        .into_iter()
        .chain(find(&repaired, "UserStore", cx))
    {
        assert_eq!(symbol.point.row, 0);
    }
    drop(repaired);
    fs.insert_file(
        path!("/alpha/types.rs"),
        b"pub struct UserState; impl UserState { pub fn init(&self) {} }".to_vec(),
    )
    .await;
    wait(cx);
    let changed = new_index(cx);
    wait(cx);
    assert_eq!(find(&changed, "UserState", cx).len(), 1);
    assert_eq!(changed.read_with(cx, |index, _| index.progress.parsed), 1);
    drop(changed);
    std::fs::write(&path, b"bad json").expect("write broken cache");
    let recovered = new_index(cx);
    wait(cx);
    assert_eq!(find(&recovered, "UserState", cx).len(), 1);
    assert!(recovered.read_with(cx, |index, _| index.progress.parsed) >= 2);
    let lease = AtomicBool::new(false);
    let original = std::fs::read(&path).expect("rebuilt");
    cache::save(&path, &[], &lease).expect("cancelled write");
    assert_eq!(original, std::fs::read(path).expect("kept previous file"));
}

#[gpui::test]
async fn cancellation_and_empty_result_do_not_leave_ghosts(cx: &mut TestAppContext) {
    let (fs, project) = setup(cx).await;
    let index = cx.new(|cx| SymbolIndex::new(project.clone(), cx));
    fs.insert_file(path!("/alpha/temporary.rs"), b"struct Vanished;".to_vec())
        .await;
    fs.remove_file(path!("/alpha/temporary.rs").as_ref(), Default::default())
        .await
        .expect("remove");
    wait(cx);
    assert!(find(&index, "Vanished", cx).is_empty());
    let snapshot = index.read_with(cx, |index, _| index.snapshot());
    let cancelled = AtomicBool::new(true);
    assert!(
        snapshot
            .search(
                SymbolQuery {
                    text: "User",
                    types: true,
                    members: true,
                    include_ignored: false,
                    limit: 20,
                    excluded: &HashSet::default()
                },
                &cancelled
            )
            .is_empty()
    );
}

#[test]
fn source_positions_count_utf16_between_ordered_names() {
    let source = "🧭甲乙\n\n中文\nxyz";
    let mut coordinates = source_coordinates(source);
    assert_eq!(coordinates(1), None);
    assert_eq!(coordinates(4), Some((0, 2)));
    assert_eq!(coordinates(7), Some((0, 3)));
    assert_eq!(coordinates(12), Some((2, 0)));
    assert_eq!(coordinates(15), Some((2, 1)));
    assert_eq!(coordinates(12), None);
    assert_eq!(coordinates(source.len()), Some((3, 3)));
}

#[test]
fn overload_identity_includes_annotated_parameter_types() {
    let left = "call(@Argument(value = \"code\") int v) {}";
    let right = "call(@Argument(value = \"code\") String v) {}";
    assert_ne!(
        signature(left, &(0..4), SymbolKind::Method),
        signature(right, &(0..4), SymbolKind::Method)
    );
}

#[test]
fn overload_identity_keeps_the_boundary_between_type_and_parameter() {
    let identity = |text| signature(text, &(0..4), SymbolKind::Method);
    assert_ne!(identity("call(A bc) {}"), identity("call(Ab c) {}"));
    assert_eq!(identity("call(A bc) {}"), identity("call(A   bc) {}"));
}

#[test]
fn query_scope_accepts_java_binary_names_and_rust_paths() {
    assert_eq!(
        SymbolQuery::parts("pkg.Outer$Nested"),
        ("pkg.Outer", "Nested")
    );
    assert_eq!(SymbolQuery::parts("Foo::bar"), ("Foo", "bar"));
    assert_eq!(SymbolQuery::parts("Type#field"), ("Type", "field"));
}
