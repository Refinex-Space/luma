use super::*;

fn table_name(table: &java_orm::Table) -> Option<String> {
    let mut names = Vec::new();
    for part in [
        table.catalog.as_deref(),
        table.schema.as_deref(),
        Some(&table.name),
    ]
    .into_iter()
    .flatten()
    {
        if !identifier(part) {
            return None;
        }
        names.push(part);
    }
    let name = names.join(".");
    (name.len() <= 512).then_some(name)
}

impl Selection<'_> {
    // A mapper need not declare an entity. Only follow index locations and
    // structured table metadata; full-text search includes arbitrary SQL.
    pub(super) fn persistence_links(&self, index: &OrmIndex, batch: &mut Batch) -> bool {
        let hits = self.position.map(|point| {
            let mut hits = index
                .at(self.path, point)
                .into_iter()
                .collect::<BTreeSet<_>>();
            let enclosing = hits
                .iter()
                .filter_map(|&id| index.rows.get(id))
                .filter_map(|row| index.enclosing_statement(&row.primary))
                .collect::<Vec<_>>();
            hits.extend(enclosing);
            hits
        });
        let mut selected = BTreeSet::new();
        let mut tables = BTreeSet::new();
        let mut owners = BTreeSet::new();
        let visible = |row: &Row| {
            (self.allows)(&row.primary.path)
                && row.targets.iter().all(|target| (self.allows)(&target.path))
        };
        let table = |row: &Row| row.table.as_ref().and_then(table_name);
        for (id, row) in index.rows.iter().enumerate() {
            let named = self.name.is_some_and(|name| {
                qualified(name)
                    && (table(row).is_some_and(|key| {
                        key == name
                            || (!name.contains('.')
                                && row.table.as_ref().is_some_and(|value| value.name == name))
                    }) || matches!(row.kind, Kind::Statement | Kind::Mapper | Kind::ResultMap)
                        && row.title == name)
            });
            let anchored = hits.as_ref().map_or_else(
                || {
                    row.primary.path == self.path
                        || row.targets.iter().any(|target| target.path == self.path)
                },
                |hits| hits.contains(&id),
            );
            if !(named || self.name.is_none() && anchored) {
                continue;
            }
            if !visible(row) {
                batch.reasons.insert("framework_source_filtered");
                continue;
            }
            selected.insert(id);
            if let Some(key) = table(row) {
                owners.insert((row.primary.module.as_str(), key.clone()));
                if row.table.as_ref().is_some_and(|table| table.explicit) {
                    tables.insert(key);
                }
            }
        }
        if selected.is_empty() {
            return false;
        }
        let ambiguous = self.name.is_some() && owners.len() > 1;
        if ambiguous {
            batch.reasons.insert("orm_table_ambiguous");
        }
        let before = batch.rows.len();
        for (id, row) in index.rows.iter().enumerate() {
            let direct = selected.contains(&id);
            let key = table(row);
            // Equal unqualified table names across modules do not prove that
            // the modules use the same database or even the same schema.
            if !direct
                && !(key.as_ref().is_some_and(|key| tables.contains(key))
                    && row.table.as_ref().is_some_and(|table| table.explicit)
                    && visible(row))
            {
                continue;
            }
            if !matches!(
                row.kind,
                Kind::Entity
                    | Kind::Hibernate
                    | Kind::Mapper
                    | Kind::Statement
                    | Kind::ResultMap
                    | Kind::Native
                    | Kind::Jpql
                    | Kind::Attribute
            ) {
                continue;
            }
            let confidence = match row.confidence {
                MappingConfidence::Unresolved => {
                    batch.reasons.insert("orm_mapping_unresolved");
                    "unknown"
                }
                MappingConfidence::Ambiguous => {
                    batch.reasons.insert("orm_mapping_ambiguous");
                    "candidate"
                }
                _ if !direct || ambiguous => "candidate",
                MappingConfidence::Inferred => "inferred",
                MappingConfidence::Confirmed => "resolved",
            };
            let fact = |kind, name: &str, confidence| {
                let mut fact = Fact::new(kind, name, &row.primary.path, "java_orm", confidence);
                fact.range = Some(row.primary.range);
                fact
            };
            if let Some(key) = key.as_deref() {
                let confidence = if confidence == "resolved"
                    && !row.table.as_ref().is_some_and(|table| table.explicit)
                {
                    "inferred"
                } else {
                    confidence
                };
                let mut mapping = fact("mapped_table", key, confidence);
                if qualified(&row.title) {
                    mapping = mapping.with("mapping", &row.title);
                }
                if !batch.push(mapping) {
                    break;
                }
            } else if matches!(row.kind, Kind::Statement | Kind::Native) || row.table.is_some() {
                batch.reasons.insert("orm_table_unresolved");
            }
            if !matches!(row.kind, Kind::Statement | Kind::Mapper | Kind::ResultMap)
                || !qualified(&row.title)
            {
                continue;
            }
            let mut linked = false;
            for target in &row.targets {
                if !matches!((row.primary.path.extension(), target.path.extension()),
                    (Some(from),Some(to)) if (from == "xml" && to == "java") || (from == "java" && to == "xml"))
                {
                    continue;
                }
                let mut link = fact("mapper_statement", &row.title, confidence);
                link.related = Some((target.path.clone(), target.range));
                if let Some(key) = key.as_deref() {
                    link = link.with("table", key);
                }
                if !batch.push(link) {
                    return true;
                }
                linked = true;
            }
            if direct && !linked && row.kind == Kind::Statement && row.targets.is_empty() {
                batch.reasons.insert("orm_mapping_unresolved");
                if !batch.push(fact("mapper_statement", &row.title, "unknown")) {
                    break;
                }
            }
        }
        batch.rows.len() != before
    }
}
