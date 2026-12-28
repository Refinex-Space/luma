use super::*;

#[gpui::test]
fn fake_startup_keeps_the_local_queue_in_memory(cx: &mut gpui::TestAppContext) {
    cx.update(|cx| {
        let state = workspace::AppState::test(cx);
        assert!(state.fs.is_fake());
        workspace::AppState::set_global(state, cx);
    });
    // Deliberately omit a Tokio runtime. The simulated workspace has no
    // persisted transfers, so startup must not schedule native journal I/O.
    let queue = cx.new(Queue::new);
    cx.run_until_parked();
    queue.read_with(cx, |queue, _| {
        assert!(queue.directory.is_none());
        assert!(queue.jobs.is_empty());
        assert!(queue.notice.is_none());
    });
}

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

#[cfg(unix)]
#[test]
fn transfer_review_never_displays_distinct_names_as_the_same_replacement_character() {
    use std::os::unix::ffi::OsStrExt as _;
    let path = |name| Path::new(std::ffi::OsStr::from_bytes(name));
    assert_ne!(
        view::path_text(path(b"/a\xff")),
        view::path_text(path(b"/a\xfe"))
    );
}

#[tokio::test]
async fn thousand_item_sync_filters_conflicts_and_seals_only_selected_differences() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    let source = root.join("source");
    let folder = root.join("target");
    std::fs::create_dir_all(&source)?;
    std::fs::create_dir_all(&folder)?;
    for index in 0..1000 {
        let name = format!("报告 {index:04}.txt");
        std::fs::write(source.join(&name), b"new")?;
        if index % 10 == 0 {
            std::fs::write(
                folder.join(name),
                if index % 20 == 0 { b"old" } else { b"new" },
            )?;
        }
    }
    std::fs::create_dir(folder.join("报告 0999.txt"))?;
    let endpoint = Endpoint::local();
    let roots = vec![endpoint.stat(&source).await?.context("source")?];
    let options = Options {
        contents_only: true,
        conflict: Conflict::Replace,
        compare: true,
        ..Options::default()
    };
    let plan = Plan::scan(
        &endpoint,
        roots.clone(),
        &endpoint,
        folder.clone(),
        options,
        &Control::default(),
    )
    .await?;
    let mut job = Job::new("local".into(), "local".into(), roots, folder.clone());
    job.options = options;
    job.preview(Batch::new(Arc::new(plan)));
    assert!(job.filter == Filter::Conflicts);
    assert_eq!(job.visible.len(), 101);
    assert_eq!(job.summary.replaced, 50);
    assert_eq!(job.summary.skipped, 51);
    job.filter = Filter::All;
    job.refilter(true);
    assert_eq!(job.visible, (0..1000).collect::<Vec<_>>());
    let stale = job.revision;
    job.pick(stale, Pick::None);
    job.pick(stale, Pick::All);
    assert_eq!(job.summary.selected, 0);
    job.pick(job.revision, Pick::Differences);
    assert_eq!(job.summary.selected, 949);
    assert_eq!(job.summary.selected_bytes, 949 * 3);
    job.filter = Filter::Replacements;
    job.refilter(true);
    assert_eq!(job.visible.len(), 50);
    let replacement = *job.visible.first().context("replacement")?;
    job.pick(job.revision, Pick::None);
    job.pick(job.revision, Pick::Row(replacement, true));
    assert_eq!(job.visible, vec![replacement]);
    let mut batch = job.batch.take().context("batch")?;
    batch.restrict(job.selection.as_ref().context("selection")?)?;
    batch
        .run(&endpoint, &endpoint, None, &Control::default())
        .await?;
    job.stopped(batch);
    assert_eq!(job.summary.verified, 1);
    assert_eq!(job.summary.skipped, 999);
    assert_eq!(std::fs::read_dir(folder)?.count(), 101);
    Ok(())
}

#[cfg(target_os = "macos")]
impl Queue {
    pub(crate) fn visual_submit(
        queue: &Entity<Self>,
        root: &Path,
        cx: &mut gpui::HeadlessAppContext,
    ) -> Result<Uuid> {
        let directory = root.join("sync-source");
        let target = root.join("sync-target");
        let setup = Tokio::spawn_result(cx, async move {
            tokio::fs::create_dir(&directory).await?;
            tokio::fs::create_dir(&target).await?;
            for index in 0..1000 {
                let name = format!("service-{index:04}.log");
                tokio::fs::write(directory.join(&name), b"new").await?;
                if index % 10 == 0 {
                    tokio::fs::write(
                        target.join(name),
                        if index % 20 == 0 { b"old" } else { b"new" },
                    )
                    .await?;
                }
            }
            tokio::fs::create_dir(target.join("service-0999.log")).await?;
            let local = Endpoint::local();
            let root = local
                .stat(&directory)
                .await?
                .context("Missing sync source")?;
            let mut command = tokio::process::Command::new("/usr/libexec/sftp-server");
            command.current_dir(&target).env_clear();
            let remote =
                Endpoint::connect(command, Uuid::new_v4().to_string(), "SFTP · staging".into())
                    .await?;
            ensure!(remote.home() == target);
            Ok((local, root, remote, target))
        });
        let (local, entry, remote, target) = cx.foreground_executor().block_test(setup)?;
        queue.update(cx, |queue, cx| {
            queue.submit_with_options(
                local,
                vec![entry],
                remote,
                target,
                Options {
                    contents_only: true,
                    compare: true,
                    conflict: Conflict::Replace,
                    ..Options::default()
                },
                cx,
            );
            queue
                .jobs
                .first()
                .map(|job| job.id)
                .context("Missing preview job")
        })
    }

    pub(crate) fn visual_scanned(&self, id: Uuid) -> bool {
        self.jobs
            .iter()
            .any(|job| job.id == id && job.stage != Stage::Scanning)
    }

    pub(crate) fn visual_select_differences(
        &mut self,
        id: Uuid,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let job = self
            .jobs
            .iter_mut()
            .find(|job| job.id == id)
            .context("Missing preview")?;
        ensure!(
            job.stage == Stage::Preview
                && job.filter == Filter::Conflicts
                && job.visible.len() == 101,
            "Expected 101 file conflicts"
        );
        job.pick(job.revision, Pick::Differences);
        job.filter = Filter::Selected;
        job.refilter(true);
        ensure!(
            job.visible.len() == 949 && job.summary.replaced == 50,
            "Expected 949 selected differences"
        );
        cx.notify();
        Ok(())
    }

    pub(crate) fn visual_restore(
        queue: &Entity<Self>,
        id: Uuid,
        root: &Path,
        cx: &mut gpui::HeadlessAppContext,
    ) -> Result<Uuid> {
        let remote = queue
            .read_with(cx, |queue, _| {
                let job = queue.jobs.iter().find(|job| job.id == id)?;
                queue.endpoints.get(&job.destination).cloned()
            })
            .context("Missing SFTP fixture")?;
        let source = root.join("release archive.bin");
        let journal = root.join("visual-transfer-journal");
        let restore = Tokio::spawn_result(cx, async move {
            let local = Endpoint::local();
            tokio::fs::write(&source, vec![0x35; 4 * 1024 * 1024]).await?;
            let entry = local
                .stat(&source)
                .await?
                .context("Missing upload fixture")?;
            let plan = Plan::scan(
                &local,
                vec![entry],
                &remote,
                remote.home().to_owned(),
                Options::default(),
                &Control::default(),
            )
            .await?;
            let mut batch = Batch::new(Arc::new(plan));
            let control = Control::default();
            {
                let transfer = batch.run(&local, &remote, Some(&journal), &control);
                tokio::pin!(transfer);
                tokio::select! {
                    result = &mut transfer => {
                        result?;
                        return Err(anyhow!("Transfer completed before pause"));
                    }
                    _ = async {
                        while control.confirmed.load(Ordering::Relaxed) < 1024 * 1024 {
                            tokio::task::yield_now().await;
                        }
                    } => {
                        control.pause();
                        transfer.await?;
                    }
                }
            }
            let offset = batch.confirmed();
            ensure!(offset > 0 && offset < batch.plan.bytes);
            drop(batch);
            let (mut batches, rejected) = transfer::restore(journal).await?;
            ensure!(rejected == 0 && batches.len() == 1);
            let restored = batches.pop().context("Missing recovery record")?;
            ensure!(
                restored.restored
                    && restored.confirmed() == offset
                    && restored
                        .results
                        .first()
                        .is_some_and(|row| row.outcome == Outcome::Partial)
            );
            Ok(restored)
        });
        let batch = cx.foreground_executor().block_test(restore)?;
        Ok(queue.update(cx, |queue, cx| {
            queue.remove(id, cx);
            let mut restored = Job::recovered(batch);
            restored.details = true;
            let id = restored.id;
            queue.jobs.insert(0, restored);
            cx.notify();
            id
        }))
    }

    pub(crate) fn visual_clear(&mut self, id: Uuid, cx: &mut Context<Self>) {
        if let Some(job) = self.jobs.iter().find(|job| job.id == id)
            && let Some(endpoint) = self.endpoints.remove(&job.destination)
        {
            endpoint.close();
        }
        self.remove(id, cx);
    }
}
