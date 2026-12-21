use super::query::{self, Query};
use super::*;

const ROW_LIMIT: usize = 24_000;
const TARGET_LIMIT: usize = 64;

fn dependencies(model: &JavaProjectSnapshot, module: &Path, test: bool) -> BTreeSet<PathBuf> {
    let mut seen = BTreeSet::new();
    let mut pending = vec![module.to_owned()];
    while let Some(path) = pending.pop() {
        if !seen.insert(path.clone()) {
            continue;
        }
        if let Some(modules) = model.graph().dependencies(&path)
            && let Some(source) = model.module(&path)
        {
            for edge in modules {
                let Some(name) = model.module(edge).and_then(|item| item.name.as_ref()) else {
                    continue;
                };
                if source.dependencies.iter().any(|reference| {
                    reference.project == *name
                        && (test && module == path
                            || !(reference.test
                                || matches!(
                                    reference.scope.as_deref(),
                                    Some("test" | "testCompile" | "testRuntime")
                                )))
                }) {
                    pending.push(edge.clone());
                }
            }
        }
    }
    seen
}

pub(super) fn related_modules(model: &JavaProjectSnapshot, module: &Path) -> BTreeSet<PathBuf> {
    let mut result = model.graph().affected(&BTreeSet::from([module.to_owned()]));
    let mut pending = result.iter().cloned().collect::<Vec<_>>();
    while let Some(next) = pending.pop() {
        for dependency in model.graph().dependencies(&next).into_iter().flatten() {
            if result.insert(dependency.clone()) {
                pending.push(dependency.clone());
            }
        }
    }
    result
}

struct Rows {
    data: Vec<Row>,
    remaining: usize,
    partial: bool,
}
impl Rows {
    fn add(&mut self, mut row: Row) {
        if self.data.len() >= ROW_LIMIT || self.remaining == 0 {
            self.partial = true;
            return;
        }
        if row.targets.len() > TARGET_LIMIT {
            row.targets.truncate(TARGET_LIMIT);
            row.confidence = Confidence::Ambiguous;
            self.partial = true;
        }
        let size = row.title.len()
            + row.detail.len()
            + row.sql.as_ref().map_or(0, String::len)
            + row.primary.path.as_os_str().len()
            + row.primary.module.len()
            + row.table.as_ref().map_or(0, |table| {
                table.name.len()
                    + [&table.column, &table.schema, &table.catalog]
                        .into_iter()
                        .flatten()
                        .map(String::len)
                        .sum::<usize>()
            })
            + row
                .targets
                .iter()
                .map(|site| site.module.len() + site.path.as_os_str().len() + 64)
                .sum::<usize>();
        if size > self.remaining || row.title.len() > 4096 || row.detail.len() > 8192 {
            self.partial = true;
            return;
        }
        self.remaining -= size;
        self.data.push(row);
    }
}

impl Row {
    pub(super) fn issue(site: Site, detail: &str) -> Self {
        Self::new(Kind::Issue, site, detail, "").confidence(Confidence::Unresolved)
    }
    fn new(kind: Kind, primary: Site, title: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            kind,
            primary,
            title: title.into(),
            detail: detail.into(),
            sql: None,
            table: None,
            targets: Vec::new(),
            confidence: Confidence::Confirmed,
        }
    }
    fn confidence(mut self, confidence: Confidence) -> Self {
        self.confidence = confidence;
        self
    }
    fn table(mut self, table: Option<Table>) -> Self {
        self.table = table;
        self
    }
    fn link(&mut self, site: Option<Site>) {
        if let Some(site) = site
            && site != self.primary
            && !self.targets.contains(&site)
            && self.targets.len() <= TARGET_LIMIT
        {
            self.targets.push(site);
        }
    }
    fn candidates(&mut self, sites: impl Iterator<Item = Site>) {
        let mut count = 0;
        for site in sites.take(TARGET_LIMIT + 1) {
            count += 1;
            self.link(Some(site));
        }
        self.confidence = match count {
            0 => Confidence::Unresolved,
            1 => self.confidence,
            _ => Confidence::Ambiguous,
        };
    }
}

impl Table {
    fn column(&self, name: Option<&str>, explicit: bool) -> Self {
        let mut table = self.clone();
        table.column = name.map(str::to_owned);
        table.explicit &= explicit;
        table
    }
}

impl JavaType {
    fn table(&self) -> Option<Table> {
        if [&self.table, &self.catalog, &self.schema]
            .into_iter()
            .flatten()
            .any(|s| s.len() > 512 || s.chars().any(char::is_control))
        {
            return None;
        }
        let name = self.table.clone()?;
        Some(Table {
            name,
            schema: self.schema.clone(),
            catalog: self.catalog.clone(),
            column: None,
            explicit: self.explicit_table,
        })
    }
    fn evidence(&self) -> Confidence {
        if self.uncertain {
            Confidence::Inferred
        } else {
            Confidence::Confirmed
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum XmlRole {
    Fragment,
    Select,
    Result,
    Parameter,
}
impl XmlRole {
    fn kind(self) -> Kind {
        match self {
            Self::Fragment | Self::Select => Kind::Statement,
            Self::Result => Kind::ResultMap,
            Self::Parameter => Kind::Parameter,
        }
    }
    fn mapping(parameter: bool) -> Self {
        if parameter {
            Self::Parameter
        } else {
            Self::Result
        }
    }
}

struct Resolver<'a> {
    files: &'a [File],
    visible: BTreeMap<(&'a Path, bool), BTreeSet<PathBuf>>,
    types: BTreeMap<&'a str, Vec<&'a JavaType>>,
    entities: BTreeMap<&'a str, Vec<(usize, &'a JavaType)>>,
    by_table: BTreeMap<String, Vec<&'a JavaType>>,
    overrides: BTreeMap<&'a str, Vec<(usize, &'a xml::Entity)>>,
    references: BTreeMap<(XmlRole, String), Vec<(usize, Range)>>,
    statements: BTreeMap<String, Vec<(usize, Option<&'a str>)>>,
}

fn mybatis_alias(value: &str) -> Option<String> {
    let name = value.to_ascii_lowercase();
    let (base, array) = name
        .strip_suffix("[]")
        .map_or((name.as_str(), ""), |base| (base, "[]"));
    let resolved = match base {
        "string" => "java.lang.String",
        "long" => "java.lang.Long",
        "int" | "integer" => "java.lang.Integer",
        "char" | "character" => "java.lang.Character",
        "byte" => "java.lang.Byte",
        "short" => "java.lang.Short",
        "double" => "java.lang.Double",
        "float" => "java.lang.Float",
        "boolean" => "java.lang.Boolean",
        "_long" => "long",
        "_integer" | "_int" => "int",
        "_char" | "_character" => "char",
        "_short" => "short",
        "_byte" => "byte",
        "_float" => "float",
        "_double" => "double",
        "_boolean" => "boolean",
        "date" => "java.util.Date",
        "decimal" | "bigdecimal" => "java.math.BigDecimal",
        "biginteger" => "java.math.BigInteger",
        "object" => "java.lang.Object",
        _ if !array.is_empty() => return None,
        "map" => "java.util.Map",
        "hashmap" => "java.util.HashMap",
        "list" => "java.util.List",
        "arraylist" => "java.util.ArrayList",
        "collection" => "java.util.Collection",
        "iterator" => "java.util.Iterator",
        "resultset" => "java.sql.ResultSet",
        _ => return None,
    };
    Some(format!("{resolved}{array}"))
}

fn qualified(namespace: &str, token: &str) -> String {
    if token.contains('.') || namespace.is_empty() {
        token.to_owned()
    } else {
        format!("{namespace}.{token}")
    }
}

impl<'a> Resolver<'a> {
    fn site(&self, id: usize, range: Range) -> Option<Site> {
        self.files.get(id)?.site(range)
    }
    fn class(&self, ty: &JavaType) -> Option<Site> {
        self.site(ty.id, ty.range)
    }
    fn visible(&self, from: usize, to: usize) -> bool {
        let (Some(source), Some(target)) = (self.files.get(from), self.files.get(to)) else {
            return false;
        };
        (!target.test || source.test && source.module == target.module)
            && self
                .visible
                .get(&(source.module.as_path(), source.test))
                .is_some_and(|modules| modules.contains(&target.module))
    }
    fn matching(&self, from: usize, name: &str) -> Vec<&'a JavaType> {
        self.types
            .get(name)
            .into_iter()
            .flatten()
            .copied()
            .filter(|ty| self.visible(from, ty.id))
            .take(TARGET_LIMIT + 1)
            .collect()
    }
    fn has_mapping(&self, file: usize, ty: &JavaType) -> bool {
        self.overrides
            .get(ty.name.as_str())
            .is_some_and(|items| items.iter().any(|(id, _)| self.visible(file, *id)))
    }
    fn entity(&self, from: usize, name: &str) -> Vec<&'a JavaType> {
        let mut types: Vec<&JavaType> = Vec::new();
        for &(id, ty) in self.entities.get(name).into_iter().flatten() {
            if self.visible(from, id)
                && self.visible(from, ty.id)
                && !types.iter().any(|old| std::ptr::eq(*old, ty))
            {
                types.push(ty);
                if types.len() > TARGET_LIMIT {
                    break;
                }
            }
        }
        if types.is_empty() && name.contains('.') {
            types = self
                .matching(from, name)
                .into_iter()
                .filter(|ty| ty.entity.is_some() || self.has_mapping(from, ty))
                .collect();
        }
        types
    }
    fn physical(&self, from: usize, ty: &JavaType) -> Option<Table> {
        let choices = self
            .overrides
            .get(ty.name.as_str())
            .into_iter()
            .flatten()
            .filter(|(file, _)| self.visible(from, *file))
            .collect::<Vec<_>>();
        match choices.as_slice() {
            [(_, entity)] => xml_table(entity).or_else(|| ty.table()),
            [] => ty.table(),
            _ => None,
        }
    }
    fn property(&self, ty: &JavaType, name: &str) -> Option<Site> {
        let property = ty.properties.iter().find(|p| p.name == name)?;
        self.site(property.source.unwrap_or(ty.id), property.range)
    }
    fn member(&self, ty: &JavaType, m: &Method) -> Option<Site> {
        self.site(m.source.unwrap_or(ty.id), m.range)
    }
    fn from_table(&self, file: usize, table: &Table) -> Vec<&'a JavaType> {
        self.by_table
            .get(&table.name.to_ascii_lowercase())
            .into_iter()
            .flatten()
            .copied()
            .filter(|ty| {
                self.visible(file, ty.id)
                    && self.physical(file, ty).is_some_and(|other| {
                        other.name == table.name
                            && other.schema == table.schema
                            && other.catalog == table.catalog
                    })
            })
            .take(TARGET_LIMIT + 1)
            .collect()
    }

    fn add_type(&self, ty: &'a JavaType, rows: &mut Rows) {
        let Some(site) = self.class(ty) else {
            rows.partial = true;
            return;
        };
        let evidence = ty.evidence();
        if let Some(entity) = &ty.entity {
            let table = self.physical(ty.id, ty);
            let mut row = Row::new(Kind::Entity, site.clone(), entity, &ty.name)
                .table(table.clone())
                .confidence(evidence);
            if self.entity(ty.id, entity).len() > 1 {
                row.confidence = Confidence::Ambiguous;
            }
            for (file, mapping) in self.overrides.get(ty.name.as_str()).into_iter().flatten() {
                if self.visible(ty.id, *file) {
                    row.link(self.site(*file, mapping.class.range));
                }
            }
            rows.add(row);
            let mut overrides = BTreeMap::<&str, Vec<(usize, &xml::Field)>>::new();
            for (file, mapping) in self.overrides.get(ty.name.as_str()).into_iter().flatten() {
                if self.visible(ty.id, *file) {
                    for field in &mapping.fields {
                        overrides
                            .entry(&field.property.value)
                            .or_default()
                            .push((*file, field));
                    }
                }
            }
            for property in &ty.properties {
                let Some(primary) = self.site(property.source.unwrap_or(ty.id), property.range)
                else {
                    rows.partial = true;
                    continue;
                };
                let title = format!("{entity}.{}", property.name);
                if let Some(fields) = overrides.get(property.name.as_str()) {
                    let kind = if property.relation.is_some() {
                        Kind::Relation
                    } else {
                        Kind::Attribute
                    };
                    let mut row = Row::new(kind, primary, title, i18n::t("XML mapping override"));
                    row.candidates(
                        fields
                            .iter()
                            .filter_map(|(file, field)| self.site(*file, field.property.range)),
                    );
                    if let [(file, field)] = fields.as_slice() {
                        if let Some(column) = &field.column
                            && !matches!(
                                field.relation.as_deref(),
                                Some("OneToMany" | "ManyToMany")
                            )
                        {
                            row.table = table.as_ref().map(|t| t.column(Some(&column.value), true));
                        }
                        if let Some(target) = &field.target {
                            row.candidates(
                                self.matching(*file, &target.value)
                                    .iter()
                                    .filter_map(|t| self.class(t)),
                            );
                        }
                    } else {
                        row.confidence = Confidence::Ambiguous;
                    }
                    rows.add(row);
                    continue;
                }
                if let Some(relation) = &property.relation {
                    let mut detail = format!("{relation} · {}", property.ty);
                    let mut column = None;
                    if let Some(name) = &property.join_column {
                        detail.push_str(&format!(" · @JoinColumn({name})"));
                        if matches!(relation.as_str(), "ManyToOne" | "OneToOne") {
                            column = table.as_ref().map(|t| t.column(Some(name), true));
                        }
                    }
                    if let Some(mapped) = &property.mapped_by {
                        detail.push_str(&format!(" · mappedBy={mapped}"));
                    }
                    let mut row = Row::new(Kind::Relation, primary, title, detail)
                        .confidence(evidence)
                        .table(column);
                    let candidates = property
                        .target
                        .as_deref()
                        .map(|name| self.matching(ty.id, name))
                        .unwrap_or_default();
                    row.candidates(candidates.iter().filter_map(|target| self.class(target)));
                    if let [target] = candidates.as_slice()
                        && let Some(mapped) = &property.mapped_by
                    {
                        let field = self.property(target, mapped);
                        if field.is_none() {
                            row.confidence = Confidence::Unresolved;
                        }
                        row.link(field);
                    }
                    rows.add(row);
                } else {
                    let mut detail = format!("{} · {}", property.ty, property.access);
                    if property.id {
                        detail.push_str(" · @Id");
                    }
                    if let Some(strategy) = &property.generated {
                        detail.push_str(&format!(" · @GeneratedValue({strategy})"));
                    }
                    let column = table
                        .as_ref()
                        .map(|t| t.column(property.column.as_deref(), property.explicit_column));
                    if let Some(name) = &property.column {
                        detail.push_str(&format!(" · {name}"));
                    }
                    rows.add(
                        Row::new(Kind::Attribute, primary, title, detail)
                            .confidence(evidence)
                            .table(column),
                    );
                }
            }
        }
        if let Some(name) = &ty.repository {
            let domain = self.matching(ty.id, name);
            let mut row =
                Row::new(Kind::Repository, site.clone(), &ty.name, name).confidence(evidence);
            row.candidates(domain.iter().filter_map(|t| self.class(t)));
            if let [target] = domain.as_slice() {
                row.table = self.physical(ty.id, target);
                if target.entity.is_none() && !self.has_mapping(ty.id, target) {
                    row.confidence = Confidence::Inferred;
                }
            }
            rows.add(row);
            for method in &ty.methods {
                let Some(location) = self.member(ty, method) else {
                    rows.partial = true;
                    continue;
                };
                let title = format!("{}.{}", ty.name, method.name);
                if let Some(query) = &method.query {
                    let kind = if method.native_query {
                        Kind::Native
                    } else {
                        Kind::Jpql
                    };
                    let mut row =
                        Row::new(kind, location, title, signature(method)).confidence(evidence);
                    self.query(&mut row, ty.id, query, method.native_query);
                    rows.add(row);
                } else if let Some(parts) = query::derived(&method.name) {
                    let mut row = Row::new(Kind::Derived, location, title, signature(method))
                        .confidence(Confidence::Inferred);
                    if let [target] = domain.as_slice() {
                        row.table = self.physical(ty.id, target);
                        self.derived(&mut row, target, parts);
                    } else {
                        row.candidates(domain.iter().filter_map(|t| self.class(t)));
                    }
                    rows.add(row);
                }
            }
        }
        if ty.mapper {
            rows.add(Row::new(Kind::Mapper, site, &ty.name, "@Mapper").confidence(evidence));
        }
        for method in &ty.methods {
            if let Some(sql) = &method.sql
                && let Some(site) = self.member(ty, method)
            {
                let mut row = Row::new(
                    Kind::Statement,
                    site,
                    format!("{}.{}", ty.name, method.name),
                    format!(
                        "{} · {}",
                        method.statement.as_deref().unwrap_or("SQL"),
                        signature(method)
                    ),
                )
                .confidence(evidence);
                self.query(&mut row, ty.id, sql, true);
                rows.add(row);
            }
        }
    }

    fn field_path<'t>(
        &self,
        source: &'t JavaType,
        part: &str,
    ) -> Option<(&'t Property, Option<&'a JavaType>)> {
        let property = source.properties.iter().find(|p| p.name == part)?;
        let ty = property.target.as_deref().unwrap_or(&property.ty);
        let candidates = self.matching(source.id, ty);
        let next = match candidates.as_slice() {
            [one] => Some(*one),
            _ => None,
        };
        Some((property, next))
    }

    fn derived(&self, row: &mut Row, domain: &'a JavaType, parts: Vec<&str>) {
        let mut paths = Vec::new();
        for part in parts {
            let mut owner = Some(domain);
            let mut path = Vec::new();
            for segment in part.split('_') {
                let mut rest = segment;
                while !rest.is_empty() {
                    if path.len() >= 16 {
                        row.confidence = Confidence::Unresolved;
                        return;
                    }
                    let Some(current) = owner else {
                        row.confidence = Confidence::Unresolved;
                        break;
                    };
                    let mut resolved = None;
                    for end in std::iter::once(rest.len()).chain(
                        rest.char_indices()
                            .rev()
                            .filter(|(offset, c)| *offset > 0 && c.is_uppercase())
                            .map(|(offset, _)| offset),
                    ) {
                        let Some(prefix) = rest.get(..end) else {
                            continue;
                        };
                        let name = query::uncapitalize(prefix);
                        if let Some((field, next)) = self.field_path(current, &name) {
                            resolved = Some((end, field, next));
                            break;
                        }
                    }
                    let Some((end, property, next)) = resolved else {
                        row.confidence = Confidence::Unresolved;
                        break;
                    };
                    row.link(self.site(property.source.unwrap_or(current.id), property.range));
                    path.push(property.name.clone());
                    owner = next;
                    rest = rest.get(end..).unwrap_or_default();
                }
            }
            if !path.is_empty() {
                paths.push(path.join("."));
            }
        }
        if !paths.is_empty() {
            row.detail.push_str(" · ");
            row.detail.push_str(&paths.join(", "));
        }
    }

    fn query(&self, row: &mut Row, file: usize, sql: &str, native: bool) {
        let Some(query) = Query::parse(sql) else {
            row.confidence = Confidence::Unresolved;
            return;
        };
        row.sql = Some(query.preview.clone());
        if !query.parameters.is_empty() {
            row.detail.push_str(&format!(
                " · :{}",
                query
                    .parameters
                    .iter()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", :")
            ));
        }
        if query.dynamic {
            row.confidence = row.confidence.max(Confidence::Inferred);
        }
        if native {
            if let Some(table) = query.native_table() {
                let mapped = self.from_table(file, &table);
                if mapped.len() > 1 {
                    row.confidence = Confidence::Ambiguous;
                }
                for ty in mapped {
                    row.link(self.class(ty));
                }
                row.table = Some(table);
            }
            return;
        }
        let mut aliases = BTreeMap::<String, &JavaType>::new();
        if query.roots.is_empty() {
            row.confidence = Confidence::Unresolved;
            return;
        }
        for (name, alias) in &query.roots {
            let mut related = Vec::new();
            if let Some((root, field)) = name.split_once('.')
                && let Some(parent) = aliases.get(root)
            {
                if let Some((property, Some(child))) = self.field_path(parent, field) {
                    row.link(self.site(property.source.unwrap_or(parent.id), property.range));
                    related.push(child);
                }
            } else {
                related = self.entity(file, name);
            }
            if let [ty] = related.as_slice() {
                if row.table.is_none() {
                    row.table = self.physical(file, ty);
                }
                aliases.insert(alias.as_ref().unwrap_or(name).clone(), ty);
                row.link(self.class(ty));
            } else {
                row.candidates(related.iter().filter_map(|t| self.class(t)));
            }
        }
        for parts in &query.paths {
            let Some((alias, fields)) = parts.split_first() else {
                continue;
            };
            let Some(&mut_owner) = aliases.get(alias) else {
                continue;
            };
            let mut current = Some(mut_owner);
            for field in fields {
                let Some(owner) = current else {
                    row.confidence = Confidence::Unresolved;
                    break;
                };
                let Some((p, next)) = self.field_path(owner, field) else {
                    row.confidence = Confidence::Unresolved;
                    break;
                };
                row.link(self.site(p.source.unwrap_or(owner.id), p.range));
                current = next;
            }
        }
    }

    fn reference(
        &self,
        out: &mut Rows,
        file: usize,
        namespace: &str,
        token: &xml::Token,
        role: XmlRole,
    ) {
        let name = qualified(namespace, &token.value);
        let Some(site) = self.site(file, token.range) else {
            out.partial = true;
            return;
        };
        let mut row = Row::new(role.kind(), site, &name, i18n::t("XML reference"));
        let candidates = self
            .references
            .get(&(role, name))
            .into_iter()
            .flatten()
            .filter(|(id, _)| self.visible(file, *id))
            .filter_map(|(id, range)| self.site(*id, *range));
        row.candidates(candidates);
        out.add(row);
    }

    fn xml_type(
        &self,
        out: &mut Rows,
        file: usize,
        token: &xml::Token,
        label: &str,
    ) -> Option<&'a JavaType> {
        let primary = self.site(file, token.range)?;
        if label != "namespace"
            && let Some(alias) = mybatis_alias(&token.value)
        {
            let kind = if label.starts_with("parameter") {
                Kind::Parameter
            } else {
                Kind::ResultMap
            };
            out.add(Row::new(
                kind,
                primary,
                &token.value,
                format!("{label} · {alias}"),
            ));
            return None;
        }
        let mut matches = self.matching(file, &token.value);
        if label == "namespace" {
            matches.retain(|ty| ty.kind == "interface");
        }
        let mut row = Row::new(Kind::Mapper, primary, &token.value, label);
        row.candidates(matches.iter().filter_map(|ty| self.class(ty)));
        let found = if let [one] = matches.as_slice() {
            row.table = self.physical(file, one);
            Some(*one)
        } else {
            None
        };
        out.add(row);
        found
    }

    fn xml_fields(
        &self,
        out: &mut Rows,
        file: usize,
        ty: Option<&'a JavaType>,
        table: Option<&Table>,
        fields: &[xml::Field],
        kind: Kind,
    ) {
        // A MyBatis result label may be an alias. Only compare labels
        // corroborated by the effective field mapping with database metadata.
        let mut columns = BTreeMap::new();
        if kind != Kind::Attribute
            && let Some(ty) = ty
        {
            for property in &ty.properties {
                if property.explicit_column {
                    columns.insert(property.name.as_str(), property.column.as_deref());
                }
            }
            for (owner, entity) in self.overrides.get(ty.name.as_str()).into_iter().flatten() {
                if self.visible(file, *owner) {
                    for override_field in &entity.fields {
                        let column = override_field
                            .column
                            .as_ref()
                            .map(|value| value.value.as_str());
                        columns.insert(override_field.property.value.as_str(), column);
                    }
                }
            }
        }
        for field in fields {
            let Some(site) = self.site(file, field.property.range) else {
                out.partial = true;
                continue;
            };
            let mut detail = Vec::new();
            let column = field.column.as_ref().map(|c| c.value.as_str());
            if let Some(name) = column {
                detail.push(name);
            }
            if field.id {
                detail.push("ID");
            }
            if let Some(strategy) = &field.generated {
                detail.push(strategy);
            }
            if let Some(relation) = &field.relation {
                detail.push(relation);
            }
            if let Some(target) = &field.target {
                detail.push(&target.value);
            }
            let mut row = Row::new(kind, site, &field.property.value, detail.join(" · "));
            let table = table.filter(|_| {
                kind == Kind::Attribute
                    || column.is_some_and(|name| {
                        columns
                            .get(field.property.value.as_str())
                            .copied()
                            .flatten()
                            == Some(name)
                    })
            });
            if let Some(ty) = ty
                && let Some(property) = self.property(ty, &field.property.value)
            {
                row.link(Some(property));
                if let Some(column) = &field.column
                    && let Some(position) = self.site(file, column.range)
                {
                    let mut link = Row::new(kind, position, &column.value, &field.property.value);
                    link.targets.clone_from(&row.targets);
                    if !matches!(field.relation.as_deref(), Some("OneToMany" | "ManyToMany")) {
                        link.table = table.map(|t| t.column(Some(&column.value), true));
                    }
                    out.add(link);
                }
            } else {
                row.confidence = Confidence::Unresolved;
            }
            if let Some(target) = &field.target {
                let choices = self.matching(file, &target.value);
                if let Some(source) = self.site(file, target.range) {
                    let mut class =
                        Row::new(Kind::Relation, source, &target.value, &field.property.value);
                    class.candidates(choices.iter().filter_map(|ty| self.class(ty)));
                    out.add(class);
                }
            }
            if !matches!(field.relation.as_deref(), Some("OneToMany" | "ManyToMany")) {
                row.table = table.map(|t| t.column(column, column.is_some()));
            }
            out.add(row);
        }
    }

    fn xml_entity(&self, out: &mut Rows, file: usize, entity: &xml::Entity, hibernate: bool) {
        let Some(site) = self.site(file, entity.class.range) else {
            out.partial = true;
            return;
        };
        let mut row = Row::new(
            if hibernate {
                Kind::Hibernate
            } else {
                Kind::Entity
            },
            site,
            &entity.class.value,
            entity.name.as_ref().map_or("", |t| t.value.as_str()),
        );
        let owners = self.matching(file, &entity.class.value);
        row.candidates(owners.iter().filter_map(|ty| self.class(ty)));
        let ty = match owners.as_slice() {
            [ty] => Some(*ty),
            _ => None,
        };
        let table = xml_table(entity).or_else(|| ty.and_then(JavaType::table));
        row.table = table.clone();
        if let Some(table) = &entity.table
            && let Some(site) = self.site(file, table.range)
        {
            let mut link = Row::new(Kind::Attribute, site, &table.value, &entity.class.value)
                .table(row.table.clone());
            link.targets.clone_from(&row.targets);
            link.confidence = row.confidence;
            out.add(link);
        }
        out.add(row);
        self.xml_fields(
            out,
            file,
            ty,
            table.as_ref(),
            &entity.fields,
            Kind::Attribute,
        );
    }

    fn xml_statement(
        &self,
        out: &mut Rows,
        file: usize,
        document: &xml::Document,
        statement: &xml::Statement,
        mapper: Option<&'a JavaType>,
    ) {
        let namespace = document.namespace.as_ref().map_or("", |v| v.value.as_str());
        let Some(site) = self.site(file, statement.id.range) else {
            out.partial = true;
            return;
        };
        let id = qualified(namespace, &statement.id.value);
        let kind = match statement.kind.as_str() {
            "hql" | "jpql" => Kind::Jpql,
            "native" => Kind::Native,
            _ => Kind::Statement,
        };
        let mut detail = statement.kind.to_uppercase();
        if let Some(database) = &statement.database_id {
            detail.push_str(&format!(" · databaseId={database}"));
        }
        if statement.dynamic {
            detail.push_str(" · ");
            detail.push_str(i18n::t("Dynamic SQL template"));
        }
        let mut row = Row::new(kind, site, &id, detail);
        let mut method = None;
        if document.kind == xml::Kind::MyBatis {
            let variants = if statement.kind == "sql" {
                self.references
                    .get(&(XmlRole::Fragment, id.clone()))
                    .map_or(0, Vec::len)
            } else {
                self.statements
                    .get(&id)
                    .into_iter()
                    .flatten()
                    .filter(|(other, _)| self.visible(file, *other) || self.visible(*other, file))
                    .take(2)
                    .count()
            };
            if statement.kind != "sql" {
                let methods = mapper
                    .into_iter()
                    .flat_map(|ty| ty.methods.iter().map(move |m| (ty, m)))
                    .filter(|(_, m)| m.name == statement.id.value)
                    .collect::<Vec<_>>();
                row.candidates(methods.iter().filter_map(|(ty, m)| self.member(ty, m)));
                if let [(ty, m)] = methods.as_slice() {
                    method = Some((*ty, *m));
                    row.detail.push_str(&format!(" · {}", signature(m)));
                    if m.sql.is_some() {
                        row.confidence = Confidence::Ambiguous;
                    }
                }
            }
            if variants > 1 {
                row.confidence = Confidence::Ambiguous;
            } else if statement.database_id.is_some() || statement.dynamic {
                row.confidence = row.confidence.max(Confidence::Inferred);
            }
            if let Some(query) = Query::parse(&statement.sql) {
                row.table = query.native_table();
                row.sql = Some(query.preview);
            } else {
                out.partial = true;
            }
            for token in &statement.includes {
                self.reference(out, file, namespace, token, XmlRole::Fragment);
            }
            for token in &statement.result_maps {
                self.reference(out, file, namespace, token, XmlRole::Result);
            }
            if let Some(token) = &statement.parameter_map {
                self.reference(out, file, namespace, token, XmlRole::Parameter);
            }
            if let Some(ty) = &statement.parameter_type {
                self.xml_type(out, file, ty, "parameterType");
            }
            if let Some(ty) = &statement.result_type {
                self.xml_type(out, file, ty, "resultType");
            }
            for parameter in &statement.parameters {
                let Some(site) = self.site(file, parameter.name.range) else {
                    out.partial = true;
                    continue;
                };
                let mut link = Row::new(Kind::Parameter, site, &parameter.name.value, &id)
                    .confidence(Confidence::Unresolved);
                if parameter.dynamic {
                    link.detail.push_str(" · ");
                    link.detail.push_str(i18n::t("Dynamic SQL template"));
                } else if let Some((ty, m)) = method {
                    let mut parts = parameter.name.value.split('.');
                    let binding = parts.next().unwrap_or_default();
                    if let Some(index) = m.params.iter().position(|name| name == binding) {
                        link.link(self.member(ty, m));
                        link.confidence = Confidence::Inferred;
                        if let Some(property) = parts.next()
                            && let Some(param_type) = m.param_types.get(index)
                            && let [target] = self.matching(file, param_type).as_slice()
                        {
                            link.link(self.property(target, property));
                        }
                    }
                }
                out.add(link);
            }
        } else {
            if let Some(owner) = &statement.owner {
                for ty in self.matching(file, &owner.value) {
                    row.link(self.class(ty));
                }
            }
            self.query(&mut row, file, &statement.sql, kind == Kind::Native);
        }
        out.add(row);
    }

    fn document(&self, out: &mut Rows, file: usize, doc: &xml::Document) {
        let namespace = doc.namespace.as_ref().map_or("", |n| n.value.as_str());
        let mapper = doc
            .namespace
            .as_ref()
            .and_then(|token| self.xml_type(out, file, token, "namespace"))
            .filter(|ty| ty.kind == "interface");
        for entity in &doc.entities {
            self.xml_entity(out, file, entity, doc.kind == xml::Kind::Hibernate);
        }
        for map in &doc.maps {
            let kind = if map.parameter {
                Kind::Parameter
            } else {
                Kind::ResultMap
            };
            let ty = map.ty.as_ref().and_then(|token| {
                self.xml_type(
                    out,
                    file,
                    token,
                    if map.parameter {
                        "parameterMap"
                    } else {
                        "resultMap"
                    },
                )
            });
            let table = ty.and_then(|ty| self.physical(file, ty));
            if let Some(site) = self.site(file, map.id.range) {
                let mut row = Row::new(
                    kind,
                    site,
                    qualified(namespace, &map.id.value),
                    map.ty.as_ref().map_or("", |t| t.value.as_str()),
                )
                .table(table.clone());
                row.link(ty.and_then(|ty| self.class(ty)));
                out.add(row);
            }
            if let Some(token) = &map.extends {
                self.reference(out, file, namespace, token, XmlRole::mapping(map.parameter));
            }
            self.xml_fields(out, file, ty, table.as_ref(), &map.fields, kind);
            for field in &map.fields {
                if let Some(token) = &field.select {
                    self.reference(out, file, namespace, token, XmlRole::Select);
                }
                if let Some(token) = &field.result_map {
                    self.reference(out, file, namespace, token, XmlRole::Result);
                }
            }
        }
        for statement in &doc.statements {
            self.xml_statement(out, file, doc, statement, mapper);
        }
    }
}

fn xml_table(entity: &xml::Entity) -> Option<Table> {
    if [&entity.table, &entity.catalog, &entity.schema]
        .into_iter()
        .flatten()
        .any(|s| s.value.len() > 512 || s.value.chars().any(char::is_control))
    {
        return None;
    }
    Some(Table {
        name: entity.table.as_ref()?.value.clone(),
        schema: entity.schema.as_ref().map(|s| s.value.clone()),
        catalog: entity.catalog.as_ref().map(|s| s.value.clone()),
        column: None,
        explicit: true,
    })
}

fn signature(method: &Method) -> String {
    let params = method
        .params
        .iter()
        .zip(&method.param_types)
        .map(|(name, ty)| format!("{ty} {name}"))
        .collect::<Vec<_>>()
        .join(", ");
    format!("{}({params}) → {}", method.name, method.ty)
}

pub(super) fn resolve(
    model: &JavaProjectSnapshot,
    files: &[File],
    types: &mut [JavaType],
    documents: &[(usize, xml::Document)],
    partial: &mut bool,
) -> Vec<Row> {
    resolve_visible(files, types, documents, partial, |file| {
        dependencies(model, &file.module, file.test)
    })
}

fn resolve_visible(
    files: &[File],
    types: &mut [JavaType],
    documents: &[(usize, xml::Document)],
    partial: &mut bool,
    visibility: impl Fn(&File) -> BTreeSet<PathBuf>,
) -> Vec<Row> {
    let mut graph = Resolver {
        files,
        visible: BTreeMap::new(),
        types: BTreeMap::new(),
        entities: BTreeMap::new(),
        by_table: BTreeMap::new(),
        overrides: BTreeMap::new(),
        references: BTreeMap::new(),
        statements: BTreeMap::new(),
    };
    for file in files {
        graph
            .visible
            .entry((file.module.as_path(), file.test))
            .or_insert_with(|| visibility(file));
    }
    for ty in types.iter_mut() {
        let previous = ty.properties.len() + ty.methods.len();
        ty.properties.retain(|p| {
            p.source.is_none_or(|id| graph.visible(ty.id, id))
                && p.name.len() <= 512
                && p.column.as_ref().is_none_or(|n| n.len() <= 512)
                && p.join_column.as_ref().is_none_or(|n| n.len() <= 512)
        });
        ty.methods
            .retain(|m| m.source.is_none_or(|id| graph.visible(ty.id, id)) && m.name.len() <= 512);
        if ty.properties.len() + ty.methods.len() != previous {
            ty.uncertain = true;
            *partial = true;
        }
    }
    for ty in types.iter() {
        if graph.class(ty).is_none() {
            *partial = true;
            continue;
        }
        graph.types.entry(&ty.name).or_default().push(ty);
        if let Some(entity) = &ty.entity {
            graph.entities.entry(entity).or_default().push((ty.id, ty));
            if let Some(table) = &ty.table {
                graph
                    .by_table
                    .entry(table.to_ascii_lowercase())
                    .or_default()
                    .push(ty);
            }
        }
    }
    for (id, doc) in documents {
        let namespace = doc.namespace.as_ref().map_or("", |v| v.value.as_str());
        if doc.kind == xml::Kind::MyBatis {
            // MyBatis keeps <sql> definitions in a separate namespace from
            // executable statements. A nested select may only refer to a query.
            for statement in &doc.statements {
                let key = qualified(namespace, &statement.id.value);
                let role = match statement.kind.as_str() {
                    "sql" => Some(XmlRole::Fragment),
                    "select" => Some(XmlRole::Select),
                    _ => None,
                };
                if let Some(role) = role {
                    graph
                        .references
                        .entry((role, key.clone()))
                        .or_default()
                        .push((*id, statement.id.range));
                }
                if statement.kind != "sql" {
                    graph
                        .statements
                        .entry(key)
                        .or_default()
                        .push((*id, statement.database_id.as_deref()));
                }
            }
            for map in &doc.maps {
                graph
                    .references
                    .entry((
                        XmlRole::mapping(map.parameter),
                        qualified(namespace, &map.id.value),
                    ))
                    .or_default()
                    .push((*id, map.id.range));
            }
        }
        for entity in &doc.entities {
            graph
                .overrides
                .entry(&entity.class.value)
                .or_default()
                .push((*id, entity));
            let candidates = graph.matching(*id, &entity.class.value);
            if let [ty] = candidates.as_slice() {
                let name = entity
                    .name
                    .as_ref()
                    .map(|n| n.value.as_str())
                    .unwrap_or_else(|| entity.class.value.rsplit('.').next().unwrap_or_default());
                graph.entities.entry(name).or_default().push((*id, *ty));
                if let Some(table) = &entity.table {
                    let entries = graph
                        .by_table
                        .entry(table.value.to_ascii_lowercase())
                        .or_default();
                    if !entries.iter().any(|entry| std::ptr::eq(*entry, *ty)) {
                        entries.push(*ty);
                    }
                }
            }
        }
    }
    let mut out = Rows {
        data: Vec::new(),
        remaining: 32 * 1024 * 1024,
        partial: false,
    };
    for ty in types.iter() {
        if out.data.len() >= ROW_LIMIT || out.remaining == 0 {
            out.partial = true;
            break;
        }
        graph.add_type(ty, &mut out);
    }
    for (file, doc) in documents {
        graph.document(&mut out, *file, doc);
    }
    *partial |= out.partial;
    out.data.sort_by(|a, b| {
        a.kind
            .cmp(&b.kind)
            .then_with(|| a.title.cmp(&b.title))
            .then_with(|| a.primary.path.cmp(&b.primary.path))
    });
    out.data
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn file(module: &str, name: &str) -> File {
        File {
            module: module.into(),
            name: module.to_owned(),
            path: Path::new(module).join(name),
            test: false,
            lines: vec![1024; 40],
        }
    }
    fn ty(id: usize, name: &str, kind: &str, entity: Option<&str>) -> JavaType {
        JavaType {
            id,
            name: name.to_owned(),
            kind: kind.to_owned(),
            range: Range::new(Position::new(0, 3), Position::new(0, 9)),
            entity: entity.map(str::to_owned),
            table: entity.map(|_| "books".into()),
            schema: None,
            catalog: None,
            explicit_table: true,
            repository: None,
            mapper: false,
            properties: Vec::new(),
            methods: Vec::new(),
            uncertain: false,
        }
    }
    fn method(name: &str, line: u32) -> Method {
        Method {
            source: None,
            name: name.to_owned(),
            ty: "Book".to_owned(),
            params: vec!["id".into()],
            param_types: vec!["java.lang.Long".into()],
            query: None,
            sql: None,
            statement: None,
            native_query: false,
            range: Range::new(Position::new(line, 0), Position::new(line, 6)),
        }
    }
    fn visible(file: &File) -> BTreeSet<PathBuf> {
        BTreeSet::from([file.module.clone(), PathBuf::from("domain")])
    }

    #[test]
    fn a_mapper_method_name_does_not_disambiguate_overloads_or_database_variants() {
        let files = [file("domain", "Books.java"), file("store", "books.xml")];
        let mut mapper = ty(0, "domain.Books", "interface", None);
        mapper.methods = vec![method("find", 1), method("find", 2)];
        let doc=xml::parse(r#"<mapper namespace="domain.Books"><select id="find" parameterType="long">select * from books</select></mapper>"#).expect("document").expect("mapper");
        let mut partial = false;
        let rows = resolve_visible(&files, &mut [mapper], &[(1, doc)], &mut partial, visible);
        let row = rows
            .iter()
            .find(|r| r.kind == Kind::Statement)
            .expect("select");
        assert_eq!(row.confidence, Confidence::Ambiguous);
        assert_eq!(row.targets.len(), 2);
        assert!(rows.iter().any(|r| r.kind == Kind::Parameter
            && r.detail.contains("java.lang.Long")
            && r.confidence == Confidence::Confirmed));
        assert_eq!(mybatis_alias("_INT[]").as_deref(), Some("int[]"));
        let mut mapper = ty(0, "domain.Books", "interface", None);
        mapper.methods.push(method("find", 1));
        let doc=xml::parse(r#"<mapper namespace="domain.Books"><select id="find">select * from books</select><select id="find" databaseId="db">select * from archives</select></mapper>"#).expect("document").expect("mapper");
        let rows = resolve_visible(&files, &mut [mapper], &[(1, doc)], &mut partial, visible);
        assert_eq!(
            rows.iter()
                .filter(|r| r.kind == Kind::Statement && r.confidence == Confidence::Ambiguous)
                .count(),
            2
        );
    }

    #[test]
    fn duplicate_entity_names_and_unqualified_tables_never_guess_a_schema() {
        let files = [
            file("domain", "Archived.java"),
            file("store", "Current.java"),
            file("store", "Repository.java"),
        ];
        let mut old = ty(0, "domain.Archived", "class", Some("Book"));
        old.schema = Some("archive".into());
        let mut current = ty(1, "store.Current", "class", Some("Book"));
        current.table = Some("published".into());
        let mut repo = ty(2, "store.Repository", "interface", None);
        repo.repository = Some("store.Current".to_owned());
        let mut jpql = method("ambiguous", 1);
        jpql.query = Some("select b from Book b".into());
        let mut native = method("native", 2);
        native.query = Some("select * from books".into());
        native.native_query = true;
        let mut explicit = method("explicit", 3);
        explicit.query = Some("select * from archive.books".into());
        explicit.native_query = true;
        repo.methods = vec![jpql, native, explicit];
        let rows = resolve_visible(&files, &mut [old, current, repo], &[], &mut false, visible);
        let named = |suffix: &str| {
            rows.iter()
                .find(|r| r.title.ends_with(suffix))
                .expect("repository row")
        };
        assert_eq!(named("ambiguous").confidence, Confidence::Ambiguous);
        assert_eq!(named("ambiguous").targets.len(), 2);
        assert!(named(".native").targets.is_empty());
        assert_eq!(
            named(".explicit").targets.first().map(|s| &s.path),
            Some(&files[0].path)
        );
        assert_eq!(
            named("Repository").targets.first().map(|s| &s.path),
            Some(&files[1].path)
        );
        assert!(
            Query::parse("select * from \"A.B\"")
                .expect("quoted")
                .native_table()
                .is_none()
        );
    }

    #[test]
    fn xml_aliases_and_inherited_members_are_scoped_to_the_declaring_module() {
        let files = [
            file("domain", "Record.java"),
            file("one", "orm.xml"),
            file("two", "Repository.java"),
            file("one", "Other.java"),
        ];
        let mut record = ty(0, "domain.Record", "class", None);
        record.properties.push(serde_json::from_value(json!({
            "name":"shadow","source":3,"ty":"String","access":"FIELD","column":"name","id":false,
            "explicitColumn":true,"range":Range::default()
        })).expect("property"));
        let doc=xml::parse(r#"<entity-mappings><entity class="domain.Record" name="OnlyVisibleInOne"><table name="one"/></entity></entity-mappings>"#).expect("document").expect("mapping");
        let mut repo = ty(2, "two.Repository", "interface", None);
        repo.repository = Some("domain.Record".into());
        let mut foreign = method("foreign", 1);
        foreign.source = Some(3);
        let mut alias = method("query", 2);
        alias.query = Some("from OnlyVisibleInOne".into());
        repo.methods = vec![foreign, alias];
        let mut types = [record, repo];
        let mut partial = false;
        let rows = resolve_visible(&files, &mut types, &[(1, doc)], &mut partial, visible);
        assert!(partial);
        assert!(types.first().expect("domain").properties.is_empty());
        assert_eq!(types.last().expect("repository").methods.len(), 1);
        let row = rows.iter().find(|r| r.kind == Kind::Jpql).expect("query");
        assert_eq!(row.confidence, Confidence::Unresolved);
        assert!(row.targets.is_empty());
    }

    #[test]
    fn an_include_cannot_resolve_to_a_select_or_a_named_query() {
        let files = [file("store", "Books.xml"), file("store", "orm.xml")];
        let mapper = xml::parse(
            r#"<mapper namespace="domain.Books">
            <select id="collision">select 1</select>
            <select id="load">select <include refid="collision"/> from books</select>
            <select id="other">select <include refid="named"/> from books</select>
        </mapper>"#,
        )
        .expect("document")
        .expect("mapper");
        let orm=xml::parse(r#"<entity-mappings><named-query name="domain.Books.named"><query>select b from Book b</query></named-query></entity-mappings>"#).expect("document").expect("JPA");
        assert_eq!(orm.statements.len(), 1);
        let rows = resolve_visible(
            &files,
            &mut [],
            &[(0, mapper), (1, orm)],
            &mut false,
            visible,
        );
        let references = rows
            .iter()
            .filter(|row| row.kind == Kind::Statement && row.detail == i18n::t("XML reference"))
            .collect::<Vec<_>>();
        assert_eq!(references.len(), 2);
        assert!(
            references
                .iter()
                .all(|row| row.confidence == Confidence::Unresolved && row.targets.is_empty())
        );
    }

    #[test]
    fn xml_overrides_do_not_combine_new_table_with_previous_annotation_columns() {
        let files = [
            file("domain", "Record.java"),
            file("domain", "orm.xml"),
            file("store", "RecordMapper.xml"),
        ];
        let mut domain = ty(0, "domain.Record", "class", Some("Record"));
        domain.properties.push(
            serde_json::from_value(json!({
                "name":"code","ty":"String","access":"FIELD","column":"old_code","id":false,
                "explicitColumn":true,"range":Range::new(Position::new(5,4),Position::new(5,8))
            }))
            .expect("property"),
        );
        let doc=xml::parse(r#"<entity-mappings><entity class="domain.Record"><table name="new_table"/><attributes>
        <basic name="code"><column name="new_code"/></basic></attributes></entity></entity-mappings>"#).expect("document").expect("mapping");
        let mapper = xml::parse(
            r#"<mapper namespace="store.RecordMapper"><resultMap id="byAlias" type="domain.Record">
            <result column="old_code" property="code"/>
        </resultMap><resultMap id="byColumn" type="domain.Record">
            <result column="new_code" property="code"/>
        </resultMap></mapper>"#,
        )
        .expect("document")
        .expect("mapper");
        let rows = resolve_visible(
            &files,
            &mut [domain],
            &[(1, doc), (2, mapper)],
            &mut false,
            visible,
        );
        let property = rows
            .iter()
            .find(|r| r.title == "Record.code")
            .expect("Java property");
        assert!(
            property
                .targets
                .iter()
                .any(|site| site.path.ends_with("orm.xml"))
        );
        assert!(
            property
                .table
                .as_ref()
                .is_some_and(|t| t.name == "new_table" && t.column.as_deref() == Some("new_code"))
        );
        assert!(!rows.iter().any(|r| {
            r.table
                .as_ref()
                .is_some_and(|t| t.name == "new_table" && t.column.as_deref() == Some("old_code"))
        }));
        assert!(rows.iter().any(|row| row.kind == Kind::ResultMap
            && row.title == "new_code"
            && row.table.as_ref().is_some_and(|table| table.explicit
                && table.name == "new_table"
                && table.column.as_deref() == Some("new_code"))));
    }
}
