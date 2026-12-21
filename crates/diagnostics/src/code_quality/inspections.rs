use super::*;
use language::{DiagnosticEntry, RelatedLocation};
use lsp::{DiagnosticSeverity as Severity, LanguageServerId, NumberOrString};
use std::{collections::HashSet, sync::Arc};
use text::{PointUtf16, Unclipped};

type JavaEntry = DiagnosticEntry<Unclipped<PointUtf16>>;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Source {
    Compiler,
    Sonar,
}

impl Source {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Compiler => "JDT LS",
            Self::Sonar => "SonarLint",
        }
    }
}

#[derive(Debug)]
pub(super) enum Origin {
    Jdt {
        server: LanguageServerId,
        code: Option<NumberOrString>,
    },
    Sonar {
        stamp: u64,
        index: usize,
    },
}

#[derive(Debug)]
pub(super) struct Evidence {
    pub origin: Origin,
    pub rule: String,
    pub range: [u32; 4],
    pub severity: Severity,
    pub original_level: String,
    pub message: String,
    pub related: Vec<(String, Option<[u32; 4]>)>,
    pub disabled: bool,
}

impl Evidence {
    pub(super) fn source(&self) -> Source {
        match self.origin {
            Origin::Jdt { .. } => Source::Compiler,
            Origin::Sonar { .. } => Source::Sonar,
        }
    }

    pub(super) fn can_suppress(&self) -> bool {
        self.severity != Severity::ERROR && !matches!(self.origin, Origin::Jdt { code: None, .. })
    }

    pub(super) fn implicit_usage(&self) -> bool {
        matches!(
            self.rule.as_str(),
            "jdtls:570425421"
                | "jdtls:603979894"
                | "jdtls:536870974"
                | "java:S1068"
                | "java:S1144"
                | "java:S1172"
        )
    }

    fn compiler(server: LanguageServerId, entry: JavaEntry) -> Self {
        let diagnostic = entry.diagnostic;
        let rule = match diagnostic.code.as_ref() {
            Some(NumberOrString::Number(number)) => format!("jdtls:{number}"),
            Some(NumberOrString::String(code)) => format!("jdtls:{code}"),
            None => "JDT LS".to_owned(),
        };
        let mut related = Vec::new();
        for info in entry
            .related_information
            .iter()
            .flat_map(|items| items.iter())
        {
            match &info.location {
                RelatedLocation::InBuffer(range) => {
                    related.push((info.message.clone(), Some(coordinates(range))))
                }
                RelatedLocation::InAnotherFile(location) => {
                    // A diagnostic does not grant permission to open an arbitrary URI.
                    let label = location
                        .uri
                        .path_segments()
                        .and_then(|mut segments| segments.next_back())
                        .unwrap_or("");
                    related.push((
                        format!(
                            "{label}:{}:{} · {}",
                            location.range.start.line.saturating_add(1),
                            location.range.start.character.saturating_add(1),
                            info.message
                        ),
                        None,
                    ));
                }
            }
        }
        Self {
            origin: Origin::Jdt {
                server,
                code: diagnostic.code,
            },
            rule,
            range: coordinates(&entry.range),
            severity: diagnostic.severity,
            original_level: format!("{:?}", diagnostic.severity),
            message: diagnostic.message.as_str().to_owned(),
            related,
            disabled: false,
        }
    }

    fn sonar(issue: &Issue, stamp: u64, index: usize) -> Self {
        Self {
            origin: Origin::Sonar { stamp, index },
            rule: issue.rule.clone(),
            range: issue.range,
            severity: sonar_level(&issue.severity),
            original_level: issue.severity.clone(),
            message: issue.message.clone(),
            related: issue
                .related
                .iter()
                .map(|related| (related.message.clone(), Some(related.range)))
                .collect(),
            disabled: false,
        }
    }
}

fn coordinates(range: &std::ops::Range<Unclipped<PointUtf16>>) -> [u32; 4] {
    [
        range.start.0.row,
        range.start.0.column,
        range.end.0.row,
        range.end.0.column,
    ]
}

pub(super) fn sonar_level(level: &str) -> Severity {
    match severity(level) {
        4 => Severity::ERROR,
        2 | 3 => Severity::WARNING,
        1 => Severity::INFORMATION,
        _ => Severity::HINT,
    }
}

// Only pairs verified against the same working copy. A line number, overlap or
// similar description alone cannot distinguish independent rules on one token.
fn equivalent_sonar_rule(jdt: &str) -> Option<&'static str> {
    match jdt {
        "jdtls:268435844" => Some("java:S1128"),
        "jdtls:570425421" => Some("java:S1068"),
        "jdtls:536870974" => Some("java:S1172"),
        "jdtls:536870973" => Some("java:S1481"),
        "jdtls:67108967" => Some("java:S1874"),
        _ => None,
    }
}

#[derive(Default)]
pub(super) struct Report {
    pub groups: Vec<Vec<Evidence>>,
    folded: HashSet<usize>,
}

impl Report {
    fn build(
        entries: Vec<(LanguageServerId, JavaEntry)>,
        file: Option<&FileResult>,
        config: &Config,
    ) -> Self {
        let mut report = Self::default();
        let mut pairs = HashMap::new();
        for (server, entry) in entries {
            let mut evidence = Evidence::compiler(server, entry);
            evidence.disabled = evidence.can_suppress()
                && config
                    .rules
                    .as_ref()
                    .and_then(|rules| rules.get(&evidence.rule))
                    .is_some_and(|rule| rule.enabled == Some(false));
            if let Some(rule) = equivalent_sonar_rule(&evidence.rule)
                && !evidence.disabled
            {
                pairs.insert((evidence.range, rule), report.groups.len());
            }
            report.groups.push(vec![evidence]);
        }
        if let Some(file) = file {
            for (index, issue) in file.issues.iter().enumerate() {
                let evidence = Evidence::sonar(issue, file.stamp, index);
                if let Some(group) = pairs
                    .remove(&(issue.range, issue.rule.as_str()))
                    .and_then(|index| report.groups.get_mut(index))
                {
                    report.folded.insert(index);
                    group.push(evidence);
                } else {
                    report.groups.push(vec![evidence]);
                }
            }
        }
        report
            .groups
            .sort_by_key(|group| group.first().map(|e| e.range));
        report
    }
}

#[derive(Default)]
pub(super) struct Index {
    pub files: BTreeMap<PathBuf, Arc<Report>>,
    pending: HashSet<PathBuf>,
    initialized: bool,
}

impl Index {
    pub(super) fn retain_open(&mut self, tracked: &HashMap<EntityId, (PathBuf, Subscription)>) {
        if self.pending.is_empty() {
            return;
        }
        let open = tracked
            .values()
            .map(|(path, _)| path)
            .collect::<HashSet<_>>();
        self.pending.retain(|path| open.contains(path));
    }

    pub(super) fn folded(&self, path: &Path, index: usize) -> bool {
        self.files
            .get(path)
            .is_some_and(|report| report.folded.contains(&index))
    }
}

impl QualityService {
    pub(super) fn java_pending(&self, path: &Path) -> bool {
        self.java.pending.contains(path)
    }

    pub(super) fn load_inspections(&mut self, cx: &mut Context<Self>) {
        if self.java.initialized || self.blocked(cx).is_some() {
            return;
        }
        self.java.initialized = true;
        let paths = self
            .project
            .read(cx)
            .lsp_store()
            .read(cx)
            .java_inspection_paths();
        for location in paths {
            if let Some(path) = self.project.read(cx).absolute_path(&location, cx) {
                self.refresh_java_report(&path, true, cx);
            }
        }
        cx.notify();
    }

    pub(super) fn java_edited(&mut self, path: &Path, cx: &mut Context<Self>) {
        self.invalidate_review(path, cx);
        if language_for(path) == Some("java") {
            self.java.pending.insert(path.to_owned());
            if self.java.files.remove(path).is_some() {
                self.publish_review(cx);
                cx.notify();
            }
        }
    }

    pub(super) fn reset_java_reports(&mut self) {
        self.java.files.clear();
        self.java.initialized = false;
    }

    pub(super) fn java_diagnostics_changed(
        &mut self,
        server: LanguageServerId,
        paths: &[ProjectPath],
        cx: &mut Context<Self>,
    ) {
        // Our own editor publication is also a DiagnosticsUpdated event.
        if self.server == server || self.blocked(cx).is_some() {
            return;
        }
        let project = self.project.read(cx);
        let store = project.lsp_store();
        if !store
            .read(cx)
            .language_server_for_id(server)
            .is_some_and(|server| server.name().0 == "jdtls")
        {
            return;
        }
        let paths: Vec<_> = paths
            .iter()
            .filter(|location| location.path.extension() == Some("java"))
            .filter_map(|location| project.absolute_path(location, cx))
            .collect();
        if paths.is_empty() {
            return;
        }
        for path in paths {
            self.java.pending.remove(&path);
            self.refresh_java_report(&path, true, cx);
        }
        cx.notify();
    }

    pub(super) fn java_server_removed(&mut self, server: LanguageServerId, cx: &mut Context<Self>) {
        let paths: Vec<_> = self
            .java
            .files
            .iter()
            .filter(|(_, report)| {
                report
                    .groups
                    .iter()
                    .flatten()
                    .any(|e| matches!(e.origin,Origin::Jdt{server:id,..} if id==server))
            })
            .map(|(path, _)| path.clone())
            .collect();
        if paths.is_empty() {
            return;
        }
        for path in paths {
            self.refresh_java_report(&path, true, cx);
        }
        cx.notify();
    }

    pub(super) fn refresh_java_report(
        &mut self,
        path: &Path,
        update_editor: bool,
        cx: &mut Context<Self>,
    ) {
        if language_for(path) != Some("java") {
            return;
        }
        let previous = self.java.files.remove(path);
        if self.blocked(cx).is_some() {
            return;
        }
        let Some((location, _, options)) = self.config(path, cx) else {
            return;
        };
        let entries = if self.java_pending(path) {
            Vec::new()
        } else {
            self.project
                .read(cx)
                .lsp_store()
                .read(cx)
                .java_inspection_diagnostics(&location)
        };
        let file = self.results.get(path);
        let report = Report::build(entries, file, &options);
        let changed = previous
            .as_ref()
            .map_or(!report.folded.is_empty(), |old| old.folded != report.folded);
        if !report.groups.is_empty() {
            self.java.files.insert(path.to_owned(), Arc::new(report));
        }
        if update_editor
            && changed
            && let Some(file) = file
        {
            self.publish(path, &file.issues, cx).log_err();
        }
        self.publish_review(cx);
    }
}

#[cfg(test)]
pub(in crate::code_quality) mod tests {
    use super::*;
    use language::{Diagnostic, DiagnosticMessage};

    #[derive(Deserialize)]
    pub(in crate::code_quality) struct Case {
        pub diagnostics: Vec<lsp::Diagnostic>,
        pub issues: Vec<Issue>,
    }

    // Captured on shared Spring working copies with JDT LS 1.62 and SonarJava 8.5.
    pub(in crate::code_quality) fn replay(name: &str) -> Case {
        let mut cases: BTreeMap<String, Case> =
            serde_json::from_str(include_str!("java_diagnostics.json"))
                .expect("diagnostic capture");
        cases.remove(name).expect("capture name")
    }

    fn project(case: Case, config: &Config) -> Report {
        let file = FileResult {
            stamp: 72,
            issues: case.issues,
            ..Default::default()
        };
        let entries = case
            .diagnostics
            .into_iter()
            .map(|diagnostic| {
                let range = language::range_from_lsp(diagnostic.range);
                (
                    LanguageServerId(3),
                    DiagnosticEntry::new(
                        range,
                        Diagnostic {
                            code: diagnostic.code,
                            message: DiagnosticMessage::plain(
                                diagnostic.message.as_str().to_owned(),
                            ),
                            severity: diagnostic.severity.expect("severity"),
                            source: diagnostic.source,
                            is_primary: true,
                            ..Default::default()
                        },
                    ),
                )
            })
            .collect();
        Report::build(entries, Some(&file), config)
    }

    #[test]
    fn java_replay_groups_only_verified_equal_ranges_and_keeps_original_evidence() {
        for (case, pairs) in [
            ("sameRange", 1),
            ("crlf", 1),
            ("unused", 4),
            ("null", 1),
            ("resource", 1),
            ("deadDeprecated", 1),
            ("reflection", 0),
            ("springInjection", 0),
            ("jdtSuppression", 0),
            ("sonarSuppression", 0),
            ("noSonar", 0),
            ("closedResource", 0),
            ("callback", 0),
            ("typeReference", 0),
            ("unreachable", 0),
            ("syntaxRecovered", 0),
            ("concurrency", 0),
        ] {
            let data = replay(case);
            let total = data.diagnostics.len() + data.issues.len();
            let report = project(data, &Config::default());
            assert_eq!(report.folded.len(), pairs, "{case}");
            assert_eq!(report.groups.len(), total - pairs, "{case}");
            assert_eq!(report.groups.iter().flatten().count(), total, "{case}");
            if matches!(case, "sameRange" | "crlf") {
                assert_eq!(report.groups.len(), 2);
                let pair = report
                    .groups
                    .iter()
                    .find(|group| group.len() == 2)
                    .expect("two reports");
                let [compiler, sonar] = pair.as_slice() else {
                    panic!("two entries")
                };
                assert_eq!(compiler.range, [20, 17, 20, 25]);
                assert_eq!(compiler.rule, "jdtls:536870973");
                assert_eq!(sonar.rule, "java:S1481");
                assert_ne!(compiler.message, sonar.message);
                assert!(matches!(
                    sonar.origin,
                    Origin::Sonar {
                        stamp: 72,
                        index: 1
                    }
                ));
                assert!(report.groups.iter().any(|group| group.len() == 1
                    && group.first().is_some_and(|item| item.rule == "java:S117")));
            }
            if case == "null" {
                assert!(
                    report
                        .groups
                        .iter()
                        .flatten()
                        .any(|item| item.rule == "java:S2259" && item.related.len() == 2)
                );
            }
        }
    }

    #[test]
    fn java_replay_suppression_is_namespaced_and_preserves_compiler_errors() {
        let config: Config = serde_json::from_value(serde_json::json!({
            "rules":{"jdtls:536870973":{"enabled":false},"jdtls:16777233":{"enabled":false}}
        }))
        .expect("settings");
        let report = project(replay("sameRange"), &config);
        let suppressed = report
            .groups
            .iter()
            .flatten()
            .filter(|item| item.disabled)
            .collect::<Vec<_>>();
        assert!(matches!(suppressed.as_slice(),[evidence] if evidence.rule=="jdtls:536870973"));
        assert!(
            report
                .groups
                .iter()
                .flatten()
                .any(|item| item.rule == "java:S1481" && !item.disabled)
        );
        let report = project(replay("typeReference"), &config);
        assert!(
            report
                .groups
                .iter()
                .flatten()
                .any(|item| item.rule == "jdtls:16777233"
                    && !item.disabled
                    && !item.can_suppress())
        );
    }

    #[test]
    fn java_sonar_identical_messages_with_different_fixes_or_flows_are_not_discarded() {
        let mut issues = replay("unused").issues;
        let issue = issues
            .iter()
            .find(|issue| issue.rule == "java:S1128")
            .expect("import")
            .clone();
        assert!(!issue.fixes.is_empty());
        issues.clear();
        let mut no_fix = issue.clone();
        no_fix.fixes.clear();
        let mut related = issue.clone();
        related.related.push(Related {
            range: issue.range,
            message: "secondary".into(),
        });
        issues.extend([issue.clone(), no_fix, issue, related]);
        filter_issues(&mut issues, "INFO");
        assert_eq!(issues.len(), 3);
        assert!(issues.iter().any(|issue| issue.fixes.is_empty()));
        assert!(issues.iter().any(|issue| !issue.related.is_empty()));
    }
}
