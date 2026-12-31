use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context as _, Result, ensure};

use crate::spring::beans::{Annotation, AttributeValue, Bean, Location};

const PROFILE: &str = "org.springframework.context.annotation.Profile";
const PROPERTY: &str = "org.springframework.boot.autoconfigure.condition.ConditionalOnProperty";
const BOOLEAN_PROPERTY: &str =
    "org.springframework.boot.autoconfigure.condition.ConditionalOnBooleanProperty";
const CONDITIONAL: &str = "org.springframework.context.annotation.Conditional";
const AUTO_CONFIGURATION: &str = "org.springframework.boot.autoconfigure.AutoConfiguration";
const BOOT_CONDITION: &str = "org.springframework.boot.autoconfigure.condition.ConditionalOn";
const PROFILE_CLASS: &str = "org.springframework.context.annotation.ProfileCondition";
const PROPERTY_CLASS: &str = "org.springframework.boot.autoconfigure.condition.OnPropertyCondition";
const MAX_ITEMS: usize = 128;
const MAX_NAME: usize = 256;
const MAX_EXPRESSION: usize = 2048;
const MAX_DEPTH: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Availability {
    Included,
    Excluded,
    Unknown,
}

use Availability::{Excluded, Included, Unknown};

impl Availability {
    fn and(self, other: Self) -> Self {
        match (self, other) {
            (Excluded, _) | (_, Excluded) => Excluded,
            (Unknown, _) | (_, Unknown) => Unknown,
            _ => Included,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Condition {
    pub name: String,
    pub location: Option<Location>,
    pub state: Availability,
}

/// An explicit active set, when supplied, and a partial set of simulated properties.
/// Neither a missing key nor an empty profile selection describes the running application.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Scenario {
    profiles: BTreeSet<String>,
    // An entry with no value records an explicitly absent key. Unmentioned
    // keys stay unknown because a scenario is only a partial environment.
    properties: BTreeMap<String, Option<String>>,
}

impl Scenario {
    pub fn parse(profiles: &str, properties: &str) -> Result<Self> {
        ensure!(
            profiles.len() <= 4096 && properties.len() <= 16384,
            "Spring condition inputs are too long"
        );
        let mut scenario = Self::default();
        if !profiles.trim().is_empty() {
            for name in profiles.split(',').map(str::trim) {
                ensure!(
                    valid_name(name) && scenario.profiles.len() < MAX_ITEMS,
                    "Expected comma-separated active profile names"
                );
                scenario.profiles.insert(name.to_owned());
            }
        }
        for entry in properties.split([',', '\n']).map(str::trim) {
            if entry.is_empty() {
                continue;
            }
            let (key, value) = if let Some(key) = entry.strip_prefix('!') {
                (key.trim(), None)
            } else {
                let (key, value) = entry
                    .split_once('=')
                    .context("Expected a Spring property assignment")?;
                (key.trim(), Some(value.trim()))
            };
            ensure!(
                scenario.properties.len() < MAX_ITEMS
                    && safe_key(key)
                    && value.is_none_or(|value| value.len() <= MAX_EXPRESSION
                        && value.chars().all(literal_character)),
                "Use non-sensitive Spring property keys and simple literal values"
            );
            ensure!(
                scenario
                    .properties
                    .insert(key.to_owned(), value.map(str::to_owned))
                    .is_none(),
                "Duplicate Spring property assignment"
            );
        }
        Ok(scenario)
    }
}

fn literal_character(character: char) -> bool {
    character.is_alphanumeric() || "._-+".contains(character)
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= MAX_NAME && name.chars().all(literal_character)
}

fn safe_key(name: &str) -> bool {
    valid_name(name) && !crate::spring::configuration::sensitive(name)
}

pub(in crate::spring) fn sensitive_key(name: &str) -> bool {
    let normalized = name.replace(['.', '-', '_'], "").to_ascii_lowercase();
    [
        "password",
        "passwd",
        "pwd",
        "passphrase",
        "secret",
        "credential",
        "token",
        "cookie",
        "authorization",
        "apikey",
        "accesskey",
        "privatekey",
        "signingkey",
        "keystore",
        "connectionstring",
        "datasourceurl",
        "databaseurl",
        "jdbcurl",
    ]
    .iter()
    .any(|sensitive| normalized.contains(sensitive))
}

pub(super) fn availability(conditions: &[Condition]) -> Availability {
    conditions
        .iter()
        .fold(Included, |state, condition| state.and(condition.state))
}

pub(super) fn evaluate(bean: &Bean, scenario: &Scenario) -> Vec<Condition> {
    // The bean index copies parent flags and profiles onto factory methods. Only the
    // annotation records belong to this definition; the graph combines parent conditions.
    if bean.annotations.len() > MAX_ITEMS {
        return vec![Condition {
            name: "@Conditional".into(),
            location: None,
            state: Unknown,
        }];
    }
    let mut conditions = Vec::new();
    let mut profile: Option<Condition> = None;
    let mut auto_configuration = bean.auto_configuration;
    for annotation in &bean.annotations {
        let (name, state) = match annotation.ty.as_str() {
            PROFILE => {
                // ProfileCondition accepts any of the direct or composed @Profile records.
                let condition = profile.get_or_insert_with(|| Condition {
                    name: "@Profile".into(),
                    location: None,
                    state: Excluded,
                });
                if condition.location.is_none() || !annotation.meta {
                    condition.location = annotation.location.clone();
                }
                match profile_matches(annotation, scenario) {
                    Some(true) => condition.state = Included,
                    None if condition.state != Included => condition.state = Unknown,
                    _ => {}
                }
                continue;
            }
            PROPERTY | BOOLEAN_PROPERTY => {
                let label = if annotation.ty == BOOLEAN_PROPERTY {
                    "@ConditionalOnBooleanProperty"
                } else {
                    "@ConditionalOnProperty"
                };
                property_condition(annotation, scenario, label)
                    .unwrap_or_else(|| (label.into(), Unknown))
            }
            AUTO_CONFIGURATION => {
                auto_configuration = false;
                ("@AutoConfiguration".into(), Unknown)
            }
            CONDITIONAL if repeated_condition(bean, annotation) => continue,
            CONDITIONAL => ("@Conditional".into(), Unknown),
            ty if ty.starts_with(BOOT_CONDITION) => {
                let short = ty
                    .rsplit('.')
                    .next()
                    .filter(|short| valid_name(short))
                    .unwrap_or("Conditional");
                (format!("@{short}"), Unknown)
            }
            _ => continue,
        };
        conditions.push(Condition {
            name,
            location: annotation.location.clone(),
            state,
        });
    }
    if auto_configuration {
        conditions.push(Condition {
            name: "@AutoConfiguration".into(),
            location: None,
            state: Unknown,
        });
    }
    if let Some(mut condition) = profile {
        let expressions = bean
            .annotations
            .iter()
            .filter(|annotation| annotation.ty == PROFILE)
            .flat_map(|annotation| values(annotation, "value"))
            .take(MAX_ITEMS + 1)
            .map(|value| value.name.as_str())
            .collect::<Vec<_>>();
        if !expressions.is_empty()
            && expressions.len() <= MAX_ITEMS
            && expressions.iter().map(|value| value.len()).sum::<usize>() <= MAX_NAME
            && expressions.iter().all(|value| {
                value
                    .chars()
                    .all(|ch| literal_character(ch) || " ()&|!".contains(ch))
            })
        {
            condition.name = format!("@Profile({})", expressions.join(", "));
        }
        conditions.push(condition);
    }
    conditions
}

fn repeated_condition(bean: &Bean, annotation: &Annotation) -> bool {
    // The wire repeats the implementing classes as meta-annotations. Never discard
    // another runtime condition in a mixed class list.
    let classes = values(annotation, "value");
    if !annotation.meta || classes.is_empty() || classes.len() > MAX_ITEMS {
        return false;
    }
    let has_profile = bean
        .annotations
        .iter()
        .any(|candidate| candidate.ty == PROFILE);
    let has_property = bean
        .annotations
        .iter()
        .any(|candidate| matches!(candidate.ty.as_str(), PROPERTY | BOOLEAN_PROPERTY));
    classes.iter().all(|class| match class.name.as_str() {
        PROFILE_CLASS => has_profile,
        PROPERTY_CLASS => has_property,
        _ => false,
    })
}

fn values<'a>(annotation: &'a Annotation, key: &str) -> &'a [AttributeValue] {
    annotation
        .attributes
        .get(key)
        .map(Vec::as_slice)
        .unwrap_or_default()
}

fn profile_matches(annotation: &Annotation, scenario: &Scenario) -> Option<bool> {
    let expressions = values(annotation, "value");
    if scenario.profiles.is_empty() || expressions.is_empty() || expressions.len() > MAX_ITEMS {
        return None;
    }
    // Profiles.of parses the entire array before testing alternatives.
    expressions.iter().try_fold(false, |matched, expression| {
        matches_profiles(&expression.name, &scenario.profiles).map(|current| matched || current)
    })
}

pub(in crate::spring) fn matches_profiles(
    expression: &str,
    active: &BTreeSet<String>,
) -> Option<bool> {
    if expression.len() > MAX_EXPRESSION {
        return None;
    }
    let mut parser = ProfileExpression {
        rest: expression,
        active,
    };
    let result = parser.expression(0)?;
    parser.rest.is_empty().then_some(result)
}

struct ProfileExpression<'a> {
    rest: &'a str,
    active: &'a BTreeSet<String>,
}

impl ProfileExpression<'_> {
    fn expression(&mut self, depth: usize) -> Option<bool> {
        let mut result = self.operand(depth)?;
        let mut operator = None;
        loop {
            self.rest = self.rest.trim_start();
            let Some(next @ ('&' | '|')) = self.rest.chars().next() else {
                return Some(result);
            };
            // Spring requires parentheses to mix AND and OR at the same level.
            if operator
                .replace(next)
                .is_some_and(|previous| previous != next)
            {
                return None;
            }
            self.rest = self.rest.strip_prefix(next)?;
            let operand = self.operand(depth)?;
            result = if next == '&' {
                result && operand
            } else {
                result || operand
            };
        }
    }

    fn operand(&mut self, depth: usize) -> Option<bool> {
        if depth > MAX_DEPTH {
            return None;
        }
        self.rest = self.rest.trim_start();
        if let Some(rest) = self.rest.strip_prefix('!') {
            self.rest = rest;
            return Some(!self.operand(depth + 1)?);
        }
        if let Some(rest) = self.rest.strip_prefix('(') {
            self.rest = rest;
            let result = self.expression(depth + 1)?;
            self.rest = self.rest.strip_prefix(')')?;
            return Some(result);
        }
        let end = self
            .rest
            .find(['(', ')', '!', '&', '|'])
            .unwrap_or(self.rest.len());
        let (name, rest) = self.rest.split_at(end);
        self.rest = rest;
        let name = name.trim_end();
        valid_name(name).then(|| self.active.contains(name))
    }
}

fn equals_ignore_case(left: &str, right: &str) -> bool {
    // Java String.equalsIgnoreCase compares single code points; expanding ß to SS would
    // make two distinct property values match.
    fn fold(character: char) -> char {
        let mut uppercase = character.to_uppercase();
        let simple = match (uppercase.next(), uppercase.next()) {
            (Some(single), None) => single,
            _ => character,
        };
        simple.to_lowercase().next().unwrap_or(simple)
    }
    if left.is_ascii() && right.is_ascii() {
        return left.eq_ignore_ascii_case(right);
    }
    left.chars().map(fold).eq(right.chars().map(fold))
}

fn property_condition(
    annotation: &Annotation,
    scenario: &Scenario,
    label: &str,
) -> Option<(String, Availability)> {
    let names = match (values(annotation, "name"), values(annotation, "value")) {
        ([], []) => return None,
        (names, []) | ([], names) if names.len() <= MAX_ITEMS => names,
        _ => return None,
    };
    let scalar = |key| match annotation.attributes.get(key).map(Vec::as_slice) {
        None => Some(""),
        Some([value]) if value.name.len() <= MAX_EXPRESSION => Some(value.name.as_str()),
        _ => None,
    };
    let mut prefix = scalar("prefix")?.trim().to_owned();
    if !prefix.is_empty() && !prefix.ends_with('.') {
        prefix.push('.');
    }
    let boolean = |key: &str, default| match annotation.attributes.get(key).map(Vec::as_slice) {
        None => Some(default),
        Some([value]) => value.name.parse::<bool>().ok(),
        _ => None,
    };
    let required = if annotation.ty == BOOLEAN_PROPERTY {
        if boolean("havingValue", true)? {
            "true"
        } else {
            "false"
        }
    } else {
        scalar("havingValue")?
    };
    let match_if_missing = boolean("matchIfMissing", false)?;
    let mut state = Included;
    let mut keys = Vec::new();
    for name in names {
        if name.name.is_empty() || name.name.len() > MAX_NAME {
            return None;
        }
        let key = format!("{prefix}{}", name.name);
        if !safe_key(&key) {
            return None;
        }
        let matched = match scenario.properties.get(&key) {
            None => Unknown,
            Some(None) if match_if_missing => Included,
            Some(Some(value)) if required.is_empty() && !equals_ignore_case(value, "false") => {
                Included
            }
            Some(Some(value)) if !required.is_empty() && equals_ignore_case(value, required) => {
                Included
            }
            Some(_) => Excluded,
        };
        state = state.and(matched);
        keys.push(key);
    }
    let mut label = label.to_owned();
    if keys.iter().map(String::len).sum::<usize>() <= MAX_NAME {
        label.push_str(&format!("({})", keys.join(", ")));
    }
    Some((label, state))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn annotation(ty: &str, attributes: &[(&str, &[&str])]) -> Annotation {
        Annotation {
            name: String::new(),
            ty: ty.into(),
            meta: false,
            location: None,
            attributes: attributes
                .iter()
                .map(|(key, values)| {
                    (
                        key.to_string(),
                        values
                            .iter()
                            .map(|value| AttributeValue {
                                name: value.to_string(),
                                location: None,
                            })
                            .collect(),
                    )
                })
                .collect(),
        }
    }

    fn bean(annotations: Vec<Annotation>) -> Bean {
        Bean {
            module: "demo".into(),
            name: "route".into(),
            ty: "demo.Route".into(),
            location: Location {
                path: "Routes.java".into(),
                range: lsp::Range::default(),
            },
            aliases: Vec::new(),
            supertypes: Vec::new(),
            annotations,
            injections: Vec::new(),
            qualifiers: Vec::new(),
            profiles: Vec::new(),
            conditional: true,
            primary: false,
            factory: false,
            declared_by: None,
            configuration: false,
            auto_configuration: false,
            boot: false,
            test: false,
        }
    }

    #[test]
    fn profile_alternatives_include_composed_annotations_but_not_parent_profiles() -> Result<()> {
        let mut route = bean(vec![]);
        route.factory = true;
        route.profiles = vec!["prod".into()];
        let active = Scenario::parse(" dev,local ", "")?;
        assert!(evaluate(&route, &active).is_empty());

        let mut direct = annotation(PROFILE, &[("value", &["prod", "dev & !(local | ci)"])]);
        direct.location = Some(route.location.clone());
        route.annotations.push(direct);
        assert_eq!(availability(&evaluate(&route, &active)), Excluded);
        let mut composed = annotation(PROFILE, &[("value", &["(dev & local) | ci"])]);
        composed.meta = true;
        route.annotations.push(composed);
        let conditions = evaluate(&route, &active);
        assert_eq!(conditions.len(), 1);
        assert_eq!(
            conditions
                .first()
                .and_then(|condition| condition.location.as_ref()),
            Some(&route.location)
        );
        assert_eq!(availability(&conditions), Included);
        assert_eq!(
            availability(&evaluate(&route, &Scenario::parse("dev", "")?)),
            Included
        );
        assert_eq!(
            availability(&evaluate(&route, &Scenario::parse("DEV", "")?)),
            Excluded
        );
        assert_eq!(
            availability(&evaluate(&route, &Scenario::default())),
            Unknown
        );
        Ok(())
    }

    #[test]
    fn invalid_or_unbounded_profile_expressions_do_not_match_by_accident() -> Result<()> {
        let active = Scenario::parse("dev", "")?;
        for expression in [
            "",
            "dev & local | ci",
            "dev | ()",
            "(dev",
            "dev |",
            "dev && local",
            "!",
            "${profile}",
            &format!("{}dev", "!".repeat(MAX_DEPTH + 1)),
            &"x".repeat(MAX_EXPRESSION + 1),
        ] {
            let route = bean(vec![annotation(
                PROFILE,
                &[("value", &["dev", expression])],
            )]);
            assert_eq!(availability(&evaluate(&route, &active)), Unknown);
        }
        for expression in ["default", "!prod"] {
            let route = bean(vec![annotation(PROFILE, &[("value", &[expression])])]);
            assert_eq!(
                availability(&evaluate(&route, &Scenario::parse("", "mode=dev")?)),
                Unknown
            );
        }
        Ok(())
    }

    #[test]
    fn boolean_conditions_distinguish_false_missing_empty_and_unknown() -> Result<()> {
        let condition =
            "org.springframework.boot.autoconfigure.condition.ConditionalOnBooleanProperty";
        let default = bean(vec![annotation(
            condition,
            &[("value", &["feature.enabled"])],
        )]);
        let disabled = bean(vec![annotation(
            condition,
            &[
                ("prefix", &["feature."]),
                ("name", &["enabled"]),
                ("havingValue", &["false"]),
                ("matchIfMissing", &["true"]),
            ],
        )]);
        for (input, expected, reversed) in [
            ("", Unknown, Unknown),
            ("feature.enabled=true", Included, Excluded),
            ("feature.enabled=FALSE", Excluded, Included),
            ("feature.enabled=on", Excluded, Excluded),
            ("feature.enabled=", Excluded, Excluded),
            ("!feature.enabled", Excluded, Included),
        ] {
            let scenario = Scenario::parse("", input)?;
            assert_eq!(availability(&evaluate(&default, &scenario)), expected);
            assert_eq!(availability(&evaluate(&disabled, &scenario)), reversed);
        }
        let regular = bean(vec![annotation(
            PROPERTY,
            &[
                ("name", &["feature.enabled"]),
                ("matchIfMissing", &["true"]),
            ],
        )]);
        assert_eq!(
            availability(&evaluate(
                &regular,
                &Scenario::parse("", "!feature.enabled")?
            )),
            Included
        );
        assert_eq!(
            availability(&evaluate(&regular, &Scenario::default())),
            Unknown
        );
        Ok(())
    }

    #[test]
    fn boolean_property_requires_every_key_and_rejects_ambiguous_values() -> Result<()> {
        let condition =
            "org.springframework.boot.autoconfigure.condition.ConditionalOnBooleanProperty";
        let group = bean(vec![
            annotation(
                condition,
                &[("prefix", &["feature"]), ("name", &["one", "two"])],
            ),
            annotation(
                condition,
                &[("value", &["third"]), ("havingValue", &["false"])],
            ),
        ]);
        for (input, expected) in [
            ("feature.one=true, feature.two=TrUe,third=false", Included),
            ("feature.one=true, third=false", Unknown),
            ("feature.one=false", Excluded),
            ("feature.one=true, feature.two=true, third=true", Excluded),
        ] {
            let choices = evaluate(&group, &Scenario::parse("", input)?);
            assert_eq!(availability(&choices), expected);
            assert_eq!(choices.len(), 2);
            assert_eq!(
                choices.first().context("first")?.name,
                "@ConditionalOnBooleanProperty(feature.one, feature.two)"
            );
        }
        for unproven in [
            annotation(
                condition,
                &[("name", &["feature.one"]), ("havingValue", &["dynamic"])],
            ),
            annotation(
                condition,
                &[("name", &["feature.one"]), ("havingValue", &[""])],
            ),
            annotation(
                condition,
                &[("name", &["feature.one"]), ("matchIfMissing", &["1"])],
            ),
            annotation(
                condition,
                &[("name", &["feature.one"]), ("value", &["two"])],
            ),
            annotation(condition, &[("name", &["${profile}.enabled"])]),
            annotation(condition, &[("name", &["feature.jwt"])]),
            annotation(condition, &[("name", &["feature.pin"])]),
            annotation(condition, &[("name", &["feature.dsn"])]),
        ] {
            let conditions = evaluate(
                &bean(vec![unproven]),
                &Scenario::parse("", "feature.one=true")?,
            );
            assert_eq!(availability(&conditions), Unknown);
            assert_eq!(
                conditions.first().context("condition")?.name,
                "@ConditionalOnBooleanProperty"
            );
        }
        for input in [
            "!feature.one,feature.one=true",
            "!feature.pin",
            "!feature.jwt",
            "!feature.dsn",
            "!",
            "feature.passcode=test",
            "!feature.one=false",
        ] {
            assert!(Scenario::parse("", input).is_err());
        }
        Ok(())
    }

    #[test]
    fn properties_require_all_keys_and_unprovided_is_distinct_from_empty() -> Result<()> {
        let route = bean(vec![annotation(
            PROPERTY,
            &[
                ("value", &["first", "second"]),
                ("prefix", &[" probe. "]),
                ("matchIfMissing", &["true"]),
            ],
        )]);
        for (input, expected) in [
            ("", Unknown),
            ("probe.first=on", Unknown),
            ("probe.first=FALSE", Excluded),
            ("probe.first=0,probe.second=", Included),
            ("probe.first=no\nprobe.second=FaLsE", Excluded),
        ] {
            assert_eq!(
                availability(&evaluate(&route, &Scenario::parse("", input)?)),
                expected
            );
        }
        Ok(())
    }

    #[test]
    fn boot_compares_property_values_ignoring_case_per_code_point() -> Result<()> {
        let route = bean(vec![annotation(
            PROPERTY,
            &[("name", &["mode"]), ("havingValue", &["Straße"])],
        )]);
        for (value, expected) in [
            ("straße", Included),
            ("STRAẞE", Included),
            ("STRASSE", Excluded),
        ] {
            let scenario = Scenario::parse("", &format!("mode={value}"))?;
            assert_eq!(availability(&evaluate(&route, &scenario)), expected);
        }
        Ok(())
    }

    #[test]
    fn spring_tools_meta_conditions_keep_only_independent_runtime_constraints() -> Result<()> {
        let mut profile_condition = annotation(
            CONDITIONAL,
            &[(
                "value",
                &["org.springframework.context.annotation.ProfileCondition"],
            )],
        );
        profile_condition.meta = true;
        let mut property_condition = annotation(
            CONDITIONAL,
            &[(
                "value",
                &["org.springframework.boot.autoconfigure.condition.OnPropertyCondition"],
            )],
        );
        property_condition.meta = true;
        let mut route = bean(vec![
            annotation(PROFILE, &[("value", &["dev"])]),
            annotation(
                PROPERTY,
                &[
                    ("prefix", &["probe"]),
                    ("name", &["mode"]),
                    ("havingValue", &["Live"]),
                ],
            ),
            profile_condition,
            property_condition,
        ]);
        let active = Scenario::parse("dev", "probe.mode=LIVE")?;
        let conditions = evaluate(&route, &active);
        assert_eq!(conditions.len(), 2);
        assert_eq!(availability(&conditions), Included);
        assert!(
            conditions
                .iter()
                .any(|condition| condition.name.contains("probe.mode"))
        );
        assert!(!format!("{conditions:?}").to_lowercase().contains("live"));
        let mut mixed = annotation(
            CONDITIONAL,
            &[(
                "value",
                &[
                    "org.springframework.context.annotation.ProfileCondition",
                    "demo.Runtime",
                ],
            )],
        );
        mixed.meta = true;
        route.annotations.push(mixed);
        assert_eq!(availability(&evaluate(&route, &active)), Unknown);
        assert_eq!(
            availability(&evaluate(
                &route,
                &Scenario::parse("dev", "probe.mode=off")?
            )),
            Excluded
        );
        Ok(())
    }

    #[test]
    fn unsupported_conditions_and_ambiguous_metadata_stay_unknown() -> Result<()> {
        let scenario = Scenario::parse("dev", "mode=on")?;
        for constraint in [
            annotation(PROPERTY, &[]),
            annotation(PROPERTY, &[("name", &["mode"]), ("value", &["mode"])]),
            annotation(
                PROPERTY,
                &[("name", &["mode"]), ("havingValue", &["on", "off"])],
            ),
            annotation(CONDITIONAL, &[]),
            annotation(AUTO_CONFIGURATION, &[]),
            annotation(
                "org.springframework.boot.autoconfigure.condition.ConditionalOnBean",
                &[],
            ),
        ] {
            assert_eq!(
                availability(&evaluate(&bean(vec![constraint]), &scenario)),
                Unknown
            );
        }
        let mut route = bean(vec![]);
        route.auto_configuration = true;
        assert_eq!(availability(&evaluate(&route, &scenario)), Unknown);
        assert_eq!(availability(&[]), Included);
        Ok(())
    }

    #[test]
    fn simulation_rejects_sensitive_or_invalid_input_without_echoing_values() -> Result<()> {
        for properties in [
            "spring.datasource.password=marker",
            "app.api-Key=marker",
            "app.token=marker",
            "x=jdbc:marker",
            "x=${marker}",
            "x=marker,x=other",
            "marker",
            "=marker",
        ] {
            let error = Scenario::parse("", properties)
                .err()
                .context("expected validation error")?;
            assert!(!error.to_string().contains("marker"));
        }
        for profiles in [
            "!prod",
            "dev | prod",
            "dev,,prod",
            &"a".repeat(MAX_NAME + 1),
        ] {
            assert!(Scenario::parse(profiles, "").is_err());
        }
        assert!(Scenario::parse("", &"x".repeat(16385)).is_err());
        Ok(())
    }
}
