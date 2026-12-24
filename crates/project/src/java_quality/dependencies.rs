use super::{Coordinate, MAX_ISSUES, Parsed, RawIssue, check, sensitive};
use crate::{
    gradle::{self, GradleProject},
    maven::{MavenModel, MavenModule},
};
use anyhow::{Result, anyhow, ensure};
use percent_encoding::percent_decode_str;
use serde::{
    Deserialize, Deserializer,
    de::{IgnoredAny, SeqAccess, Visitor},
};
use serde_json::value::RawValue;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fmt,
    path::{Component, Path, PathBuf},
    sync::{Arc, atomic::AtomicBool},
};

const MAX_BYTES: usize = 16 * 1024 * 1024;
const MAX_DEPENDENCIES: usize = 100_000;

// Even a small JSON file can contain millions of empty entries. Skip the tail
// without allocating for it, but never treat a truncated package list as unique.
#[derive(Default)]
struct Limited<'a, const LIMIT: usize> {
    values: Vec<&'a RawValue>,
    truncated: bool,
}

impl<'de: 'a, 'a, const LIMIT: usize> Deserialize<'de> for Limited<'a, LIMIT> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_seq(Limited::<LIMIT>::default())
    }
}

impl<'de, const LIMIT: usize> Visitor<'de> for Limited<'de, LIMIT> {
    type Value = Self;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON array")
    }

    fn visit_seq<A: SeqAccess<'de>>(mut self, mut sequence: A) -> Result<Self, A::Error> {
        while self.values.len() < LIMIT {
            let Some(raw) = sequence.next_element()? else {
                return Ok(self);
            };
            self.values.push(raw);
        }
        while sequence.next_element::<IgnoredAny>()?.is_some() {
            self.truncated = true;
        }
        Ok(self)
    }
}

// The report can contain local paths, credentials in URLs and exception traces. Only
// deserialize the fields we can validate. Keep large arrays borrowed until consumed.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Report<'a> {
    report_schema: String,
    scan_info: ScanInfo,
    #[serde(borrow)]
    dependencies: Limited<'a, MAX_DEPENDENCIES>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ScanInfo {
    engine_version: Option<String>,
    #[serde(default)]
    analysis_exceptions: Vec<IgnoredAny>,
}

#[derive(Deserialize)]
struct Dependency<'a> {
    #[serde(default, borrow)]
    packages: Limited<'a, 64>,
    #[serde(default, borrow)]
    vulnerabilities: Limited<'a, MAX_ISSUES>,
}

#[derive(Deserialize)]
struct Package {
    id: String,
    confidence: Option<String>,
}

#[derive(Deserialize)]
struct Vulnerability<'a> {
    name: Option<String>,
    source: Option<String>,
    severity: Option<String>,
    #[serde(default, borrow)]
    cwes: Limited<'a, 16>,
    cvssv4: Option<Score>,
    cvssv3: Option<Score>,
    cvssv2: Option<Score>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Score {
    version: Option<String>,
    #[serde(alias = "score")]
    base_score: Option<f64>,
    #[serde(alias = "severity")]
    base_severity: Option<String>,
}

pub(super) fn parse(bytes: &[u8], cancel: &AtomicBool) -> Result<Parsed> {
    check(cancel)?;
    let invalid = i18n::t("Invalid or unsupported Dependency-Check report.");
    ensure!(bytes.len() <= MAX_BYTES, "{invalid}");
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    let report: Report = serde_json::from_slice(bytes).map_err(|_| anyhow!("{invalid}"))?;
    ensure!(report.report_schema == "1.1", "{invalid}");
    let version = report.scan_info.engine_version.filter(|value| {
        let release = value.strip_suffix("-SNAPSHOT").unwrap_or(value);
        release.len() <= 32
            && (2..=4).contains(&release.split('.').count())
            && release.split('.').all(digits)
    });
    let mut parsed = Parsed {
        incomplete: version.is_none()
            || report.dependencies.truncated
            || !report.scan_info.analysis_exceptions.is_empty(),
        version,
        ..Default::default()
    };
    for raw in report.dependencies.values {
        check(cancel)?;
        let dependency: Dependency =
            serde_json::from_str(raw.get()).map_err(|_| anyhow!("{invalid}"))?;
        if dependency.vulnerabilities.values.is_empty() {
            continue;
        }
        let package = package(&dependency.packages);
        parsed.incomplete |= package.is_none() || dependency.vulnerabilities.truncated;
        for raw in dependency.vulnerabilities.values {
            check(cancel)?;
            if parsed.issues.len() >= MAX_ISSUES {
                parsed.incomplete = true;
                return Ok(parsed);
            }
            let risk: Vulnerability =
                serde_json::from_str(raw.get()).map_err(|_| anyhow!("{invalid}"))?;
            parsed
                .issues
                .push(risk.issue(package.as_ref(), &mut parsed.incomplete));
        }
    }
    check(cancel)?;
    Ok(parsed)
}

fn digits(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
}

fn advisory_id(name: &str) -> bool {
    if let Some((year, number)) = name.strip_prefix("CVE-").and_then(|id| id.split_once('-')) {
        return year.len() == 4
            && digits(year)
            && (4..=19).contains(&number.len())
            && digits(number);
    }
    name.strip_prefix("GHSA-").is_some_and(|id| {
        id.len() == 14
            && id.split('-').all(|part| {
                part.len() == 4
                    && part
                        .bytes()
                        .all(|byte| b"23456789cfghjmpqrvwx".contains(&byte))
            })
    })
}

fn severity(value: &str) -> Option<&str> {
    [
        "CRITICAL", "HIGH", "MEDIUM", "MODERATE", "LOW", "NONE", "UNKNOWN",
    ]
    .into_iter()
    .any(|level| value.eq_ignore_ascii_case(level))
    .then_some(value)
}

impl Vulnerability<'_> {
    fn issue(
        self,
        package: Option<&(Coordinate, Option<String>)>,
        incomplete: &mut bool,
    ) -> RawIssue {
        let mut detail = Vec::new();
        let rule = self
            .name
            .filter(|name| advisory_id(name))
            .unwrap_or_else(|| {
                *incomplete = true;
                "Dependency-Check".into()
            });
        match self.source.as_deref() {
            Some(
                source @ ("NVD" | "OSSINDEX" | "NPM" | "RETIREJS" | "BUNDLEAUDIT" | "MIXAUDIT"
                | "RUSTSEC" | "GOVULNCHECK"),
            ) => {
                detail.push(format!("{} · {source}", i18n::t("Source")));
            }
            _ => *incomplete = true,
        }
        if let Some((_, Some(confidence))) = package {
            detail.push(format!("PURL · {confidence}"));
        }
        let mut level = self.severity.as_deref().and_then(severity);
        for (major, score) in [
            ("4", &self.cvssv4),
            ("3", &self.cvssv3),
            ("2", &self.cvssv2),
        ] {
            let Some(score) = score else { continue };
            let rating = score.base_severity.as_deref().and_then(severity);
            level = level.or(rating);
            if let Some(value) = score
                .base_score
                .filter(|value| (0.0..=10.0).contains(value))
            {
                let version = score
                    .version
                    .as_deref()
                    .filter(|value| {
                        value.starts_with(major) && matches!(*value, "4.0" | "3.1" | "3.0" | "2.0")
                    })
                    .unwrap_or(major);
                let mut evidence = format!("CVSS {version} · {value}");
                if let Some(rating) = rating {
                    evidence.push_str(" · ");
                    evidence.push_str(rating);
                }
                detail.push(evidence);
            } else {
                *incomplete = true;
            }
        }
        *incomplete |= self.cwes.truncated;
        for raw in self.cwes.values {
            let Ok(cwe) = serde_json::from_str::<String>(raw.get()) else {
                *incomplete = true;
                continue;
            };
            let id = cwe.split([' ', ':']).next().unwrap_or_default();
            if id
                .strip_prefix("CWE-")
                .is_some_and(|code| code.len() <= 7 && digits(code))
            {
                detail.push(id.to_string());
            }
        }
        RawIssue {
            rule,
            level: level.unwrap_or("UNKNOWN").to_owned(),
            message: i18n::t("Potential dependency risk reported.").to_owned(),
            suggestion: Some(i18n::t("Review the selected version and dependency path against the advisory before testing an upgrade.").to_owned()),
            dependency: package.map(|(coordinate, _)| coordinate.clone()),
            detail,
            ..Default::default()
        }
    }
}

// An advisory belongs to the report's dependency, not to a particular package
// candidate. Never choose a package by order, filename, CPE or project name.
fn package(packages: &Limited<'_, 64>) -> Option<(Coordinate, Option<String>)> {
    if packages.truncated {
        return None;
    }
    let mut result: Option<(Coordinate, Option<String>)> = None;
    for raw in &packages.values {
        let package: Package = serde_json::from_str(raw.get()).ok()?;
        if !matches!(
            package.confidence.as_deref(),
            None | Some("HIGH" | "HIGHEST")
        ) {
            return None;
        }
        let coordinate = maven_purl(&package.id)?;
        if let Some((previous, confidence)) = &mut result {
            if *previous != coordinate {
                return None;
            }
            if *confidence != package.confidence {
                *confidence = None;
            }
        } else {
            result = Some((coordinate, package.confidence));
        }
    }
    result
}

fn component(raw: &str, version: bool) -> Option<String> {
    let value = percent_decode_str(raw).decode_utf8().ok()?;
    if value.is_empty()
        || value.len() > 512
        || sensitive(&value)
        || !value.bytes().any(|byte| byte.is_ascii_alphanumeric())
        || !value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || b"._-".contains(&byte) || (version && byte == b'+')
        })
        || (version
            && (value.ends_with('+')
                || matches!(
                    value.as_ref(),
                    "LATEST" | "RELEASE" | "latest.release" | "latest.integration"
                )))
    {
        return None;
    }
    Some(value.into_owned())
}

fn maven_purl(id: &str) -> Option<Coordinate> {
    let body = id.strip_prefix("pkg:maven/")?;
    let (path, query) = body
        .split_once('?')
        .map_or((body, None), |(path, query)| (path, Some(query)));
    let (group, artifact) = path.split_once('/')?;
    let (artifact, version) = artifact.split_once('@')?;
    let mut packaging = None;
    let mut classifier = None;
    if let Some(query) = query {
        for pair in query.split('&') {
            let (key, value) = pair.split_once('=')?;
            match key {
                "type" if packaging.is_none() => packaging = Some(component(value, false)?),
                "classifier" if classifier.is_none() => classifier = Some(component(value, false)?),
                _ => return None,
            }
        }
    }
    Some(Coordinate {
        group: component(group, false)?,
        artifact: component(artifact, false)?,
        version: component(version, true)?,
        packaging: packaging.unwrap_or_else(|| "jar".into()),
        classifier,
    })
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Binding {
    pub module: PathBuf,
    pub file: Option<PathBuf>,
    pub line: Option<u32>,
    pub scope: String,
    pub direct: bool,
}

type Candidates<'a> = HashMap<String, (&'a Coordinate, BTreeSet<Binding>)>;

pub(super) fn index<'a>(
    coordinates: impl IntoIterator<Item = &'a Coordinate>,
    maven: &[Arc<MavenModel>],
    gradle: &[Arc<GradleProject>],
    cancel: &AtomicBool,
) -> Result<BTreeMap<Coordinate, Vec<Binding>>> {
    check(cancel)?;
    let mut wanted = Candidates::new();
    for coordinate in coordinates {
        check(cancel)?;
        wanted
            .entry(coordinate.display())
            .or_insert_with(|| (coordinate, BTreeSet::new()));
    }
    if wanted.is_empty() {
        return Ok(BTreeMap::new());
    }
    for model in maven {
        index_maven(&mut wanted, model, cancel)?;
    }
    for project in gradle {
        index_gradle(&mut wanted, &project.modules, cancel)?;
    }
    check(cancel)?;
    Ok(wanted
        .into_values()
        .filter(|(_, bindings)| !bindings.is_empty())
        .map(|(coordinate, bindings)| (coordinate.clone(), bindings.into_iter().collect()))
        .collect())
}

fn module_directory(module: &MavenModule) -> Option<&Path> {
    module.directory().filter(|path| {
        !path
            .components()
            .any(|part| matches!(part, Component::ParentDir))
    })
}

fn index_maven(wanted: &mut Candidates<'_>, model: &MavenModel, cancel: &AtomicBool) -> Result<()> {
    let mut directories = HashMap::new();
    for module in &model.modules {
        check(cancel)?;
        if let Some(directory) = module_directory(module) {
            directories.insert(module.coordinate(), directory);
        }
    }
    for module in &model.modules {
        check(cancel)?;
        let Some(directory) = module_directory(module) else {
            continue;
        };
        let mut declarations = HashMap::new();
        for dependency in &module.dependencies {
            check(cancel)?;
            if wanted.contains_key(&dependency.coordinate) {
                declarations
                    .entry(&dependency.coordinate)
                    .and_modify(|origin| *origin = None)
                    .or_insert_with(|| {
                        let origin = directories.get(dependency.declaration.as_ref()?)?;
                        let line = dependency.declaration_line.filter(|line| *line > 0)?;
                        Some((*origin, line))
                    });
            }
        }
        // The JSON tree is Maven's selected classpath. The verbose graph also
        // includes omitted conflict losers, and may be unavailable after import.
        let mut pending = vec![(&module.tree, true)];
        while let Some((dependencies, direct)) = pending.pop() {
            for dependency in dependencies {
                check(cancel)?;
                if !dependency.children.is_empty() {
                    pending.push((&dependency.children, false));
                }
                let Some((_, bindings)) = wanted.get_mut(&dependency.coordinate) else {
                    continue;
                };
                let declaration = declarations
                    .get(&dependency.coordinate)
                    .filter(|_| direct)
                    .copied()
                    .flatten();
                bindings.insert(Binding {
                    module: directory.to_owned(),
                    file: Some(
                        declaration
                            .map_or(directory, |(path, _)| path)
                            .join("pom.xml"),
                    ),
                    line: declaration.map(|(_, line)| line),
                    scope: dependency.scope.clone(),
                    direct,
                });
            }
        }
    }
    Ok(())
}

fn index_gradle(
    wanted: &mut Candidates<'_>,
    modules: &[gradle::Module],
    cancel: &AtomicBool,
) -> Result<()> {
    for module in modules {
        check(cancel)?;
        for dependency in &module.dependencies {
            check(cancel)?;
            // Gradle exports selected module IDs, not artifact variants or classifiers.
            if dependency.unresolved || dependency.project.is_some() {
                continue;
            }
            let Some((coordinate, bindings)) = dependency
                .selected
                .as_ref()
                .and_then(|selected| wanted.get_mut(selected))
            else {
                continue;
            };
            if coordinate.packaging != "jar" || coordinate.classifier.is_some() {
                continue;
            }
            bindings.insert(Binding {
                module: module.directory.clone(),
                file: module.build_file.clone(),
                line: None,
                scope: if sensitive(&dependency.configuration) {
                    dependency.scope.clone()
                } else {
                    dependency.configuration.clone()
                },
                direct: dependency.direct,
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::maven::{MavenDependency, graph::MavenDependencyGraph};
    use anyhow::Context as _;
    use serde_json::json;

    const FIXTURE: &[u8] = include_bytes!(
        "../../../../tooling/code_quality/fixtures/dependencies/dependency-check-report.json"
    );

    fn read(dependency: serde_json::Value) -> Result<Parsed> {
        let report = json!({
            "reportSchema": "1.1", "scanInfo": {"engineVersion": "12.1.0"},
            "dependencies": [dependency],
        });
        parse(&serde_json::to_vec(&report)?, &AtomicBool::new(false))
    }

    #[test]
    fn reports_the_engine_version_and_keeps_only_structured_evidence() -> Result<()> {
        let cancel = AtomicBool::new(false);
        let parsed = parse(FIXTURE, &cancel)?;
        assert!(!parsed.incomplete);
        assert_eq!(parsed.version.as_deref(), Some("13.1.0"));
        let [issue] = parsed.issues.as_slice() else {
            anyhow::bail!("expected one synthetic advisory")
        };
        assert_eq!(issue.rule, "CVE-0000-0019");
        assert_eq!(issue.level, "HIGH");
        assert_eq!(
            issue
                .dependency
                .as_ref()
                .map(Coordinate::display)
                .as_deref(),
            Some("org.example.t19:fixture-lib:1.2.3")
        );
        assert!(
            issue
                .detail
                .iter()
                .any(|text| text.contains("CVSS 3.1 · 7.5"))
        );
        assert!(issue.detail.iter().any(|text| text == "CWE-000"));
        assert!(issue.suggestion.is_some());
        assert!(issue.file.is_none() && issue.span.is_none());

        let previous = std::str::from_utf8(FIXTURE)?.replace("13.1.0", "8.4.3");
        let previous = parse(previous.as_bytes(), &cancel)?;
        assert_eq!(previous.version.as_deref(), Some("8.4.3"));
        assert_eq!(
            previous.issues.first().map(|item| &item.rule),
            Some(&issue.rule)
        );

        let parsed = read(json!({
            "filePath": "PRIVATE_MARKER", "evidenceCollected": {"versionEvidence": ["PRIVATE_MARKER"]},
            "packages": [{"id": "pkg:maven/g/a@2", "url": "PRIVATE_MARKER"}],
            "vulnerabilities": [{
                "source":"NVD", "name":"CVE-0000-0020",
                "description":"PRIVATE_MARKER", "notes":"PRIVATE_MARKER",
                "cvssv4":{"version":"4.0", "baseScore":9.1, "baseSeverity":"Critical"},
                "cvssv2":{"score":6.2, "severity":"Medium"},
                "cwes":["CWE-000: PRIVATE_MARKER", "PRIVATE_MARKER"],
                "references":[{"source":"PRIVATE_MARKER"}]
            }],
            "suppressedVulnerabilities":[{"name":"CVE-0000-0021"}]
        }))?;
        assert_eq!(parsed.version.as_deref(), Some("12.1.0"));
        assert_eq!(parsed.issues.len(), 1);
        let issue = parsed.issues.first().context("missing advisory")?;
        assert_eq!(issue.level, "Critical");
        assert!(
            issue
                .detail
                .iter()
                .any(|text| text.contains("CVSS 4.0 · 9.1"))
        );
        assert!(
            issue
                .detail
                .iter()
                .any(|text| text.contains("CVSS 2 · 6.2"))
        );
        assert!(issue.detail.iter().any(|text| text.ends_with("NVD")));
        assert!(!format!("{parsed:?}").contains("PRIVATE_MARKER"));
        Ok(())
    }

    #[test]
    fn ambiguous_or_low_confidence_packages_never_guess_a_coordinate() -> Result<()> {
        for packages in [
            json!([]),
            json!([{"id":"pkg:maven/g/a@1","confidence":"LOW"}]),
            json!([{"id":"pkg:maven/g/a@1"},{"id":"pkg:maven/g/a@2"}]),
            json!([{"id":"pkg:maven/g/a@1"},{"id":"pkg:maven/g/a@1?classifier=tests"}]),
            json!([{"id":"pkg:maven/g/a@1"},{"id":"pkg:maven/g/a"}]),
            json!([{"id":"pkg:npm/a@1"}]),
        ] {
            let parsed = read(json!({
                "fileName":"a-1.jar", "packages":packages,
                "vulnerabilities":[{"source":"NVD","name":"CVE-0000-0019"}]
            }))?;
            assert!(parsed.incomplete);
            let issue = parsed.issues.first().context("missing unbound advisory")?;
            assert!(issue.dependency.is_none());
        }
        let parsed = read(json!({
            "packages":[{"id":"pkg:maven/g/a@1?type=jar"},{"id":"pkg:maven/g/a@1"}],
            "vulnerabilities":[{"source":"NVD","name":"CVE-0000-0019"}]
        }))?;
        assert!(!parsed.incomplete);
        Ok(())
    }

    #[test]
    fn purls_require_a_unique_fixed_version_and_exact_artifact_variant() -> Result<()> {
        let coordinate = maven_purl("pkg:maven/g/a@1.2%2B3?classifier=tests&type=test-jar")
            .context("valid qualified Maven PURL")?;
        assert_eq!(coordinate.display(), "g:a:test-jar:tests:1.2+3");
        for id in [
            "pkg:maven/a@1",
            "pkg:maven/g/a",
            "pkg:maven/g/a@",
            "pkg:maven/g/a@LATEST",
            "pkg:maven/g/a@1.+",
            "pkg:maven/g/a@[1,2)",
            "pkg:maven/g/a@1#src",
            "pkg:maven/g/a@1?type=jar&type=pom",
            "pkg:maven/g/a@1?classifier=",
            "pkg:maven/g/a@1?repository_url=PRIVATE_MARKER",
            "pkg:maven/g/a%2Fb@1",
            "pkg:maven/g/a@1%00",
            "pkg:maven/g/a@1?type=jar%26classifier%3Dtests",
        ] {
            assert!(maven_purl(id).is_none());
        }
        Ok(())
    }

    #[test]
    fn exceptions_and_unknown_fields_do_not_echo_report_contents() -> Result<()> {
        let cancel = AtomicBool::new(false);
        let report = json!({
            "reportSchema":"1.1",
            "scanInfo":{"engineVersion":"PRIVATE_MARKER","analysisExceptions":[{"exception":"PRIVATE_MARKER"}]},
            "dependencies":[{"vulnerabilities":[{"name":"PRIVATE_MARKER","source":"PRIVATE_MARKER","severity":"PRIVATE_MARKER","cvssv4":{"baseScore":103}}]}]
        });
        let parsed = parse(&serde_json::to_vec(&report)?, &cancel)?;
        assert!(parsed.incomplete && parsed.version.is_none());
        assert!(!format!("{parsed:?}").contains("PRIVATE_MARKER"));
        for invalid in [
            r#"{"reportSchema":"2","scanInfo":{},"dependencies":[]}"#,
            r#"{"reportSchema":"1.1","scanInfo":{},"dependencies":[{"vulnerabilities":"PRIVATE_MARKER"}]}"#,
            r#"{"reportSchema":"1.1","scanInfo":{},"dependencies":[],"dependencies":[]}"#,
            "PRIVATE_MARKER",
        ] {
            let error = parse(invalid.as_bytes(), &cancel).expect_err("invalid report accepted");
            assert!(!format!("{error:?}").contains("PRIVATE_MARKER"));
        }
        Ok(())
    }

    #[test]
    fn import_and_model_lookup_respect_cancellation_and_output_bounds() -> Result<()> {
        let cancelled = AtomicBool::new(true);
        assert!(parse(FIXTURE, &cancelled).is_err());
        assert!(index([], &[], &[], &cancelled).is_err());
        let advisory = json!({"source":"NVD","name":"CVE-0000-0019"});
        let parsed = read(json!({
            "packages":[{"id":"pkg:maven/g/a@1"}],
            "vulnerabilities":vec![advisory;MAX_ISSUES+1]
        }))?;
        assert_eq!(parsed.issues.len(), MAX_ISSUES);
        assert!(parsed.incomplete);
        Ok(())
    }

    #[test]
    fn bounds_untrusted_input_before_expanding_json_arrays() -> Result<()> {
        let cancel = AtomicBool::new(false);
        let mut oversized = FIXTURE.to_vec();
        oversized.resize(16 * 1024 * 1024 + 1, b' ');
        assert!(parse(&oversized, &cancel).is_err());
        let report = json!({
            "reportSchema":"1.1", "scanInfo":{"engineVersion":"13.1.0"},
            "dependencies":vec![json!({});100_001]
        });
        assert!(parse(&serde_json::to_vec(&report)?, &cancel)?.incomplete);
        Ok(())
    }

    fn edge(coordinate: &str) -> MavenDependency {
        MavenDependency {
            coordinate: coordinate.to_string(),
            scope: "compile".into(),
            optional: false,
            exclusions: vec![],
            declaration: None,
            declaration_line: None,
            origin: None,
            origin_line: None,
            children: vec![],
        }
    }

    fn module(root: &Path, name: &str, tree: Vec<MavenDependency>) -> MavenModule {
        MavenModule {
            group_id: "g".into(),
            artifact_id: name.into(),
            version: "1".into(),
            packaging: "jar".into(),
            parent: None,
            modules: vec![],
            repositories: vec![],
            managed: vec![],
            dependencies: vec![],
            tree,
            plugins: vec![],
            annotation_processing: vec![],
            source_directory: Some(root.join(name).join("src/main/java")),
            test_source_directory: None,
            test_output_directory: None,
            resources: Vec::new(),
            test_resources: Vec::new(),
            output_directory: None,
        }
    }

    #[test]
    fn indexes_selected_maven_edges_across_modules_without_inventing_lines() -> Result<()> {
        let root = std::env::temp_dir().join("t19-test");
        let selected = maven_purl("pkg:maven/g/a@2").context("PURL")?;
        let loser = maven_purl("pkg:maven/g/a@1").context("PURL")?;
        let variant =
            maven_purl("pkg:maven/g/a@2?type=test-jar&classifier=tests").context("PURL")?;
        let mut app = module(&root, "app", vec![edge("g:a:2"), edge("g:b:1")]);
        let mut declaration = edge("g:a:2");
        declaration.declaration = Some("g:parent:1".into());
        declaration.declaration_line = Some(17);
        app.dependencies.push(declaration);
        app.managed.push(edge("g:a:1"));
        let mut bridge = edge("g:b:1");
        bridge.children.push(edge("g:a:2"));
        let other = module(&root, "other", vec![bridge, edge("g:a:test-jar:tests:2")]);
        let modules = vec![module(&root, "parent", vec![]), app, other];
        let graph = MavenDependencyGraph::parse(
            &modules,
            concat!(
                "g:parent:jar:1\n",
                "g:app:jar:1\n",
                "+- g:a:jar:2:compile\n",
                "\\- g:b:jar:1:compile\n",
                "   \\- (g:a:jar:1:compile - omitted for conflict with 2)\n",
                "g:other:jar:1\n",
                "+- g:b:jar:1:compile\n",
                "|  \\- g:a:jar:2:compile\n",
                "\\- g:a:test-jar:tests:2:compile\n",
            ),
        )?;
        let model = Arc::new(MavenModel {
            modules,
            graph: Some(Arc::new(graph)),
            profiles: vec![],
        });
        let cancel = AtomicBool::new(false);
        let found = index(
            [&selected, &loser, &variant, &selected],
            &[model],
            &[],
            &cancel,
        )?;
        assert!(!found.contains_key(&loser));
        let bindings = found.get(&selected).context("selected dependency")?;
        assert_eq!(bindings.len(), 2);
        let direct = bindings
            .iter()
            .find(|binding| binding.direct)
            .context("direct dependency")?;
        assert_eq!(direct.module, root.join("app"));
        assert_eq!(direct.file, Some(root.join("parent/pom.xml")));
        assert_eq!(direct.line, Some(17));
        let indirect = bindings
            .iter()
            .find(|binding| !binding.direct)
            .context("transitive dependency")?;
        assert_eq!(indirect.module, root.join("other"));
        assert_eq!(indirect.file, Some(root.join("other/pom.xml")));
        assert_eq!(indirect.line, None);
        assert_eq!(found.get(&variant).context("variant")?.len(), 1);
        assert!(index([&selected], &[], &[], &cancel)?.is_empty());
        Ok(())
    }

    #[test]
    fn gradle_uses_selected_components_and_preserves_configuration_scope() -> Result<()> {
        let directory = std::env::temp_dir().join("t19-gradle");
        let build_file = directory.join("build.gradle.kts");
        let edge = |configuration: &str, selected: Option<&str>, project: Option<&str>| {
            json!({
                "sourceSet":"main", "configuration":configuration, "scope":"runtime",
                "test":false, "direct":true, "from":":app", "requested":"g:a:1",
                "selected":selected, "project":project, "unresolved":selected.is_none()
            })
        };
        let module: gradle::Module = serde_json::from_value(json!({
            "path":":app", "name":"app", "directory":directory, "buildFile":build_file,
            "incomplete":true, "sourceSets":[], "catalogs":[], "tasks":[],
            "dependencies":[
                edge("runtimeClasspath", Some("g:a:2"), None),
                edge("runtimeClasspath", Some("g:a:2"), None),
                edge("testRuntimeClasspath", Some("g:a:2"), None),
                edge("other", None, None),
                edge("substitution", Some(":lib"), Some(":lib"))
            ]
        }))?;
        let selected = maven_purl("pkg:maven/g/a@2").context("PURL")?;
        let requested = maven_purl("pkg:maven/g/a@1").context("PURL")?;
        let variant = maven_purl("pkg:maven/g/a@2?classifier=tests").context("PURL")?;
        let mut wanted: Candidates = [&selected, &requested, &variant]
            .into_iter()
            .map(|coordinate| (coordinate.display(), (coordinate, BTreeSet::new())))
            .collect();
        index_gradle(&mut wanted, &[module], &AtomicBool::new(false))?;
        let (_, found) = wanted.get("g:a:2").context("missing selection")?;
        assert_eq!(found.len(), 2);
        assert!(found.iter().all(|binding| binding.file.as_ref() == Some(&build_file) && binding.line.is_none()));
        assert!(
            found
                .iter()
                .any(|binding| binding.scope == "testRuntimeClasspath")
        );
        assert!(wanted.get("g:a:1").context("requested")?.1.is_empty());
        assert!(
            wanted
                .get(&variant.display())
                .context("variant")?
                .1
                .is_empty()
        );
        Ok(())
    }
}
