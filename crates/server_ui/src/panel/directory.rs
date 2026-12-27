use super::*;
use std::{
    cmp::Reverse,
    collections::{BTreeMap, HashSet},
};

pub(super) enum Row {
    Group(String, usize),
    Temporary,
    Host(Uuid),
}

impl Row {
    pub(super) fn host(&self) -> Option<Uuid> {
        match self {
            Self::Host(id) => Some(*id),
            _ => None,
        }
    }
}

pub(super) struct Record {
    pub host: Host,
    title: String,
    address: String,
    target: String,
    fields: String,
    pub ambiguous: bool,
}

impl Record {
    fn new(host: Host) -> Self {
        let title = host.title().to_lowercase();
        let address = host.address.to_ascii_lowercase();
        let target = host.target().to_ascii_lowercase();
        let environment = if host.production {
            format!("production prod {}", t("Production"))
        } else {
            String::new()
        };
        let fields = format!(
            "{title} {target} {} {} {environment}",
            groups::label(&host.group),
            host.tags
        )
        .to_lowercase();
        Self {
            host,
            title,
            address,
            target,
            fields,
            ambiguous: false,
        }
    }

    fn rank(&self, query: &str) -> Option<u8> {
        if self.title == query || self.address == query || self.target == query {
            Some(0)
        } else if self.title.starts_with(query) || self.address.starts_with(query) {
            Some(1)
        } else if query
            .split_whitespace()
            .all(|word| self.fields.contains(word))
        {
            Some(2)
        } else {
            None
        }
    }
}

// Lowercasing can expand a character (e.g. İ). Keep offsets in the original UTF-8 string.
pub(super) fn highlights(text: &str, query: &str) -> Vec<usize> {
    if query.is_empty() {
        return Vec::new();
    }
    let mut normalized = String::new();
    let mut offsets = Vec::new();
    for (index, character) in text.char_indices() {
        normalized.extend(character.to_lowercase());
        offsets.resize(normalized.len(), index);
    }
    let mut indices = Vec::new();
    for word in query.split_whitespace() {
        for (start, _) in normalized.match_indices(word) {
            if let Some(matched) = offsets.get(start..start + word.len()) {
                indices.extend_from_slice(matched);
            }
        }
    }
    indices.sort_unstable();
    indices.dedup();
    indices
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Filter {
    #[default]
    All,
    Active,
    Favorites,
    Recent,
}

#[derive(Default)]
pub(super) struct Directory {
    generation: Option<u64>,
    groups: BTreeMap<String, Vec<Uuid>>,
    temporary: Vec<Uuid>,
    pub records: HashMap<Uuid, Record>,
    pub query: String,
    pub filter: Filter,
    pub active: HashSet<Uuid>,
    folded: HashSet<String>,
    pub rows: Vec<Row>,
}

impl Directory {
    pub fn empty(&self) -> bool {
        self.records.is_empty() && self.groups.keys().all(String::is_empty)
    }

    pub fn rebuild_if_needed(&mut self, registry: &Registry, temporary: &[Host]) -> bool {
        if self.generation == Some(registry.generation)
            && self.records.len() == registry.catalog.hosts.len() + temporary.len()
            && self
                .temporary
                .iter()
                .copied()
                .eq(temporary.iter().map(|h| h.id))
            && registry
                .catalog
                .groups
                .iter()
                .all(|name| self.groups.contains_key(name))
        {
            return false;
        }

        let catalog = &registry.catalog;
        self.generation = Some(registry.generation);
        self.records.clear();
        self.temporary.clear();
        self.groups.clear();
        self.groups.insert(String::new(), Vec::new());
        for name in catalog.group_names() {
            self.groups.insert(name, Vec::new());
        }
        let mut counts = HashMap::<String, usize>::new();
        for host in &catalog.hosts {
            self.groups
                .entry(host.group.clone())
                .or_default()
                .push(host.id);
            self.records
                .insert(host.id, Record::new(catalog.resolved(host)));
        }
        for host in temporary {
            self.temporary.push(host.id);
            self.records.insert(host.id, Record::new(host.clone()));
        }
        for record in self.records.values() {
            *counts.entry(record.title.clone()).or_default() += 1;
        }
        for record in self.records.values_mut() {
            record.ambiguous = counts.get(&record.title).is_some_and(|count| *count > 1);
        }
        for members in self.groups.values_mut() {
            let key = |id: &Uuid| self.records.get(id).map(|r| (!r.host.favorite, &r.title));
            members.sort_by(|left, right| key(left).cmp(&key(right)));
        }
        true
    }

    pub fn filter_rows(
        &mut self,
        query: String,
        filter: Filter,
        active: HashSet<Uuid>,
        folded: &HashSet<String>,
        rebuilt: bool,
    ) {
        let changed = rebuilt
            || query != self.query
            || filter != self.filter
            || self.folded != *folded
            || (filter == Filter::Active && active != self.active);
        self.active = active;
        if !changed {
            return;
        }
        self.query = query;
        self.filter = filter;
        self.folded.clone_from(folded);
        self.rows.clear();
        if self.query.is_empty() && self.filter == Filter::All {
            if !self.temporary.is_empty() {
                self.rows.push(Row::Temporary);
                self.rows
                    .extend(self.temporary.iter().copied().map(Row::Host));
            }
            for (group, members) in &self.groups {
                self.rows.push(Row::Group(group.clone(), members.len()));
                if !folded.contains(group) {
                    self.rows.extend(members.iter().copied().map(Row::Host));
                }
            }
            return;
        }
        let mut matches = self
            .records
            .values()
            .filter(|record| match filter {
                Filter::All => true,
                Filter::Active => self.active.contains(&record.host.id),
                Filter::Favorites => record.host.favorite,
                Filter::Recent => record.host.last_used > 0,
            })
            .filter_map(|record| {
                let rank = record.rank(&self.query)?;
                Some((
                    rank,
                    Reverse(record.host.last_used),
                    !record.host.favorite,
                    &record.title,
                    record.host.id,
                ))
            })
            .collect::<Vec<_>>();
        matches.sort_unstable();
        self.rows
            .extend(matches.into_iter().map(|(_, _, _, _, id)| Row::Host(id)));
    }

    pub fn position(&self, selected: Option<Uuid>) -> Option<usize> {
        let id = selected?;
        self.rows.iter().position(|row| row.host() == Some(id))
    }

    pub fn next(&self, selected: Option<Uuid>, reverse: bool) -> Option<(usize, Uuid)> {
        let current = self.position(selected);
        let mut hosts = self
            .rows
            .iter()
            .enumerate()
            .filter_map(|(index, row)| Some((index, row.host()?)));
        if reverse {
            hosts
                .rev()
                .find(|(index, _)| current.is_none_or(|position| *index < position))
        } else {
            hosts.find(|(index, _)| current.is_none_or(|position| *index > position))
        }
    }
}
