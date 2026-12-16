use super::*;

#[gpui::test]
async fn queue_survives_browser_close_and_only_confirms_after_review(
    cx: &mut gpui::TestAppContext,
) {
    let directory = tempfile::tempdir().expect("temporary root");
    let root = directory.path().canonicalize().expect("canonical path");
    let folder = root.join("destination");
    let source = root.join("source");
    std::fs::create_dir(&folder).expect("target");
    std::fs::write(&source, b"payload").expect("source");
    let endpoint = Endpoint::local();
    cx.executor().allow_parking();
    let entry = cx
        .update(|cx| {
            let settings = settings::SettingsStore::test(cx);
            cx.set_global(settings);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            gpui_tokio::init(cx);
            let endpoint = endpoint.clone();
            Tokio::spawn_result(cx, async move { endpoint.stat(&source).await })
        })
        .await
        .expect("source stat")
        .expect("source entry");
    let queue = cx.new(|cx| Queue::new_at(root.join("recovery"), cx));
    let (browser, window_cx) = cx.add_window_view(|_, cx| {
        cx.observe(&queue, |_: &mut Transfers, _, cx| cx.notify())
            .detach();
        Transfers {
            queue: queue.clone(),
            focus: cx.focus_handle(),
        }
    });
    window_cx.update(|window, cx| {
        queue.update(cx, |queue, cx| {
            queue.submit(
                endpoint.clone(),
                vec![entry],
                endpoint,
                folder.clone(),
                window,
                cx,
            );
        });
    });
    window_cx
        .condition(&queue, |queue, _| {
            queue
                .jobs
                .first()
                .is_some_and(|job| job.stage != Stage::Scanning)
        })
        .await;
    let id = queue.read_with(window_cx, |queue, _| {
        let job = queue.jobs.first().expect("job");
        assert!(job.stage == Stage::Preview);
        assert!(queue.active_for("local"));
        assert_eq!(queue.revision(), 0);
        job.id
    });
    assert!(!folder.join("source").exists());
    window_cx.update(|window, cx| {
        queue.update(cx, |queue, cx| queue.confirm(id, window, cx));
        window.remove_window();
    });
    drop(browser);
    cx.condition(&queue, |queue, _| {
        queue
            .jobs
            .first()
            .is_some_and(|job| job.stage == Stage::Stopped)
    })
    .await;
    queue.read_with(cx, |queue, _| {
        let job = queue.jobs.first().expect("job");
        assert!(job.stage == Stage::Stopped);
        assert_eq!(job.summary.verified, 1);
        assert_eq!(queue.revision(), 1);
        assert!(!queue.active_for("local"));
        let path = root.join("receipt.json");
        let batch = job.batch.as_ref().expect("completed batch");
        save_manifest(batch, &path).expect("manifest");
        assert!(save_manifest(batch, &path).is_err());
    });
    assert_eq!(
        std::fs::read(folder.join("source")).expect("destination"),
        b"payload"
    );
}

#[test]
fn queue_summary_combines_confirmed_bytes_and_distinguishes_review_from_pause() {
    use super::view::Activity;

    let running = |bytes, confirmed| {
        let mut job = Job::new(
            "left".into(),
            "right".into(),
            Vec::new(),
            PathBuf::from("/target"),
        );
        job.stage = Stage::Running;
        job.plan = Some(Arc::new(Plan {
            id: job.id,
            created: 0,
            origin: job.origin.clone(),
            destination: job.destination.clone(),
            folder: job.folder.clone(),
            roots: Vec::new(),
            options: job.options,
            items: Vec::new(),
            bytes,
            available: None,
        }));
        job.control.confirmed.store(confirmed, Ordering::Relaxed);
        job
    };
    let first = running(300, 30);
    let second = running(100, 70);
    let mut paused = running(1000, 500);
    paused.stage = Stage::Stopped;
    paused.summary.remaining = 1;
    let mut preview = running(400, 0);
    preview.stage = Stage::Preview;
    let mut warning = running(500, 500);
    warning.stage = Stage::Stopped;
    warning.summary.review_rows = 1;
    let mut jobs = [first, second, paused, preview, warning];
    assert_eq!(
        Activity::collect(&jobs),
        Activity {
            active: 2,
            paused: 1,
            attention: 2,
            percent: Some(25),
            checking: false
        }
    );
    for job in &mut jobs {
        job.stage = Stage::Stopped;
        job.summary = Summary::default();
    }
    assert_eq!(Activity::collect(&jobs), Activity::default());
    let checking = running(200, 200);
    checking.control.verifying.store(true, Ordering::Relaxed);
    let result = Activity::collect(&[checking]);
    assert!(result.checking && result.percent.is_none());
}
