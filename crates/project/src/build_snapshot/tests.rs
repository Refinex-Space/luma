use super::*;
use crate::trusted_worktrees::{self, PathTrust};
use gpui::TestAppContext;

fn sample(artifact: &str) -> BuildSnapshot {
    BuildSnapshot::new(vec![Module {
        name: artifact.into(),
        id: format!("org.sample:{artifact}:1"),
        directory: PathBuf::new(),
        build: "Maven".into(),
        sources: vec![Source {
            directory: "src/main/java".into(),
            name: "main".into(),
            test: false,
            resource: false,
        }],
        dependencies: vec![Dependency {
            requested: "org.sample:math:1".into(),
            selected: Some("org.sample:math:2".into()),
            scope: "compile".into(),
            depth: Some(0),
        }],
    }])
}

#[gpui::test]
async fn build_snapshot_checks_the_worktree_revision_and_staged_report(cx: &mut TestAppContext) {
    exercise(cx).await.expect("Isolated build snapshots");
}

async fn exercise(cx: &mut TestAppContext) -> Result<()> {
    cx.executor().allow_parking();
    let fixture = tempfile::tempdir()?;
    let base = SanitizedPath::new(&fixture.path().canonicalize()?)
        .as_path()
        .to_path_buf();
    let root = base.join("reactor");
    fs::create_dir_all(root.join("src/main/java"))?;
    for name in ["app", "common", "peer"] {
        fs::create_dir(root.join(name))?;
        fs::write(
            root.join(name).join("settings.gradle"),
            "rootProject.name = 'sample'",
        )?;
    }
    let descriptor = root.join("pom.xml");
    fs::write(&descriptor, b"<project>1</project>")?;
    cx.update(|cx| {
        let settings = settings::SettingsStore::test(cx);
        cx.set_global(settings);
        cx.set_global(TestCache(base.join("local")));
        trusted_worktrees::init(Default::default(), cx);
    });
    let project = Project::test_with_worktree_trust(
        ::fs::RealFs::new(None, cx.executor()),
        [root.as_path()],
        cx,
    )
    .await;
    let (tree, trees) = project.read_with(cx, |project, cx| {
        (
            project
                .visible_worktrees(cx)
                .next()
                .expect("worktree")
                .read(cx)
                .id(),
            project.worktree_store(),
        )
    });
    let trust = cx
        .update(|cx| TrustedWorktrees::try_get_global(cx))
        .context("Trust")?;
    trust.update(cx, |store, cx| {
        store.trust(
            &trees,
            [PathTrust::Worktree(tree)].into_iter().collect(),
            cx,
        )
    });
    let owner = project
        .read_with(cx, |project, cx| Owner::capture(project, tree, cx))
        .context("Local build")?;
    let cache = owner.store(Tool::Maven, &root)?;
    let other = owner.store(Tool::Gradle, &root)?;
    let proof = || cache.inputs([descriptor.clone(), root.join(".mvn/maven.config")]);
    assert!(cache.load()?.is_none());
    assert!(!cache.file.parent().context("Cache directory")?.exists());
    let previous = proof()?.stage(sample("old"))?;
    let latest = proof()?.stage(sample("new"))?;
    latest.publish()?;
    assert!(
        previous.publish().is_err(),
        "Late data replaced a newer publication"
    );
    let snapshot = cache.load()?.context("Missing snapshot")?;
    ensure!(
        snapshot
            .modules
            .first()
            .is_some_and(|module| module.id == "org.sample:new:1")
    );
    assert!(other.load()?.is_none());
    let bytes = fs::read(&cache.file)?;
    assert!(!String::from_utf8_lossy(&bytes).contains(root.to_str().context("Path")?));
    fs::write(&descriptor, b"<project>2</project>")?;
    assert!(cache.load()?.is_none());
    let changed = proof()?;
    fs::write(&descriptor, b"<project>1</project>")?;
    assert!(changed.stage(sample("late")).is_err());
    assert!(cache.load()?.is_some());
    fs::create_dir_all(root.join(".mvn"))?;
    let config = root.join(".mvn/maven.config");
    fs::write(&config, b"-o")?;
    assert!(cache.load()?.is_none());
    assert!(
        cache
            .inputs([root.join("src/main/java/Test.java")])
            .is_err()
    );
    assert!(cache.inputs([base.join("external/pom.xml")]).is_err());
    let mut broken = sample("untrusted");
    broken.modules[0].directory = "../elsewhere".into();
    assert!(proof()?.stage(broken).is_err());
    let mut orphan = sample("orphan");
    orphan.modules[0].dependencies[0].depth = Some(1);
    assert!(proof()?.stage(orphan).is_err());
    let mut expired = sample("previous");
    expired.imported = SystemTime::UNIX_EPOCH;
    assert!(proof()?.stage(expired).is_err());
    fs::write(&cache.file, b"truncated")?;
    assert!(cache.load().is_err());
    proof()?.stage(sample("recovered"))?.publish()?;
    assert!(cache.load()?.is_some());
    #[cfg(unix)]
    {
        let extra = base.join("alias");
        fs::hard_link(&cache.file, &extra)?;
        assert!(cache.load().is_err());
        fs::remove_file(&extra)?;
        fs::remove_file(&cache.file)?;
        std::os::unix::fs::symlink(&descriptor, &cache.file)?;
        assert!(cache.load().is_err());
        assert!(proof()?.stage(sample("alias"))?.publish().is_err());
        assert_eq!(fs::read(&descriptor)?, b"<project>1</project>");
    }
    let control = root.join("common/settings.gradle");
    let save = |name: &str| -> Result<()> {
        let directory = root.join(name);
        let store = owner.store(Tool::Gradle, &directory)?;
        let module = |folder: &str, id: &str| Module {
            id: id.into(),
            name: "sample".into(),
            directory: folder.into(),
            build: id.into(),
            sources: Vec::new(),
            dependencies: Vec::new(),
        };
        let data = BuildSnapshot::new(vec![module(name, ":"), module("common", ":shared")]);
        store
            .inputs([directory.join("settings.gradle"), control.clone()])?
            .stage(data)?
            .publish()
    };
    save("app")?;
    let restored = project
        .update(cx, |p, cx| p.gradle_snapshots(control.clone(), cx))
        .await;
    ensure!(
        matches!(restored.as_slice(), [data] if data.build.root == root.join("app")),
        "A file in an included build should reopen its saved composite"
    );
    save("peer")?;
    let restored = project
        .update(cx, |p, cx| p.gradle_snapshots(control.clone(), cx))
        .await;
    ensure!(
        restored
            .iter()
            .map(|data| data.build.root.clone())
            .collect::<Vec<_>>()
            == [root.join("app"), root.join("peer")]
    );
    fs::write(root.join("app/settings.gradle"), "// edited")?;
    let restored = project
        .update(cx, |p, cx| p.gradle_snapshots(control.clone(), cx))
        .await;
    ensure!(matches!(restored.as_slice(), [data] if data.build.root == root.join("peer")));
    trust.update(cx, |store, cx| {
        store.restrict(
            trees.downgrade(),
            [PathTrust::Worktree(tree)].into_iter().collect(),
            cx,
        )
    });
    assert!(!project.read_with(cx, |project, cx| owner.current(project, cx)));
    assert!(
        project
            .read_with(cx, |project, cx| Owner::capture(project, tree, cx))
            .is_none()
    );
    trust.update(cx, |store, cx| {
        store.trust(
            &trees,
            [PathTrust::Worktree(tree)].into_iter().collect(),
            cx,
        )
    });
    assert!(!project.read_with(cx, |project, cx| owner.current(project, cx)));
    Ok(())
}

#[test]
fn build_snapshot_rejects_duplicate_identity_and_control_data() -> Result<()> {
    let mut structure = sample("engine");
    let mut second = sample("engine").modules.remove(0);
    second.directory = "other".into();
    structure.modules.push(second);
    assert!(structure.validate().is_err());
    let mut structure = sample("engine");
    structure.modules[0].dependencies[0].requested = "file:/outside/library".into();
    assert!(structure.validate().is_err());
    structure.modules[0].dependencies.clear();
    structure.modules[0].sources[0].directory = "../private".into();
    assert!(structure.validate().is_err());
    let mut limited = LimitedBuffer(vec![0; MAX_BYTES as usize - HEADER - 1]);
    limited.write_all(b"a")?;
    assert!(limited.write_all(b"b").is_err());
    assert_eq!(limited.0.len(), MAX_BYTES as usize - HEADER);
    Ok(())
}
