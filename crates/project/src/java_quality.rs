//! Local Java inspection results. A build report supplies evidence, never
//! authority to run a tool, open an arbitrary path or apply an edit.
mod dependencies;
mod reports;
mod scan;
#[cfg(test)]
mod tests;

use anyhow::{Context as _, Result, ensure};
pub use scan::{Batch, Input};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, Ordering},
    },
};

const MAX_ISSUES: usize = 20_000;

/// Source layouts can contain an ordinary package named `target`. Reserve
/// the exception for Java package paths below a conventional source root.
/// Imported generated roots, ignored paths and user filters still take precedence.
pub fn target_is_java_package(relative: &Path) -> bool {
    if relative
        .extension()
        .and_then(|extension| extension.to_str())
        != Some("java")
    {
        return false;
    }
    let Some(parent) = relative.parent() else {
        return false;
    };
    target_is_package_directory(parent)
}

/// Apply the same package convention before requesting a deferred directory.
pub fn target_is_package_directory(parent: &Path) -> bool {
    let mut source = false;
    let mut target = false;
    let mut directories = parent.iter().peekable();
    while let Some(component) = directories.next() {
        let Some(name) = component.to_str() else {
            return false;
        };
        match name {
            "target" if !source => return false,
            "target" => {
                if matches!(
                    directories.peek().and_then(|part| part.to_str()),
                    Some(
                        "classes"
                            | "test-classes"
                            | "generated"
                            | "generated-sources"
                            | "generated-test-sources"
                    )
                ) {
                    return false;
                }
                target = true;
            }
            "src" | "testSrc" => source = true,
            "generated-sources" | "generated-test-sources" => return false,
            _ if source
                && !name
                    .chars()
                    .all(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '$')) =>
            {
                return false;
            }
            _ => {}
        }
    }
    target
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tool {
    SpotBugs,
    Pmd,
    Checkstyle,
    DependencyCheck,
    Jdt,
    Sonar,
    Local,
}

impl Tool {
    pub fn label(self) -> &'static str {
        match self {
            Self::SpotBugs => "SpotBugs",
            Self::Pmd => "PMD",
            Self::Checkstyle => "Checkstyle",
            Self::DependencyCheck => "OWASP Dependency-Check",
            Self::Jdt => "JDT LS",
            Self::Sonar => "SonarLint",
            Self::Local => "Luma",
        }
    }

    fn prefix(self) -> &'static str {
        match self {
            Self::SpotBugs => "spotbugs",
            Self::Pmd => "pmd",
            Self::Checkstyle => "checkstyle",
            Self::DependencyCheck => "dependency-check",
            Self::Jdt => "jdtls",
            Self::Sonar => "java",
            Self::Local => "local",
        }
    }

    fn level(self, raw: &str) -> Level {
        use Level::*;
        match (self, raw.to_ascii_uppercase().as_str()) {
            (Self::SpotBugs | Self::Pmd, "1") => Critical,
            (Self::SpotBugs | Self::Pmd, "2") => Major,
            (Self::Pmd, "3") => Major,
            (Self::SpotBugs, "3") | (Self::Pmd, "4") => Minor,
            (Self::SpotBugs, "4") | (Self::Pmd, "5") => Info,
            (Self::DependencyCheck, "CRITICAL") => Blocker,
            (_, "BLOCKER") => Blocker,
            (_, "CRITICAL" | "HIGH" | "ERROR") => Critical,
            (_, "MAJOR" | "MEDIUM" | "WARNING" | "MODERATE" | "UNKNOWN") => Major,
            (_, "MINOR" | "LOW") => Minor,
            _ => Info,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Info,
    Minor,
    Major,
    Critical,
    Blocker,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Category {
    Correctness,
    Style,
    Security,
    Dependency,
    Resource,
    Concurrency,
    Privacy,
    Configuration,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Site {
    pub path: PathBuf,
    pub range: [u32; 4],
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Evidence {
    pub tool: Tool,
    pub version: Option<String>,
    pub rule: String,
    pub original_level: String,
    pub level: Level,
    pub message: String,
    pub detail: Vec<String>,
    pub suggestion: Option<String>,
    pub scope: String,
    pub report: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub struct Finding {
    pub level: Level,
    pub category: Category,
    pub module: String,
    pub site: Option<Site>,
    pub dependency: Option<String>,
    pub evidence: Vec<Evidence>,
    pub uncertain: bool,
}

#[derive(Clone, Default, Debug)]
pub struct QualityReport {
    pub findings: Vec<Finding>,
    pub notices: Vec<String>,
    pub files: usize,
    pub reports: usize,
    pub reused: usize,
    pub omitted: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
struct Coordinate {
    group: String,
    artifact: String,
    version: String,
    classifier: Option<String>,
    packaging: String,
}

impl Coordinate {
    fn display(&self) -> String {
        let mut coordinate = format!("{}:{}", self.group, self.artifact);
        if self.packaging != "jar" || self.classifier.is_some() {
            coordinate.push(':');
            coordinate.push_str(&self.packaging);
        }
        if let Some(classifier) = &self.classifier {
            coordinate.push(':');
            coordinate.push_str(classifier);
        }
        format!("{coordinate}:{}", self.version)
    }
}

#[derive(Clone, Copy, Debug)]
struct Span {
    line: u32,
    column: Option<u32>,
    end_line: Option<u32>,
    end_column: Option<u32>,
}

#[derive(Default, Debug)]
struct RawIssue {
    rule: String,
    level: String,
    message: String,
    file: Option<PathBuf>,
    span: Option<Span>,
    detail: Vec<String>,
    suggestion: Option<String>,
    dependency: Option<Coordinate>,
}

#[derive(Default, Debug)]
struct Parsed {
    version: Option<String>,
    issues: Vec<RawIssue>,
    incomplete: bool,
}

fn check(cancel: &AtomicBool) -> Result<()> {
    ensure!(!cancel.load(Ordering::Acquire), "Cancelled");
    Ok(())
}

fn credential_prefix(text: &str) -> bool {
    static PREFIX: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
        r"(?i)(?:^|[^a-z0-9])(?:sk[-_]|gh[pousr]_|github_pat_|xox[baprs]-|akia|asia)[a-z0-9_-]{4,}"
    ).expect("fixed credential prefix pattern")
    });
    PREFIX.is_match(text)
}

fn private_identifier(text: &str) -> bool {
    // Java package names and compound rule IDs can be long; individual
    // opaque segments must still be checked, including in version suffixes.
    credential_prefix(text)
        || text.split(['.', ':', '/', '\\', '_', '-']).any(|word| {
            word.len() >= 32
                && (word.bytes().any(|b| b.is_ascii_digit())
                    || word.bytes().all(|b| b.is_ascii_hexdigit()))
        })
}

fn identifier(text: &str) -> bool {
    !text.is_empty()
        && !private_identifier(text)
        && text.len() <= 256
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-$+".contains(&b))
}

pub fn configurable_rule(rule: &str) -> bool {
    rule.split_once(':').is_some_and(|(prefix, code)| {
        matches!(
            prefix,
            "java" | "spotbugs" | "pmd" | "checkstyle" | "dependency-check" | "local"
        ) && code != "unknown"
            && identifier(code)
    })
}

fn release(value: &str) -> bool {
    value.len() <= 80 && value.starts_with(|c: char| c.is_ascii_digit()) && identifier(value)
}

fn sensitive(text: &str) -> bool {
    static PRIVATE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
        r"(?i)://|jdbc:|[a-z]:[\\/]|(?:^|\s)/(?:[^/\s]+/)+|-----BEGIN|[a-z0-9_+/=-]{36,}|(?:secret|token|password|passwd|credential|authorization|private[-_ ]?key|api[-_ ]?key|access[-_ ]?key|cookie)\s*[:=]|bearer\s+|[\w.+-]+@[\w.-]+\.[a-z]+"
    ).expect("fixed quality privacy pattern")
    });
    text.len() > 2048
        || text
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\r' | '\n' | '\t'))
        || credential_prefix(text)
        || PRIVATE.is_match(text)
}

fn safe_message(text: &str) -> String {
    if sensitive(text) {
        i18n::t("Sensitive diagnostic text withheld.").to_owned()
    } else {
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    }
}

fn category(tool: Tool, key: &str) -> Category {
    let id = key.rsplit(':').next().unwrap_or(key);
    let lower = id.to_ascii_lowercase();
    let contains = |tokens: &[&str]| tokens.iter().any(|token| lower.contains(token));
    if tool == Tool::DependencyCheck {
        return Category::Dependency;
    }
    if tool == Tool::Local && id.starts_with("maven-") {
        return Category::Configuration;
    }
    if matches!(id, "S2068" | "S6418" | "S6437" | "sensitive-literal")
        || contains(&[
            "hardcodedpassword",
            "hardcodedsecret",
            "hardcodedcredential",
            "hardcoded_password",
        ])
    {
        return Category::Privacy;
    }
    if matches!(id, "S2095" | "S2093")
        || contains(&[
            "resourceleak",
            "closeresource",
            "unclosed",
            "open_stream",
            "open_database",
            "obl_unsatisfied",
        ])
    {
        return Category::Resource;
    }
    if matches!(
        id,
        "S2273" | "S2274" | "S2142" | "S2885" | "S2445" | "S1217" | "S3077" | "S2222" | "S2925"
    ) || contains(&[
        "synchroniz",
        "concurren",
        "thread",
        "volatile",
        "lock_",
        "monitor",
        "waitin",
        "async",
        "deadlock",
    ]) || [
        "IS2_",
        "MTIA_",
        "JLM_",
        "JMM_",
        "UG_",
        "SWL_",
        "WA_",
        "UW_",
        "LI_",
        "DM_MONITOR",
    ]
    .iter()
    .any(|p| id.starts_with(p))
    {
        return Category::Concurrency;
    }
    if matches!(
        id,
        "S2076"
            | "S2077"
            | "S3649"
            | "S5131"
            | "S2083"
            | "S4544"
            | "S5135"
            | "S2755"
            | "S5332"
            | "S5042"
            | "S4423"
            | "S4502"
            | "S2255"
            | "S5542"
            | "S4790"
            | "S2245"
            | "S2089"
    ) || contains(&[
        "injection",
        "insecure",
        "untrusted",
        "security",
        "deserializ",
        "sql_",
        "sqlinject",
        "unsafe",
        "path_traversal",
        "xss",
        "xxe",
        "command_line",
        "hardcoded",
        "weak_cipher",
    ]) {
        return Category::Security;
    }
    if tool == Tool::Checkstyle
        || contains(&[
            "unused",
            "naming",
            "emptyline",
            "whitespace",
            "comment",
            "style",
            "indent",
        ])
        || matches!(id, "S1128" | "S1068" | "S1172" | "S1481")
    {
        Category::Style
    } else {
        Category::Correctness
    }
}

fn suggestion(category: Category) -> Option<String> {
    let value = match category {
        Category::Security => i18n::t(
            "Review the API, data source and trust boundary. Prefer parameterized queries and constrained input types.",
        ),
        Category::Privacy => i18n::t(
            "Check the original file locally. Remove sensitive literals before committing and use a secret provider.",
        ),
        Category::Resource => i18n::t(
            "Check ownership and every exit path. Prefer try-with-resources where appropriate.",
        ),
        Category::Concurrency => {
            i18n::t("Review shared state, synchronization and interrupt handling.")
        }
        Category::Dependency => {
            i18n::t("Verify the resolved version and dependency path before changing a dependency.")
        }
        Category::Configuration => {
            i18n::t("Review the effective plugin version and goals in the Maven project.")
        }
        Category::Correctness | Category::Style => return None,
    };
    Some(value.to_owned())
}

impl Evidence {
    pub fn live(
        tool: Tool,
        rule: &str,
        raw_level: &str,
        message: &str,
        scope: &str,
        version: Option<String>,
    ) -> Self {
        let level = tool.level(raw_level);
        let kind = category(tool, rule);
        Self {
            tool,
            rule: if private_identifier(rule) || rule.contains(char::is_control) {
                format!("{}:unknown", tool.prefix())
            } else {
                rule.to_owned()
            },
            level,
            original_level: raw_level.into(),
            version: version.filter(|v| release(v)),
            message: if kind == Category::Privacy {
                i18n::t("Potential sensitive literal. Value withheld.").into()
            } else {
                safe_message(message)
            },
            scope: scope.to_owned(),
            report: None,
            detail: Vec::new(),
            suggestion: suggestion(kind),
        }
    }
}

impl Finding {
    pub fn live(site: Site, module: String, evidence: Vec<Evidence>) -> Option<Self> {
        let first = evidence.first()?;
        let category = category(first.tool, &first.rule);
        let level = evidence.iter().map(|ev| ev.level).max()?;
        Some(Self {
            category,
            level,
            module,
            site: Some(site),
            dependency: None,
            evidence,
            uncertain: false,
        })
    }
}

fn family(rule: &str) -> &str {
    match rule {
        "java:S4973"
        | "pmd:CompareObjectsWithEquals"
        | "pmd:UseEqualsToCompareStrings"
        | "spotbugs:ES_COMPARING_PARAMETER_STRING_WITH_EQ"
        | "spotbugs:ES_COMPARING_STRINGS_WITH_EQ"
        | "checkstyle:com.puppycrawl.tools.checkstyle.checks.coding.StringLiteralEqualityCheck" => {
            "string-equality"
        }
        "pmd:UnusedLocalVariable" | "jdtls:536870973" | "java:S1481" => "unused-local",
        "pmd:UnusedPrivateField" | "jdtls:570425421" | "java:S1068" => "unused-field",
        "pmd:UnusedFormalParameter" | "jdtls:536870974" | "java:S1172" => "unused-parameter",
        "checkstyle:com.puppycrawl.tools.checkstyle.checks.imports.UnusedImportsCheck"
        | "jdtls:268435844"
        | "java:S1128" => "unused-import",
        _ => rule,
    }
}

impl Finding {
    fn family(&self) -> &str {
        self.evidence.first().map_or("", |ev| family(&ev.rule))
    }

    fn merge(&mut self, other: Finding) {
        self.level = self.level.max(other.level);
        self.uncertain |= other.uncertain;
        self.evidence.extend(other.evidence);
    }
}

impl QualityReport {
    /// Keep each tool's version, severity, provenance and advice. Only
    /// verified rule families can share a group across analyzers.
    pub fn combine(&self, live: Vec<Finding>) -> Self {
        let mut result = Self {
            notices: self.notices.clone(),
            files: self.files,
            reports: self.reports,
            reused: self.reused,
            omitted: self.omitted,
            ..Default::default()
        };
        let mut exact = BTreeMap::<_, usize>::new();
        let mut candidates = BTreeMap::<(PathBuf, u32), Vec<usize>>::new();
        let mut imprecise = Vec::new();
        for item in self.findings.iter().cloned().chain(live) {
            if result.findings.len() + imprecise.len() >= MAX_ISSUES {
                result.omitted += 1;
                continue;
            }
            if item.family() == "string-equality"
                && item.evidence.first().is_some_and(|e| {
                    matches!(e.tool, Tool::Checkstyle | Tool::SpotBugs | Tool::Sonar)
                })
            {
                imprecise.push(item);
                continue;
            }
            let id = result.findings.len();
            if item.site.is_some() {
                let key = (
                    item.site.clone(),
                    item.module.clone(),
                    item.dependency.clone(),
                    item.family().to_owned(),
                );
                let previous = *exact.entry(key).or_insert(id);
                if let Some(prior) = result.findings.get_mut(previous) {
                    prior.merge(item);
                    continue;
                }
            }
            if item.family() == "string-equality"
                && let Some(site) = &item.site
                && site.range[0] == site.range[2]
                && site.range[1] < site.range[3]
            {
                candidates
                    .entry((site.path.clone(), site.range[0]))
                    .or_default()
                    .push(id);
            }
            result.findings.push(item);
        }
        // PMD gives an expression, SonarJava gives its operator, and
        // SpotBugs may provide only a line. Never pick between two expressions.
        imprecise.sort_by_key(|item| {
            item.evidence.first().map(|e| match e.tool {
                Tool::Sonar => 0,
                Tool::Checkstyle => 1,
                _ => 2,
            })
        });
        for item in imprecise {
            if result.findings.len() >= MAX_ISSUES {
                result.omitted += 1;
                continue;
            }
            let target = item.site.as_ref().and_then(|site| {
                let ids = candidates.get(&(site.path.clone(), site.range[0]))?;
                if ids.len() > 64 {
                    return None;
                }
                let mut matches = ids.iter().filter(|id| {
                    let Some(s) = result.findings.get(**id).and_then(|row| row.site.as_ref())
                    else {
                        return false;
                    };
                    let [_, start, _, end] = site.range;
                    (start == 0 && end == 0)
                        || (s.range[1] <= start && start < s.range[3] && end <= s.range[3])
                });
                let only = matches.next()?;
                matches.next().is_none().then_some(*only)
            });
            if let Some(prior) = target.and_then(|id| result.findings.get_mut(id)) {
                prior.merge(item);
            } else {
                if let Some(site) = &item.site
                    && site.range[0] == site.range[2]
                    && site.range[1] < site.range[3]
                    && item
                        .evidence
                        .first()
                        .is_some_and(|ev| ev.tool == Tool::Sonar)
                {
                    candidates
                        .entry((site.path.clone(), site.range[0]))
                        .or_default()
                        .push(result.findings.len());
                }
                result.findings.push(item);
            }
        }
        for item in &mut result.findings {
            if private_identifier(&item.module) || item.module.contains(char::is_control) {
                item.module = i18n::t("Withheld").to_owned();
            }
            item.evidence.sort();
            item.evidence.dedup();
        }
        result.findings.sort_by(|a, b| {
            b.level
                .cmp(&a.level)
                .then(a.module.cmp(&b.module))
                .then(a.site.cmp(&b.site))
                .then(a.dependency.cmp(&b.dependency))
                .then_with(|| a.family().cmp(b.family()))
        });
        result
    }

    /// The summary deliberately excludes messages, absolute paths, code,
    /// arbitrary report fields and remediation text supplied by plugins.
    pub fn summary(&self, roots: &[PathBuf]) -> Result<Vec<u8>> {
        use serde_json::json;
        let mut entries = Vec::new();
        for finding in &self.findings {
            let position = finding.site.as_ref().and_then(|site| {
                let relative = roots
                    .iter()
                    .filter_map(|root| site.path.strip_prefix(root).ok())
                    .min_by_key(|path| path.components().count())?;
                let name = relative.to_str()?;
                if sensitive(name)
                    || private_identifier(name)
                    || relative
                        .components()
                        .any(|part| !matches!(part, std::path::Component::Normal(_)))
                {
                    return None;
                }
                Some(json!({"path":name,"utf16":site.range}))
            });
            let proofs=finding.evidence.iter().map(|ev|{
                json!({"analyzer":ev.tool.label(),"version":ev.version.as_deref().filter(|version|release(version)),
                    "rule":ev.rule.split_once(':').filter(|(prefix,id)|*prefix==ev.tool.prefix() && identifier(id)).map(|_|&ev.rule),
                    "originalLevel":identifier(&ev.original_level).then_some(&ev.original_level),"level":format!("{:?}",ev.level)})
            }).collect::<Vec<_>>();
            entries.push(json!({"level":format!("{:?}",finding.level),"category":format!("{:?}",finding.category),
                "module":identifier(&finding.module).then_some(&finding.module),"location":position,
                "coordinate":finding.dependency.as_deref().filter(|id|id.split(':').all(identifier)),"uncertain":finding.uncertain,"evidence":proofs}));
        }
        Ok(serde_json::to_vec_pretty(
            &json!({"schema":"luma.java.quality.v1","staticAnalysis":true,
            "files":self.files,"reports":self.reports,"omitted":self.omitted,"notices":self.notices.len(),"findings":entries}),
        )?)
    }
}
