use super::{
    SpringProject,
    beans::{BeanIndex, Location},
    graph,
};
use crate::{Project, WorktreeId};
use anyhow::{Context as _, Result, ensure};
use gpui::{AppContext as _, Context, Task};
use lsp::Position;
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
};

pub(super) mod cloud;
pub(super) mod editor;
mod loader;
mod metadata;
#[cfg(test)]
mod tests;

#[derive(Clone, Debug)]
pub struct Source {
    pub path_label: String,
    pub name: String,
    pub document: usize,
    pub profile: Option<String>,
    pub location: Option<Location>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
pub enum BindingKind {
    Field,
    Value,
    Prefix,
    Enable,
    PropertySource,
}

#[derive(Clone, Debug)]
pub struct Binding {
    pub kind: BindingKind,
    pub ty: Option<String>,
    pub location: Location,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub enum IssueKind {
    Deprecated,
    Unknown,
    Duplicate,
    Conflict,
    Parse,
    Type,
    Unsupported,
}

#[derive(Clone, Debug)]
pub struct Problem {
    pub kind: IssueKind,
    pub location: Location,
}

#[derive(Clone, Debug, Default)]
pub struct Setting {
    pub key: String,
    pub ty: Option<String>,
    pub description: Option<String>,
    pub default_value: Option<String>,
    pub metadata: Option<String>,
    pub deprecated: bool,
    pub replacement: Option<String>,
    pub environment: String,
    pub before: Vec<Source>,
    pub after: Vec<Source>,
    pub changed: bool,
    pub uncertain: bool,
    pub bindings: Vec<Binding>,
    pub problems: Vec<Problem>,
}

pub(super) fn sensitive(name: &str) -> bool {
    let normalized = name.to_ascii_lowercase();
    let canonical = uniform(name);
    canonical.split(['.', '[', ']']).any(|segment| {
        [
            "key",
            "pin",
            "jwt",
            "passcode",
            "salt",
            "bearer",
            "signature",
        ]
        .iter()
        .any(|suffix| segment.ends_with(suffix))
    }) || graph::sensitive_key(name)
        || normalized.split(['.', '-', '_', '[', ']']).any(|part| {
            matches!(
                part,
                "key"
                    | "pin"
                    | "jwt"
                    | "pass"
                    | "signature"
                    | "pem"
                    | "bearer"
                    | "dsn"
                    | "credential"
                    | "credentials"
                    | "auth"
                    | "salt"
                    | "encryption"
                    | "passcode"
            )
        })
        || [
            "encryptionkey",
            "jwtkey",
            "signingkey",
            "clientkey",
            "authkey",
            "masterkey",
            "passcode",
            "accessid",
        ]
        .iter()
        .any(|key| canonical.contains(key))
}

impl Setting {
    pub fn sensitive(&self) -> bool {
        sensitive(&self.key)
    }
}

#[derive(Clone)]
struct Definition {
    source: Source,
    file_profile: Option<String>,
    condition: Option<String>,
    control: Option<String>,
    priority: u8,
    order: usize,
    value_id: u64,
    shape: String,
    invalid_types: Vec<String>,
    cloud: Option<Box<cloud::Fact>>,
}

impl Definition {
    fn bootstrap(&self) -> bool {
        self.cloud.is_some() && self.source.name.starts_with("bootstrap")
    }
}

#[derive(Default)]
struct Property {
    setting: Setting,
    definitions: Vec<Definition>,
}

#[derive(Default)]
struct Model {
    keys: BTreeMap<String, Property>,
    incomplete: bool,
}

pub struct ConfigurationIndex {
    pub index: Arc<BeanIndex>,
    pub generation: u64,
    pub modules: Vec<String>,
    pub profiles: Vec<String>,
    pub omitted: usize,
    pub limited: bool,
    models: BTreeMap<String, Model>,
    cloud_models: BTreeMap<String, Model>,
    owners: BTreeMap<PathBuf, String>,
    consumers: BTreeMap<PathBuf, Vec<String>>,
    positions: BTreeMap<PathBuf, Vec<(lsp::Range, String)>>,
}

// Spring's uniform form ignores separators within each unindexed element.
// Map keys in brackets keep their case and punctuation.
fn uniform(key: &str) -> String {
    let mut result = String::new();
    let mut indexed = false;
    for c in key.chars() {
        match c {
            '[' => {
                indexed = true;
                result.push(c);
            }
            ']' => {
                indexed = false;
                result.push(c);
            }
            '-' | '_' if !indexed => {}
            _ if indexed => result.push(c),
            _ => result.extend(c.to_lowercase()),
        }
    }
    result
}

fn environment_name(key: &str) -> String {
    let normalized = uniform(key);
    let mut result = String::new();
    for c in normalized.chars() {
        match c {
            '.' | '[' | ']' => {
                if !result.ends_with('_') {
                    result.push('_')
                }
            }
            c if c.is_ascii_alphanumeric() => result.push(c.to_ascii_uppercase()),
            _ => return String::new(),
        }
    }
    result
}

fn profile_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 96
        && value
            .chars()
            .all(|c| c.is_alphanumeric() || "_-+.".contains(c))
}

fn selections(input: &str, environment: bool) -> Result<Vec<String>> {
    ensure!(input.len() <= 1024, "Too many Spring selections");
    if input.trim().is_empty() {
        return Ok(Vec::new());
    }
    let mut names = Vec::new();
    for name in input.split(',').map(str::trim) {
        let valid = if environment {
            name.len() <= 192
                && name.starts_with(|c: char| c == '_' || c.is_ascii_uppercase())
                && name
                    .bytes()
                    .all(|c| c == b'_' || c.is_ascii_uppercase() || c.is_ascii_digit())
        } else {
            profile_name(name)
        };
        ensure!(
            valid && names.len() < 32,
            "Invalid Spring profile or environment name"
        );
        if !names.iter().any(|item| item == name) {
            names.push(name.to_owned());
        }
    }
    Ok(names)
}

fn list_root(key: &str) -> Option<&str> {
    // A map entry can own a list, e.g. routes-map[orders].predicates[0].
    key.match_indices('[').find_map(|(offset, _)| {
        let (index, _) = key.get(offset + 1..)?.split_once(']')?;
        let root = key.get(..offset)?;
        (!index.is_empty() && index.bytes().all(|c| c.is_ascii_digit())).then_some(root)
    })
}

impl Model {
    fn property(&mut self, key: &str) -> &mut Property {
        self.keys.entry(uniform(key)).or_insert_with(|| Property {
            setting: Setting {
                key: key.into(),
                environment: environment_name(key),
                ..Default::default()
            },
            definitions: Vec::new(),
        })
    }

    fn active(&self, profiles: &[String]) -> Vec<String> {
        let control = |key: &str| {
            let mut candidates = Vec::new();
            for (number, property) in std::iter::once(key.to_owned())
                .chain((0..64).map(|i| format!("{key}[{i}]")))
                .enumerate()
                .filter_map(|(number, key)| self.keys.get(&key).map(|value| (number, value)))
            {
                for d in property
                    .definitions
                    .iter()
                    .filter(|d| d.file_profile.is_none() && d.condition.is_none() && d.priority > 0)
                {
                    if let Some(list) = d.control.as_ref().and_then(|s| selections(s, false).ok()) {
                        candidates.push((
                            (!d.bootstrap(), d.priority, d.source.document, d.order),
                            number,
                            list,
                        ));
                    }
                }
            }
            let best = candidates.iter().map(|(rank, _, _)| *rank).max();
            candidates
                .into_iter()
                .filter(|(rank, _, _)| Some(*rank) == best)
                .flat_map(|(_, _, list)| list)
                .collect::<Vec<_>>()
        };
        let mut names = control("spring.profiles.include");
        names.extend(if profiles.is_empty() {
            control("spring.profiles.active")
        } else {
            profiles.to_vec()
        });
        if names.is_empty() {
            names = control("spring.profiles.default");
        }
        if names.is_empty() {
            names.push("default".into());
        }
        let mut expanded = Vec::new();
        let mut pending = names.into_iter().rev().collect::<Vec<_>>();
        while let Some(name) = pending.pop() {
            if expanded.contains(&name) || expanded.len() >= 64 {
                continue;
            }
            pending.extend(
                control(&format!("spring.profiles.group.{}", uniform(&name)))
                    .into_iter()
                    .rev(),
            );
            expanded.push(name);
        }
        expanded
    }

    fn resolve<'a>(
        &'a self,
        profiles: &[String],
        env: &'a [String],
        system: &[String],
        arguments: &[String],
    ) -> BTreeMap<&'a str, Vec<Choice<'a>>> {
        let active = self.active(profiles);
        let set = active.iter().cloned().collect::<BTreeSet<_>>();
        let mut winners = BTreeMap::<&str, Vec<Choice>>::new();
        let mut lists = BTreeMap::<&str, Priority>::new();
        for (key, property) in &self.keys {
            let mut sources = Vec::new();
            for d in &property.definitions {
                let rank = match &d.file_profile {
                    Some(profile) => match active.iter().position(|name| name == profile) {
                        Some(id) => id + 1,
                        None => continue,
                    },
                    None => 0,
                };
                if let Some(expression) = &d.condition
                    && condition(expression, &set) != Some(true)
                {
                    continue;
                }
                sources.push(Choice {
                    priority: (
                        u8::from(d.priority > 0 && !d.bootstrap()),
                        rank,
                        d.priority,
                        d.source.document,
                        d.order,
                    ),
                    source: SourceRef::File(d),
                    value: d.value_id,
                });
            }
            if let Some(name) = env.iter().find(|name| property.matches_env(name)) {
                sources.push(Choice {
                    priority: (2, 0, 0, 0, 0),
                    source: SourceRef::Environment(name),
                    value: u64::MAX,
                });
            }
            for (rank, source, keys) in [
                (3, "systemProperties", system),
                (4, "commandLineArgs", arguments),
            ] {
                if keys.iter().any(|name| name == key) {
                    sources.push(Choice {
                        priority: (rank, 0, 0, 0, 0),
                        source: SourceRef::Environment(source),
                        value: u64::MAX - u64::from(rank),
                    });
                }
            }
            if !sources.is_empty() {
                sources.sort_by_key(|d| std::cmp::Reverse(d.priority));
                if let Some(root) = list_root(key) {
                    let priority = sources[0].priority;
                    lists
                        .entry(root)
                        .and_modify(|p: &mut _| *p = (*p).max(priority))
                        .or_insert(priority);
                }
                winners.insert(key, sources);
            }
        }
        // Binder takes all indexed descendants from the first supplying source.
        // Never fill a short list with lower-priority tail elements.
        for (root, rank) in &mut lists {
            if let Some(source) = winners.get(root).and_then(|values| values.first()) {
                *rank = (*rank).max(source.priority);
            }
        }
        winners.retain(|key, values| {
            let root = list_root(key).unwrap_or(key);
            if let Some(priority) = lists.get(root) {
                let top = values[0].priority;
                if top < *priority {
                    return false;
                }
            }
            true
        });
        winners
    }
}

impl Property {
    fn matches_env(&self, name: &str) -> bool {
        let key = &self.setting.environment;
        !key.is_empty()
            && (key == name
                || key.ends_with('_') && key.trim_end_matches('_') == name
                || self
                    .setting
                    .key
                    .replace(['.', '-'], "_")
                    .to_ascii_uppercase()
                    == name)
    }
}

type Priority = (u8, usize, u8, usize, usize);
struct Choice<'a> {
    priority: Priority,
    source: SourceRef<'a>,
    value: u64,
}
enum SourceRef<'a> {
    File(&'a Definition),
    Environment(&'a str),
}

impl Choice<'_> {
    fn public(&self) -> Source {
        match self.source {
            SourceRef::File(definition) => definition.source.clone(),
            SourceRef::Environment(name) => Source {
                name: name.to_owned(),
                path_label: name.to_owned(),
                document: 1,
                profile: None,
                location: None,
            },
        }
    }
}

impl ConfigurationIndex {
    // Only visit the selected properties. A full profile comparison clones
    // defaults and documentation that have no place in navigation results.
    pub(super) fn visit_related(
        &self,
        source: &Location,
        mut visit: impl FnMut(&str, &Location, Option<BindingKind>, bool) -> bool,
    ) {
        let keys = self.at(&source.path, source.range.start);
        if keys.is_empty() {
            return;
        }
        let anchored = |location: &Location| {
            location.path == source.path
                && (location.range.start..location.range.end).contains(&source.range.start)
        };
        for module in self.modules_for(&source.path) {
            let Some(model) = self.models.get(&module) else {
                continue;
            };
            for key in &keys {
                let Some(property) = model.keys.get(&uniform(key)) else {
                    continue;
                };
                let setting = &property.setting;
                if setting.sensitive() || !valid_key(&setting.key) {
                    continue;
                }
                if !property
                    .definitions
                    .iter()
                    .filter_map(|definition| definition.source.location.as_ref())
                    .any(anchored)
                    && !setting
                        .bindings
                        .iter()
                        .any(|binding| anchored(&binding.location))
                {
                    continue;
                }
                let uncertain = setting.uncertain
                    || model.incomplete
                    || setting
                        .problems
                        .iter()
                        .any(|issue| !matches!(issue.kind, IssueKind::Deprecated));
                for definition in &property.definitions {
                    if let Some(location) = &definition.source.location
                        && !visit(
                            &setting.key,
                            location,
                            None,
                            uncertain
                                || definition.file_profile.is_some()
                                || definition.condition.is_some(),
                        )
                    {
                        return;
                    }
                }
                for binding in &setting.bindings {
                    if !visit(
                        &setting.key,
                        &binding.location,
                        Some(binding.kind),
                        uncertain,
                    ) {
                        return;
                    }
                }
            }
        }
    }

    pub fn module_for(&self, path: &Path) -> Option<&str> {
        match self.consumers.get(path).map(Vec::as_slice) {
            Some([name]) => Some(name),
            Some([_, _, ..]) => None,
            _ => self.owners.get(path).map(String::as_str),
        }
    }

    pub fn modules_for(&self, path: &Path) -> Vec<String> {
        self.consumers
            .get(path)
            .cloned()
            .unwrap_or_else(|| self.owners.get(path).cloned().into_iter().collect())
    }
    pub fn at(&self, path: &Path, position: Position) -> Vec<String> {
        self.positions
            .get(path)
            .into_iter()
            .flatten()
            .filter_map(|(range, key)| {
                ((range.start..range.end).contains(&position)).then(|| key.clone())
            })
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }
    pub fn compare(
        &self,
        module: &str,
        before: &str,
        after: &str,
        environment: &str,
    ) -> Result<Vec<Setting>> {
        self.compare_with_overrides(module, before, after, environment, &[], &[])
    }

    /// Only names are accepted. Explicit test or launch layers belong to side B.
    pub fn compare_with_overrides(
        &self,
        module: &str,
        before: &str,
        after: &str,
        environment: &str,
        system: &[&str],
        arguments: &[&str],
    ) -> Result<Vec<Setting>> {
        let accepted = |keys: &[&str]| -> Result<Vec<String>> {
            ensure!(
                keys.len() <= 64 && keys.iter().all(|key| valid_key(key)),
                "Expected property names only"
            );
            Ok(keys.iter().map(|name| uniform(name)).collect())
        };
        let system = accepted(system)?;
        let arguments = accepted(arguments)?;
        let model = self
            .models
            .get(module)
            .context("No Spring configuration for this module")?;
        let first = selections(before, false)?;
        let second = selections(after, false)?;
        let env = selections(environment, true)?;
        let left = model.resolve(&first, &[], &[], &[]);
        let right = model.resolve(&second, &env, &system, &arguments);
        Ok(model
            .keys
            .iter()
            .map(|(key, property)| {
                let mut result = property.setting.clone();
                let a = left
                    .get(key.as_str())
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                let b = right
                    .get(key.as_str())
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                result.changed = a.first().map(|v| v.value) != b.first().map(|v| v.value);
                if result.sensitive() {
                    result.description = None;
                    result.default_value = None;
                    result.changed = a.first().map(|s| s.priority) != b.first().map(|s| s.priority);
                }
                result.before = a.iter().map(Choice::public).collect();
                result.after = b.iter().map(Choice::public).collect();
                result
            })
            .collect())
    }
}

pub(super) fn valid_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 512
        && !key.contains("..")
        && key
            .chars()
            .all(|c| c.is_alphanumeric() || ".-_[]/".contains(c))
}

fn invalid_scalar(ty: &str, definition: &Definition) -> bool {
    let target = match ty {
        "int" => "Integer",
        "long" => "Long",
        "short" => "Short",
        "byte" => "Byte",
        "float" => "Float",
        "double" => "Double",
        "boolean" => "Boolean",
        name => name.strip_prefix("java.lang.").unwrap_or(name),
    };
    definition.invalid_types.iter().any(|item| item == target)
}

impl Model {
    fn validate(&mut self) {
        let mut prefixes = BTreeSet::new();
        let mut dynamic = BTreeSet::new();
        let mut inherited = Vec::new();
        let mut remaining = 32768usize;
        for (key, property) in &self.keys {
            let row = &property.setting;
            if let Some((prefix, _)) = key.rsplit_once('.')
                && row.metadata.is_some()
            {
                prefixes.insert(prefix.to_owned());
            }
            if row.ty.as_ref().is_some_and(|ty| ty.contains("Map<")) {
                dynamic.insert(key.clone());
            }
            if let Some(root) = list_root(key)
                && let Some(parent) = self.keys.get(root)
            {
                let Some(rest) = remaining.checked_sub(parent.setting.bindings.len()) else {
                    self.incomplete = true;
                    continue;
                };
                remaining = rest;
                inherited.push((
                    key.clone(),
                    parent.setting.bindings.clone(),
                    parent.setting.ty.clone(),
                ));
            }
        }
        for (key, bindings, ty) in inherited {
            if let Some(property) = self.keys.get_mut(&key) {
                let row = &mut property.setting;
                row.bindings.extend(bindings);
                if row.ty.is_none() {
                    row.ty = ty.and_then(|name| {
                        name.strip_suffix("[]")
                            .or_else(|| name.split_once('<')?.1.strip_suffix('>'))
                            .map(str::to_owned)
                    });
                }
            }
        }
        let mut unknowns = BTreeMap::<PathBuf, usize>::new();
        for (key, property) in &mut self.keys {
            let row = &mut property.setting;
            let missing = row.metadata.is_none()
                && row
                    .bindings
                    .iter()
                    .all(|b| b.kind == BindingKind::PropertySource);
            if missing {
                row.uncertain = true;
            }
            let can_warn = missing
                && !self.incomplete
                && !key.contains('[')
                && key
                    .rsplit_once('.')
                    .is_some_and(|(parent, _)| prefixes.contains(parent))
                && !dynamic
                    .iter()
                    .any(|group| key.starts_with(&format!("{group}.")));
            let mut seen = BTreeMap::new();
            for definition in &property.definitions {
                let Some(location) = &definition.source.location else {
                    continue;
                };
                let mut report = |kind| {
                    row.problems.push(Problem {
                        kind,
                        location: location.clone(),
                    })
                };
                if can_warn && *unknowns.entry(location.path.clone()).or_default() < 8 {
                    report(IssueKind::Unknown);
                    *unknowns.entry(location.path.clone()).or_default() += 1;
                }
                if row.deprecated {
                    report(IssueKind::Deprecated);
                }
                if row
                    .ty
                    .as_deref()
                    .is_some_and(|ty| invalid_scalar(ty, definition))
                {
                    report(IssueKind::Type);
                }
                if matches!(definition.shape.as_str(), "placeholder")
                    || definition
                        .condition
                        .as_ref()
                        .is_some_and(|s| condition(s, &BTreeSet::new()).is_none())
                {
                    row.uncertain = true;
                }
                if let Some(previous) = seen.insert(
                    (definition.order, definition.source.document),
                    definition.value_id,
                ) {
                    row.uncertain |= previous != definition.value_id;
                    report(if previous == definition.value_id {
                        IssueKind::Duplicate
                    } else {
                        IssueKind::Conflict
                    });
                }
            }
        }
    }
}

fn condition(expression: &str, profiles: &BTreeSet<String>) -> Option<bool> {
    expression.split(',').try_fold(false, |matched, s| {
        Some(graph::matches_profiles(s, profiles)? || matched)
    })
}

type Loading = futures::future::Shared<Task<Result<Arc<ConfigurationIndex>, Arc<anyhow::Error>>>>;
#[derive(Default)]
pub(super) struct State {
    pub(super) index: Option<Arc<ConfigurationIndex>>,
    cache: metadata::Cache,
    catalogs: Arc<parking_lot::Mutex<BTreeMap<String, Arc<Model>>>>,
    loading: Option<Loading>,
    scheduled: Option<Task<()>>,
    lifetime: Arc<()>,
    generation: u64,
}

impl State {
    pub(super) fn lifetime(&self) -> std::sync::Weak<()> {
        Arc::downgrade(&self.lifetime)
    }

    pub(super) fn invalidate(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.lifetime = Arc::new(());
        self.index = None;
        self.loading = None;
        self.scheduled = None;
        self.catalogs = Default::default();
    }
}
impl SpringProject {
    pub fn configuration_generation(&self) -> u64 {
        self.configuration.generation
    }
}

impl Project {
    pub fn spring_configuration(
        &mut self,
        tree: WorktreeId,
        cx: &mut Context<Self>,
    ) -> Task<Result<Arc<ConfigurationIndex>>> {
        use futures::FutureExt as _;
        let index = match self.current_bean_index(tree, cx) {
            Ok(index) => index,
            Err(error) => return Task::ready(Err(error)),
        };
        let Some(slot) = self.spring_project(tree) else {
            return Task::ready(Err(anyhow::anyhow!("No Spring project")));
        };
        let jdt = slot.jdt;
        let generation = slot.configuration.generation;
        if let Some(current) = slot
            .configuration
            .index
            .as_ref()
            .filter(|current| !current.limited)
        {
            return Task::ready(Ok(current.clone()));
        }
        let task = if let Some(loading) = &slot.configuration.loading {
            loading.clone()
        } else {
            let Some(worktree) = self.worktree_for_id(tree, cx) else {
                return Task::ready(Err(anyhow::anyhow!("Spring worktree closed")));
            };
            let lifetime = slot.configuration.lifetime();
            let (scan, scan_task) = super::scan_channel(worktree.clone(), lifetime.clone(), cx);
            let input = loader::Input {
                index,
                generation,
                project: slot.snapshot.clone(),
                modules: slot.modules.clone(),
                fs: self.fs().clone(),
                cache: slot.configuration.cache.clone(),
                lifetime,
                scan,
                executor: cx.background_executor().clone(),
                settings: super::source_settings(tree, cx).clone(),
                launch: slot.launch.clone(),
                other_roots: slot.other_roots.clone(),
                snapshot: worktree.read(cx).snapshot(),
            };
            let task = cx
                .background_spawn(async move {
                    let _scan = scan_task;
                    input.load().await.map(Arc::new).map_err(Arc::new)
                })
                .shared();
            if let Some(slot) = self.spring.slots.get_mut(&jdt) {
                slot.configuration.loading = Some(task.clone());
            }
            task
        };
        cx.spawn(async move |project, cx| {
            let result = task.await;
            project.update(cx, |project, cx| {
                if let Some(slot) = project
                    .spring
                    .slots
                    .get_mut(&jdt)
                    .filter(|s| s.configuration.generation == generation)
                {
                    slot.configuration.loading = None;
                }
                let current = result.map_err(|e| anyhow::anyhow!("{e}"))?;
                ensure!(
                    Arc::ptr_eq(&project.current_bean_index(tree, cx)?, &current.index),
                    "Spring configuration changed"
                );
                let slot = project
                    .spring
                    .slots
                    .get_mut(&jdt)
                    .filter(|s| s.configuration.generation == generation)
                    .context("Spring configuration changed")?;
                if !slot
                    .configuration
                    .index
                    .as_ref()
                    .is_some_and(|index| Arc::ptr_eq(&current, index))
                {
                    slot.configuration.index = Some(current.clone());
                    if let Some(server) = slot.server_id() {
                        project.publish_configuration(server, &current, cx);
                    }
                    cx.notify();
                }
                Ok(current)
            })?
        })
    }

    pub fn open_configuration_location(
        &mut self,
        tree: WorktreeId,
        index: &Arc<ConfigurationIndex>,
        location: Location,
        cx: &mut Context<Self>,
    ) -> Task<Result<crate::Location>> {
        if !index
            .positions
            .get(&location.path)
            .is_some_and(|keys| keys.iter().any(|(range, _)| *range == location.range))
        {
            return Task::ready(Err(anyhow::anyhow!(
                "Unknown Spring configuration location"
            )));
        }
        self.open_verified_spring_location(
            tree,
            index.index.revision,
            &index.index,
            location,
            Some(index.clone()),
            cx,
        )
    }
}

#[cfg(any(test, feature = "test-support"))]
impl ConfigurationIndex {
    pub fn synthetic(count: usize) -> Arc<Self> {
        let mut model = Model::default();
        let mut positions = BTreeMap::<PathBuf, Vec<_>>::new();
        let mut owners = BTreeMap::new();
        for i in 0..count {
            let key = format!("sample.item-{i}");
            let mut location = |path: &str| {
                let range = lsp::Range::new(Position::new(i as u32, 0), Position::new(i as u32, 5));
                let path = PathBuf::from(path);
                positions
                    .entry(path.clone())
                    .or_default()
                    .push((range, key.clone()));
                owners.insert(path.clone(), "application".to_owned());
                Location { path, range }
            };
            let property = model.property(&key);
            let base = Definition {
                source: Source {
                    path_label: "application/src/main/resources/application.yml".into(),
                    name: "application.yml".into(),
                    document: 1,
                    profile: None,
                    location: Some(location("/sample/application.yml")),
                },
                priority: 1,
                order: 0,
                value_id: 0,
                condition: None,
                file_profile: None,
                control: None,
                shape: "string".into(),
                invalid_types: Vec::new(),
                cloud: None,
            };
            if i % 2 == 0 {
                let mut variant = base.clone();
                variant.file_profile = Some("dev".into());
                variant.source.name = "application-dev.yml".into();
                variant.source.profile = Some("dev".into());
                variant.value_id = 1;
                property.definitions.push(variant);
            }
            property.definitions.push(base);
            property.setting.bindings.push(Binding {
                kind: BindingKind::Field,
                ty: Some("java.lang.String".into()),
                location: location("/sample/ClientProperties.java"),
            });
        }
        Arc::new(Self {
            index: Arc::default(),
            generation: 0,
            modules: vec!["application".into()],
            profiles: vec!["dev".into(), "prod".into()],
            omitted: 0,
            limited: false,
            models: BTreeMap::from([("application".into(), model)]),
            cloud_models: BTreeMap::new(),
            owners,
            consumers: BTreeMap::new(),
            positions,
        })
    }
}
