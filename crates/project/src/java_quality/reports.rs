use super::{MAX_ISSUES, Parsed, RawIssue, Span, Tool, check};
use anyhow::{Context as _, Result, anyhow, bail, ensure};
use quick_xml::{
    Reader, XmlVersion,
    escape::resolve_xml_entity,
    events::{BytesStart, Event},
};
use serde::{
    Deserialize, Deserializer,
    de::{IgnoredAny, SeqAccess, Visitor},
};
use serde_json::value::RawValue;
use std::{collections::HashMap, path::PathBuf, sync::atomic::AtomicBool};

const MAX_BYTES: usize = 16 * 1024 * 1024;
const MAX_FIELD: usize = 64 * 1024;
const MAX_POSITION: u32 = 10_000_000;

pub(super) fn parse(tool: Tool, bytes: &[u8], cancel: &AtomicBool) -> Result<Parsed> {
    check(cancel)?;
    let invalid = || {
        anyhow!(
            "{}",
            i18n::t("Invalid or unsupported Java analyzer report.")
        )
    };
    if bytes.len() > MAX_BYTES {
        return Err(invalid());
    }
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    let result = if tool == Tool::Pmd && bytes.trim_ascii_start().starts_with(b"{") {
        pmd_json(bytes, cancel)
    } else {
        xml(tool, bytes, cancel)
    };
    check(cancel)?;
    // Decoder errors can echo arbitrary report contents, including source and paths.
    result.map_err(|_| invalid())
}

#[derive(Default)]
struct Report {
    parsed: Parsed,
    copied: usize,
}

impl Report {
    fn version(&mut self, value: Option<&str>) -> Result<()> {
        if let Some(value) = value {
            ensure!(
                !value.is_empty()
                    && value.len() <= 128
                    && value
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b".-_+".contains(&byte))
            );
            self.parsed.version = Some(value.to_owned());
        } else {
            self.parsed.incomplete = true;
        }
        Ok(())
    }

    fn push(&mut self, issue: RawIssue) -> Result<()> {
        ensure!(self.parsed.issues.len() < MAX_ISSUES);
        ensure!(
            !issue.rule.trim().is_empty()
                && issue.rule.len() <= 512
                && !issue.rule.chars().any(char::is_control)
        );
        ensure!(!issue.message.trim().is_empty() && issue.message.len() <= MAX_FIELD);
        ensure!(issue.detail.iter().all(|value| value.len() <= MAX_FIELD));
        if let Some(span) = issue.span {
            ensure!((1..=MAX_POSITION).contains(&span.line));
            ensure!(
                span.end_line
                    .is_none_or(|end| (span.line..=MAX_POSITION).contains(&end))
            );
            ensure!(
                span.column
                    .is_none_or(|column| (1..=MAX_POSITION).contains(&column))
            );
            if let Some(end) = span.end_column {
                ensure!((1..=MAX_POSITION).contains(&end) && span.end_line.is_some());
                ensure!(
                    span.end_line != Some(span.line)
                        || span.column.is_none_or(|column| column <= end)
                );
            }
        }
        // A single long filename or rule description can be referenced by every finding.
        self.copied += issue.file.as_ref().map_or(0, |file| file.as_os_str().len());
        ensure!(self.copied <= MAX_BYTES);
        self.parsed.issues.push(issue);
        Ok(())
    }
}

fn file_path(value: &str) -> Result<PathBuf> {
    ensure!(
        !value.trim().is_empty() && value.len() <= 4096 && !value.chars().any(char::is_control)
    );
    Ok(value.into())
}

// Reject overlong arrays as they arrive. Collecting unvalidated raw values
// first could allocate millions of references even for a tiny item like '0'.
fn records<'de, D: Deserializer<'de>>(input: D) -> Result<Vec<&'de RawValue>, D::Error> {
    struct Records;

    impl<'de> Visitor<'de> for Records {
        type Value = Vec<&'de RawValue>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a bounded array of PMD records")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut input: A) -> Result<Self::Value, A::Error> {
            let mut rows = Vec::new();
            while let Some(row) = input.next_element()? {
                if rows.len() == MAX_ISSUES {
                    return Err(serde::de::Error::custom("Too many PMD records"));
                }
                rows.push(row);
            }
            Ok(rows)
        }
    }

    input.deserialize_seq(Records)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PmdReport<'a> {
    format_version: u32,
    pmd_version: String,
    #[serde(borrow, deserialize_with = "records")]
    files: Vec<&'a RawValue>,
    #[serde(default)]
    processing_errors: Vec<IgnoredAny>,
    #[serde(default)]
    configuration_errors: Vec<IgnoredAny>,
    #[serde(rename = "timestamp")]
    _timestamp: Option<String>,
    #[serde(default, rename = "suppressedViolations")]
    _suppressed: Vec<IgnoredAny>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PmdFile<'a> {
    filename: String,
    #[serde(borrow, deserialize_with = "records")]
    violations: Vec<&'a RawValue>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Violation {
    rule: String,
    priority: u8,
    description: String,
    ruleset: Option<String>,
    beginline: u32,
    begincolumn: Option<u32>,
    endline: Option<u32>,
    endcolumn: Option<u32>,
    #[serde(rename = "externalInfoUrl")]
    _link: Option<IgnoredAny>,
}

impl Violation {
    fn issue(self, file: &str, version: Option<&str>) -> Result<RawIssue> {
        ensure!((1..=5).contains(&self.priority));
        if let Some(end) = self.endcolumn {
            ensure!(self.endline.is_some());
            ensure!(
                self.endline != Some(self.beginline)
                    || self.begincolumn.is_none_or(|start| start <= end)
            );
        }
        // The Java rule renderers in PMD 6 include the last character. PMD 7
        // reports one-based UTF-16 columns with an exclusive end in XML and JSON.
        let mut detail = Vec::new();
        if let Some(ruleset) = self.ruleset {
            detail.push(format!("ruleset={ruleset}"));
        }
        let major = version.and_then(|value| value.split('.').next()?.parse::<u32>().ok());
        let end_column = match (self.endcolumn, major) {
            (Some(end), Some(6)) => {
                ensure!((1..MAX_POSITION).contains(&end));
                Some(end + 1)
            }
            (Some(end), Some(7..)) => Some(end),
            (Some(end), _) => {
                ensure!((1..=MAX_POSITION).contains(&end));
                detail.push(format!("endcolumn={end}"));
                None
            }
            (None, _) => None,
        };
        Ok(RawIssue {
            rule: self.rule,
            level: self.priority.to_string(),
            message: self.description,
            file: Some(file_path(file)?),
            span: Some(Span {
                line: self.beginline,
                column: self.begincolumn,
                end_line: self.endline,
                end_column,
            }),
            detail,
            ..Default::default()
        })
    }
}

fn pmd_json(bytes: &[u8], cancel: &AtomicBool) -> Result<Parsed> {
    let input: PmdReport = serde_json::from_slice(bytes)?;
    ensure!(input.format_version == 0);
    let mut report = Report::default();
    report.version(Some(&input.pmd_version))?;
    report.parsed.incomplete =
        !input.processing_errors.is_empty() || !input.configuration_errors.is_empty();
    for raw in input.files {
        check(cancel)?;
        let file: PmdFile = serde_json::from_str(raw.get())?;
        file_path(&file.filename)?;
        for raw in file.violations {
            check(cancel)?;
            let violation: Violation = serde_json::from_str(raw.get())?;
            report.push(violation.issue(&file.filename, report.parsed.version.as_deref())?)?;
        }
    }
    Ok(report.parsed)
}

struct Element {
    name: String,
    attributes: HashMap<String, String>,
    text: String,
}

impl Element {
    fn read(tag: BytesStart<'_>, pmd_root: bool) -> Result<Self> {
        ensure!(tag.len() <= MAX_FIELD);
        let name = std::str::from_utf8(tag.name().as_ref())?.to_owned();
        ensure!(xml_name(&name));
        let mut attributes = HashMap::new();
        for (index, attribute) in tag.attributes().enumerate() {
            ensure!(index < 64);
            let attribute = attribute?;
            let key = std::str::from_utf8(attribute.key.as_ref())?;
            ensure!(!attribute.value.contains(&b'<'));
            let value = attribute.decoded_and_normalized_value_with(
                XmlVersion::Implicit1_0,
                tag.decoder(),
                1,
                resolve_xml_entity,
            )?;
            ensure!(value.chars().all(xml_char));
            match key {
                "xmlns" => ensure!(pmd_root && value == "http://pmd.sourceforge.net/report/2.0.0"),
                "xmlns:xsi" => {
                    ensure!(pmd_root && value == "http://www.w3.org/2001/XMLSchema-instance")
                }
                "xsi:schemaLocation" => ensure!(pmd_root),
                _ => ensure!(xml_name(key)),
            }
            attributes.insert(key.to_owned(), value.into_owned());
        }
        Ok(Self {
            name,
            attributes,
            text: String::new(),
        })
    }

    fn get(&self, key: &str) -> Option<&str> {
        self.attributes.get(key).map(String::as_str)
    }

    fn required(&self, key: &str) -> Result<&str> {
        self.get(key)
            .filter(|value| !value.trim().is_empty())
            .context("Missing attribute")
    }

    fn number(&self, key: &str) -> Result<Option<u32>> {
        self.get(key)
            .map(|value| {
                ensure!(value.bytes().all(|byte| byte.is_ascii_digit()));
                Ok(value.parse()?)
            })
            .transpose()
    }

    fn detail(&self, keys: &[&str]) -> Vec<String> {
        keys.iter()
            .filter_map(|key| self.get(key).map(|value| format!("{key}={value}")))
            .collect()
    }
}

fn xml_name(name: &str) -> bool {
    name.starts_with(|character: char| character.is_ascii_alphabetic() || character == '_')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
}

fn xml_char(character: char) -> bool {
    matches!(character, '\t' | '\n' | '\r' | ' '..='\u{d7ff}' | '\u{e000}'..='\u{fffd}' | '\u{10000}'..='\u{10ffff}')
}

fn xml(tool: Tool, bytes: &[u8], cancel: &AtomicBool) -> Result<Parsed> {
    let root = match tool {
        Tool::SpotBugs => "BugCollection",
        Tool::Checkstyle => "checkstyle",
        Tool::Pmd => "pmd",
        _ => bail!("Unsupported tool"),
    };
    let input = std::str::from_utf8(bytes)?;
    let mut reader = Reader::from_str(input);
    reader.config_mut().expand_empty_elements = true;
    reader.config_mut().check_comments = true;
    let mut stack: Vec<Element> = Vec::new();
    let mut report = Report::default();
    let mut spotbugs = SpotBugs::default();
    let mut closed = false;
    let mut first = true;
    loop {
        check(cancel)?;
        let inside = !stack.is_empty();
        let mut append = |value: &str| -> Result<()> {
            ensure!(value.chars().all(xml_char));
            if let Some(element) = stack.last_mut() {
                if element.text.is_empty() && value.trim_ascii().is_empty() {
                    return Ok(());
                }
                ensure!(element.text.len() + value.len() <= MAX_FIELD);
                element.text.push_str(value);
            } else {
                ensure!(value.trim_ascii().is_empty());
            }
            Ok(())
        };
        match reader.read_event()? {
            Event::Decl(declaration) if first => {
                ensure!(declaration.len() <= 256 && declaration.version()?.as_ref() == b"1.0");
                let declaration = BytesStart::from_content(std::str::from_utf8(&declaration)?, 3);
                for (index, attribute) in declaration.attributes().enumerate() {
                    let attribute = attribute?;
                    match (index, attribute.key.as_ref()) {
                        (0, b"version") => {}
                        (1, b"encoding") => ensure!(attribute.value.eq_ignore_ascii_case(b"utf-8")),
                        (1 | 2, b"standalone") => {
                            ensure!(matches!(attribute.value.as_ref(), b"yes" | b"no"))
                        }
                        _ => bail!("Invalid XML declaration"),
                    }
                }
            }
            Event::Start(tag) => {
                ensure!(!closed && stack.len() < 32);
                let element = Element::read(tag, tool == Tool::Pmd && stack.is_empty())?;
                if stack.is_empty() {
                    ensure!(element.name == root);
                    report.version(element.get("version"))?;
                }
                stack.push(element);
            }
            Event::End(_) => {
                let element = stack.pop().context("Missing opening tag")?;
                if stack.is_empty() {
                    ensure!(element.text.trim_ascii().is_empty());
                    closed = true;
                } else if tool == Tool::SpotBugs {
                    spotbugs.close(&mut report, &stack, element)?;
                } else {
                    source_element(tool, &mut report, &stack, element)?;
                }
            }
            Event::Text(text) => {
                let value = text.decode()?;
                ensure!(!value.contains("]]>"));
                append(&value)?;
            }
            Event::CData(text) if inside => append(&text.decode()?)?,
            Event::GeneralRef(reference) if inside => {
                if let Some(character) = reference.resolve_char_ref()? {
                    append(character.encode_utf8(&mut [0; 4]))?;
                } else {
                    append(
                        resolve_xml_entity(&reference.decode()?).context("Unknown XML entity")?,
                    )?;
                }
            }
            Event::Comment(comment) => ensure!(comment.decode()?.chars().all(xml_char)),
            Event::Eof => break,
            _ => bail!("Unsupported XML"),
        }
        first = false;
    }
    ensure!(closed);
    for issue in &mut report.parsed.issues {
        check(cancel)?;
        if let Some(suggestion) = spotbugs.suggestions.get(&issue.rule) {
            report.copied += suggestion.len();
            ensure!(report.copied <= MAX_BYTES);
            issue.suggestion = Some(suggestion.clone());
        }
    }
    Ok(report.parsed)
}

fn source_element(
    tool: Tool,
    report: &mut Report,
    stack: &[Element],
    element: Element,
) -> Result<()> {
    let parent = stack.last().context("Missing parent")?;
    let under_file = stack.len() == 2 && parent.name == "file";
    let direct = stack.len() == 1;
    match (tool, element.name.as_str()) {
        (_, "file") if direct => {
            file_path(element.required("name")?)?;
            ensure!(element.text.trim_ascii().is_empty());
        }
        (Tool::Pmd, "violation") if under_file => {
            let violation = Violation {
                rule: element.required("rule")?.to_owned(),
                priority: element.required("priority")?.parse()?,
                description: element.text.trim().to_owned(),
                ruleset: element.get("ruleset").map(str::to_owned),
                beginline: element.number("beginline")?.context("Missing line")?,
                begincolumn: element.number("begincolumn")?,
                endline: element.number("endline")?,
                endcolumn: element.number("endcolumn")?,
                _link: None,
            };
            let mut issue =
                violation.issue(parent.required("name")?, report.parsed.version.as_deref())?;
            issue
                .detail
                .extend(element.detail(&["package", "class", "method", "variable"]));
            report.push(issue)?;
        }
        (Tool::Pmd, "error" | "configerror") if direct => report.parsed.incomplete = true,
        (Tool::Pmd, "suppressedviolation") if direct => {}
        (Tool::Checkstyle, "exception") if direct || under_file => report.parsed.incomplete = true,
        (Tool::Checkstyle, "error") if direct || under_file => {
            ensure!(element.text.trim_ascii().is_empty());
            let level = element.required("severity")?;
            ensure!(matches!(level, "error" | "warning" | "info"));
            let line = element.number("line")?.context("Missing line")?;
            let column = element.number("column")?;
            ensure!(line > 0 || column.is_none());
            // XMLLogger may also emit a file-less audit event. Checkstyle's
            // reported column already expands tabs using an unreported tabWidth.
            let file = under_file
                .then(|| file_path(parent.required("name")?))
                .transpose()?;
            report.push(RawIssue {
                rule: element.required("source")?.to_owned(),
                level: level.to_owned(),
                file,
                message: element.required("message")?.to_owned(),
                span: (line > 0).then_some(Span {
                    line,
                    column,
                    end_line: None,
                    end_column: None,
                }),
                ..Default::default()
            })?;
        }
        _ => bail!("Invalid report structure"),
    }
    Ok(())
}

// Without -xml:withMessages the primary flags are absent. Match the priority
// order in BugInstance.getPrimarySourceLineAnnotation, keeping the first tie.
#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
enum Location {
    #[default]
    Missing,
    File,
    Class,
    Field,
    Method,
    Secondary,
    Direct,
    Primary,
}

#[derive(Default)]
struct SpotBugs {
    issue: RawIssue,
    short: Option<String>,
    location: Location,
    suggestions: HashMap<String, String>,
}

impl SpotBugs {
    fn close(&mut self, report: &mut Report, stack: &[Element], element: Element) -> Result<()> {
        let tag = element.name.as_str();
        match stack {
            [_] => match tag {
                "BugInstance" => {
                    ensure!(element.text.trim_ascii().is_empty());
                    let mut issue = std::mem::take(&mut self.issue);
                    let short = self.short.take();
                    self.location = Location::Missing;
                    // A nonnegative last version marks a historical, resolved finding.
                    if element.number("last")?.is_some() {
                        return Ok(());
                    }
                    issue.rule = element.required("type")?.to_owned();
                    issue.level = element.required("priority")?.to_owned();
                    ensure!(matches!(issue.level.as_str(), "1" | "2" | "3" | "4"));
                    issue
                        .detail
                        .extend(element.detail(&["category", "rank", "cweid", "abbrev"]));
                    if issue.message.is_empty() {
                        // Plain -xml omits messages. The rule remains useful without a description.
                        issue.message = short.unwrap_or_else(|| issue.rule.clone());
                    } else if let Some(short) = short {
                        issue.detail.push(short);
                    }
                    report.push(issue)?;
                }
                "Errors" => {
                    report.parsed.incomplete |= element.number("errors")?.unwrap_or(0) > 0
                        || element.number("missingClasses")?.unwrap_or(0) > 0;
                }
                "Project" | "BugPattern" | "BugCode" | "BugCategory" | "FindBugsSummary"
                | "ClassFeatures" | "History" | "SummaryHTML" | "ClassHashes" => {}
                _ => bail!("Unknown SpotBugs section"),
            },
            [_, section, rest @ ..] => {
                ensure!(!matches!(
                    tag,
                    "BugInstance" | "BugCollection" | "BugPattern" | "Errors"
                ));
                match section.name.as_str() {
                    "BugInstance" => self.annotation(rest, &element)?,
                    "BugPattern" if tag == "Details" && rest.is_empty() => {
                        let rule = section.required("type")?;
                        ensure!(self.suggestions.len() < MAX_ISSUES);
                        let text = plain_description(&element.text);
                        ensure!(self.suggestions.insert(rule.to_owned(), text).is_none());
                    }
                    "Errors" if matches!(tag, "Error" | "MissingClass") => {
                        report.parsed.incomplete = true
                    }
                    _ => ensure!(!matches!(
                        tag,
                        "LongMessage" | "ShortMessage" | "SourceLine"
                    )),
                }
            }
            _ => bail!("Missing parent"),
        }
        Ok(())
    }

    fn annotation(&mut self, parents: &[Element], element: &Element) -> Result<()> {
        let value = element.text.trim();
        match (parents, element.name.as_str()) {
            ([], "LongMessage") => {
                ensure!(!value.is_empty() && self.issue.message.is_empty());
                self.issue.message = value.to_owned();
            }
            ([], "ShortMessage") => {
                ensure!(!value.is_empty() && self.short.is_none());
                self.short = Some(value.to_owned());
            }
            ([], "SourceLine") => {
                let location = match element.get("primary") {
                    Some("true") => Location::Primary,
                    None | Some("false") => match element.get("role") {
                        None | Some("SOURCE_LINE_DEFAULT") => Location::Direct,
                        _ => Location::Secondary,
                    },
                    _ => bail!("Invalid source annotation"),
                };
                self.source(element, location)?;
            }
            ([owner], "SourceLine")
                if matches!(owner.name.as_str(), "Class" | "Method" | "Field" | "Type") =>
            {
                // A type annotation can point into the JDK. Only a primary member or
                // class may supply a fallback when no direct source annotation exists.
                if owner.get("primary") == Some("true")
                    || owner
                        .get("role")
                        .is_none_or(|role| role.ends_with("DEFAULT"))
                {
                    let location = match owner.name.as_str() {
                        "Class" => Location::Class,
                        "Field" => Location::Field,
                        "Method" => Location::Method,
                        _ => return Ok(()),
                    };
                    self.source(element, location)?;
                }
            }
            ([owner], "Message") if matches!(owner.name.as_str(), "Class" | "Field" | "Method") => {
                if owner.get("primary") == Some("true") && self.issue.detail.len() < 3 {
                    self.issue.detail.push(value.to_owned());
                }
            }
            ([owner], "Message")
                if !matches!(owner.name.as_str(), "LongMessage" | "ShortMessage") => {}
            ([_, owner], "Message") if owner.name == "SourceLine" => {}
            (
                [],
                "Class" | "Method" | "Field" | "Type" | "LocalVariable" | "Int" | "String"
                | "Property" | "UserAnnotation",
            ) => {}
            _ => bail!("Invalid SpotBugs annotation"),
        }
        Ok(())
    }

    fn source(&mut self, element: &Element, location: Location) -> Result<()> {
        ensure!(location != Location::Primary || self.location != Location::Primary);
        let line = element.number("start")?;
        let end_line = element.number("end")?;
        let location = if let Some(line) = line {
            ensure!((1..=MAX_POSITION).contains(&line));
            ensure!(end_line.is_none_or(|end| (line..=MAX_POSITION).contains(&end)));
            location
        } else {
            ensure!(end_line.is_none());
            if location == Location::Primary {
                location
            } else {
                Location::File
            }
        };
        if location > self.location {
            self.issue.file = element
                .get("sourcepath")
                .or_else(|| element.get("sourcefile"))
                .map(file_path)
                .transpose()?;
            self.issue.span = line.map(|line| Span {
                line,
                column: None,
                end_line,
                end_column: None,
            });
            self.location = location;
        }
        Ok(())
    }
}

fn plain_description(text: &str) -> String {
    // Details is escaped HTML. Keep the prose without interpreting links or markup.
    let mut plain = String::new();
    let mut rest = text;
    while let Some((before, after)) = rest.split_once('<') {
        plain.push_str(before);
        if let Some((tag, tail)) = after.split_once('>') {
            if matches!(
                tag,
                "br" | "br/" | "p" | "/p" | "li" | "/li" | "pre" | "/pre"
            ) {
                plain.push(' ');
            }
            rest = tail;
        } else {
            plain.push('<');
            rest = after;
            break;
        }
    }
    plain.push_str(rest);
    plain.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    const SPOTBUGS: &[u8] =
        include_bytes!("../../../../tooling/code_quality/fixtures/reports/spotbugsXml.xml");
    const CHECKSTYLE: &[u8] =
        include_bytes!("../../../../tooling/code_quality/fixtures/reports/checkstyle-result.xml");
    const PMD_XML: &[u8] =
        include_bytes!("../../../../tooling/code_quality/fixtures/reports/pmd.xml");
    const PMD_JSON: &[u8] =
        include_bytes!("../../../../tooling/code_quality/fixtures/reports/pmd.json");
    const PMD_6_XML: &[u8] =
        include_bytes!("../../../../tooling/code_quality/fixtures/reports/pmd-6.xml");
    const PMD_6_JSON: &[u8] =
        include_bytes!("../../../../tooling/code_quality/fixtures/reports/pmd-6.json");

    fn read(tool: Tool, bytes: &[u8]) -> Result<Parsed> {
        parse(tool, bytes, &AtomicBool::new(false))
    }

    #[test]
    fn maven_pmd_reports_agree_across_java_renderer_versions() -> Result<()> {
        for (version, bytes) in [
            ("7.7.0", PMD_XML),
            ("7.7.0", PMD_JSON),
            ("6.55.0", PMD_6_XML),
            ("6.55.0", PMD_6_JSON),
        ] {
            let report = read(Tool::Pmd, bytes)?;
            assert!(!report.incomplete);
            assert_eq!(report.version.as_deref(), Some(version));
            let [first, second] = report.issues.as_slice() else {
                bail!("Expected both PMD rules")
            };
            assert_eq!(first.rule, "CompareObjectsWithEquals");
            assert_eq!(first.message, "Use equals() to compare object references.");
            assert_eq!(second.rule, "UseEqualsToCompareStrings");
            assert!(second.message.contains("'=='"));
            for issue in &report.issues {
                assert_eq!(issue.level, "3");
                assert_eq!(
                    issue.file.as_deref(),
                    Some(Path::new("src/main/java/sample/QualitySample.java"))
                );
                assert!(
                    issue
                        .detail
                        .iter()
                        .any(|value| value == "ruleset=Error Prone")
                );
                let span = issue.span.context("PMD location")?;
                assert_eq!(
                    (span.line, span.column, span.end_line, span.end_column),
                    (22, Some(16), Some(22), Some(33))
                );
            }
        }
        Ok(())
    }

    #[test]
    fn maven_spotbugs_uses_the_direct_source_and_preserves_the_native_explanation() -> Result<()> {
        let report = read(Tool::SpotBugs, SPOTBUGS)?;
        assert!(!report.incomplete);
        assert_eq!(report.version.as_deref(), Some("4.9.3"));
        let [issue] = report.issues.as_slice() else {
            bail!("Expected one SpotBugs issue")
        };
        assert_eq!(issue.rule, "ES_COMPARING_PARAMETER_STRING_WITH_EQ");
        assert_eq!(issue.level, "1");
        assert_eq!(
            issue.file.as_deref(),
            Some(Path::new("sample/QualitySample.java"))
        );
        let span = issue.span.context("SpotBugs location")?;
        assert_eq!(
            (span.line, span.column, span.end_line, span.end_column),
            (22, None, Some(22), None)
        );
        assert!(
            issue
                .message
                .ends_with("sample.QualitySample.isReady(String)")
        );
        assert!(issue.detail.iter().any(|value| value == "rank=14"));
        assert!(issue.detail.iter().any(|value| value == "cweid=597"));
        let description = issue.suggestion.as_deref().context("Missing Details")?;
        assert!(description.contains("equals(Object)") && !description.contains("<code>"));
        Ok(())
    }

    #[test]
    fn maven_checkstyle_keeps_the_reported_point_and_decodes_entities() -> Result<()> {
        let report = read(Tool::Checkstyle, CHECKSTYLE)?;
        assert_eq!(report.version.as_deref(), Some("9.3"));
        assert!(!report.incomplete);
        let [issue] = report.issues.as_slice() else {
            bail!("Expected one Checkstyle issue")
        };
        assert_eq!(
            issue.rule,
            "com.puppycrawl.tools.checkstyle.checks.coding.StringLiteralEqualityCheck"
        );
        assert_eq!(issue.level, "error");
        assert!(issue.message.ends_with("'=='."));
        let span = issue.span.context("Checkstyle location")?;
        assert_eq!(
            (span.line, span.column, span.end_line, span.end_column),
            (22, Some(23), None, None)
        );
        Ok(())
    }

    #[test]
    fn secondary_annotations_and_resolved_bugs_do_not_replace_current_findings() -> Result<()> {
        let report = read(Tool::SpotBugs, br#"<BugCollection version="4.9">
            <BugInstance type="OLD" priority="3" last="0"/>
            <BugInstance type="LIVE" priority="2">
                <ShortMessage>Short</ShortMessage>
                <LongMessage>Keep &amp; <![CDATA[<review>]]> &#x3f;</LongMessage>
                <SourceLine sourcefile="Other.java" start="2"/>
                <SourceLine primary="true" sourcepath="sample/Main.java" start="7"/>
                <SourceLine sourcefile="Later.java" start="3"/>
            </BugInstance>
            <BugInstance type="WITHOUT_DEBUG_INFO" priority="3">
                <Type><SourceLine sourcepath="java/lang/String.java" start="15"/></Type>
            </BugInstance>
            <Errors errors="0" missingClasses="1"><MissingClass>private-value</MissingClass></Errors>
        </BugCollection>"#)?;
        assert!(report.incomplete);
        let [current, no_debug] = report.issues.as_slice() else {
            bail!("Unexpected history")
        };
        assert_eq!(current.file.as_deref(), Some(Path::new("sample/Main.java")));
        assert_eq!(current.span.context("primary source")?.line, 7);
        assert_eq!(current.message, "Keep & <review> ?");
        assert!(current.detail.iter().any(|value| value == "Short"));
        assert!(no_debug.file.is_none() && no_debug.span.is_none());
        assert!(!format!("{report:?}").contains("private-value"));
        Ok(())
    }

    #[test]
    fn plain_spotbugs_uses_default_roles_and_source_order_without_primary_markers() -> Result<()> {
        let report = read(Tool::SpotBugs, br#"<BugCollection version="4.9.3">
            <BugInstance type="DIRECT" priority="2">
                <SourceLine sourcepath="Other.java" start="20" end="21" role="SOURCE_LINE_ANOTHER_INSTANCE"/>
                <SourceLine sourcepath="Sample.java" start="15" end="16"/>
                <SourceLine sourcepath="Sample.java" start="19" end="19"/>
            </BugInstance>
            <BugInstance type="MEMBER" priority="2">
                <Class><SourceLine sourcefile="Sample.java" start="1" end="100"/></Class>
                <Field><SourceLine sourcefile="Sample.java" start="7" end="7"/></Field>
                <Method><SourceLine sourcefile="Sample.java" start="25" end="30"/></Method>
            </BugInstance>
        </BugCollection>"#)?;
        let [direct, member] = report.issues.as_slice() else {
            bail!("Missing locations")
        };
        assert_eq!(direct.span.context("direct location")?.line, 15);
        assert_eq!(member.span.context("member location")?.line, 25);
        Ok(())
    }

    #[test]
    fn suppressed_findings_and_engine_traces_never_become_active_issues() -> Result<()> {
        for (tool, data) in [
            (
                Tool::Pmd,
                r#"<pmd version="7"><suppressedviolation msg="hidden"/><configerror msg="hidden"/><error><![CDATA[hidden]]></error></pmd>"#,
            ),
            (
                Tool::Pmd,
                r#"{"formatVersion":0,"pmdVersion":"7","files":[],"processingErrors":[{"detail":"hidden"}],"suppressedViolations":[{"filename":"hidden"}]}"#,
            ),
            (
                Tool::Checkstyle,
                r#"<checkstyle version="9"><file name="X.java"><exception><![CDATA[hidden]]></exception></file></checkstyle>"#,
            ),
        ] {
            let report = read(tool, data.as_bytes())?;
            assert!(report.incomplete && report.issues.is_empty());
            assert!(!format!("{report:?}").contains("hidden"));
        }
        let report = read(Tool::Checkstyle, br#"<checkstyle version="9">
            <file name="X.java"><error line="0" severity="warning" source="custom.id" message="review"/></file>
        </checkstyle>"#)?;
        assert!(
            report
                .issues
                .first()
                .is_some_and(|issue| issue.span.is_none() && issue.rule == "custom.id")
        );
        Ok(())
    }

    #[test]
    fn rejects_unknown_xml_grammars_entities_and_dangerous_coordinates() -> Result<()> {
        for (tool, data) in [
            (Tool::Pmd, "<pmd><file name='X.java'>"),
            (Tool::Pmd, "<pmd/><pmd/>"),
            (Tool::Pmd, "<pmd/>tail"),
            (
                Tool::Pmd,
                "<?xml version='1.0' standalone='invalid'?><pmd/>",
            ),
            (Tool::Pmd, "<?xml version='1.0' version='1.0'?><pmd/>"),
            (Tool::Pmd, "<?xml version='1.0' unknown='value'?><pmd/>"),
            (Tool::Pmd, "<pmd xmlns='urn:other'/>"),
            (Tool::Pmd, "<pmd><file name='X.java' name='Y.java'/></pmd>"),
            (Tool::Pmd, "<pmd><file name='&unknown;'/></pmd>"),
            (Tool::Pmd, "<pmd><?unsupported?></pmd>"),
            (
                Tool::Pmd,
                "<!DOCTYPE pmd [<!ENTITY x 'private-value'>]><pmd/>",
            ),
            (
                Tool::Pmd,
                "<pmd><file name='X.java'><violation beginline='1' begincolumn='3' endline='1' endcolumn='2' priority='1' rule='R'>error</violation></file></pmd>",
            ),
            (
                Tool::Pmd,
                "<pmd><file name='X.java'><violation beginline='0' priority='1' rule='R'>error</violation></file></pmd>",
            ),
            (
                Tool::Checkstyle,
                "<checkstyle><file name='X.java'><error line='999999999' message='bad' source='R' severity='warning'/></file></checkstyle>",
            ),
            (
                Tool::Checkstyle,
                "<checkstyle><file name='X.java'><wrapper><error line='2' message='bad' source='R' severity='warning'/></wrapper></file></checkstyle>",
            ),
            (
                Tool::SpotBugs,
                "<BugCollection><Project><BugInstance type='fake' priority='1'/></Project></BugCollection>",
            ),
            (
                Tool::SpotBugs,
                "<BugCollection><BugInstance type='R' priority='1'><SourceLine start='2' end='1'/></BugInstance></BugCollection>",
            ),
            (
                Tool::SpotBugs,
                "<BugCollection><BugInstance type='R' priority='1'><SourceLine primary='true'/><SourceLine primary='true'/></BugInstance></BugCollection>",
            ),
            (
                Tool::SpotBugs,
                "<BugCollection><BugInstance type='R' priority='1'><LongMessage>&#1;</LongMessage></BugInstance></BugCollection>",
            ),
            (
                Tool::SpotBugs,
                "<BugCollection><BugInstance type='R' priority='1'><LongMessage>private-value</Wrong></BugInstance></BugCollection>",
            ),
        ] {
            let error = read(tool, data.as_bytes()).expect_err(data);
            assert!(!format!("{error:#}").contains("private-value"));
        }
        assert!(read(Tool::Pmd, CHECKSTYLE).is_err());
        assert!(read(Tool::Checkstyle, PMD_JSON).is_err());
        assert!(read(Tool::SpotBugs, PMD_XML).is_err());
        Ok(())
    }

    #[test]
    fn rejects_unsupported_and_malformed_pmd_json() {
        for data in [
            r#"{"formatVersion":1,"pmdVersion":"7.0","files":[]}"#,
            r#"{"formatVersion":0,"files":[]}"#,
            r#"{"formatVersion":0,"pmdVersion":"7","files":[],"violations":[{}]}"#,
            r#"{"formatVersion":0,"pmdVersion":"7","files":[{"filename":"X.java","violations":[{"description":"issue","rule":"R","priority":1,"beginline":1,"suppressiontype":"nopmd"}]}]}"#,
            r#"{"formatVersion":0,"pmdVersion":"7","files":[{"filename":"X.java","violations":[{}]}]}"#,
            r#"{"formatVersion":0,"pmdVersion":"7","files":[{"filename":"X.java","violations":[{"description":"issue","rule":"R","rule":"Q","priority":1,"beginline":1}]}]}"#,
            r#"{"formatVersion":0,"pmdVersion":"6.55","files":[{"filename":"X.java","violations":[{"description":"issue","rule":"R","priority":1,"beginline":1,"endline":2,"endcolumn":4294967295}]}]}"#,
        ] {
            assert!(read(Tool::Pmd, data.as_bytes()).is_err(), "{data}");
        }
    }

    #[test]
    fn observes_cancellation_and_limits_before_publishing_results() {
        for data in [PMD_XML, PMD_JSON] {
            assert!(parse(Tool::Pmd, data, &AtomicBool::new(true)).is_err());
        }
        let repeated =
            "<error line='1' severity='info' source='R' message='x'/>".repeat(MAX_ISSUES + 1);
        let xml = format!("<checkstyle><file name='X.java'>{repeated}</file></checkstyle>");
        assert!(read(Tool::Checkstyle, xml.as_bytes()).is_err());
        let files = std::iter::repeat_n(r#"{"filename":"X.java","violations":[]}"#, MAX_ISSUES + 1)
            .collect::<Vec<_>>()
            .join(",");
        let json = format!(r#"{{"formatVersion":0,"pmdVersion":"7","files":[{files}]}}"#);
        assert!(read(Tool::Pmd, json.as_bytes()).is_err());
        let nested = format!(
            "<BugCollection><Project>{}{}</Project></BugCollection>",
            "<Node>".repeat(32),
            "</Node>".repeat(32)
        );
        assert!(read(Tool::SpotBugs, nested.as_bytes()).is_err());
    }
}
