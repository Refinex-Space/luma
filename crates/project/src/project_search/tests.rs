use super::*;
use fs::FakeFs;
use gpui::TestAppContext;
use serde_json::json;
use settings::SettingsStore;

async fn test_project(cx: &mut TestAppContext) -> (Arc<FakeFs>, Entity<Project>) {
    cx.update(|cx| {
        let settings = SettingsStore::test(cx);
        cx.set_global(settings);
        release_channel::init(semver::Version::new(0, 0, 0), cx);
    });
    let fs = FakeFs::new(cx.executor());
    let root = Path::new(util::path!("/project"));
    fs.insert_tree(root, json!({"one.txt": "x", "two.txt": "x"}))
        .await;
    let project = Project::test(fs.clone(), [root], cx).await;
    (fs, project)
}

fn query() -> SearchQuery {
    query_with_buffers(None)
}

fn query_with_buffers(buffers: Option<Vec<Entity<Buffer>>>) -> SearchQuery {
    SearchQuery::text(
        "x",
        false,
        false,
        false,
        Default::default(),
        Default::default(),
        false,
        buffers,
    )
    .expect("a literal search")
}

fn local_search(
    fs: Arc<FakeFs>,
    project: &Project,
    limit: usize,
    cx: &mut App,
) -> SearchResultsHandle {
    Search::local(
        fs,
        project.buffer_store().clone(),
        project.worktree_store(),
        limit,
        cx,
    )
    .into_handle(query(), cx)
}

async fn collect_counts(results: &Receiver<SearchResult>) -> (usize, usize) {
    let mut matches = 0;
    let mut limits = 0;
    while let Ok(result) = results.recv().await {
        match result {
            SearchResult::Buffer { ranges, .. } => {
                assert_eq!(limits, 0, "the limit must follow all matches");
                matches += ranges.len();
            }
            SearchResult::LimitReached => limits += 1,
            SearchResult::WaitingForScan | SearchResult::Searching => {}
        }
    }
    (matches, limits)
}

#[gpui::test]
async fn text_search_open_and_regular_open_share_one_eager_document(cx: &mut TestAppContext) {
    let (fs, project) = test_project(cx).await;
    project.read_with(cx, |project, _| {
        project.languages().add(language::rust_lang())
    });
    for (name, search_first) in [("first.rs", true), ("second.rs", false)] {
        let absolute = Path::new(util::path!("/project")).join(name);
        fs.insert_file(&absolute, b"fn source() {}".to_vec()).await;
        cx.run_until_parked();
        let (store, path) = project.read_with(cx, |project, cx| {
            (
                project.buffer_store().clone(),
                project
                    .find_project_path(&absolute, cx)
                    .expect("indexed file"),
            )
        });
        let (first, second) = store.update(cx, |store, cx| {
            let open =
                |store: &mut crate::buffer_store::BufferStore,
                 search,
                 cx: &mut gpui::Context<crate::buffer_store::BufferStore>| {
                    if search {
                        store.open_for_text_search(path.clone(), cx)
                    } else {
                        store.open_buffer(path.clone(), cx)
                    }
                };
            (
                open(store, search_first, cx),
                open(store, !search_first, cx),
            )
        });
        let first = first.await.expect("first client");
        let second = second.await.expect("second client");
        cx.run_until_parked();
        assert_eq!(first, second);
        first.read_with(cx, |buffer, _| {
            assert!(!buffer.is_syntax_deferred());
            assert!(buffer.snapshot().syntax_layers().next().is_some());
        });
    }
}

#[gpui::test]
async fn delayed_document_keeps_current_text_and_resumes_on_same_path(cx: &mut TestAppContext) {
    let (fs, project) = test_project(cx).await;
    let absolute = Path::new(util::path!("/project/later.rs"));
    fs.insert_file(absolute, b"fn initial() {}".to_vec()).await;
    cx.run_until_parked();
    let (store, path) = project.read_with(cx, |project, cx| {
        project.languages().add(language::rust_lang());
        (
            project.buffer_store().clone(),
            project
                .find_project_path(absolute, cx)
                .expect("indexed file"),
        )
    });
    let buffer = store
        .update(cx, |store, cx| store.open_for_text_search(path.clone(), cx))
        .await
        .expect("search");
    cx.run_until_parked();
    buffer.update(cx, |buffer, cx| {
        assert!(buffer.is_syntax_deferred());
        assert!(buffer.language().is_some());
        assert!(buffer.snapshot().syntax_layers().next().is_none());
        buffer.set_text("fn edited() {}", cx);
        assert!(!buffer.is_parsing());
    });
    let opened = project
        .update(cx, |project, cx| project.open_buffer(path.clone(), cx))
        .await
        .expect("open");
    cx.run_until_parked();
    assert_eq!(opened, buffer);
    opened.read_with(cx, |buffer, _| {
        let snapshot = buffer.snapshot();
        assert!(!buffer.is_syntax_deferred());
        assert!(snapshot.syntax_layers().next().is_some());
        assert_eq!(
            snapshot
                .shared_declarations(Path::new("later.rs"))
                .expect("lookup")
                .first()
                .expect("function")
                .name,
            "edited"
        );
    });
    let reused = store
        .update(cx, |store, cx| store.open_for_text_search(path, cx))
        .await
        .expect("search again");
    assert_eq!(reused, opened);
    assert!(!reused.read_with(cx, |buffer, _| buffer.is_syntax_deferred()));
}

#[gpui::test]
async fn candidate_limit_ends_the_search(cx: &mut TestAppContext) {
    let (fs, project) = test_project(cx).await;
    let results = project.update(cx, |project, cx| {
        local_search(fs, project, 1, cx).results(cx)
    });
    assert_eq!(collect_counts(&results.rx).await, (1, 1));
    assert!(results.incomplete());
}

#[gpui::test]
async fn in_memory_candidates_respect_the_same_limit(cx: &mut TestAppContext) {
    let (fs, project) = test_project(cx).await;
    let (local, opened) = project.update(cx, |project, cx| {
        let first = project.create_local_buffer("x", None, true, cx);
        let second = project.create_local_buffer("x", None, true, cx);
        let local = local_search(fs, project, 1, cx).results(cx);
        let opened_query = query_with_buffers(Some(vec![first, second]));
        let opened =
            Search::open_buffers_only(project.buffer_store().clone(), project.worktree_store(), 1)
                .into_handle(opened_query, cx)
                .results(cx);
        (local, opened)
    });
    for results in [local, opened] {
        assert_eq!(collect_counts(&results.rx).await, (1, 1));
        assert!(results.incomplete());
    }
}

#[gpui::test]
async fn missing_file_does_not_hide_other_matches(cx: &mut TestAppContext) {
    let (fs, project) = test_project(cx).await;
    fs.pause_events();
    fs.remove_file(
        Path::new(util::path!("/project/one.txt")),
        Default::default(),
    )
    .await
    .expect("remove a file while keeping it in the scan snapshot");
    let results = project.update(cx, |project, cx| project.search(query(), cx));
    assert_eq!(collect_counts(&results.rx).await, (1, 0));
    assert!(results.incomplete());
    fs.unpause_events_and_flush();
}

#[gpui::test]
async fn literal_candidates_do_not_depend_on_stale_sizes_or_utf8_chunk_boundaries(
    cx: &mut TestAppContext,
) {
    let (fs, project) = test_project(cx).await;
    fs.pause_events();
    fs.insert_file(
        util::path!("/project/one.txt"),
        format!("{}éX", "a".repeat(8 * 1024 - 1)).into_bytes(),
    )
    .await;
    fs.insert_file(
        util::path!("/project/two.txt"),
        format!("{}界x", "b".repeat(64 * 1024 - 1)).into_bytes(),
    )
    .await;
    let results = project.update(cx, |project, cx| project.search(query(), cx));
    assert_eq!(collect_counts(&results.rx).await, (2, 0));
    assert!(!results.incomplete());
    fs.unpause_events_and_flush();
}

#[gpui::test]
async fn missing_file_after_candidate_scan_is_not_a_new_buffer(cx: &mut TestAppContext) {
    let (_, project) = test_project(cx).await;
    let (buffer_store, worktree_id) = project.read_with(cx, |project, cx| {
        (
            project.buffer_store().clone(),
            project
                .worktrees(cx)
                .next()
                .expect("worktree")
                .read(cx)
                .id(),
        )
    });
    let (paths, candidates) = unbounded();
    let (buffers, opened) = unbounded();
    let progress = Arc::new(SearchProgress::default());
    paths
        .send((
            ProjectPath {
                worktree_id,
                path: RelPath::from_unix_str("vanished.txt").expect("path").into(),
            },
            MatchPositionHint::default(),
        ))
        .await
        .expect("candidate");
    drop(paths);
    Search::open_buffers(
        buffer_store,
        false,
        candidates,
        buffers,
        Vec::new(),
        progress.clone(),
        cx.to_async(),
    )
    .await;
    assert!(progress.failed.load(Ordering::Relaxed));
    assert!(opened.is_empty());
}

#[gpui::test]
async fn regex_runtime_failure_invalidates_open_buffer_results(cx: &mut TestAppContext) {
    let (_, project) = test_project(cx).await;
    let buffer = cx.new(|cx| Buffer::local("xxxxxxxxxxy", cx));
    let pattern = "(x+x+)+(?>y)";
    let mut query = SearchQuery::regex(
        pattern,
        false,
        false,
        false,
        false,
        Default::default(),
        Default::default(),
        false,
        Some(vec![buffer]),
    )
    .expect("a valid expression");
    if let SearchQuery::Regex { regex, .. } = &mut query {
        *regex = fancy_regex::RegexBuilder::new(pattern)
            .backtrack_limit(1)
            .build()
            .expect("expression with a small backtrack limit");
    }
    let results = project.update(cx, |project, cx| project.search(query, cx));
    assert_eq!(collect_counts(&results.rx).await, (0, 0));
    assert!(results.incomplete());
}

#[gpui::test]
async fn complete_only_after_a_successful_search(cx: &mut TestAppContext) {
    let (_, project) = test_project(cx).await;
    let results = project.update(cx, |project, cx| project.search(query(), cx));
    assert!(results.incomplete());
    assert_eq!(collect_counts(&results.rx).await, (2, 0));
    assert!(!results.incomplete());
}

#[gpui::test]
async fn cancelled_search_cannot_authorize_bulk_edits(cx: &mut TestAppContext) {
    let (_, project) = test_project(cx).await;
    let mut results = project.update(cx, |project, cx| project.search(query(), cx));
    results.task_handle = Task::ready(());
    while results.rx.recv().await.is_ok() {}
    assert!(results.incomplete());
}

#[gpui::test]
async fn disconnected_host_is_not_a_successful_empty_search(cx: &mut TestAppContext) {
    let (_, project) = test_project(cx).await;
    let results = project.update(cx, |project, cx| {
        project.mark_as_collab_for_testing();
        project.search(query(), cx)
    });
    assert_eq!(collect_counts(&results.rx).await, (0, 0));
    assert!(results.incomplete());

    let buffer = cx.new(|cx| Buffer::local("x", cx));
    let results = project.update(cx, |project, cx| {
        project.search(query_with_buffers(Some(vec![buffer])), cx)
    });
    assert_eq!(collect_counts(&results.rx).await, (1, 0));
    assert!(!results.incomplete());
}

#[gpui::test]
async fn matching_buffers_at_the_exact_candidate_limit_are_complete(cx: &mut TestAppContext) {
    let (fs, project) = test_project(cx).await;
    let results = project.update(cx, |project, cx| {
        local_search(fs, project, 2, cx).matching_buffers(cx)
    });
    let mut count = 0;
    while results.rx.recv().await.is_ok() {
        count += 1;
    }
    assert_eq!(count, 2);
    assert!(!results.incomplete());
}

#[gpui::test]
async fn regex_position_hint_preserves_lookbehind(cx: &mut TestAppContext) {
    let query = SearchQuery::regex(
        "(?<=foo)bar",
        false,
        false,
        false,
        false,
        Default::default(),
        Default::default(),
        false,
        None,
    )
    .expect("a valid lookbehind");
    let text = "foobar";
    let line_hint = query
        .detect(&mut text.as_bytes())
        .await
        .expect("detect match")
        .expect("match offset");
    assert_eq!(line_hint, MatchPositionHint::ByteOffset(3));
    let buffer = cx.new(|cx| Buffer::local(text, cx));
    let snapshot = buffer.read_with(cx, |buffer, _| buffer.snapshot());
    let (report_matches, mut reports) = oneshot::channel();
    RequestHandler {
        query: &query,
        fs: None,
        open_entries: &HashMap::default(),
        confirm_contents_will_match_tx: &unbounded().0,
        progress: &SearchProgress::default(),
    }
    .handle_find_all_matches(FindAllMatchesRequest {
        buffer,
        snapshot,
        line_hint,
        report_matches,
    })
    .await;
    let (_, ranges) = reports.next().await.expect("report buffer matches");
    assert_eq!(ranges.len(), 1);
}

async fn reported_limits(
    counts: impl IntoIterator<Item = usize>,
    cx: &mut TestAppContext,
) -> usize {
    let buffer = cx.new(|cx| Buffer::local("x", cx));
    let range = buffer.read_with(cx, |buffer, _| {
        buffer.anchor_before(0)..buffer.anchor_after(1)
    });
    let (requests, pending) = unbounded();
    let (results, reported) = unbounded();
    for count in counts {
        let (mut sender, receiver) = oneshot::channel();
        sender
            .send((buffer.clone(), vec![range.clone(); count]))
            .await
            .expect("send buffer results");
        requests.send(receiver).await.expect("send pending results");
    }
    drop(requests);
    let progress = SearchProgress::default();
    Search::ensure_matched_ranges_are_reported_in_order(pending, &results, &progress).await;
    drop(results);
    collect_counts(&reported).await.1
}

#[gpui::test]
async fn last_buffer_exceeds_file_limit(cx: &mut TestAppContext) {
    let limit = Search::MAX_SEARCH_RESULT_FILES;
    assert_eq!(reported_limits(std::iter::repeat_n(1, limit), cx).await, 0);
    assert_eq!(
        reported_limits(std::iter::repeat_n(1, limit + 1), cx).await,
        1
    );
}

#[gpui::test]
async fn last_buffer_exceeds_cumulative_match_limit(cx: &mut TestAppContext) {
    let limit = Search::MAX_SEARCH_RESULT_RANGES;
    assert_eq!(reported_limits([limit - 1, 1], cx).await, 0);
    assert_eq!(reported_limits([limit - 1, 2], cx).await, 1);
}
