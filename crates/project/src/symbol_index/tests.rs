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
async fn navigation_reuses_only_live_parses_and_rechecks_the_destination(cx: &mut TestAppContext) {
    let (fs, project) = setup(cx).await;
    let directory = tempfile::tempdir().expect("cache directory");
    let create = |cx: &mut TestAppContext| {
        cx.new(|cx| SymbolIndex::test_with_cache(project.clone(), directory.path().to_owned(), cx))
    };
    let index = create(cx);
    wait(cx);
    let symbol = find(&index, "Data", cx).pop().expect("Data declaration");
    let buffer = project
        .update(cx, |project, cx| {
            project.open_buffer(symbol.path.clone(), cx)
        })
        .await
        .expect("target buffer");
    wait(cx);
    let locate = |index: &Entity<SymbolIndex>, symbol: IndexedSymbol, cx: &mut TestAppContext| {
        index.update(cx, |index, cx| {
            index.resolve_in_buffer(symbol, buffer.clone(), false, cx)
        })
    };
    let target = locate(&index, symbol.clone(), cx)
        .await
        .expect("revalidation")
        .expect("fresh");
    assert!(target.reused_index);
    assert_eq!(
        cx.read(|cx| target.current_range(cx)),
        Some(symbol.range.clone())
    );
    buffer.update(cx, |buffer, _| {
        buffer.set_encoding(encoding_rs::WINDOWS_1252)
    });
    assert!(cx.read(|cx| target.current_range(cx)).is_none());
    buffer.update(cx, |buffer, _| buffer.set_encoding(encoding_rs::UTF_8));
    let queued = locate(&index, symbol.clone(), cx);
    buffer.update(cx, |buffer, cx| {
        buffer.set_line_ending(language::LineEnding::Windows, cx)
    });
    assert!(queued.await.expect("line endings changed").is_none());
    buffer.update(cx, |buffer, cx| {
        buffer.set_line_ending(language::LineEnding::Unix, cx)
    });
    let mut wrong = symbol.clone();
    wrong.signature = 1;
    assert!(
        locate(&index, wrong, cx)
            .await
            .expect("signature")
            .is_none()
    );
    let mut wrong = symbol.clone();
    wrong.path = find(&index, "init", cx).pop().expect("other file").path;
    assert!(locate(&index, wrong, cx).await.expect("path").is_none());

    drop(index);
    let cached = create(cx);
    wait(cx);
    assert!(cached.read_with(cx, |index, _| index.progress().reused > 0));
    let from_disk = locate(&cached, symbol.clone(), cx)
        .await
        .expect("cache")
        .expect("current");
    assert!(!from_disk.reused_index);

    buffer.update(cx, |buffer, cx| buffer.edit([(0..0, "// λ\n")], None, cx));
    wait(cx);
    assert!(cx.read(|cx| target.current_range(cx)).is_none());
    let moved = locate(&cached, symbol.clone(), cx)
        .await
        .expect("edits")
        .expect("moved declaration");
    assert!(!moved.reused_index);
    let shift = "// λ\n".len();
    assert_eq!(
        cx.read(|cx| moved.current_range(cx)),
        Some(symbol.range.start + shift..symbol.range.end + shift)
    );
    buffer.update(cx, |buffer, cx| buffer.set_language(None, cx));
    assert!(cx.read(|cx| moved.current_range(cx)).is_none());
    fs.remove_file(path!("/alpha/inner/data.rs").as_ref(), Default::default())
        .await
        .expect("remove fixture");
    wait(cx);
    assert!(
        locate(&cached, symbol, cx)
            .await
            .expect("removed")
            .is_none()
    );
}

#[gpui::test]
async fn navigation_rechecks_path_policy_and_worktree_before_selection(cx: &mut TestAppContext) {
    let (_, project) = setup(cx).await;
    let index = cx.new(|cx| SymbolIndex::new(project.clone(), cx));
    wait(cx);
    let symbol = find(&index, "Data", cx).pop().expect("Data declaration");
    let buffer = project
        .update(cx, |project, cx| {
            project.open_buffer(symbol.path.clone(), cx)
        })
        .await
        .expect("destination");
    wait(cx);
    let locate = |cx: &mut TestAppContext| {
        index.update(cx, |index, cx| {
            index.resolve_in_buffer(symbol.clone(), buffer.clone(), false, cx)
        })
    };
    let target = locate(cx).await.expect("current").expect("visible");
    let queued = locate(cx);
    cx.update_global::<SettingsStore, _>(|store, cx| {
        store.update_user_settings(cx, |user| {
            user.project.worktree.private_files =
                Some(serde_json::from_value(json!(["**/data.rs"])).expect("private file"));
        });
    });
    assert!(cx.read(|cx| target.current_range(cx)).is_none());
    assert!(queued.await.expect("privacy changed").is_none());
    cx.update_global::<SettingsStore, _>(|store, cx| {
        store.update_user_settings(cx, |user| user.project.worktree.private_files = None);
    });
    wait(cx);
    let target = locate(cx).await.expect("restored").expect("visible");
    let queued = locate(cx);
    project.update(cx, |project, cx| {
        project.remove_worktree(symbol.path.worktree_id, cx)
    });
    assert!(cx.read(|cx| target.current_range(cx)).is_none());
    assert!(queued.await.expect("removed root").is_none());
}

#[gpui::test]
async fn navigation_rejects_a_new_disk_state_before_the_buffer_reloads(cx: &mut TestAppContext) {
    let (_, project) = setup(cx).await;
    let index = cx.new(|cx| SymbolIndex::new(project.clone(), cx));
    wait(cx);
    let symbol = find(&index, "Data", cx).pop().expect("Data declaration");
    let buffer = project
        .update(cx, |project, cx| {
            project.open_buffer(symbol.path.clone(), cx)
        })
        .await
        .expect("destination");
    wait(cx);
    let target = index
        .update(cx, |index, cx| {
            index.resolve_in_buffer(symbol, buffer.clone(), false, cx)
        })
        .await
        .expect("revalidation")
        .expect("fresh file");
    cx.update(|cx| {
        let version = buffer.read(cx).version();
        let mut file = worktree::File::from_dyn(buffer.read(cx).file())
            .expect("local file")
            .clone();
        if let language::DiskState::Present { size, .. } = &mut file.disk_state {
            *size += 1;
        }
        buffer.update(cx, |buffer, cx| buffer.file_updated(Arc::new(file), cx));
        assert_eq!(version, buffer.read(cx).version());
        assert!(target.current_range(cx).is_none());
    });
}

#[gpui::test]
async fn navigation_reparses_normalized_text_and_renamed_overlays(cx: &mut TestAppContext) {
    let (fs, project) = setup(cx).await;
    fs.insert_file(
        path!("/alpha/inner/data.rs"),
        b"// note\r\nstruct Data;\r\n".to_vec(),
    )
    .await;
    let index = cx.new(|cx| SymbolIndex::new(project.clone(), cx));
    wait(cx);
    let symbol = find(&index, "Data", cx).pop().expect("normalized symbol");
    let buffer = project
        .update(cx, |project, cx| {
            project.open_buffer(symbol.path.clone(), cx)
        })
        .await
        .expect("target");
    wait(cx);
    let locate = |cx: &mut TestAppContext| {
        index.update(cx, |index, cx| {
            index.resolve_in_buffer(symbol.clone(), buffer.clone(), false, cx)
        })
    };
    let target = locate(cx).await.expect("revalidation").expect("normalized");
    assert!(!target.reused_index);
    let range = cx
        .read(|cx| target.current_range(cx))
        .expect("normalized range");
    assert_eq!(range, symbol.range);
    buffer.update(cx, |buffer, cx| buffer.edit([(range, "Renamed")], None, cx));
    wait(cx);
    assert!(locate(cx).await.expect("overlay").is_none());
}

#[gpui::test]
async fn java_application_prefilter_skips_only_unchanged_indexed_sources(cx: &mut TestAppContext) {
    let (fs, project) = setup(cx).await;
    let source = include_bytes!("../debugger/java/fixtures/launch/LaunchProbe.java");
    fs.insert_file(path!("/alpha/LaunchProbe.java"), source.to_vec())
        .await;
    let index = cx.new(|cx| SymbolIndex::new(project.clone(), cx));
    wait(cx);
    let snapshot = index.read_with(cx, |index, _| index.snapshot());
    let tree = project.read_with(cx, |project, cx| {
        project
            .find_worktree(std::path::Path::new(path!("/alpha/LaunchProbe.java")), cx)
            .expect("worktree")
            .0
    });
    let before = tree.read_with(cx, |tree, _| tree.snapshot());
    let file = before
        .entry_for_path(util::rel_path::rel_path("LaunchProbe.java"))
        .expect("source");
    assert_eq!(
        snapshot
            .declaration_presence(&before, "java", "main")
            .get(&file.id),
        Some(&true)
    );
    assert_eq!(
        snapshot
            .declaration_presence(&before, "java", "missing")
            .get(&file.id),
        Some(&false)
    );
    assert!(
        !snapshot
            .declaration_presence(&before, "rs", "main")
            .contains_key(&file.id)
    );
    fs.insert_file(path!("/alpha/LaunchProbe.java"), Vec::new())
        .await;
    wait(cx);
    let after = tree.read_with(cx, |tree, _| tree.snapshot());
    assert!(
        snapshot
            .declaration_presence(&after, "java", "main")
            .is_empty()
    );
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

#[test]
fn completing_later_segments_does_not_wait_for_a_slow_file_or_shuffle_records() {
    let end = 16 + FILES_PER_SEGMENT + 3;
    let mut batches = SegmentBatches::new(end, true, true);
    for ordinal in (1..8).rev() {
        assert!(batches.finish(ordinal, ordinal).is_none());
    }
    for group in [8..16, 16..(end - 3), (end - 3)..end] {
        let mut published = None;
        for ordinal in group.clone().rev() {
            let ready = batches.finish(ordinal, ordinal);
            if let Some(ready) = ready {
                assert!(published.is_none());
                published = Some(ready.collect::<Vec<_>>());
            }
        }
        assert_eq!(
            published.expect("independent batch"),
            group.collect::<Vec<_>>()
        );
    }
    assert_eq!(
        batches
            .finish(0, 0)
            .expect("slow batch")
            .collect::<Vec<_>>(),
        (0..8).collect::<Vec<_>>()
    );
    assert!(batches.pending.is_empty());
    for initial in [true, false] {
        for count in [1, 7, 8, 9, 15, 16, 17, 95, 96, 97, 112, 113, 450] {
            let mut batches = SegmentBatches::new(count, initial, false);
            let mut all = Vec::new();
            for ordinal in 0..count {
                if let Some(items) = batches.finish(ordinal, ordinal) {
                    all.extend(items);
                }
            }
            assert_eq!(all, (0..count).collect::<Vec<_>>());
            assert!(batches.pending.is_empty());
        }
    }
}

#[gpui::test]
async fn interactive_request_wakes_initial_roots_but_not_edit_debounce(cx: &mut TestAppContext) {
    let (fs, project) = setup(cx).await;
    let index = cx.new(|cx| SymbolIndex::new(project.clone(), cx));
    cx.run_until_parked();
    assert!(index.read_with(cx, |index, _| index.progress().building));
    index.read_with(cx, |index, _| index.prioritize("UserStore"));
    cx.run_until_parked();
    assert_eq!(find(&index, "UserStore", cx).len(), 2);
    fs.insert_file(path!("/alpha/types.rs"), b"struct NewStore;".to_vec())
        .await;
    cx.run_until_parked();
    index.read_with(cx, |index, _| index.prioritize("NewStore"));
    cx.run_until_parked();
    assert!(index.read_with(cx, |index, _| index.progress().building));
    wait(cx);
    assert_eq!(find(&index, "NewStore", cx).len(), 1);
}

#[gpui::test]
async fn a_damaged_block_reparses_only_its_source_and_a_bad_directory_is_discarded(
    cx: &mut TestAppContext,
) {
    let (_, project) = setup(cx).await;
    let directory = tempfile::tempdir().expect("cache");
    let open = |cx: &mut TestAppContext| {
        cx.new(|cx| SymbolIndex::test_with_cache(project.clone(), directory.path().to_owned(), cx))
    };
    let initial = open(cx);
    wait(cx);
    drop(initial);
    let path = cache::path(directory.path(), path!("/alpha").as_ref());
    let mut bytes = std::fs::read(&path).expect("written");
    *bytes.first_mut().expect("first record") = b'!';
    std::fs::write(&path, &bytes).expect("damage one block");
    let repaired = open(cx);
    wait(cx);
    assert_eq!(find(&repaired, "UserStore", cx).len(), 2);
    assert_eq!(find(&repaired, "Data", cx).len(), 1);
    assert_eq!(
        repaired.read_with(cx, |index, _| index.progress().parsed),
        1
    );
    drop(repaired);
    let mut bytes = std::fs::read(&path).expect("rewritten");
    bytes.truncate(bytes.len().saturating_sub(8));
    std::fs::write(&path, &bytes).expect("truncate directory");
    let fresh = open(cx);
    wait(cx);
    assert_eq!(find(&fresh, "Data", cx).len(), 1);
    assert_eq!(fresh.read_with(cx, |index, _| index.progress().parsed), 2);
    assert_eq!(fresh.read_with(cx, |index, _| index.progress().reused), 1);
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
    let invalid_container = content.replacen("\"container\":0", "\"container\":9", 1);
    assert_ne!(content, invalid_container);
    std::fs::write(&path, invalid_container).expect("out-of-bounds container");
    let recovered = new_index(cx);
    wait(cx);
    assert_eq!(recovered.read_with(cx, |index, _| index.progress.parsed), 1);
    assert_eq!(find(&recovered, "UserStore", cx).len(), 2);
    drop(recovered);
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
    let lease = cache::WriteLease::new(path.clone());
    lease.cancel();
    let original = std::fs::read(&path).expect("rebuilt");
    lease
        .save(&[], &cache::Repairs::default())
        .expect("cancelled write");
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

#[gpui::test]
async fn busy_root_cannot_starve_or_replace_an_independent_index(cx: &mut TestAppContext) {
    let (fs, project) = setup(cx).await;
    let index = cx.new(|cx| SymbolIndex::new(project.clone(), cx));
    cx.run_until_parked();
    let beta = project.read_with(cx, |project, cx| {
        project
            .find_project_path(path!("/beta/types.rs"), cx)
            .expect("beta")
            .worktree_id
    });
    for revision in 0..5 {
        cx.executor().advance_clock(Duration::from_millis(70));
        fs.insert_file(
            path!("/beta/types.rs"),
            format!("struct Revision{revision};").into_bytes(),
        )
        .await;
        cx.run_until_parked();
    }
    let retained = index.read_with(cx, |index, _| {
        assert!(index.progress().building);
        let segment = index
            .snapshot
            .segments
            .iter()
            .find(|segment| segment.root != beta)
            .expect("independent root");
        assert!(
            segment.files.iter().any(|file| file
                .data
                .records
                .iter()
                .any(|record| record.name == "Data"))
        );
        segment.clone()
    });
    wait(cx);
    assert_eq!(find(&index, "Revision4", cx).len(), 1);
    assert!(find(&index, "Revision3", cx).is_empty());
    assert!(index.read_with(cx, |index, _| {
        index
            .snapshot
            .segments
            .iter()
            .any(|segment| Arc::ptr_eq(segment, &retained))
    }));
    project.update(cx, |project, cx| project.remove_worktree(beta, cx));
    wait(cx);
    assert!(find(&index, "Revision4", cx).is_empty());
}

#[gpui::test]
async fn incremental_index_reuses_postings_and_matches_a_fresh_scan(cx: &mut TestAppContext) {
    let (fs, project) = setup(cx).await;
    let mut code = serde_json::Map::new();
    for number in 0..260 {
        code.insert(
            format!("source_{number}.rs"),
            format!("struct Item{number};").into(),
        );
    }
    fs.insert_tree(path!("/alpha/many"), serde_json::Value::Object(code))
        .await;
    cx.run_until_parked();
    let index = cx.new(|cx| SymbolIndex::new(project.clone(), cx));
    wait(cx);
    let previous = index.read_with(cx, |index, _| index.snapshot());
    let untouched = previous
        .segments
        .iter()
        .find(|segment| {
            segment.files.len() == FILES_PER_SEGMENT
                && segment
                    .files
                    .iter()
                    .all(|file| !file.path.path.as_unix_str().ends_with("source_25.rs"))
        })
        .expect("large untouched segment")
        .clone();
    for version in 0..5 {
        fs.insert_file(
            path!("/alpha/many/source_25.rs"),
            format!("struct Current{version};").into_bytes(),
        )
        .await;
        cx.run_until_parked();
    }
    wait(cx);
    index.read_with(cx, |index, _| {
        assert_eq!(index.progress.parsed, 1);
        assert!(
            index
                .snapshot
                .segments
                .iter()
                .any(|segment| Arc::ptr_eq(segment, &untouched))
        );
    });
    assert!(
        find(&index, "Item25", cx)
            .iter()
            .all(|hit| hit.name != "Item25")
    );
    assert_eq!(find(&index, "Current4", cx).len(), 1);
    let fresh = cx.new(|cx| SymbolIndex::new(project, cx));
    wait(cx);
    let records = |index: &Entity<SymbolIndex>, cx: &TestAppContext| {
        index.read_with(cx, |index, _| {
            let mut result = Vec::new();
            for segment in &index.snapshot.segments {
                for file in &segment.files {
                    for record in &file.data.records {
                        result.push((
                            file.path.clone(),
                            record.name.clone(),
                            record.range.start,
                            record.range.end,
                        ));
                    }
                }
            }
            result.sort();
            result
        })
    };
    assert_eq!(records(&index, cx), records(&fresh, cx));
}

#[gpui::test]
async fn symbol_index_branch_switch_retires_removed_renamed_and_ignored_declarations(
    cx: &mut TestAppContext,
) {
    let (fs, project) = setup(cx).await;
    let git = PathBuf::from(path!("/alpha/.git"));
    fs.set_branch_name(&git, Some("main"));
    let index = cx.new(|cx| SymbolIndex::new(project, cx));
    wait(cx);
    assert_eq!(find(&index, "Data", cx).len(), 1);
    fs.pause_events();
    fs.set_branch_name(&git, Some("experiment"));
    fs.insert_file(path!("/alpha/.gitignore"), b"types.rs\n".to_vec())
        .await;
    fs.remove_file(path!("/alpha/inner/data.rs").as_ref(), Default::default())
        .await
        .expect("deleted on experiment");
    fs.insert_file(path!("/alpha/inner/price.rs"), b"struct Price;".to_vec())
        .await;
    fs.unpause_events_and_flush();
    wait(cx);
    assert!(find(&index, "Data", cx).is_empty());
    assert_eq!(find(&index, "UserStore", cx).len(), 1);
    assert_eq!(find(&index, "Price", cx).len(), 1);
    assert_eq!(find(&index, "ShouldStayHidden", cx).len(), 1);
    fs.pause_events();
    fs.set_branch_name(&git, Some("main"));
    fs.insert_file(path!("/alpha/.gitignore"), b"ignored.rs\n".to_vec())
        .await;
    fs.insert_file(path!("/alpha/inner/data.rs"), b"struct Data;".to_vec())
        .await;
    fs.remove_file(path!("/alpha/inner/price.rs").as_ref(), Default::default())
        .await
        .expect("deleted on main");
    fs.unpause_events_and_flush();
    wait(cx);
    assert_eq!(find(&index, "Data", cx).len(), 1);
    assert!(find(&index, "Price", cx).is_empty());
    assert_eq!(find(&index, "UserStore", cx).len(), 2);
    assert!(find(&index, "ShouldStayHidden", cx).is_empty());
}

async fn resolve_both_roots(
    index: &Entity<SymbolIndex>,
    project: &Entity<Project>,
    cx: &mut TestAppContext,
) -> (ResolvedDeclaration, ResolvedDeclaration) {
    let alpha = find(index, "Data", cx).pop().expect("alpha");
    let beta = find(index, "UserStore", cx)
        .into_iter()
        .find(|symbol| symbol.path.worktree_id != alpha.path.worktree_id)
        .expect("beta");
    let mut results = Vec::new();
    for symbol in [alpha, beta] {
        let buffer = project
            .update(cx, |project, cx| {
                project.open_buffer(symbol.path.clone(), cx)
            })
            .await
            .expect("open declaration");
        wait(cx);
        let resolved = index
            .update(cx, |index, cx| {
                index.resolve_in_buffer(symbol, buffer, false, cx)
            })
            .await
            .expect("resolve")
            .expect("current");
        results.push(resolved);
    }
    let beta = results.pop().expect("beta");
    let alpha = results.pop().expect("alpha");
    assert!(cx.read(|cx| alpha.current_range(cx).is_some() && beta.current_range(cx).is_some()));
    (alpha, beta)
}

#[gpui::test]
async fn build_only_changes_retire_only_the_affected_root_destination(cx: &mut TestAppContext) {
    let (fs, project) = setup(cx).await;
    let index = cx.new(|cx| SymbolIndex::new(project.clone(), cx));
    wait(cx);
    for (file, text) in [
        (
            path!("/alpha/Cargo.toml"),
            "[features]\ndefault = [\"fast\"]\nfast = []\n",
        ),
        (
            path!("/alpha/package.json"),
            r#"{"exports":{".":{"import":"./client.js","require":"./server.js"}}}"#,
        ),
        (
            path!("/alpha/tsconfig.json"),
            r#"{"compilerOptions":{"customConditions":["browser"]}}"#,
        ),
        (path!("/alpha/pom.xml"), "<project/>"),
        (
            path!("/alpha/gradle-wrapper.properties"),
            "distributionBase=GRADLE_USER_HOME",
        ),
        (path!("/alpha/common.gradle.kts"), "plugins {}"),
        (path!("/alpha/module-info.java"), "module app {}"),
        (path!("/alpha/toolchains.xml"), "<toolchains/>"),
    ] {
        let (alpha, beta) = resolve_both_roots(&index, &project, cx).await;
        fs.insert_file(file, text.as_bytes().to_vec()).await;
        cx.run_until_parked();
        assert!(
            cx.read(|cx| alpha.current_range(cx).is_none()),
            "stale after {file:?}"
        );
        assert!(
            cx.read(|cx| beta.current_range(cx).is_some()),
            "unrelated root invalidated"
        );
        wait(cx);
        assert!(
            cx.read(|cx| alpha.current_range(cx).is_none()),
            "old destination revived"
        );
        assert!(cx.read(|cx| beta.current_range(cx).is_some()));
    }
}

#[gpui::test]
async fn slow_root_read_cannot_consume_the_only_parser_slot(cx: &mut TestAppContext) {
    let (fs, project) = setup(cx).await;
    let index = cx.new(|cx| SymbolIndex::new(project.clone(), cx));
    wait(cx);
    index.update(cx, |index, _| index.permits = Arc::new(Semaphore::new(1)));
    let (release, blocked) = futures::channel::oneshot::channel();
    let reading = Arc::new(AtomicBool::new(false));
    fs.before_load_bytes(
        path!("/alpha/types.rs"),
        Box::pin({
            let reading = reading.clone();
            async move {
                reading.store(true, Ordering::Release);
                blocked.await.expect("slow file released");
            }
        }),
    );
    fs.insert_file(path!("/alpha/types.rs"), b"struct AlphaAfterWait;".to_vec())
        .await;
    wait(cx);
    assert!(reading.load(Ordering::Acquire));
    fs.insert_file(path!("/beta/types.rs"), b"struct BetaReady;".to_vec())
        .await;
    wait(cx);
    let hits = index.read_with(cx, |index, _| {
        assert!(index.progress().building);
        index.snapshot().search(
            SymbolQuery {
                text: "BetaReady",
                types: true,
                members: true,
                include_ignored: false,
                limit: 5,
                excluded: &HashSet::default(),
            },
            &AtomicBool::new(false),
        )
    });
    assert_eq!(hits.len(), 1, "one slow read blocked an independent root");
    release.send(()).expect("resume alpha");
    wait(cx);
    assert_eq!(find(&index, "AlphaAfterWait", cx).len(), 1);
}

#[gpui::test]
async fn cancellation_invalidates_held_destinations_without_restarting_visible_siblings(
    cx: &mut TestAppContext,
) {
    let (fs, project) = setup(cx).await;
    let index = cx.update(|cx| SymbolIndex::shared(project.clone(), cx));
    let other = cx.update(|cx| SymbolIndex::shared(project.clone(), cx));
    assert_eq!(index, other);
    let initial = index.read_with(cx, |index, _| index.roots());
    assert_eq!(initial.len(), 2);
    assert!(
        initial
            .iter()
            .all(|root| root.state == RootIndexState::Scanning)
    );
    wait(cx);
    let (alpha, beta) = resolve_both_roots(&index, &project, cx).await;
    let id = alpha.path.worktree_id;
    let sibling = beta.path.worktree_id;
    let progress = |id, cx: &TestAppContext| {
        index.read_with(cx, |index, _| index.root_progress(id).expect("root"))
    };
    let beta_generation = progress(sibling, cx).generation;
    assert_eq!(progress(sibling, cx).state, RootIndexState::Ready);
    let snapshot = index.read_with(cx, |index, _| index.snapshot());
    fs.insert_file(path!("/alpha/types.rs"), b"struct AlphaOne;".to_vec())
        .await;
    cx.run_until_parked();
    let updating = progress(id, cx);
    assert_eq!(updating.state, RootIndexState::Partial);
    assert!(updating.progress.building);
    assert!(other.update(cx, |index, cx| index.cancel_root(
        id,
        updating.generation,
        cx
    )));
    assert_eq!(progress(id, cx).state, RootIndexState::Cancelled);
    assert!(cx.read(|cx| alpha.current_range(cx).is_none()));
    assert!(cx.read(|cx| beta.current_range(cx).is_some()));
    let stale = snapshot.search(
        SymbolQuery {
            text: "Data",
            types: true,
            members: true,
            include_ignored: false,
            limit: 8,
            excluded: &HashSet::default(),
        },
        &AtomicBool::new(false),
    );
    assert!(
        stale.is_empty(),
        "retired segment remained visible to an async reader"
    );
    fs.insert_file(path!("/alpha/types.rs"), b"struct AlphaTwo;".to_vec())
        .await;
    wait(cx);
    assert_eq!(progress(id, cx).state, RootIndexState::Cancelled);
    assert!(index.update(cx, |index, cx| index.retry_root(
        id,
        updating.generation,
        cx
    )));
    assert!(!index.update(cx, |index, cx| index.cancel_root(
        id,
        updating.generation,
        cx
    )));
    wait(cx);
    assert_eq!(progress(id, cx).state, RootIndexState::Ready);
    assert_eq!(progress(sibling, cx).generation, beta_generation);
    assert_eq!(find(&index, "AlphaTwo", cx).len(), 1);
    assert!(find(&index, "AlphaOne", cx).is_empty());
    assert!(cx.read(|cx| alpha.current_range(cx).is_none()));
}

async fn cargo_conditions_at(directory: &RelPath, cx: &mut TestAppContext) {
    let (_, project) = setup(cx).await;
    let index = cx.new(|cx| SymbolIndex::new(project.clone(), cx));
    wait(cx);
    let (alpha, beta) = resolve_both_roots(&index, &project, cx).await;
    let settings_json = json!({
        "lsp": {"rust-analyzer": {"initialization_options": {"cargo": {"features": ["server"]}}}}
    })
    .to_string();
    cx.update_global::<SettingsStore, _>(|settings, cx| {
        settings
            .set_local_settings(
                alpha.path.worktree_id,
                settings::LocalSettingsPath::InWorktree(directory.into()),
                settings::LocalSettingsKind::Settings,
                Some(&settings_json),
                cx,
            )
            .expect("features");
    });
    cx.read(|cx| {
        let location = settings::SettingsLocation {
            worktree_id: alpha.path.worktree_id,
            path: directory,
        };
        let options = crate::lsp_store::language_server_settings_for(
            location,
            &lsp::LanguageServerName::new_static("rust-analyzer"),
            cx,
        )
        .and_then(|server| server.initialization_options.as_ref())
        .expect("effective options");
        assert_eq!(options.pointer("/cargo/features"), Some(&json!(["server"])));
    });
    wait(cx);
    assert!(cx.read(|cx| alpha.current_range(cx).is_none()));
    assert!(cx.read(|cx| beta.current_range(cx).is_some()));
}

#[gpui::test]
async fn local_cargo_condition_changes_invalidate_only_the_selected_project(
    cx: &mut TestAppContext,
) {
    cargo_conditions_at(RelPath::empty(), cx).await;
}

#[gpui::test]
async fn nested_cargo_conditions_retire_the_owning_project(cx: &mut TestAppContext) {
    cargo_conditions_at(util::rel_path::rel_path("inner"), cx).await;
}

#[gpui::test]
async fn dirty_build_file_removes_published_segments_until_rechecked(cx: &mut TestAppContext) {
    let (fs, project) = setup(cx).await;
    fs.insert_file(path!("/alpha/Cargo.toml"), b"[features]\n".to_vec())
        .await;
    let index = cx.new(|cx| SymbolIndex::new(project.clone(), cx));
    wait(cx);
    let (alpha, beta) = resolve_both_roots(&index, &project, cx).await;
    let root = alpha.path.worktree_id;
    let manifest = project
        .update(cx, |project, cx| {
            project.open_buffer(
                ProjectPath {
                    worktree_id: root,
                    path: util::rel_path::rel_path("Cargo.toml").into(),
                },
                cx,
            )
        })
        .await
        .expect("manifest");
    wait(cx);
    let before = index.read_with(cx, |index, _| index.snapshot());
    manifest.update(cx, |buffer, cx| {
        let end = buffer.len();
        buffer.edit([(end..end, "server = []\n")], None, cx);
        assert!(buffer.is_dirty());
    });
    cx.run_until_parked();
    assert!(cx.read(|cx| alpha.current_range(cx).is_none() && beta.current_range(cx).is_some()));
    let during = index.read_with(cx, |index, _| {
        assert_eq!(
            index.root_progress(root).expect("alpha").state,
            RootIndexState::Scanning
        );
        index.snapshot()
    });
    for snapshot in [before, during] {
        let results = snapshot.search(
            SymbolQuery {
                text: "UserStore",
                types: true,
                members: false,
                include_ignored: false,
                limit: 10,
                excluded: &HashSet::default(),
            },
            &AtomicBool::new(false),
        );
        assert_eq!(results.len(), 1);
        assert_eq!(
            results.first().expect("beta").symbol.path.worktree_id,
            beta.path.worktree_id
        );
    }
    wait(cx);
    assert_eq!(find(&index, "UserStore", cx).len(), 2);
    index.read_with(cx, |index, _| {
        let progress = index.root_progress(root).expect("alpha").progress;
        assert_eq!(
            progress.parsed, 0,
            "metadata changes can reuse unchanged declarations"
        );
        assert!(progress.reused >= 2);
    });
}

#[gpui::test]
async fn revoked_then_regranted_root_never_revalidates_an_old_destination(cx: &mut TestAppContext) {
    use crate::trusted_worktrees::{self, PathTrust};
    let (fs, original) = setup(cx).await;
    drop(original);
    cx.update(|cx| trusted_worktrees::init(Default::default(), cx));
    let project = Project::test_with_worktree_trust(
        fs,
        [path!("/alpha").as_ref(), path!("/beta").as_ref()],
        cx,
    )
    .await;
    let (store, trust) = cx.update(|cx| {
        let owner = project.read(cx);
        owner.languages().add(language::rust_lang());
        let store = owner.worktree_store();
        let trust = TrustedWorktrees::try_get_global(cx).expect("trust");
        let roots = owner
            .visible_worktrees(cx)
            .map(|root| PathTrust::Worktree(root.read(cx).id()))
            .collect();
        trust.update(cx, |trust, cx| trust.trust(&store, roots, cx));
        (store, trust)
    });
    let index = cx.new(|cx| SymbolIndex::new(project.clone(), cx));
    wait(cx);
    let (alpha, beta) = resolve_both_roots(&index, &project, cx).await;
    let affected = alpha.path.worktree_id;
    let before = index.read_with(cx, |index, _| {
        index
            .root_progress(beta.path.worktree_id)
            .expect("beta")
            .generation
    });
    trust.update(cx, |trust, cx| {
        trust.restrict(
            store.downgrade(),
            [PathTrust::Worktree(affected)].into_iter().collect(),
            cx,
        );
        trust.trust(
            &store,
            [PathTrust::Worktree(affected)].into_iter().collect(),
            cx,
        );
    });
    wait(cx);
    assert!(cx.read(|cx| alpha.current_range(cx).is_none()));
    assert!(cx.read(|cx| beta.current_range(cx).is_some()));
    assert_eq!(
        index.read_with(cx, |index, _| index
            .root_progress(beta.path.worktree_id)
            .expect("beta")
            .generation),
        before
    );
}

#[gpui::test]
async fn nested_visibility_applies_before_read_publish_and_cache(cx: &mut TestAppContext) {
    let (fs, project) = setup(cx).await;
    for (name, text) in [
        (path!("/alpha/inner/before.rs"), "struct VisibleBefore;"),
        (path!("/alpha/inner/next.rs"), "struct VisibleAfter;"),
    ] {
        fs.insert_file(name, text.as_bytes().to_vec()).await;
    }
    let directory = tempfile::tempdir().expect("cache");
    let file = cache::path(directory.path(), path!("/alpha").as_ref());
    let index =
        cx.new(|cx| SymbolIndex::test_with_cache(project.clone(), directory.path().to_owned(), cx));
    wait(cx);
    let data = find(&index, "Data", cx).pop().expect("data");
    assert!(cache::load(&file).contains_key("inner/data.rs"));
    for setting in ["private_files", "file_scan_exclusions"] {
        let update = |value: Option<&str>, cx: &mut TestAppContext| {
            cx.update_global::<SettingsStore, _>(|settings, cx| {
                settings
                    .set_local_settings(
                        data.path.worktree_id,
                        settings::LocalSettingsPath::InWorktree(
                            util::rel_path::rel_path("inner").into(),
                        ),
                        settings::LocalSettingsKind::Settings,
                        value,
                        cx,
                    )
                    .expect("nested visibility");
            });
        };
        let options = json!({(setting): ["**/data.rs"]}).to_string();
        update(Some(&options), cx);
        wait(cx);
        assert!(!project.read_with(cx, |project, cx| can_navigate(
            project, &data.path, false, cx
        )));
        assert!(find(&index, "Data", cx).is_empty(), "{setting}");
        let stored = cache::load(&file);
        assert!(!stored.contains_key("inner/data.rs"));
        for (path, name) in [
            ("inner/before.rs", "VisibleBefore"),
            ("inner/next.rs", "VisibleAfter"),
        ] {
            assert!(stored.contains_key(path));
            assert_eq!(find(&index, name, cx).len(), 1);
        }
        let read = Arc::new(AtomicBool::new(false));
        fs.before_load_bytes(
            path!("/alpha/inner/data.rs"),
            Box::pin({
                let read = read.clone();
                async move {
                    read.store(true, Ordering::Release);
                }
            }),
        );
        fs.insert_file(
            path!("/alpha/inner/data.rs"),
            format!("struct Data; // {setting}").into_bytes(),
        )
        .await;
        wait(cx);
        assert!(!read.load(Ordering::Acquire), "read after {setting}");
        assert!(find(&index, "Data", cx).is_empty());
        let stored = cache::load(&file);
        assert!(!stored.contains_key("inner/data.rs"));
        for (path, name) in [
            ("inner/before.rs", "VisibleBefore"),
            ("inner/next.rs", "VisibleAfter"),
        ] {
            assert!(stored.contains_key(path));
            assert_eq!(find(&index, name, cx).len(), 1);
        }
        update(None, cx);
        wait(cx);
        assert_eq!(find(&index, "Data", cx).len(), 1);
    }
}

#[gpui::test]
async fn cargo_feature_changes_with_custom_flags_invalidate_pending_queries(
    cx: &mut TestAppContext,
) {
    let (_, project) = setup(cx).await;
    let index = cx.new(|cx| SymbolIndex::new(project.clone(), cx));
    wait(cx);
    let id = find(&index, "Data", cx)
        .pop()
        .expect("alpha")
        .path
        .worktree_id;
    let change = |feature: &str, cx: &mut TestAppContext| {
        let options = json!({
            "lsp": {"rust-analyzer":{"initialization_options":{
                "cargo":{"features":[feature], "cfgs":["custom"]}}}}
        });
        cx.update_global::<SettingsStore, _>(|settings, cx| {
            settings
                .set_local_settings(
                    id,
                    settings::LocalSettingsPath::InWorktree(RelPath::empty_arc()),
                    settings::LocalSettingsKind::Settings,
                    Some(&options.to_string()),
                    cx,
                )
                .expect("custom flags")
        });
        wait(cx);
    };
    change("client", cx);
    let before = index.read_with(cx, |index, _| index.analysis_versions());
    assert!(project.read_with(cx, |project, cx| before.is_current(id, project, cx)));
    change("server", cx);
    assert!(!project.read_with(cx, |project, cx| before.is_current(id, project, cx)));
}

#[gpui::test]
async fn trust_updates_reflect_indirectly_changed_roots(cx: &mut TestAppContext) {
    use crate::trusted_worktrees::{self, PathTrust};
    let (fs, original) = setup(cx).await;
    drop(original);
    cx.update(|cx| trusted_worktrees::init(Default::default(), cx));
    let project = Project::test_with_worktree_trust(
        fs,
        [path!("/alpha").as_ref(), path!("/beta").as_ref()],
        cx,
    )
    .await;
    let (store, trust, first, other) = project.read_with(cx, |owner, cx| {
        owner.languages().add(language::rust_lang());
        let mut roots = owner.visible_worktrees(cx).map(|root| root.read(cx).id());
        (
            owner.worktree_store(),
            TrustedWorktrees::try_get_global(cx).expect("trust"),
            roots.next().expect("first"),
            roots.next().expect("other"),
        )
    });
    let approve = |id, cx: &mut TestAppContext| {
        trust.update(cx, |trust, cx| {
            trust.trust(&store, [PathTrust::Worktree(id)].into_iter().collect(), cx)
        })
    };
    approve(first, cx);
    let index = cx.new(|cx| SymbolIndex::new(project.clone(), cx));
    wait(cx);
    trust.update(cx, |trust, cx| {
        trust.restrict(
            store.downgrade(),
            [PathTrust::Worktree(first)].into_iter().collect(),
            cx,
        )
    });
    wait(cx);
    let (restricted, old_snapshot) =
        index.read_with(cx, |index, _| (index.analysis_versions(), index.snapshot()));
    assert!(trust.read_with(cx, |trust, cx| {
        trust.worktree_trust_version(&store, first, cx).is_none()
    }));
    approve(other, cx);
    wait(cx);
    let current = index.read_with(cx, |index, _| index.analysis_versions());
    assert!(
        project.read_with(cx, |project, cx| current.is_current(first, project, cx)
            && current.is_current(other, project, cx))
    );
    if trust.read_with(cx, |trust, cx| {
        trust.worktree_trust_version(&store, first, cx).is_some()
    }) {
        assert!(!project.read_with(cx, |project, cx| restricted.is_current(first, project, cx)));
        assert!(!old_snapshot.versions.get(&first).expect("first").is_live());
    }
}

#[gpui::test]
async fn clearing_trust_disables_future_cache_writers_until_approval(cx: &mut TestAppContext) {
    use crate::trusted_worktrees::{self, PathTrust};
    let (fs, first) = setup(cx).await;
    drop(first);
    cx.update(|cx| trusted_worktrees::init(Default::default(), cx));
    let project =
        Project::test_with_worktree_trust(fs.clone(), [path!("/alpha").as_ref()], cx).await;
    let (store, trust, root) = project.read_with(cx, |project, cx| {
        project.languages().add(language::rust_lang());
        let id = project
            .visible_worktrees(cx)
            .next()
            .expect("alpha")
            .read(cx)
            .id();
        (
            project.worktree_store(),
            TrustedWorktrees::try_get_global(cx).expect("trust"),
            id,
        )
    });
    trust.update(cx, |trust, cx| {
        trust.trust(
            &store,
            [PathTrust::Worktree(root)].into_iter().collect(),
            cx,
        )
    });
    let directory = tempfile::tempdir().expect("cache");
    let file = cache::path(directory.path(), path!("/alpha").as_ref());
    let index =
        cx.new(|cx| SymbolIndex::test_with_cache(project.clone(), directory.path().to_owned(), cx));
    wait(cx);
    let old = std::fs::read(&file).expect("approved cache");
    trust.update(cx, |trust, cx| trust.clear_trusted_paths(cx));
    wait(cx);
    assert!(trust.read_with(cx, |trust, cx| {
        trust.worktree_trust_version(&store, root, cx).is_none()
    }));
    fs.insert_file(
        path!("/alpha/types.rs"),
        b"struct RestrictedReadOnly;".to_vec(),
    )
    .await;
    wait(cx);
    assert_eq!(find(&index, "RestrictedReadOnly", cx).len(), 1);
    assert!(
        std::fs::read(&file).expect("original cache") == old,
        "untrusted edit persisted"
    );
}

#[gpui::test]
async fn changing_the_last_usable_file_cannot_advertise_partial_results(cx: &mut TestAppContext) {
    let (fs, project) = setup(cx).await;
    let index = cx.new(|cx| SymbolIndex::new(project.clone(), cx));
    wait(cx);
    // Opening the buffer would consume the read hook during editor reload.
    let alpha = find(&index, "Data", cx).pop().expect("alpha");
    let beta = find(&index, "UserStore", cx)
        .into_iter()
        .find(|symbol| symbol.path.worktree_id != alpha.path.worktree_id)
        .expect("beta");
    let (release, gate) = futures::channel::oneshot::channel();
    fs.before_load_bytes(
        path!("/beta/types.rs"),
        Box::pin(async move {
            gate.await.expect("resume beta");
        }),
    );
    fs.insert_file(
        path!("/beta/types.rs"),
        b"pub struct UpdatedOnlyFile;".to_vec(),
    )
    .await;
    wait(cx);
    index.read_with(cx, |index, _| {
        let progress = index.root_progress(beta.path.worktree_id).expect("beta");
        assert!(progress.progress.building);
        let hits = index.snapshot().search(
            SymbolQuery {
                text: "UserStore",
                types: true,
                members: false,
                include_ignored: false,
                limit: 8,
                excluded: &HashSet::default(),
            },
            &AtomicBool::new(false),
        );
        assert_eq!(hits.len(), 1);
        assert_eq!(
            hits.first().expect("alpha").symbol.path.worktree_id,
            alpha.path.worktree_id
        );
        assert_eq!(progress.state, RootIndexState::Scanning);
    });
    release.send(()).expect("beta still reading");
    wait(cx);
    assert_eq!(find(&index, "UpdatedOnlyFile", cx).len(), 1);
}

#[gpui::test]
async fn document_query_rejects_in_place_change_behind_dirty_text(cx: &mut TestAppContext) {
    check_dirty_document_revision(cx, false).await;
}

#[gpui::test]
async fn document_query_rejects_an_inode_replacement_behind_dirty_text(cx: &mut TestAppContext) {
    check_dirty_document_revision(cx, true).await;
}

async fn check_dirty_document_revision(cx: &mut TestAppContext, replace: bool) {
    let (fs, project) = setup(cx).await;
    let index = cx.update(|cx| SymbolIndex::shared(project.clone(), cx));
    wait(cx);
    let path = find(&index, "Data", cx).pop().expect("data").path;
    let stamp = |cx: &TestAppContext| {
        project.read_with(cx, |project, cx| {
            let entry = project.entry_for_path(&path, cx).expect("entry");
            (entry.id, entry.inode)
        })
    };
    let before = stamp(cx);
    let buffer = project
        .update(cx, |project, cx| project.open_buffer(path.clone(), cx))
        .await
        .expect("buffer");
    buffer.update(cx, |buffer, cx| {
        buffer.set_text("pub struct DataDraft;", cx)
    });
    wait(cx);
    let snapshot = index.read_with(cx, |index, cx| index.snapshot_with_documents([], cx));
    let found = snapshot
        .search(
            SymbolQuery {
                text: "DataDraft",
                types: true,
                members: false,
                limit: 5,
                include_ignored: false,
                excluded: &HashSet::default(),
            },
            &AtomicBool::new(false),
            |_| true,
        )
        .pop()
        .expect("dirty declaration");
    assert!(project.read_with(cx, |project, cx| found.is_current(project, cx)));
    let file = std::path::Path::new(path!("/alpha/inner/data.rs"));
    if replace {
        fs.insert_file(file, b"struct Different;".to_vec()).await;
    } else {
        fs.write(file, b"struct Different;")
            .await
            .expect("in-place change");
    }
    wait(cx);
    let after = stamp(cx);
    if replace {
        assert_ne!(before.1, after.1);
    } else {
        assert_eq!(before, after, "the path and inode are intentionally reused");
    }
    assert!(buffer.read_with(cx, |buffer, _| buffer.is_dirty()
        && buffer.text() == "pub struct DataDraft;"));
    assert!(!project.read_with(cx, |project, cx| found.is_current(project, cx)));
}

#[gpui::test]
async fn symbol_source_scope_keeps_leaf_checks_when_siblings_share_a_directory(
    cx: &mut TestAppContext,
) {
    use util::rel_path::rel_path;
    let (fs, project) = setup(cx).await;
    fs.insert_tree(
        path!("/alpha/second"),
        json!({
            "data.rs":"", "hidden.rs":"", "third":{"data.rs":""}
        }),
    )
    .await;
    fs.insert_tree(
        path!("/alpha/inner"),
        json!({
            "denied.rs":"", "private":{"data.rs":""}, "third":{"data.rs":""}
        }),
    )
    .await;
    wait(cx);
    let root = project.read_with(cx, |project, cx| {
        project
            .find_project_path(path!("/alpha/types.rs"), cx)
            .expect("worktree")
            .worktree_id
    });
    cx.update_global::<SettingsStore, _>(|store, cx| {
        let local = json!({
            "private_files": ["**/denied.rs", "**/private"],
            "file_scan_exclusions": ["**/third"]
        });
        store
            .set_local_settings(
                root,
                settings::LocalSettingsPath::InWorktree(rel_path("inner").into()),
                settings::LocalSettingsKind::Settings,
                Some(&local.to_string()),
                cx,
            )
            .expect("folder policy");
        store.update_user_settings(cx, |settings| {
            settings.project.worktree.private_files =
                Some(serde_json::from_value(json!(["**/hidden.rs"])).expect("leaf"));
        });
    });
    wait(cx);
    project.read_with(cx, |project, cx| {
        let visible = source_scope(project, root, cx).expect("source scope");
        let checks = [
            ("types.rs", true),
            ("ignored.rs", false),
            ("inner/data.rs", true),
            ("inner/denied.rs", false),
            ("inner/private/data.rs", false),
            ("inner/third/data.rs", false),
            ("second/third/data.rs", true),
            ("second/data.rs", true),
            ("second/hidden.rs", false),
            ("alias/data.rs", false),
            ("missing.rs", false),
        ];
        for (name, expected) in checks.into_iter().chain(checks.into_iter().rev()) {
            let location = ProjectPath {
                worktree_id: root,
                path: rel_path(name).into(),
            };
            assert_eq!(visible(&location), expected, "{name}");
            assert_eq!(
                can_inspect_source(project, &location, false, cx),
                expected,
                "{name}"
            );
        }
    });
}

#[gpui::test]
async fn symbol_source_scope_considers_other_roots_before_the_result_limit(
    cx: &mut TestAppContext,
) {
    let (_, project) = setup(cx).await;
    let index = cx.update(|cx| SymbolIndex::shared(project.clone(), cx));
    wait(cx);
    let path = find(&index, "Data", cx).pop().expect("data").path;
    let scope = |cx: &TestAppContext| {
        project.read_with(cx, |project, cx| {
            let allowed = source_scope(project, path.worktree_id, cx).expect("local scope");
            assert_eq!(
                allowed(&path),
                can_inspect_source(project, &path, false, cx)
            );
            allowed(&path)
        })
    };
    assert!(scope(cx));
    let nested = project
        .update(cx, |project, cx| {
            project.create_worktree(path!("/alpha/inner"), false, cx)
        })
        .await
        .expect("nested");
    wait(cx);
    assert!(!scope(cx));
    let nested_id = nested.read_with(cx, |tree, _| tree.id());
    project.update(cx, |project, cx| project.remove_worktree(nested_id, cx));
    wait(cx);
    assert!(scope(cx));
}

#[gpui::test]
async fn cache_retains_the_difference_between_headers_and_one_line_items(cx: &mut TestAppContext) {
    let (fs, project) = setup(cx).await;
    fs.insert_file(path!("/alpha/a.java"), b"class Draft {".to_vec())
        .await;
    fs.insert_file(path!("/alpha/b.java"), b"class Draft {}".to_vec())
        .await;
    let directory = tempfile::tempdir().expect("cache");
    for warm in [false, true] {
        let index = cx.new(|cx| {
            SymbolIndex::test_with_cache(project.clone(), directory.path().to_owned(), cx)
        });
        wait(cx);
        assert_eq!(find(&index, "Draft", cx).len(), 2);
        let view = index.read_with(cx, |index, cx| {
            assert_eq!(index.progress().parsed == 0, warm);
            index.snapshot_with_documents([], cx)
        });
        let matches = view.search_excerpts(
            SymbolQuery {
                text: "Draft",
                types: true,
                members: true,
                include_ignored: false,
                limit: 1,
                excluded: &HashSet::default(),
            },
            &AtomicBool::new(false),
            |_| true,
        );
        let item = matches.first().expect("complete type");
        assert_eq!(item.symbol.path.path.as_unix_str(), "b.java");
        assert_eq!(item.line_range, 0..=0);
    }
}

#[test]
fn item_rows_round_trip_single_and_large_declarations() {
    assert!(ItemRows::default().is_single());
    for (first, name, last) in [
        (9, 9, 9),
        (5, 5, 19),
        (0, 83_001, 301_232),
        (0, u32::MAX, u32::MAX),
    ] {
        let storage = ItemRows::new(first, name, last).expect("ordered rows");
        let encoded = serde_json::to_vec(&storage).expect("encode");
        let stored: ItemRows = serde_json::from_slice(&encoded).expect("decode");
        assert_eq!(stored.range(name), Some(first..=last));
    }
    assert!(ItemRows::new(3, 2, 4).is_none());
    assert!(ItemRows::new(0, 2, 1).is_none());
    assert!(ItemRows(1_u64 << 32).range(0).is_none());
    assert!(ItemRows(1).range(u32::MAX).is_none());
    assert_eq!(std::mem::size_of::<ItemRows>(), 8);
}

#[gpui::test]
#[ignore = "requires the isolated source tree created by script/bench-search.mjs"]
async fn benchmark_incremental_symbol_index(cx: &mut TestAppContext) {
    use language::{LanguageConfig, LanguageMatcher, tree_sitter_typescript};
    use std::{io::Write, time::Instant};
    fn inventory(
        path: &std::path::Path,
    ) -> std::collections::BTreeMap<PathBuf, (u64, u64, Option<std::time::SystemTime>)> {
        std::fs::read_dir(path)
            .expect("shards")
            .map(|entry| {
                let file = entry.expect("entry");
                let metadata = file.metadata().expect("metadata");
                assert!(metadata.is_file());
                #[cfg(unix)]
                let identity = std::os::unix::fs::MetadataExt::ino(&metadata);
                #[cfg(not(unix))]
                let identity = 0;
                (
                    file.path(),
                    (metadata.len(), identity, metadata.modified().ok()),
                )
            })
            .collect()
    }
    let root = PathBuf::from(std::env::var_os("LUMA_SYMBOL_BENCH_ROOT").expect("source"))
        .canonicalize()
        .expect("scope");
    let directory = PathBuf::from(std::env::var_os("LUMA_SYMBOL_BENCH_CACHE").expect("cache"))
        .canonicalize()
        .expect("cache root");
    let scratch = std::env::temp_dir().canonicalize().expect("scratch");
    assert!(
        root.ends_with("source")
            && !root.join(".git").exists()
            && root.join("crates/project/src/symbol_index.rs").is_file()
            && root.parent() == scratch.parent()
            && directory.parent() == scratch.parent()
            && directory
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("symbols-"))
            && inventory(&directory).is_empty()
    );
    let mut probe = tempfile::Builder::new()
        .prefix("LumaIndexWriteSample")
        .rand_bytes(0)
        .suffix(".rs")
        .tempfile_in(&root)
        .expect("new sample only");
    writeln!(probe, "pub struct IndexWriteSample;").expect("write initial declaration");
    probe.flush().expect("flush");
    let path: Arc<RelPath> = RelPath::from_unix_str("LumaIndexWriteSample.rs")
        .expect("path")
        .into();
    cx.background_executor.allow_parking();
    cx.update(|cx| {
        let settings = SettingsStore::test(cx);
        cx.set_global(settings);
        release_channel::init(semver::Version::new(0, 0, 0), cx);
    });
    cx.update_global::<SettingsStore, _>(|store, cx| {
        store.update_user_settings(cx, |settings| {
            settings.project.worktree.file_scan_depth = Some(0);
        })
    });
    let start = Instant::now();
    let fs = fs::RealFs::new(None, cx.executor());
    let project = Project::test(fs, [root.as_path()], cx).await;
    let tree = project.read_with(cx, |project, cx| {
        project.languages().add(language::rust_lang());
        for (name, suffix, grammar, outline) in [
            (
                "TypeScript",
                "ts",
                tree_sitter_typescript::LANGUAGE_TYPESCRIPT,
                include_str!("../../../grammars/src/typescript/outline.scm"),
            ),
            (
                "TSX",
                "tsx",
                tree_sitter_typescript::LANGUAGE_TSX,
                include_str!("../../../grammars/src/tsx/outline.scm"),
            ),
        ] {
            project.languages().add(Arc::new(
                Language::new(
                    LanguageConfig {
                        name: name.into(),
                        matcher: Arc::new(LanguageMatcher {
                            path_suffixes: vec![suffix.into()],
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                    Some(grammar.into()),
                )
                .with_outline_query(outline)
                .expect("outline"),
            ));
        }
        project.visible_worktrees(cx).next().expect("worktree")
    });
    let count = tree.read_with(cx, |tree, _| tree.snapshot().visible_file_count());
    assert!(count > 2000);
    eprintln!(
        "SYMBOL scan={:.2}ms files={count}",
        start.elapsed().as_secs_f64() * 1000.
    );
    let open = |cx: &mut TestAppContext| {
        cx.new(|cx| SymbolIndex::test_with_cache(project.clone(), directory.clone(), cx))
    };
    let index = open(cx);
    wait(cx);
    let initial = index.read_with(cx, |index, _| index.progress());
    assert!(!initial.building && initial.parsed == initial.total && initial.skipped == 0);
    let mut before = inventory(&directory);
    assert!(before.len() > 1);
    eprintln!(
        "SYMBOL index={initial:?} record_bytes={} shards={}",
        std::mem::size_of::<Record>(),
        before.len()
    );
    let mut damaged = None;
    for round in 0..3 {
        let name = format!("UpdatedOnlyOneSource{round}");
        let started = Instant::now();
        writeln!(probe, "pub struct {name};").expect("append declaration");
        probe.flush().expect("flush");
        tree.update(cx, |tree, cx| {
            tree.as_local()
                .expect("local")
                .refresh_entry(path.clone(), None, cx)
        })
        .await
        .expect("refresh")
        .expect("tracked");
        wait(cx);
        let hits = find(&index, &name, cx);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits.first().expect("new symbol").path.path, path);
        let elapsed = started.elapsed().as_secs_f64() * 1000.;
        let progress = index.read_with(cx, |index, _| index.progress());
        assert_eq!(progress.parsed, 1);
        assert_eq!(progress.reused + 1, initial.total);
        assert_eq!(progress.declarations, initial.declarations + round + 1);
        let after = inventory(&directory);
        let changed = after
            .iter()
            .filter(|(path, stamp)| before.get(*path) != Some(*stamp))
            .collect::<Vec<_>>();
        let [(updated, stamp)] = changed.as_slice() else {
            panic!("unexpected shard write count {}", changed.len())
        };
        let total = after.values().map(|stamp| stamp.0).sum::<u64>();
        assert_eq!(before.len(), after.len());
        assert!(stamp.0 > 0 && stamp.0 < total / 2);
        eprintln!(
            "SYMBOL edit={round} ready_ms={elapsed:.3} parsed={} reused={} written_bytes={} total_bytes={total} replaced=1",
            progress.parsed, progress.reused, stamp.0
        );
        damaged = Some((*updated).clone());
        before = after;
    }
    drop(index);
    let warm = open(cx);
    wait(cx);
    assert_eq!(
        warm.read_with(cx, |index, _| index.progress().reused),
        initial.total
    );
    assert_eq!(before, inventory(&directory));
    drop(warm);
    let damaged = damaged.expect("sample shard");
    let bytes = std::fs::read(&damaged).expect("directory bytes");
    let end = bytes.len().checked_sub(21).expect("footer");
    let length = std::str::from_utf8(bytes.get(end..).expect("tail"))
        .expect("decimal")
        .trim()
        .parse::<usize>()
        .expect("length");
    let start = end.checked_sub(length).expect("directory");
    let directory_bytes = bytes.get(start..end).expect("bounded directory");
    let records: serde_json::Value =
        serde_json::from_slice(directory_bytes).expect("valid directory");
    let expected = records
        .get(1)
        .and_then(|items| items.as_array())
        .expect("entries")
        .len();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&damaged)
        .expect("owned shard")
        .set_len(2)
        .expect("truncate");
    let repaired = open(cx);
    wait(cx);
    let progress = repaired.read_with(cx, |index, _| index.progress());
    assert!(progress.reused > 0 && expected > 0);
    assert_eq!(progress.parsed, expected);
    assert_eq!(progress.reused + progress.parsed, initial.total);
    let after = inventory(&directory);
    assert_eq!(before.len(), after.len());
    assert!(
        before
            .iter()
            .all(|(path, entry)| *path == damaged || after.get(path) == Some(entry))
    );
    assert_eq!(find(&repaired, "UpdatedOnlyOneSource2", cx).len(), 1);
    eprintln!(
        "SYMBOL repaired_shard_files={expected} parsed={} reused={} preserved=true",
        progress.parsed, progress.reused
    );
    drop(repaired);
    probe.close().expect("remove only scratch sample");
}

fn ranked_names(
    view: &DocumentSnapshot,
    text: &str,
    limit: usize,
    allow: impl Fn(&ProjectPath) -> bool,
) -> Vec<(ProjectPath, SharedString, Range<usize>, Vec<usize>)> {
    view.search(
        SymbolQuery {
            text,
            types: true,
            members: true,
            include_ignored: false,
            limit,
            excluded: &HashSet::default(),
        },
        &AtomicBool::new(false),
        allow,
    )
    .into_iter()
    .map(|hit| {
        (
            hit.symbol.path,
            hit.symbol.name,
            hit.symbol.range,
            hit.positions,
        )
    })
    .collect()
}

#[gpui::test]
async fn ranking_compares_all_eligible_postings_before_limiting_a_segment(cx: &mut TestAppContext) {
    let (fs, project) = setup(cx).await;
    for name in ["a_target.rs", "z_target.rs"] {
        fs.insert_file(
            std::path::Path::new(path!("/alpha")).join(name),
            b"struct IdenticalName;".to_vec(),
        )
        .await;
    }
    let mut content = String::new();
    for ordinal in 0..350 {
        content.push_str(&format!("pub struct Abacus{ordinal};\n"));
    }
    content.push_str("pub struct AccountBalance;");
    fs.insert_file(path!("/alpha/candidates.rs"), content.into_bytes())
        .await;
    let index = cx.update(|cx| SymbolIndex::shared(project.clone(), cx));
    wait(cx);
    let view = index.update(cx, |index, cx| {
        // Jobs from a later directory may complete first. Build postings in
        // reverse path order so the best tie cannot be inferred from physical order.
        let mut by_root = std::collections::BTreeMap::<_, Vec<_>>::new();
        for segment in &index.snapshot.segments {
            by_root
                .entry(segment.root)
                .or_default()
                .extend(segment.files.iter().cloned());
        }
        index.snapshot.segments = by_root
            .into_iter()
            .map(|(root, mut files)| {
                files.sort_by(|left, right| right.path.cmp(&left.path));
                Arc::new(Segment::new(root, files))
            })
            .collect();
        index.snapshot_with_documents([], cx)
    });
    let all = ranked_names(&view, "IdenticalName", 1000, |_| true);
    assert_eq!(all.len(), 2);
    assert_eq!(
        all.first().expect("canonical path").0.path.as_unix_str(),
        "a_target.rs"
    );
    assert_eq!(ranked_names(&view, "IdenticalName", 1, |_| true), all[..1]);
    let inspected = std::cell::Cell::new(0);
    let qualified = ranked_names(&view, "a_target::IdenticalName", 1, |_| {
        inspected.set(inspected.get() + 1);
        true
    });
    assert_eq!(qualified, all[..1]);
    assert_eq!(inspected.get(), 1, "do not walk unrelated ancestor paths");
    for (query, expected) in [("AB", "AccountBalance"), ("Abacus3", "Abacus3")] {
        let all = ranked_names(&view, query, 1000, |_| true);
        assert_eq!(all.first().expect("best result").1, expected);
        for limit in [0, 1, 2, 5, 32, 100, 300] {
            assert_eq!(
                ranked_names(&view, query, limit, |_| true),
                all[..limit.min(all.len())],
                "{query} limit {limit}"
            );
        }
    }
}

#[gpui::test]
async fn live_and_persisted_duplicates_keep_the_same_best_position_across_limits(
    cx: &mut TestAppContext,
) {
    let (fs, project) = setup(cx).await;
    let text = (0..160)
        .map(|number| format!("mod scope{number} {{ pub struct SameTitle; }}\n"))
        .collect::<String>();
    fs.insert_file(path!("/alpha/drop.rs"), text.as_bytes().to_vec())
        .await;
    fs.insert_file(path!("/beta/keep.rs"), b"pub struct SameTitle;".to_vec())
        .await;
    let index = cx.update(|cx| SymbolIndex::shared(project.clone(), cx));
    wait(cx);
    let snapshot = |cx: &TestAppContext| {
        index.read_with(cx, |index, cx| index.snapshot_with_documents([], cx))
    };
    let disk = snapshot(cx);
    let all = ranked_names(&disk, "SameTitle", 1000, |_| true);
    assert_eq!(all.len(), 161);
    let restricted = |path: &ProjectPath| path.path.as_unix_str() == "keep.rs";
    let only = ranked_names(&disk, "SameTitle", 1, restricted);
    assert_eq!(only.len(), 1);
    assert!(restricted(&only.first().expect("legal hit").0));
    let masked = all
        .iter()
        .find(|item| item.0.path.as_unix_str() == "drop.rs")
        .expect("alpha")
        .0
        .clone();
    let buffer = project
        .update(cx, |project, cx| project.open_buffer(masked.clone(), cx))
        .await
        .expect("open");
    buffer.update(cx, |buffer, cx| buffer.set_text(format!("{text}\n"), cx));
    wait(cx);
    let live = snapshot(cx);
    let first = ranked_names(&live, "SameTitle", 1, |path| path == &masked);
    assert_eq!(
        first,
        ranked_names(&live, "SameTitle", 1000, |path| path == &masked)[..1]
    );
    assert_eq!(ranked_names(&live, "SameTitle", 1, restricted), only);
    buffer.update(cx, |buffer, cx| buffer.set_text("", cx));
    wait(cx);
    assert_eq!(
        ranked_names(&snapshot(cx), "SameTitle", 1000, |_| true),
        only
    );
}

fn cache_inventory(
    directory: &std::path::Path,
) -> std::collections::BTreeMap<PathBuf, (u64, String)> {
    std::fs::read_dir(directory)
        .expect("cache files")
        .map(|entry| {
            let entry = entry.expect("directory entry");
            let metadata = entry.metadata().expect("cache metadata");
            assert!(metadata.is_file());
            let bytes = std::fs::read(entry.path()).expect("cache bytes");
            (entry.path(), (metadata.len(), cache::digest(&bytes)))
        })
        .collect()
}

#[cfg(unix)]
fn cache_identities(
    directory: &std::path::Path,
) -> std::collections::BTreeMap<PathBuf, (u64, u64)> {
    use std::os::unix::fs::MetadataExt as _;

    std::fs::read_dir(directory)
        .expect("cache files")
        .map(|entry| {
            let entry = entry.expect("cache entry");
            let metadata = entry.metadata().expect("file identity");
            (entry.path(), (metadata.dev(), metadata.ino()))
        })
        .collect()
}

#[gpui::test]
async fn a_single_edit_does_not_rewrite_or_repair_unrelated_cache_blocks(cx: &mut TestAppContext) {
    let (fs, owner) = setup(cx).await;
    drop(owner);
    let inputs = (0..1024)
        .map(|number| {
            let source = format!(
                "pub struct Table{number:04};\nimpl Table{number:04} {{ pub fn query(&self) {{}} }}"
            );
            (format!("file{number:04}.rs"), json!(source))
        })
        .collect();
    fs.insert_tree(path!("/many"), serde_json::Value::Object(inputs))
        .await;
    let project = Project::test(fs.clone(), [path!("/many").as_ref()], cx).await;
    project.read_with(cx, |project, _| {
        project.languages().add(language::rust_lang())
    });
    let directory = tempfile::tempdir().expect("cache");
    let open = |cx: &mut TestAppContext| {
        cx.new(|cx| SymbolIndex::test_with_cache(project.clone(), directory.path().to_owned(), cx))
    };
    let index = open(cx);
    wait(cx);
    let before = cache_inventory(directory.path());
    assert_eq!(before.len(), 32);
    let path = cache::path(directory.path(), path!("/many").as_ref());
    let pinned = cache::load(&path)
        .remove("file0017.rs")
        .expect("cached declaration");
    #[cfg(unix)]
    let initial_identities = cache_identities(directory.path());
    assert_eq!(
        index.read_with(cx, |index, _| index.progress().parsed),
        1024
    );
    let total = before.values().map(|(bytes, _)| *bytes).sum::<u64>();
    fs.insert_file(
        path!("/many/file0017.rs"),
        b"pub struct EditedOnly;".to_vec(),
    )
    .await;
    wait(cx);
    let after = cache_inventory(directory.path());
    assert_eq!(after.len(), before.len());
    assert_eq!(
        after
            .iter()
            .filter(|(path, entry)| before.get(*path) != Some(*entry))
            .count(),
        1
    );
    assert!(
        pinned
            .decode()
            .expect("original file")
            .records
            .iter()
            .any(|record| record.name == "Table0017")
    );
    #[cfg(unix)]
    let edited_identities = cache_identities(directory.path());
    #[cfg(unix)]
    assert_eq!(
        edited_identities
            .iter()
            .filter(|(path, id)| initial_identities.get(*path) != Some(*id))
            .count(),
        1
    );
    let changed = after
        .iter()
        .filter(|(path, entry)| before.get(*path) != Some(*entry))
        .map(|(_, entry)| entry.0)
        .sum::<u64>();
    assert_eq!(find(&index, "EditedOnly", cx).len(), 1);
    let progress = index.read_with(cx, |index, _| index.progress());
    assert_eq!((progress.parsed, progress.reused), (1, 1023));
    assert!(
        changed > 0 && changed < total / 2,
        "one file replaced {changed} bytes out of {total}"
    );
    drop(index);
    let warm = open(cx);
    wait(cx);
    assert_eq!(warm.read_with(cx, |index, _| index.progress().reused), 1024);
    assert_eq!(cache_inventory(directory.path()), after);
    #[cfg(unix)]
    assert_eq!(cache_identities(directory.path()), edited_identities);
    drop(warm);
    let broken = after
        .keys()
        .find(|path| std::fs::read_to_string(path).is_ok_and(|data| data.contains("EditedOnly")))
        .expect("edited declaration persisted");
    let contents = std::fs::read_to_string(broken).expect("intact shard");
    let manifest: serde_json::Value =
        serde_json::from_str(contents.lines().rev().nth(1).expect("directory"))
            .expect("valid directory");
    let damaged_count = manifest
        .get(1)
        .and_then(serde_json::Value::as_array)
        .expect("entries")
        .len();
    let truncate = std::fs::OpenOptions::new()
        .write(true)
        .open(broken)
        .expect("test cache");
    truncate.set_len(2).expect("corrupt one directory");
    drop(truncate);
    let repaired = open(cx);
    wait(cx);
    let progress = repaired.read_with(cx, |index, _| index.progress());
    assert!(progress.parsed > 0 && progress.reused > 0);
    assert_eq!(progress.parsed, damaged_count);
    assert_eq!(progress.parsed + progress.reused, 1024);
    assert_eq!(find(&repaired, "EditedOnly", cx).len(), 1);
    assert_eq!(cache_inventory(directory.path()), after);
    #[cfg(unix)]
    for (path, identity) in cache_identities(directory.path()) {
        assert_eq!(
            edited_identities.get(&path) == Some(&identity),
            &path != broken
        );
    }
}

#[gpui::test]
async fn a_late_scan_cannot_overwrite_a_newer_window_at_the_same_cache_path(
    cx: &mut TestAppContext,
) {
    let (first_fs, owner) = setup(cx).await;
    drop(owner);
    let second_fs = FakeFs::new(cx.executor());
    first_fs
        .insert_tree(path!("/root"), json!({"only.rs":"pub struct Before;"}))
        .await;
    second_fs
        .insert_tree(path!("/root"), json!({"only.rs":"pub struct After;"}))
        .await;
    let first = Project::test(first_fs.clone(), [path!("/root").as_ref()], cx).await;
    let second = Project::test(second_fs, [path!("/root").as_ref()], cx).await;
    for project in [&first, &second] {
        project.read_with(cx, |project, _| {
            project.languages().add(language::rust_lang())
        });
    }
    let directory = tempfile::tempdir().expect("cache");
    let open = |project: &Entity<Project>, cx: &mut TestAppContext| {
        cx.new(|cx| SymbolIndex::test_with_cache(project.clone(), directory.path().to_owned(), cx))
    };
    let (release, gate) = futures::channel::oneshot::channel();
    first_fs.before_load_bytes(
        path!("/root/only.rs"),
        Box::pin(async move {
            gate.await.expect("release first scan");
        }),
    );
    let older = open(&first, cx);
    wait(cx);
    assert!(older.read_with(cx, |index, _| index.progress().building));
    let newer = open(&second, cx);
    wait(cx);
    assert_eq!(find(&newer, "After", cx).len(), 1);
    let accepted = cache_inventory(directory.path());
    assert!(accepted.values().any(|entry| entry.0 > 0));
    drop(newer);
    release.send(()).expect("scan still held");
    wait(cx);
    assert_eq!(find(&older, "Before", cx).len(), 1);
    assert!(
        cache_inventory(directory.path()) == accepted,
        "older scan rewrote the newer cache"
    );
    let reopened = open(&second, cx);
    wait(cx);
    assert_eq!(
        reopened.read_with(cx, |index, _| index.progress().reused),
        1
    );
    assert_eq!(find(&reopened, "After", cx).len(), 1);
}

#[gpui::test]
async fn cache_shards_follow_renames_and_nested_privacy_without_touching_sibling_roots(
    cx: &mut TestAppContext,
) {
    let (fs, original) = setup(cx).await;
    drop(original);
    let mut inputs = (0..320)
        .map(|number| {
            (
                format!("file{number:04}.rs"),
                json!(format!("pub struct Entry{number:04};")),
            )
        })
        .collect::<serde_json::Map<_, _>>();
    inputs.insert(
        "private".into(),
        json!({"hidden.rs": "pub struct HiddenByPolicy;"}),
    );
    fs.insert_tree(path!("/many"), serde_json::Value::Object(inputs))
        .await;
    let project = Project::test(
        fs.clone(),
        [path!("/many").as_ref(), path!("/beta").as_ref()],
        cx,
    )
    .await;
    project.read_with(cx, |project, _| {
        project.languages().add(language::rust_lang())
    });
    let directory = tempfile::tempdir().expect("cache directory");
    let path = cache::path(directory.path(), path!("/many").as_ref());
    let sibling = cache::path(directory.path(), path!("/beta").as_ref());
    let open = |cx: &mut TestAppContext| {
        cx.new(|cx| SymbolIndex::test_with_cache(project.clone(), directory.path().to_owned(), cx))
    };
    let index = open(cx);
    wait(cx);
    let initial = cache_inventory(directory.path());
    assert_eq!(initial.len(), 33);
    assert!(initial.contains_key(&sibling));
    let hidden = find(&index, "HiddenByPolicy", cx)
        .pop()
        .expect("visible file");
    fs.rename(
        path!("/many/file0099.rs").as_ref(),
        path!("/many/renamed.rs").as_ref(),
        Default::default(),
    )
    .await
    .expect("move across shards");
    wait(cx);
    let renamed = cache_inventory(directory.path());
    assert_eq!(renamed.len(), initial.len());
    assert_eq!(
        renamed
            .iter()
            .filter(|(path, entry)| initial.get(*path) != Some(*entry))
            .count(),
        2
    );
    let contents = cache::load(&path);
    assert!(!contents.contains_key("file0099.rs"));
    assert!(contents.contains_key("renamed.rs"));
    assert_eq!(contents.len(), 321);
    drop(contents);
    cx.update_global::<SettingsStore, _>(|settings, cx| {
        settings
            .set_local_settings(
                hidden.path.worktree_id,
                settings::LocalSettingsPath::InWorktree(util::rel_path::rel_path("private").into()),
                settings::LocalSettingsKind::Settings,
                Some(r#"{"private_files":["**/hidden.rs"]}"#),
                cx,
            )
            .expect("restrict nested file");
    });
    wait(cx);
    assert!(find(&index, "HiddenByPolicy", cx).is_empty());
    let restricted = cache_inventory(directory.path());
    assert_eq!(
        restricted
            .iter()
            .filter(|(path, entry)| renamed.get(*path) != Some(*entry))
            .count(),
        1
    );
    assert_eq!(restricted.get(&sibling), initial.get(&sibling));
    assert!(!cache::load(&path).contains_key("private/hidden.rs"));
    assert!(restricted.keys().all(|path| {
        let bytes = std::fs::read_to_string(path).expect("cache");
        !bytes.contains("HiddenByPolicy") && !bytes.contains("private/hidden.rs")
    }));
    drop(index);
    let reopened = open(cx);
    wait(cx);
    let progress = reopened.read_with(cx, |index, _| index.progress());
    assert_eq!((progress.parsed, progress.reused), (0, 321));
    assert!(find(&reopened, "HiddenByPolicy", cx).is_empty());
    assert_eq!(
        find(&reopened, "Entry0099", cx)
            .first()
            .expect("new location")
            .path
            .path
            .as_unix_str(),
        "renamed.rs"
    );
    assert_eq!(cache_inventory(directory.path()), restricted);
}

#[gpui::test]
async fn regrant_does_not_revive_an_unrelated_roots_pending_cache_write(cx: &mut TestAppContext) {
    use crate::trusted_worktrees::{self, PathTrust};
    let (fs, original) = setup(cx).await;
    drop(original);
    cx.update(|cx| trusted_worktrees::init(Default::default(), cx));
    let project = Project::test_with_worktree_trust(
        fs.clone(),
        [path!("/alpha").as_ref(), path!("/beta").as_ref()],
        cx,
    )
    .await;
    let (store, trust) = cx.update(|cx| {
        let owner = project.read(cx);
        owner.languages().add(language::rust_lang());
        let store = owner.worktree_store();
        let trust = TrustedWorktrees::try_get_global(cx).expect("trust");
        let roots = owner
            .visible_worktrees(cx)
            .map(|root| PathTrust::Worktree(root.read(cx).id()))
            .collect();
        trust.update(cx, |trust, cx| trust.trust(&store, roots, cx));
        (store, trust)
    });
    let directory = tempfile::tempdir().expect("cache");
    let index =
        cx.new(|cx| SymbolIndex::test_with_cache(project.clone(), directory.path().to_owned(), cx));
    wait(cx);
    let alpha = find(&index, "Data", cx)
        .pop()
        .expect("alpha")
        .path
        .worktree_id;
    let beta = find(&index, "UserStore", cx)
        .into_iter()
        .find(|symbol| symbol.path.worktree_id != alpha)
        .expect("beta")
        .path
        .worktree_id;
    let file = cache::path(directory.path(), path!("/beta").as_ref());
    let initial = std::fs::read(&file).expect("trusted cache");
    let (release, gate) = futures::channel::oneshot::channel();
    fs.before_load_bytes(
        path!("/beta/types.rs"),
        Box::pin(async move {
            gate.await.expect("beta resumed");
        }),
    );
    fs.insert_file(path!("/beta/types.rs"), b"struct PendingBeta;".to_vec())
        .await;
    wait(cx);
    let pending = index.read_with(cx, |index, _| index.root_progress(beta).expect("held root"));
    assert!(pending.progress.building);
    trust.update(cx, |trust, cx| {
        trust.restrict(
            store.downgrade(),
            [PathTrust::Worktree(alpha)].into_iter().collect(),
            cx,
        );
        trust.trust(
            &store,
            [PathTrust::Worktree(alpha)].into_iter().collect(),
            cx,
        );
    });
    wait(cx);
    release.send(()).expect("beta still scanning");
    wait(cx);
    assert_eq!(find(&index, "PendingBeta", cx).len(), 1);
    assert_eq!(
        index.read_with(cx, |index, _| index
            .root_progress(beta)
            .expect("beta")
            .generation),
        pending.generation
    );
    assert_eq!(std::fs::read(&file).expect("old cache"), initial);
    fs.insert_file(path!("/beta/types.rs"), b"struct FreshBeta;".to_vec())
        .await;
    wait(cx);
    assert!(
        std::fs::read_to_string(file)
            .expect("new cache")
            .contains("FreshBeta")
    );
}
