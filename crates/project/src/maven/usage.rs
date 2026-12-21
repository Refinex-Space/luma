use super::{MavenModel, model::dependency_coordinate};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BytecodeUsage {
    Used,
    Undeclared,
    PossiblyUnused,
    TestOnly,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Finding {
    pub usage: BytecodeUsage,
    pub test_only: bool,
    pub classes: Vec<String>,
}

#[derive(Debug, Default)]
pub struct UsageReport {
    findings: BTreeMap<usize, BTreeMap<String, Finding>>,
}

impl UsageReport {
    pub fn get(&self, module: usize, coordinate: &str) -> Option<&Finding> {
        self.findings.get(&module)?.get(coordinate)
    }

    pub fn has_evidence(&self, module: usize) -> bool {
        self.findings.contains_key(&module)
    }
}

// analyze-only has no structured output for unused dependencies. Keep just validated
// coordinates from that exact goal, never arbitrary build output or plugin suggestions.
#[derive(Default)]
pub(super) struct Collector {
    modules: BTreeMap<String, Option<usize>>,
    seen: BTreeSet<usize>,
    current: Option<usize>,
    section: Option<BytecodeUsage>,
    last: Option<String>,
    report: UsageReport,
    remaining: usize,
}

impl Collector {
    pub fn new(model: &MavenModel) -> Self {
        let mut collector = Self {
            remaining: 16 * 1024 * 1024,
            ..Self::default()
        };
        for (index, module) in model.modules.iter().enumerate() {
            collector
                .modules
                .entry(module.artifact_id.clone())
                .and_modify(|entry| *entry = None)
                .or_insert(Some(index));
        }
        collector
    }

    pub fn line(&mut self, bytes: &[u8]) {
        let Ok(line) = std::str::from_utf8(bytes) else {
            return;
        };
        let Some(text) = line
            .strip_prefix("[INFO] ")
            .or_else(|| line.strip_prefix("[WARNING] "))
        else {
            return;
        };
        if text.starts_with("--- ") {
            self.last = None;
            self.section = None;
            self.current = text
                .strip_prefix("--- dependency:3.8.1:analyze-only (default-cli) @ ")
                .and_then(|header| header.strip_suffix(" ---"))
                .and_then(|artifact| self.modules.get(artifact).copied().flatten())
                .filter(|module| self.seen.insert(*module));
            return;
        }
        let Some(module) = self.current else { return };
        if !text.starts_with("   ") {
            self.last = None;
            self.section = match text {
                "Used declared dependencies found:" => Some(BytecodeUsage::Used),
                "Used undeclared dependencies found:" => Some(BytecodeUsage::Undeclared),
                "Unused declared dependencies found:" => Some(BytecodeUsage::PossiblyUnused),
                "Non-test scoped test only dependencies found:" => Some(BytecodeUsage::TestOnly),
                _ => None,
            };
            return;
        }
        let Some(usage) = self.section else { return };
        self.remaining = self.remaining.saturating_sub(bytes.len());
        if self.remaining == 0 {
            return;
        }
        let text = text.trim();
        if let Some(class) = text.strip_prefix("class ") {
            if class.len() <= 512
                && class.split('.').all(|part| {
                    !part.is_empty()
                        && part
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$'))
                })
                && let Some(last) = &self.last
                && let Some(finding) = self
                    .report
                    .findings
                    .get_mut(&module)
                    .and_then(|entries| entries.get_mut(last))
                && finding.classes.len() < 64
            {
                finding.classes.push(class.to_owned());
            }
            return;
        }
        self.last = None;
        let Some((coordinate, scope)) = text.rsplit_once(':') else {
            return;
        };
        if !matches!(
            scope,
            "compile" | "runtime" | "test" | "provided" | "system"
        ) {
            return;
        }
        let parts = coordinate.split(':').collect::<Vec<_>>();
        let coordinate = match parts.as_slice() {
            [group, artifact, kind, version] => {
                dependency_coordinate(group, artifact, version, Some(kind), None)
            }
            [group, artifact, kind, classifier, version] => {
                dependency_coordinate(group, artifact, version, Some(kind), Some(classifier))
            }
            _ => return,
        };
        if let Ok(coordinate) = coordinate {
            // The same library can be both undeclared and referenced only by tests.
            let finding = self
                .report
                .findings
                .entry(module)
                .or_default()
                .entry(coordinate.clone())
                .or_insert_with(|| Finding {
                    usage,
                    test_only: false,
                    classes: Vec::new(),
                });
            if usage == BytecodeUsage::TestOnly {
                finding.test_only = true;
            } else {
                finding.usage = usage;
            }
            self.last = Some(coordinate);
        }
    }

    pub fn finish(mut self, model: &MavenModel) -> anyhow::Result<UsageReport> {
        anyhow::ensure!(
            self.remaining > 0,
            "Maven dependency analysis exceeds the size limit"
        );
        self.report.findings.retain(|index, findings| {
            let Some(module) = model.modules.get(*index) else {
                return false;
            };
            let mut selected = BTreeSet::new();
            let mut stack = module.tree.iter().collect::<Vec<_>>();
            while let Some(node) = stack.pop() {
                selected.insert(node.coordinate.as_str());
                stack.extend(&node.children);
            }
            findings.retain(|coordinate, _| selected.contains(coordinate.as_str()));
            // An empty target directory can produce a successful report marking
            // *every* dependency unused. Require positive evidence from this module.
            findings
                .values()
                .any(|finding| finding.usage != BytecodeUsage::PossiblyUnused)
        });
        anyhow::ensure!(
            !self.report.findings.is_empty(),
            "No matching Maven bytecode evidence. Check compiled classes, profiles and analyzer output."
        );
        Ok(self.report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::maven::model::parse_reports;

    fn model() -> anyhow::Result<MavenModel> {
        parse_reports(
            "<project><groupId>g</groupId><artifactId>a</artifactId><version>1</version></project>",
            r#"{"groupId":"g","artifactId":"a","version":"1","children":[{"groupId":"lib","artifactId":"used","version":"2"},{"groupId":"lib","artifactId":"hidden","version":"1"}]}"#,
            "",
        )
    }
    const HEADER: &[u8] = b"[INFO] --- dependency:3.8.1:analyze-only (default-cli) @ a ---";
    #[test]
    fn skipped_and_empty_builds_do_not_imply_unused() -> anyhow::Result<()> {
        let model = model()?;
        let mut collector = Collector::new(&model);
        collector.line(HEADER);
        collector.line(b"[WARNING] Unused declared dependencies found:");
        collector.line(b"[WARNING]    lib:hidden:jar:1:runtime");
        assert!(collector.finish(&model).is_err());
        Ok(())
    }
    #[test]
    fn runtime_is_unconfirmed_and_missing_is_a_declaration_not_a_missing_jar() -> anyhow::Result<()>
    {
        let model = model()?;
        let mut collector = Collector::new(&model);
        collector.line(HEADER);
        for line in [
            "[WARNING] Used undeclared dependencies found:",
            "[WARNING]    lib:used:jar:2:compile",
            "[WARNING]       class example.Entry",
            "[WARNING]       class https://invalid",
            "[WARNING]    lib:unresolved:jar:2:compile",
            "[WARNING] Unused declared dependencies found:",
            "[WARNING]    lib:hidden:jar:1:runtime",
            "[WARNING] Non-test scoped test only dependencies found:",
            "[WARNING]    lib:used:jar:2:compile",
            "[INFO] --- other:3.8.1:analyze-only (default-cli) @ a ---",
            "[INFO] Used declared dependencies found:",
            "[INFO]    lib:hidden:jar:1:runtime",
        ] {
            collector.line(line.as_bytes());
        }
        let report = collector.finish(&model)?;
        assert_eq!(
            report.get(0, "lib:used:2"),
            Some(&Finding {
                usage: BytecodeUsage::Undeclared,
                test_only: true,
                classes: vec!["example.Entry".into()]
            })
        );
        assert_eq!(
            report.get(0, "lib:hidden:1").map(|item| item.usage),
            Some(BytecodeUsage::PossiblyUnused)
        );
        assert!(report.get(0, "lib:unresolved:2").is_none());
        Ok(())
    }
}
