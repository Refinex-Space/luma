use super::*;

#[test]
fn java_target_packages_are_not_build_artifacts() {
    for path in [
        "module/src/com/example/target/Example.java",
        "src/main/java/com/example/target/local/LocalExample.java",
        "src/test/java/example/target/ExampleTest.java",
    ] {
        assert!(target_is_java_package(Path::new(path)), "{path}");
    }
    for path in [
        "module/target/classes/Example.java",
        "module/target/generated-sources/src/example/Example.java",
        "module/src/tools/target/generated-sources/example/Example.java",
        "src/example/target/Example.JAVA",
        "src/main/java/example/target/Pom.xml",
        "src/example/target/Task.py",
    ] {
        assert!(!target_is_java_package(Path::new(path)), "{path}");
    }
}

#[test]
fn report_versions_and_independent_rules_survive_grouping() {
    let path = PathBuf::from("Example.java");
    let mut report = QualityReport::default();
    for (tool, rule, version) in [
        (Tool::Pmd, "pmd:UnusedLocalVariable", "7.7.0"),
        (Tool::Pmd, "pmd:UnusedLocalVariable", "6.55.0"),
        (Tool::Sonar, "java:S1481", "8.5"),
        (Tool::Sonar, "java:S2095", "8.5"),
    ] {
        let ev = Evidence::live(tool, rule, "MAJOR", "message", "main", Some(version.into()));
        report.findings.push(
            Finding::live(
                Site {
                    path: path.clone(),
                    range: [0, 1, 0, 2],
                },
                "app".into(),
                vec![ev],
            )
            .expect("evidence"),
        );
    }
    let rows = report.combine(Vec::new()).findings;
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().any(|row| row.evidence.len() == 3));
    assert!(rows.iter().any(|row| row.category == Category::Resource));
}

#[test]
fn severity_and_rule_categories_are_analyzer_specific() {
    assert_eq!(Tool::SpotBugs.level("1"), Level::Critical);
    assert_eq!(Tool::Pmd.level("5"), Level::Info);
    assert_eq!(Tool::DependencyCheck.level("HIGH"), Level::Critical);
    assert_eq!(category(Tool::Sonar, "java:S2095"), Category::Resource);
    assert_eq!(category(Tool::Sonar, "java:S2077"), Category::Security);
    assert_eq!(category(Tool::Sonar, "java:S5135"), Category::Security);
    assert_eq!(category(Tool::Sonar, "java:S2274"), Category::Concurrency);
    for rule in ["java:S2068", "java:S6418", "java:S6437"] {
        let proof = Evidence::live(
            Tool::Sonar,
            rule,
            "BLOCKER",
            "private example",
            "local",
            None,
        );
        assert_eq!(category(Tool::Sonar, rule), Category::Privacy);
        assert!(!proof.message.contains("private example"));
        assert!(proof.suggestion.is_some());
    }
}
use crate::{
    Project,
    trusted_worktrees::{self, PathTrust, TrustedWorktrees},
};
use gpui::{Entity, TestAppContext};
use settings::{CodeQualitySettingsContent as Config, SettingsStore};
use std::{fs, time::Instant};

pub(super) async fn local(root: &Path, cx: &mut TestAppContext) -> Entity<Project> {
    cx.executor().allow_parking();
    cx.update(|cx| {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        trusted_worktrees::init(Default::default(), cx);
    });
    let project =
        Project::test_with_worktree_trust(::fs::RealFs::new(None, cx.executor()), [root], cx).await;
    let (tree, store) = project.read_with(cx, |p, cx| {
        (
            p.find_project_path(root, cx).expect("worktree").worktree_id,
            p.worktree_store(),
        )
    });
    cx.update(|cx| {
        TrustedWorktrees::try_get_global(cx)
            .expect("trust")
            .update(cx, |trusted, cx| {
                trusted.trust(
                    &store,
                    collections::HashSet::from_iter([PathTrust::Worktree(tree)]),
                    cx,
                );
            })
    });
    project
}

fn fixture(root: &Path) -> Result<BTreeSet<PathBuf>> {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tooling/code_quality/fixtures");
    let source = Path::new("src/main/java/sample/QualitySample.java");
    fs::create_dir_all(root.join("src/main/java/sample"))?;
    fs::copy(base.join("reports").join(source), root.join(source))?;
    let mut reports = BTreeSet::new();
    for name in [
        "pmd-6.xml",
        "pmd.xml",
        "pmd.json",
        "spotbugsXml.xml",
        "checkstyle-result.xml",
        "dependency-check-report.json",
    ] {
        let folder = if name == "dependency-check-report.json" {
            "dependencies"
        } else {
            "reports"
        };
        // Model a fresh analyzer invocation rather than inheriting the checkout's mtimes.
        fs::write(root.join(name), fs::read(base.join(folder).join(name))?)?;
        reports.insert(root.join(name));
    }
    Ok(reports)
}

#[gpui::test]
async fn real_files_preserve_engine_provenance_and_expire_after_edits(cx: &mut TestAppContext) {
    exercise(cx).await.expect("review");
}

async fn exercise(cx: &mut TestAppContext) -> Result<()> {
    let workspace = tempfile::tempdir()?;
    let root = workspace.path().canonicalize()?;
    let reports = fixture(&root)?;
    let credentials = root.join("application.properties");
    let marker = ["fixture", "private", "example"].join("-");
    fs::write(
        &credentials,
        format!("service.password={marker}\nother.password=${{EXTERNAL_VALUE}}\n"),
    )?;
    let project = local(&root, cx).await;
    let input = |config: Config, cx: &mut TestAppContext| {
        project.update(cx, |p, cx| p.java_quality_input(config, Vec::new(), cx))
    };
    let cancel = AtomicBool::new(false);
    let first = input(Config::default(), cx)?.run(None, &reports, false, true, &cancel)?;
    let result = first.report.combine(Vec::new());
    assert_eq!(result.reports, 6);
    let comparison = result
        .findings
        .iter()
        .find(|row| row.evidence.iter().any(|ev| ev.tool == Tool::Pmd))
        .context("PMD group")?;
    assert_eq!(
        comparison.site.as_ref().context("source")?.range,
        [21, 15, 21, 32]
    );
    for (tool, version) in [
        (Tool::Pmd, "6.55.0"),
        (Tool::Pmd, "7.7.0"),
        (Tool::SpotBugs, "4.9.3"),
        (Tool::Checkstyle, "9.3"),
    ] {
        ensure!(
            comparison
                .evidence
                .iter()
                .any(|proof| proof.tool == tool && proof.version.as_deref() == Some(version)),
            "missing {tool:?} {version}"
        );
    }
    let risk = result
        .findings
        .iter()
        .find(|row| row.category == Category::Dependency)
        .context("dependency")?;
    assert_eq!(
        risk.dependency.as_deref(),
        Some("org.example.t19:fixture-lib:1.2.3")
    );
    assert!(risk.uncertain && risk.site.is_none());
    assert_eq!(
        result
            .findings
            .iter()
            .filter(|row| row.category == Category::Privacy)
            .count(),
        1
    );
    let summary = String::from_utf8(result.summary(std::slice::from_ref(&root))?)?;
    assert!(
        !summary.contains(&marker)
            && !summary.contains(root.to_str().context("root")?)
            && !summary.contains("message")
    );
    assert!(!format!("{result:?}").contains(&marker));
    let second = input(Config::default(), cx)?.run(Some(&first), &reports, false, true, &cancel)?;
    assert_eq!(second.report.reused, first.report.files);
    assert!(second.changed.is_empty());
    let path = root.join("src/main/java/sample/QualitySample.java");
    let before = path.metadata()?.modified()?;
    let content = fs::read_to_string(&path)?;
    let replacement = content.replace("isReady", "isValid");
    ensure!(
        replacement != content && replacement.len() == content.len(),
        "same-length edit"
    );
    fs::write(&path, replacement)?;
    fs::File::options()
        .write(true)
        .open(&path)?
        .set_modified(before)?;
    let next = input(Config::default(), cx)?;
    assert!(
        first
            .validate(&next, comparison.site.as_ref().context("site")?)
            .is_err()
    );
    let after = next.run(Some(&second), &reports, false, true, &cancel)?;
    assert_eq!(after.changed, vec![path]);
    assert!(
        after
            .report
            .findings
            .iter()
            .filter(|r| r.evidence.iter().any(|ev| ev.tool == Tool::Pmd))
            .all(|r| r.site.is_none() && r.uncertain)
    );
    let config: Config = serde_json::from_value(
        serde_json::json!({"rules":{"local:sensitive-literal":{"enabled":false}},"exclude":["src/**"]}),
    )?;
    let filtered = input(config, cx)?.run(None, &reports, false, true, &cancel)?;
    assert!(
        filtered
            .report
            .findings
            .iter()
            .all(|f| f.category == Category::Dependency)
    );
    cancel.store(true, Ordering::Release);
    assert!(
        input(Config::default(), cx)?
            .run(Some(&after), &reports, false, true, &cancel)
            .is_err()
    );
    Ok(())
}

#[gpui::test]
async fn batch_and_incremental_file_costs(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("temp");
    let root = directory.path().canonicalize().expect("root");
    let input = "service.password=${ENV}\n".repeat(100);
    for index in 0..240 {
        fs::write(root.join(format!("application-{index}.properties")), &input).expect("fixture");
    }
    let project = local(&root, cx).await;
    let capture = |cx: &mut TestAppContext| {
        project
            .update(cx, |p, cx| {
                p.java_quality_input(Config::default(), Vec::new(), cx)
            })
            .expect("input")
    };
    let cancelled = AtomicBool::new(false);
    let reports = BTreeSet::new();
    let start = Instant::now();
    let first = capture(cx)
        .run(None, &reports, false, true, &cancelled)
        .expect("batch");
    let batch = start.elapsed();
    assert_eq!(first.report.files, 240);
    fs::write(
        root.join("application-81.properties"),
        "service.password=${NEW_VALUE}\n",
    )
    .expect("update");
    let start = Instant::now();
    let second = capture(cx)
        .run(Some(&first), &reports, false, true, &cancelled)
        .expect("incremental");
    let incremental = start.elapsed();
    assert_eq!(second.report.reused, 239);
    assert_eq!(
        first.report.findings.len() + second.report.findings.len(),
        0
    );
    println!(
        "PASS offline review 240 files, 239 reused; batch {batch:?}, one change {incremental:?}"
    );
}

#[gpui::test]
async fn changed_ignored_report_revokes_the_source_link(cx: &mut TestAppContext) {
    let workspace = tempfile::tempdir().expect("temp");
    let root = workspace.path().canonicalize().expect("canonical");
    let source = root.join("Main.java");
    fs::write(
        &source,
        include_str!(
            "../../../../tooling/code_quality/fixtures/reports/src/main/java/sample/QualitySample.java"
        ),
    )
    .expect("source");
    fs::create_dir(root.join("target")).expect("target");
    fs::write(root.join(".gitignore"), "target/\n").expect("ignore");
    let report = root.join("target/checkstyle-result.xml");
    let body = r#"<checkstyle version="9.3"><file name="Main.java"><error line="1" severity="warning" message="first" source="Sample"/></file></checkstyle>"#;
    fs::write(&report, body).expect("fixture");
    let project = local(&root, cx).await;
    let input = |cx: &mut TestAppContext| {
        project
            .update(cx, |p, cx| {
                p.java_quality_input(Config::default(), Vec::new(), cx)
            })
            .expect("input")
    };
    let batch = input(cx)
        .run(None, &BTreeSet::new(), true, true, &AtomicBool::new(false))
        .expect("batch");
    let site = batch
        .report
        .findings
        .first()
        .and_then(|f| f.site.as_ref())
        .expect("source link");
    let before = report
        .metadata()
        .expect("metadata")
        .modified()
        .expect("mtime");
    fs::write(&report, body.replace("first", "other")).expect("same-length change");
    fs::File::options()
        .write(true)
        .open(&report)
        .expect("report")
        .set_modified(before)
        .expect("mtime restored");
    assert!(batch.validate(&input(cx), site).is_err());
}

#[gpui::test]
async fn source_budgets_limit_line_index_reuse_across_the_whole_scan(cx: &mut TestAppContext) {
    let workspace = tempfile::tempdir().expect("temp");
    let root = workspace.path().canonicalize().expect("canonical");
    for index in 0..12 {
        fs::write(
            root.join(format!("application-{index}.properties")),
            "\n".repeat(95_000),
        )
        .expect("large line count");
    }
    let project = local(&root, cx).await;
    let input = |cx: &mut TestAppContext| {
        project
            .update(cx, |p, cx| {
                p.java_quality_input(Config::default(), Vec::new(), cx)
            })
            .expect("input")
    };
    let cancel = AtomicBool::new(false);
    let first = input(cx)
        .run(None, &BTreeSet::new(), false, false, &cancel)
        .expect("batch");
    assert!(first.report.files <= 10 && first.report.omitted > 0);
    let second = input(cx)
        .run(Some(&first), &BTreeSet::new(), false, false, &cancel)
        .expect("incremental");
    assert_eq!(first.report.files, second.report.reused);
    assert_eq!(first.report.omitted, second.report.omitted);
}

#[test]
fn only_unique_comparison_expressions_can_absorb_an_operator_or_line_record() {
    let candidate = |tool, rule, range| {
        let proof = Evidence::live(tool, rule, "MAJOR", "comparison", "main", None);
        Finding::live(
            Site {
                path: "Sample.java".into(),
                range,
            },
            "app".into(),
            vec![proof],
        )
        .expect("finding")
    };
    let pmd = candidate(Tool::Pmd, "pmd:UseEqualsToCompareStrings", [21, 15, 21, 32]);
    let sonar = candidate(Tool::Sonar, "java:S4973", [21, 22, 21, 24]);
    let spot = candidate(
        Tool::SpotBugs,
        "spotbugs:ES_COMPARING_PARAMETER_STRING_WITH_EQ",
        [21, 0, 21, 0],
    );
    let report = QualityReport {
        findings: vec![spot.clone(), pmd],
        ..Default::default()
    };
    let merged = report.combine(vec![sonar.clone()]);
    assert_eq!(merged.findings.len(), 1);
    assert_eq!(merged.findings.first().expect("merged").evidence.len(), 3);
    let other = candidate(Tool::Pmd, "pmd:UseEqualsToCompareStrings", [21, 37, 21, 53]);
    let distinct = report.combine(vec![other, sonar]);
    assert_eq!(distinct.findings.len(), 3);
    assert!(
        distinct
            .findings
            .iter()
            .any(|row| row.site == spot.site && row.evidence.len() == 1)
    );
}

#[test]
fn opaque_ids_in_versions_are_not_rules_or_export_fields() {
    for prefix in ["xoxa", "xoxr", "xoxs", "sk"] {
        let candidate = format!("1.0-{prefix}-{}", "z8".repeat(6));
        assert!(!release(&candidate));
        assert!(!configurable_rule(&format!("pmd:{candidate}")));
    }
    assert!(release("8.5.0.37199"));
}

#[test]
fn unmatched_packages_in_different_worktrees_do_not_collapse_by_module_name() {
    let issue = |dir: &str| {
        let mut proof = Evidence::live(
            Tool::DependencyCheck,
            "dependency-check:CVE-0000-0019",
            "HIGH",
            "potential risk",
            "local",
            Some("13.1.0".into()),
        );
        proof.report = Some(Path::new(dir).join("target/dependency-check-report.json"));
        Finding {
            module: "app".into(),
            dependency: Some("example:sample:1".into()),
            site: None,
            category: Category::Dependency,
            level: proof.level,
            evidence: vec![proof],
            uncertain: true,
        }
    };
    let review = QualityReport {
        findings: vec![issue("one"), issue("two")],
        ..Default::default()
    };
    assert_eq!(review.combine(Vec::new()).findings.len(), 2);
}

#[gpui::test]
async fn truncated_source_keeps_the_incomplete_indicator_on_a_cache_hit(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("temp");
    let root = directory.path().canonicalize().expect("root");
    let content = (0..120)
        .map(|i| format!("sample{i}.password=sample-{}\n", i + 100))
        .collect::<String>();
    fs::write(root.join("application.properties"), content).expect("test properties");
    let project = local(&root, cx).await;
    let capture = |cx: &mut TestAppContext| {
        project
            .update(cx, |p, cx| {
                p.java_quality_input(Config::default(), Vec::new(), cx)
            })
            .expect("input")
    };
    let cancelled = AtomicBool::new(false);
    let first = capture(cx)
        .run(None, &BTreeSet::new(), false, true, &cancelled)
        .expect("first");
    assert!(first.report.omitted > 0);
    let next = capture(cx)
        .run(Some(&first), &BTreeSet::new(), false, true, &cancelled)
        .expect("cached");
    assert_eq!(next.report.reused, 1);
    assert_eq!(next.report.omitted, first.report.omitted);
    assert_eq!(next.report.findings.len(), 100);
}
