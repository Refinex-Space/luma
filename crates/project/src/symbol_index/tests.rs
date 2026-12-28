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
