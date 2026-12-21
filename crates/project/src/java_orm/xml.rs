use anyhow::{Context as _, Result, anyhow, bail, ensure};
use lsp::{Position, Range};
use quick_xml::{NsReader, XmlVersion, events::Event, name::ResolveResult};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};
use text::Rope;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    MyBatis,
    Hibernate,
    Jpa,
}

#[derive(Clone, Debug)]
pub(super) struct Document {
    pub kind: Kind,
    pub namespace: Option<Token>,
    pub statements: Vec<Statement>,
    pub maps: Vec<Mapping>,
    pub entities: Vec<Entity>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Token {
    pub value: String,
    pub range: Range,
}

#[derive(Clone)]
pub(super) struct Statement {
    pub id: Token,
    pub kind: String,
    pub owner: Option<Token>,
    pub database_id: Option<String>,
    pub parameter_type: Option<Token>,
    pub result_type: Option<Token>,
    pub parameter_map: Option<Token>,
    pub result_maps: Vec<Token>,
    pub includes: Vec<Token>,
    pub parameters: Vec<Parameter>,
    pub sql: String,
    pub dynamic: bool,
    pub range: Range,
}

// SQL literals and substituted expressions can contain private data.
impl fmt::Debug for Statement {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Statement")
            .field("kind", &self.kind)
            .field("range", &self.range)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug)]
pub(super) struct Parameter {
    pub name: Token,
    pub dynamic: bool,
}

#[derive(Clone, Debug)]
pub(super) struct Mapping {
    pub id: Token,
    pub parameter: bool,
    pub ty: Option<Token>,
    pub extends: Option<Token>,
    pub fields: Vec<Field>,
}

#[derive(Clone, Debug)]
pub(super) struct Entity {
    pub class: Token,
    pub name: Option<Token>,
    pub table: Option<Token>,
    pub schema: Option<Token>,
    pub catalog: Option<Token>,
    pub fields: Vec<Field>,
}

#[derive(Clone, Debug)]
pub(super) struct Field {
    pub property: Token,
    pub column: Option<Token>,
    pub target: Option<Token>,
    pub result_map: Option<Token>,
    pub select: Option<Token>,
    pub relation: Option<String>,
    pub generated: Option<String>,
    pub id: bool,
}

const SOURCE_LIMIT: usize = 2 * 1024 * 1024;
const DEPTH_LIMIT: usize = 64;
const ELEMENT_LIMIT: usize = 16_384;
const ATTRIBUTE_LIMIT: usize = 64;

struct Source<'a> {
    text: &'a str,
    rope: Rope,
}

impl Source<'_> {
    fn range(&self, start: usize, end: usize) -> Range {
        let position = |offset| {
            let point = self.rope.offset_to_point_utf16(offset);
            Position::new(point.row, point.column)
        };
        Range::new(position(start), position(end))
    }

    fn token(&self, raw: &str, value: String) -> Result<Token> {
        // The slice reader borrows the original input. Looking up a decoded value by
        // its spelling would pick the wrong occurrence for aliases and repeated IDs.
        let span = self
            .text
            .substr_range(raw)
            .context("Invalid XML source span")?;
        Ok(Token {
            value,
            range: self.range(span.start, span.end),
        })
    }
}

struct Element {
    name: String,
    attributes: Vec<(String, Token)>,
    children: Vec<Content>,
    start: usize,
    open_end: usize,
    close_start: usize,
    end: usize,
}

enum Content {
    Element(Element),
    Text(XmlText),
}

struct XmlText {
    value: String,
    start: usize,
    // Every XML character reference changes the byte offset of the remaining text.
    // Keep its decoded end and original end to recover ranges inside placeholders.
    references: Vec<(usize, usize)>,
}

impl XmlText {
    fn source_offset(&self, index: usize) -> usize {
        let count = self.references.partition_point(|(end, _)| *end <= index);
        let (decoded, original) = count
            .checked_sub(1)
            .and_then(|index| self.references.get(index))
            .copied()
            .unwrap_or((0, self.start));
        original + (index - decoded)
    }

    fn token(&self, source: &Source, name: &str) -> Result<Token> {
        let span = self
            .value
            .substr_range(name)
            .context("Invalid XML text span")?;
        Ok(Token {
            value: name.to_owned(),
            range: source.range(self.source_offset(span.start), self.source_offset(span.end)),
        })
    }
}

impl Element {
    fn append_text(&mut self, start: usize, raw: &str, reference: Option<char>) {
        let mut fresh = XmlText {
            value: String::new(),
            start,
            references: Vec::new(),
        };
        let text = match self.children.last_mut() {
            Some(Content::Text(previous))
                if previous.source_offset(previous.value.len()) == start =>
            {
                previous
            }
            _ => &mut fresh,
        };
        if let Some(character) = reference {
            text.value.push(character);
            text.references.push((text.value.len(), start + raw.len()));
        } else {
            text.value.push_str(raw);
        }
        if !fresh.value.is_empty() {
            self.children.push(Content::Text(fresh));
        }
    }

    fn attribute(&self, key: &str) -> Option<&Token> {
        self.attributes
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, token)| token)
    }

    fn attr(&self, key: &str) -> Option<Token> {
        self.attribute(key).cloned()
    }

    fn value(&self, key: &str) -> Option<&str> {
        self.attribute(key).map(|token| token.value.as_str())
    }

    fn elements(&self) -> impl Iterator<Item = &Self> {
        self.children.iter().filter_map(|child| match child {
            Content::Element(element) => Some(element),
            _ => None,
        })
    }

    fn child(&self, name: &str) -> Option<&Self> {
        self.elements().find(|element| element.name == name)
    }

    fn text(&self) -> String {
        let mut text = String::new();
        for child in &self.children {
            match child {
                Content::Text(value) => text.push_str(&value.value),
                Content::Element(_) => {}
            }
        }
        text.trim().to_owned()
    }
}

fn document_kind(root: &str, namespace: &[u8]) -> Option<Kind> {
    match (root, namespace) {
        ("mapper", b"" | b"http://mybatis.org/schema/mybatis-mapper") => Some(Kind::MyBatis),
        (
            "hibernate-mapping",
            b""
            | b"http://www.hibernate.org/xsd/orm/hbm"
            | b"http://www.hibernate.org/xsd/hibernate-mapping",
        ) => Some(Kind::Hibernate),
        (
            "entity-mappings",
            b""
            | b"https://jakarta.ee/xml/ns/persistence/orm"
            | b"http://xmlns.jcp.org/xml/ns/persistence/orm"
            | b"http://java.sun.com/xml/ns/persistence/orm"
            | b"http://www.hibernate.org/xsd/orm/mapping",
        ) => Some(Kind::Jpa),
        _ => None,
    }
}

fn read_xml(source: &Source) -> Result<Option<(Kind, Element)>> {
    let input = source.text.strip_prefix('\u{feff}').unwrap_or(source.text);
    let offset = source.text.len() - input.len();
    let mut reader = NsReader::from_str(input);
    reader.config_mut().check_comments = true;
    reader.config_mut().expand_empty_elements = true;
    let mut stack = Vec::<Element>::new();
    let mut root = None;
    let mut root_namespace = Vec::new();
    let mut kind = None;
    let mut doctype = false;
    let mut element_count = 0;
    let mut attribute_count = 0;
    let mut events = 0;
    loop {
        events += 1;
        ensure!(events <= 100_000);
        let start = offset + reader.buffer_position() as usize;
        let (namespace, event) = reader.read_resolved_event()?;
        match event {
            Event::Start(tag) => {
                element_count += 1;
                ensure!(
                    root.is_none() && stack.len() < DEPTH_LIMIT && element_count <= ELEMENT_LIMIT
                );
                ensure!(tag.len() <= 16 * 1024);
                let namespace = match namespace {
                    ResolveResult::Unbound => &[][..],
                    ResolveResult::Bound(namespace) => namespace.into_inner(),
                    ResolveResult::Unknown(_) => bail!("Undeclared XML namespace"),
                };
                let local_name = tag.local_name();
                let name = std::str::from_utf8(local_name.as_ref())?;
                if stack.is_empty() {
                    kind = document_kind(name, namespace);
                    if kind.is_none() {
                        return Ok(None);
                    }
                    root_namespace.extend_from_slice(namespace);
                }
                let name = if namespace == root_namespace {
                    name.to_owned()
                } else {
                    String::new()
                };
                let mut attributes = Vec::new();
                for (index, attribute) in tag.attributes().enumerate() {
                    ensure!(index < ATTRIBUTE_LIMIT);
                    let attribute = attribute?;
                    let key = std::str::from_utf8(attribute.key.as_ref())?;
                    let value = attribute.normalized_value(XmlVersion::Implicit1_0)?;
                    let raw = std::str::from_utf8(&attribute.value)?.trim();
                    if key == "xmlns" || key.contains(':') || value.trim().is_empty() {
                        continue;
                    }
                    ensure!(value.len() <= 2048);
                    if key == "resultMap" && raw.contains(',') {
                        for part in raw
                            .split(',')
                            .map(str::trim)
                            .filter(|part| !part.is_empty())
                        {
                            ensure!(attributes.len() < ATTRIBUTE_LIMIT);
                            let value = quick_xml::escape::unescape(part)?.into_owned();
                            attributes.push((key.to_owned(), source.token(part, value)?));
                        }
                    } else {
                        attributes
                            .push((key.to_owned(), source.token(raw, value.trim().to_owned())?));
                    }
                }
                attribute_count += attributes.len();
                ensure!(attribute_count <= 65_536);
                stack.push(Element {
                    name,
                    attributes,
                    children: Vec::new(),
                    start,
                    open_end: offset + reader.buffer_position() as usize,
                    close_start: 0,
                    end: 0,
                });
            }
            Event::End(_) => {
                let mut element = stack.pop().context("Unmatched XML end tag")?;
                element.close_start = start;
                element.end = offset + reader.buffer_position() as usize;
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(Content::Element(element));
                } else {
                    root = Some(element);
                }
            }
            Event::Text(_) | Event::CData(_) => {
                let end = offset + reader.buffer_position() as usize;
                let raw = source.text.get(start..end).context("Invalid XML text")?;
                let (start, text) = if matches!(event, Event::CData(_)) {
                    ensure!(!stack.is_empty());
                    let text = raw
                        .strip_prefix("<![CDATA[")
                        .and_then(|text| text.strip_suffix("]]>"))
                        .context("Invalid CDATA")?;
                    (start + "<![CDATA[".len(), text)
                } else {
                    (start, raw)
                };
                if let Some(element) = stack.last_mut() {
                    element.append_text(start, text, None);
                } else {
                    ensure!(text.trim().is_empty());
                }
            }
            Event::GeneralRef(reference) => {
                let character = if let Some(character) = reference.resolve_char_ref()? {
                    character
                } else {
                    quick_xml::escape::resolve_xml_entity(&reference.decode()?)
                        .and_then(|value| value.chars().next())
                        .context("Unknown XML entity")?
                };
                let end = offset + reader.buffer_position() as usize;
                let raw = source
                    .text
                    .get(start..end)
                    .context("Invalid XML reference")?;
                stack
                    .last_mut()
                    .context("Invalid entity location")?
                    .append_text(start, raw, Some(character));
            }
            Event::DocType(declaration) => {
                // Standard mapper and HBM files often declare an external DTD.
                // Never resolve it or allow an internal subset to define entities.
                ensure!(stack.is_empty() && root.is_none() && !doctype);
                ensure!(declaration.len() <= 2048 && !declaration.contains(&b'['));
                doctype = true;
            }
            Event::Decl(_) if start == offset => {}
            Event::Comment(_) | Event::PI(_) => {}
            Event::Eof => break,
            _ => bail!("Invalid ORM XML structure"),
        }
    }
    ensure!(stack.is_empty() && root.is_some());
    Ok(kind.zip(root))
}

pub(super) fn parse(text: &str) -> Result<Option<Document>> {
    ensure!(text.len() <= SOURCE_LIMIT, "ORM XML exceeds size limit");
    // Resource roots also contain empty files, truncated build descriptors and
    // unrelated XML. Only the namespace-aware reader can confirm a mapping.
    if ![
        "<mapper",
        ":mapper",
        "<entity-mappings",
        ":entity-mappings",
        "<hibernate-mapping",
        ":hibernate-mapping",
    ]
    .iter()
    .any(|marker| text.contains(marker))
    {
        return Ok(None);
    }
    let source = Source {
        text,
        rope: Rope::from(text),
    };
    // Reader errors can contain raw input (including SQL or private identifiers).
    let Some((kind, root)) =
        read_xml(&source).map_err(|_| anyhow!("Invalid or oversized ORM XML"))?
    else {
        return Ok(None);
    };
    let mut document = Document {
        kind,
        namespace: None,
        statements: Vec::new(),
        maps: Vec::new(),
        entities: Vec::new(),
    };
    match kind {
        Kind::MyBatis => document.read_mapper(&source, &root)?,
        Kind::Hibernate | Kind::Jpa => document.read_entities(&source, &root)?,
    }
    Ok(Some(document))
}

impl Document {
    pub(super) fn estimated_bytes(&self) -> usize {
        fn storage<T>(list: &Vec<T>) -> usize {
            list.capacity().saturating_mul(size_of::<T>())
        }

        let mut bytes = size_of::<Self>();
        let mut add = |size| bytes = bytes.saturating_add(size);
        add(storage(&self.statements));
        add(storage(&self.maps));
        add(storage(&self.entities));
        if let Some(namespace) = &self.namespace {
            add(namespace.value.capacity());
        }
        for statement in &self.statements {
            add(statement.kind.capacity());
            add(statement.sql.capacity());
            add(statement.database_id.as_ref().map_or(0, String::capacity));
            add(storage(&statement.result_maps));
            add(storage(&statement.includes));
            add(storage(&statement.parameters));
            for token in std::iter::once(&statement.id)
                .chain(&statement.owner)
                .chain(&statement.parameter_type)
                .chain(&statement.result_type)
                .chain(&statement.parameter_map)
                .chain(&statement.result_maps)
                .chain(&statement.includes)
                .chain(statement.parameters.iter().map(|parameter| &parameter.name))
            {
                add(token.value.capacity());
            }
        }
        for mapping in &self.maps {
            for token in std::iter::once(&mapping.id)
                .chain(&mapping.ty)
                .chain(&mapping.extends)
            {
                add(token.value.capacity());
            }
        }
        for entity in &self.entities {
            for token in std::iter::once(&entity.class)
                .chain(&entity.name)
                .chain(&entity.table)
                .chain(&entity.schema)
                .chain(&entity.catalog)
            {
                add(token.value.capacity());
            }
        }
        for fields in self
            .entities
            .iter()
            .map(|entity| &entity.fields)
            .chain(self.maps.iter().map(|mapping| &mapping.fields))
        {
            add(storage(fields));
            for field in fields {
                add(field.relation.as_ref().map_or(0, String::capacity));
                add(field.generated.as_ref().map_or(0, String::capacity));
                for token in std::iter::once(&field.property)
                    .chain(&field.column)
                    .chain(&field.target)
                    .chain(&field.result_map)
                    .chain(&field.select)
                {
                    add(token.value.capacity());
                }
            }
        }
        bytes
    }
}

impl Statement {
    fn new(id: Token, kind: &str, range: Range) -> Self {
        Self {
            id,
            kind: kind.to_owned(),
            owner: None,
            database_id: None,
            parameter_type: None,
            result_type: None,
            parameter_map: None,
            result_maps: Vec::new(),
            includes: Vec::new(),
            parameters: Vec::new(),
            sql: String::new(),
            dynamic: false,
            range,
        }
    }

    fn append_text(&mut self, source: &Source, content: &XmlText) -> Result<()> {
        let mut text = content.value.as_str();
        // MyBatis joins adjacent SQL nodes with whitespace. Avoid merging
        // identifiers when a fragment is written flush against a keyword.
        let identifier = |ch: char| ch.is_alphanumeric() || ch == '_';
        if self.sql.ends_with(identifier) && text.starts_with(identifier) {
            self.sql.push(' ');
        }
        self.sql.push_str(text);
        while let Some(index) = text.find(['#', '$']) {
            let (before, marker) = text.split_at(index);
            let dynamic = marker.starts_with('$');
            text = marker.get(1..).context("Invalid placeholder")?;
            if before.ends_with('\\') || !text.starts_with('{') {
                continue;
            }
            let Some((body, rest)) = text.get(1..).and_then(|body| body.split_once('}')) else {
                self.dynamic = true;
                break;
            };
            text = rest;
            self.dynamic |= dynamic;
            let name = if dynamic {
                body
            } else {
                body.split([',', ':']).next().unwrap_or_default()
            }
            .trim();
            if name.is_empty() {
                continue;
            }
            ensure!(
                name.len() <= 2048 && self.parameters.len() < 4096,
                "Too many or oversized SQL placeholders"
            );
            self.parameters.push(Parameter {
                name: content.token(source, name)?,
                dynamic,
            });
        }
        Ok(())
    }
}

type Variants<'a> = BTreeMap<Option<&'a str>, Option<&'a Element>>;

struct Mapper<'a> {
    source: &'a Source<'a>,
    namespace: &'a str,
    fragments: BTreeMap<&'a str, Variants<'a>>,
    results: BTreeMap<&'a str, Option<&'a Element>>,
    visits: usize,
    bytes: usize,
}

impl Document {
    fn read_mapper(&mut self, source: &Source, root: &Element) -> Result<()> {
        let namespace = root
            .value("namespace")
            .context("Missing MyBatis namespace")?;
        self.namespace = root.attr("namespace");
        let mut mapper = Mapper {
            source,
            namespace,
            fragments: BTreeMap::new(),
            results: BTreeMap::new(),
            visits: 0,
            bytes: 0,
        };
        for node in root.elements() {
            let Some(id) = node.value("id").and_then(|id| mapper.local(id)) else {
                continue;
            };
            match node.name.as_str() {
                "sql" => {
                    mapper
                        .fragments
                        .entry(id)
                        .or_default()
                        .entry(node.value("databaseId"))
                        .and_modify(|found| *found = None)
                        .or_insert(Some(node));
                }
                "resultMap" => {
                    mapper
                        .results
                        .entry(id)
                        .and_modify(|found| *found = None)
                        .or_insert(Some(node));
                }
                _ => {}
            }
        }
        for node in root.elements() {
            let Some(mut id) = node.attr("id") else {
                continue;
            };
            let Some(local_id) = mapper.local(&id.value) else {
                continue;
            };
            id.value = local_id.to_owned();
            match node.name.as_str() {
                "parameterMap" | "resultMap" => self.maps.push(mapper.mapping(node, id)?),
                "select" | "insert" | "update" | "delete" | "sql" => {
                    let mut statement =
                        Statement::new(id, &node.name, source.range(node.start, node.end));
                    statement.database_id = node.value("databaseId").map(str::to_owned);
                    statement.parameter_type = node.attr("parameterType");
                    statement.result_type = node.attr("resultType");
                    statement.parameter_map = node.attr("parameterMap");
                    statement.result_maps = node
                        .attributes
                        .iter()
                        .filter(|(key, _)| key == "resultMap")
                        .map(|(_, token)| token.clone())
                        .collect();
                    statement.dynamic = node.value("lang").is_some();
                    mapper.expand(node, &mut statement, &mut Vec::new())?;
                    statement.sql = statement.sql.trim().to_owned();
                    self.statements.push(statement);
                }
                _ => {}
            }
        }
        Ok(())
    }
}

impl<'a> Mapper<'a> {
    fn local<'b>(&self, id: &'b str) -> Option<&'b str> {
        let id = if id.contains('.') {
            id.strip_prefix(self.namespace)?.strip_prefix('.')?
        } else {
            id
        };
        (!id.is_empty() && !id.contains('.') && !id.contains("${")).then_some(id)
    }

    fn fragment(&self, id: &str, database: Option<&str>) -> Option<&'a Element> {
        let variants = self.fragments.get(self.local(id)?)?;
        // A generic statement can run against multiple vendors. Only a specific
        // statement's databaseId can disambiguate a vendor-specific fragment.
        if database.is_none() && variants.keys().any(Option::is_some) {
            return None;
        }
        variants
            .get(&database)
            .or_else(|| variants.get(&None))
            .copied()
            .flatten()
    }

    fn charge(&mut self, bytes: usize, visits: usize) -> Result<()> {
        // A small acyclic include graph can expand exponentially, including when
        // its leaves contain no text. Charge both work and copied source bytes.
        self.visits += visits;
        self.bytes += bytes;
        ensure!(
            self.visits <= 65_536 && self.bytes <= 4 * SOURCE_LIMIT,
            "MyBatis expansion limit exceeded"
        );
        Ok(())
    }

    fn expand(
        &mut self,
        node: &Element,
        statement: &mut Statement,
        path: &mut Vec<usize>,
    ) -> Result<()> {
        ensure!(path.len() < DEPTH_LIMIT, "MyBatis include depth exceeded");
        path.push(node.start);
        for child in &node.children {
            match child {
                Content::Text(text) => {
                    let previous = statement.parameters.len();
                    statement.append_text(self.source, text)?;
                    self.charge(text.value.len(), 1 + statement.parameters.len() - previous)?;
                }
                Content::Element(child) => {
                    self.charge(
                        child.open_end - child.start + child.end - child.close_start,
                        1,
                    )?;
                    match child.name.as_str() {
                        "include" => {
                            let reference = child
                                .attr("refid")
                                .context("Missing MyBatis fragment reference")?;
                            let fragment =
                                self.fragment(&reference.value, statement.database_id.as_deref());
                            statement.includes.push(reference);
                            statement.dynamic |= child.child("property").is_some();
                            if let Some(fragment) =
                                fragment.filter(|fragment| !path.contains(&fragment.start))
                            {
                                self.expand(fragment, statement, path)?;
                            } else {
                                statement.dynamic = true;
                                self.charge(child.close_start - child.open_end, 0)?;
                                statement.sql.push_str(
                                    self.source
                                        .text
                                        .get(child.start..child.end)
                                        .context("Invalid XML include")?,
                                );
                            }
                        }
                        // Preserve branches as markup. Concatenating their contents
                        // would manufacture a query no runtime path can produce.
                        "if" | "choose" | "when" | "otherwise" | "where" | "trim" | "set"
                        | "foreach" | "bind" => {
                            statement.dynamic = true;
                            statement.sql.push_str(
                                self.source
                                    .text
                                    .get(child.start..child.open_end)
                                    .context("Invalid XML start tag")?,
                            );
                            self.expand(child, statement, path)?;
                            statement.sql.push_str(
                                self.source
                                    .text
                                    .get(child.close_start..child.end)
                                    .context("Invalid XML end tag")?,
                            );
                        }
                        _ => statement.dynamic = true,
                    }
                }
            }
            ensure!(
                statement.sql.len() <= 256 * 1024,
                "MyBatis statement size limit exceeded"
            );
        }
        path.pop();
        Ok(())
    }

    fn mapping(&mut self, node: &Element, id: Token) -> Result<Mapping> {
        let parameter = node.name == "parameterMap";
        let mut result = Mapping {
            id,
            parameter,
            ty: node.attr("type"),
            extends: node.attr("extends"),
            fields: Vec::new(),
        };
        let mut seen = BTreeSet::new();
        let mut overridden = BTreeSet::new();
        let mut has_constructor = false;
        let mut declared_fields = 0;
        let mut next = Some(node);
        while let Some(current) = next {
            if !seen.insert(current.start) {
                // A cycle invalidates all inferred inheritance, but the local
                // declarations and original extends reference still navigate.
                result.fields.truncate(declared_fields);
                break;
            }
            ensure!(seen.len() <= DEPTH_LIMIT, "MyBatis mapping depth exceeded");
            self.charge(current.end - current.start, 1 + current.children.len())?;
            let mut fields = Vec::new();
            for child in current.elements() {
                match child.name.as_str() {
                    "constructor" if !parameter && !has_constructor => {
                        self.charge(0, child.children.len())?;
                        fields.extend(
                            child
                                .elements()
                                .filter(|argument| {
                                    matches!(argument.name.as_str(), "idArg" | "arg")
                                })
                                .filter_map(mapper_field),
                        );
                        has_constructor = true;
                    }
                    "parameter" if parameter => fields.extend(mapper_field(child)),
                    "id" | "result" | "association" | "collection" if !parameter => {
                        fields.extend(mapper_field(child))
                    }
                    _ => {}
                }
            }
            fields.retain(|field| !overridden.contains(&field.property.value));
            overridden.extend(fields.iter().map(|field| field.property.value.clone()));
            result.fields.extend(fields);
            if seen.len() == 1 {
                declared_fields = result.fields.len();
            }
            next = current
                .value("extends")
                .filter(|_| !parameter)
                .and_then(|name| self.local(name))
                .and_then(|name| self.results.get(name).copied().flatten());
        }
        Ok(result)
    }
}

fn mapper_field(node: &Element) -> Option<Field> {
    let kind = node.name.as_str();
    let property = if matches!(kind, "idArg" | "arg") {
        node.attr("name")?
    } else {
        node.attr("property")?
    };
    Some(Field {
        property,
        column: node.attr("column"),
        target: node.attr("ofType").or_else(|| node.attr("javaType")),
        result_map: node.attr("resultMap"),
        select: node.attr("select"),
        relation: matches!(kind, "association" | "collection").then(|| kind.to_owned()),
        generated: None,
        id: matches!(kind, "id" | "idArg"),
    })
}

struct Defaults {
    package: Option<Token>,
    schema: Option<Token>,
    catalog: Option<Token>,
}

impl Defaults {
    fn read(source: &Source, root: &Element, kind: Kind) -> Result<Self> {
        if kind == Kind::Hibernate {
            return Ok(Self {
                package: root.attr("package"),
                schema: root.attr("schema"),
                catalog: root.attr("catalog"),
            });
        }
        let unit = root
            .child("persistence-unit-metadata")
            .and_then(|metadata| metadata.child("persistence-unit-defaults"));
        let setting = |name: &str| -> Result<Option<Token>> {
            let Some(node) = root
                .child(name)
                .or_else(|| unit.and_then(|unit| unit.child(name)))
            else {
                return Ok(None);
            };
            let text = node.text();
            if text.is_empty() {
                return Ok(None);
            }
            ensure!(text.len() <= 512, "Oversized JPA default");
            let raw = source
                .text
                .get(node.open_end..node.close_start)
                .context("Invalid JPA setting")?;
            Ok(Some(source.token(raw.trim(), text)?))
        };
        Ok(Self {
            package: setting("package")?,
            schema: setting("schema")?,
            catalog: setting("catalog")?,
        })
    }

    fn qualify(&self, mut class: Token) -> Token {
        if !class.value.contains('.')
            && let Some(package) = &self.package
        {
            class.value = format!("{}.{}", package.value, class.value);
        }
        class
    }
}

impl Document {
    fn read_entities(&mut self, source: &Source, root: &Element) -> Result<()> {
        let defaults = Defaults::read(source, root, self.kind)?;
        self.read_mappings(source, root, &defaults, None)
    }

    fn read_mappings(
        &mut self,
        source: &Source,
        container: &Element,
        defaults: &Defaults,
        owner: Option<&Entity>,
    ) -> Result<()> {
        for node in container.elements() {
            let kind = match (self.kind, node.name.as_str()) {
                (Kind::Jpa, "named-query") => "jpql",
                (Kind::Jpa, "named-native-query") | (Kind::Hibernate, "sql-query") => "native",
                (Kind::Hibernate, "query") => "hql",
                (Kind::Jpa, "entity") if owner.is_none() => {
                    let class = defaults.qualify(node.attr("class").context("Missing JPA class")?);
                    let table = node.child("table");
                    let mut entity = Entity {
                        class,
                        name: node.attr("name"),
                        table: table.and_then(|table| table.attr("name")),
                        schema: table
                            .and_then(|table| table.attr("schema"))
                            .or_else(|| defaults.schema.clone()),
                        catalog: table
                            .and_then(|table| table.attr("catalog"))
                            .or_else(|| defaults.catalog.clone()),
                        fields: Vec::new(),
                    };
                    if let Some(attributes) = node.child("attributes") {
                        for field in attributes.elements() {
                            entity.add_field(field, defaults, self.kind)?;
                        }
                    }
                    self.read_mappings(source, node, defaults, Some(&entity))?;
                    self.entities.push(entity);
                    continue;
                }
                (Kind::Hibernate, "class" | "subclass" | "joined-subclass" | "union-subclass") => {
                    // HBM also permits dynamic entities with no Java class.
                    let Some(class) = node.attr("name") else {
                        continue;
                    };
                    let parent_table = owner.filter(|_| node.name == "subclass");
                    let mut entity = Entity {
                        class: defaults.qualify(class),
                        name: node.attr("entity-name"),
                        table: node
                            .attr("table")
                            .or_else(|| parent_table.and_then(|owner| owner.table.clone())),
                        schema: node
                            .attr("schema")
                            .or_else(|| parent_table.and_then(|owner| owner.schema.clone()))
                            .or_else(|| defaults.schema.clone()),
                        catalog: node
                            .attr("catalog")
                            .or_else(|| parent_table.and_then(|owner| owner.catalog.clone()))
                            .or_else(|| defaults.catalog.clone()),
                        fields: Vec::new(),
                    };
                    for field in node.elements() {
                        if field.name == "composite-id" && field.value("name").is_none() {
                            for part in field.elements() {
                                entity.add_field(part, defaults, self.kind)?;
                            }
                        } else {
                            entity.add_field(field, defaults, self.kind)?;
                        }
                    }
                    self.read_mappings(source, node, defaults, Some(&entity))?;
                    self.entities.push(entity);
                    continue;
                }
                _ => continue,
            };
            let id = node.attr("name").context("Missing ORM query name")?;
            let mut statement = Statement::new(id, kind, source.range(node.start, node.end));
            statement.owner = owner.map(|entity| entity.class.clone());
            let (query, result_type) = if self.kind == Kind::Jpa {
                (
                    node.child("query").context("Missing JPA query")?,
                    node.attr("result-class"),
                )
            } else {
                (
                    node,
                    node.child("return").and_then(|result| result.attr("class")),
                )
            };
            statement.result_type = result_type.map(|ty| defaults.qualify(ty));
            statement.sql = query.text();
            ensure!(
                statement.sql.len() <= 256 * 1024,
                "ORM query size limit exceeded"
            );
            self.statements.push(statement);
        }
        Ok(())
    }
}

impl Entity {
    fn add_field(&mut self, node: &Element, defaults: &Defaults, kind: Kind) -> Result<()> {
        let name = node.name.as_str();
        let (mapping, columns) = match (kind, name) {
            (Kind::Hibernate, "set" | "bag" | "list" | "map" | "array" | "idbag") => {
                let Some(target) = node
                    .child("one-to-many")
                    .or_else(|| node.child("many-to-many"))
                else {
                    return Ok(());
                };
                (target, node.child("key"))
            }
            (
                Kind::Hibernate,
                "property" | "composite-id" | "key-property" | "key-many-to-one" | "timestamp",
            )
            | (Kind::Jpa, "basic" | "embedded" | "embedded-id" | "one-to-many" | "many-to-many")
            | (_, "id" | "version" | "many-to-one" | "one-to-one") => (node, Some(node)),
            _ => return Ok(()),
        };
        let Some(property) = node.attr("name") else {
            return Ok(());
        };
        let relation = match mapping.name.as_str() {
            "one-to-many" => Some("OneToMany"),
            "many-to-many" => Some("ManyToMany"),
            "many-to-one" | "key-many-to-one" => Some("ManyToOne"),
            "one-to-one" => Some("OneToOne"),
            _ => None,
        };
        let target = if kind == Kind::Jpa {
            mapping.attr("target-entity")
        } else {
            mapping.attr("class")
        };
        let generated = if kind == Kind::Jpa {
            node.child("generated-value")
                .map(|value| value.value("strategy").unwrap_or("AUTO").to_owned())
        } else {
            node.child("generator")
                .and_then(|value| value.value("class"))
                .map(str::to_owned)
        };
        let field = Field {
            property,
            column: None,
            target: target.map(|target| defaults.qualify(target)),
            result_map: None,
            select: None,
            relation: relation.map(str::to_owned),
            generated,
            id: matches!(
                name,
                "id" | "embedded-id" | "composite-id" | "key-property" | "key-many-to-one"
            ) || matches!(node.value("id"), Some("true" | "1")),
        };
        let mut found = false;
        if let Some(columns) = columns {
            let direct = (kind == Kind::Hibernate)
                .then(|| columns.attr("column"))
                .flatten();
            let nested = columns
                .elements()
                .filter(|column| {
                    matches!(
                        column.name.as_str(),
                        "column" | "join-column" | "primary-key-join-column"
                    )
                })
                .filter_map(|column| column.attr("name"));
            for (index, column) in direct.into_iter().chain(nested).enumerate() {
                ensure!(
                    index < ATTRIBUTE_LIMIT,
                    "Too many ORM columns on a single property"
                );
                self.fields.push(Field {
                    column: Some(column),
                    ..field.clone()
                });
                found = true;
            }
        }
        if !found {
            self.fields.push(field);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn document(text: &str) -> Result<Document> {
        parse(text)?.context("Expected an ORM document")
    }

    fn value(token: &Option<Token>) -> Option<&str> {
        token.as_ref().map(|token| token.value.as_str())
    }

    fn source_at(text: &str, range: Range) -> Result<&str> {
        let rope = Rope::from(text);
        let offset = |position: Position| {
            rope.point_utf16_to_offset(text::PointUtf16::new(position.line, position.character))
        };
        text.get(offset(range.start)..offset(range.end))
            .context("Invalid LSP range")
    }

    #[test]
    fn mapper_and_legacy_hbm_accept_standard_external_doctypes_offline() -> Result<()> {
        let mapper = document(include_str!(
            "fixtures/persistence/src/main/resources/mappers/CustomerMapper.xml"
        ))?;
        assert_eq!(mapper.kind, Kind::MyBatis);
        assert_eq!(
            value(&mapper.namespace),
            Some("com.example.crm.CustomerMapper")
        );
        let [fragment, query] = mapper.statements.as_slice() else {
            bail!("Expected fragment and query")
        };
        assert_eq!(fragment.kind, "sql");
        assert_eq!(query.id.value, "findOne");
        assert!(query.sql.contains("SELECT customer_id, login_name"));
        assert!(!query.dynamic);
        assert_eq!(value(&query.parameter_type), Some("long"));
        let [parameter] = query.parameters.as_slice() else {
            bail!("Expected one parameter")
        };
        assert_eq!(parameter.name.value, "customerId");
        let [include] = query.includes.as_slice() else {
            bail!("Expected one fragment reference")
        };
        assert_eq!(include.value, fragment.id.value);
        let [mapping] = mapper.maps.as_slice() else {
            bail!("Missing result map")
        };
        assert_eq!(
            query
                .result_maps
                .first()
                .context("Missing result reference")?
                .value,
            mapping.id.value
        );
        assert_eq!(value(&mapping.ty), Some("com.example.crm.Customer"));
        let [id, login] = mapping.fields.as_slice() else {
            bail!("Unexpected mapping fields")
        };
        assert!(id.id);
        assert_eq!(login.property.value, "login");
        assert_eq!(value(&login.column), Some("login_name"));

        let legacy = document(include_str!(
            "fixtures/domain/src/main/resources/hibernate/LegacyRecord.hbm.xml"
        ))?;
        assert_eq!(legacy.kind, Kind::Hibernate);
        let [entity] = legacy.entities.as_slice() else {
            bail!("Missing entity")
        };
        assert_eq!(entity.class.value, "com.example.crm.LegacyRecord");
        assert_eq!(value(&entity.table), Some("legacy_records"));
        let [id, label] = entity.fields.as_slice() else {
            bail!("Expected both properties")
        };
        assert!(id.id);
        assert_eq!(id.generated.as_deref(), Some("assigned"));
        assert_eq!(value(&label.column), Some("legacy_label"));
        let [query] = legacy.statements.as_slice() else {
            bail!("Missing HQL query")
        };
        assert_eq!(query.kind, "hql");
        assert_eq!(query.sql, "from LegacyRecord l where l.label = :label");
        Ok(())
    }

    #[test]
    fn ranges_use_original_utf16_even_with_bom_cdata_duplicates_and_entities() -> Result<()> {
        let xml = "\u{feff}<mapper namespace='com.acme.查'>\r\n<!-- 🧩 --> <select resultType='查' id='查' resultMap='甲, 乙'>\r\n<![CDATA[SELECT '🎯' WHERE id < #{ 参数.id, jdbcType=INTEGER }]]> AND x &lt; ${字段}<!-- #{ignored} -->\r\n</select></mapper>";
        let mapper = document(xml)?;
        let namespace = mapper.namespace.context("Missing namespace")?;
        assert_eq!(source_at(xml, namespace.range)?, "com.acme.查");
        let [query] = mapper.statements.as_slice() else {
            bail!("Expected one statement")
        };
        let start = xml.find("<select").context("Missing statement")?;
        let end = xml.find("</mapper>").context("Missing end tag")?;
        assert_eq!(
            source_at(xml, query.range)?,
            xml.get(start..end).context("Invalid source range")?
        );
        assert_eq!(
            query.id.range.start,
            Position::new(
                1,
                "<!-- 🧩 --> <select resultType='查' id='"
                    .encode_utf16()
                    .count() as u32
            )
        );
        assert_eq!(source_at(xml, query.id.range)?, "查");
        assert_eq!(value(&query.result_type), Some("查"));
        let [left, right] = query.result_maps.as_slice() else {
            bail!("Expected two result maps")
        };
        assert_eq!(source_at(xml, left.range)?, "甲");
        assert_eq!(source_at(xml, right.range)?, "乙");
        let [bound, dynamic] = query.parameters.as_slice() else {
            bail!("Unexpected bindings")
        };
        assert!(!bound.dynamic);
        assert_eq!(source_at(xml, bound.name.range)?, "参数.id");
        assert_eq!(source_at(xml, dynamic.name.range)?, "字段");
        assert!(dynamic.dynamic && query.dynamic);
        assert!(query.sql.contains("AND x < ${字段}"));
        assert!(!query.sql.contains("ignored"));
        assert!(!format!("{query:?}").contains("SELECT"));
        Ok(())
    }

    #[test]
    fn references_inheritance_and_dynamic_branches_remain_distinct() -> Result<()> {
        let xml = r#"<mapper namespace="app.UserMapper">
            <parameterMap id="params" type="app.Params"><parameter property="active" resultMap="out"/></parameterMap>
            <resultMap id="detail" extends="app.UserMapper.base" type="app.User">
                <result property="login" column="display_login"/>
                <association property="address" column="address_id" resultMap="other.Address.map" javaType="other.Address"/>
                <collection property="roles" ofType="app.Role" select="findRoles"/>
            </resultMap>
            <resultMap id="base" type="app.User">
                <constructor><idArg name="id" column="user_id"/></constructor>
                <result property="login" column="login"/>
            </resultMap>
            <select id="find" parameterMap="params" resultMap="detail">select <include refid="app.UserMapper.fields"/>
              <where><choose><when test="active">active = #{active}</when><otherwise>active = 0</otherwise></choose>
              <if test="items != null"><foreach collection="items" item="item">#{item.id}</foreach></if></where>
              <include refid="outside.Mapper.orderBy"/></select>
            <sql id="fields"><include refid="prefix"/>user_id</sql>
            <sql id="prefix">u.</sql>
            <insert id="add">insert into users values (#{id})</insert>
            <update id="rename"><set>name = #{name}</set></update>
            <delete id="remove">delete from users where id = #{id}</delete>
        </mapper>"#;
        let mapper = document(xml)?;
        let [params, detail, base] = mapper.maps.as_slice() else {
            bail!("Expected parameter and result maps")
        };
        assert!(params.parameter && !detail.parameter);
        assert_eq!(
            params
                .fields
                .first()
                .context("Missing mapped parameter")?
                .property
                .value,
            "active"
        );
        assert_eq!(value(&detail.extends), Some("app.UserMapper.base"));
        let [login, address, roles, inherited] = detail.fields.as_slice() else {
            bail!("Unexpected overrides")
        };
        assert_eq!(value(&login.column), Some("display_login"));
        assert_eq!(value(&address.result_map), Some("other.Address.map"));
        assert_eq!(value(&roles.select), Some("findRoles"));
        assert_eq!(
            inherited.property,
            base.fields.first().context("Missing base ID")?.property
        );
        let [query, _, _, insert, update, delete] = mapper.statements.as_slice() else {
            bail!("Unexpected SQL statements")
        };
        assert_eq!(value(&query.parameter_map), Some("params"));
        assert_eq!(query.parameters.len(), 2);
        assert!(query.dynamic && query.sql.contains("select u.user_id"));
        assert!(query.sql.contains("<otherwise>active = 0</otherwise>"));
        assert!(query.sql.contains("outside.Mapper.orderBy"));
        assert_eq!(
            query.includes.last().context("Missing reference")?.value,
            "outside.Mapper.orderBy"
        );
        assert_eq!(insert.kind, "insert");
        assert_eq!(update.kind, "update");
        assert_eq!(delete.kind, "delete");
        Ok(())
    }

    #[test]
    fn database_variants_and_cycles_never_select_an_arbitrary_fragment() -> Result<()> {
        let xml = r#"<mapper namespace="app.Mapper">
            <select id="list"><include refid="fields"/></select>
            <select id="list" databaseId="pg"><include refid="fields"/></select>
            <select id="list" databaseId="db2"><include refid="fields"/></select>
            <sql id="fields">generic</sql><sql id="fields" databaseId="pg">postgres</sql>
            <sql id="loop"><include refid="loop"/></sql>
            <resultMap id="loop" extends="loop" type="R"><id property="id" column="id"/></resultMap>
        </mapper>"#;
        let mapper = document(xml)?;
        let [generic, postgres, db2, _, _, cycle] = mapper.statements.as_slice() else {
            bail!("Expected all variants")
        };
        assert!(generic.dynamic && generic.sql.contains("<include"));
        assert_eq!(postgres.database_id.as_deref(), Some("pg"));
        assert_eq!(postgres.sql, "postgres");
        assert_eq!(db2.sql, "generic");
        assert!(cycle.dynamic && cycle.sql.contains("<include"));
        assert_eq!(mapper.maps.first().context("Missing map")?.fields.len(), 1);
        let cyclic = document(
            r#"<mapper namespace="app.Cycle">
            <resultMap id="first" extends="second" type="R"><id property="id" column="id"/></resultMap>
            <resultMap id="second" extends="first" type="R"><result property="name" column="name"/></resultMap>
        </mapper>"#,
        )?;
        assert!(cyclic.maps.iter().all(|mapping| mapping.fields.len() == 1));
        Ok(())
    }

    #[test]
    fn adjacent_tokens_and_xml_escapes_keep_their_sql_and_source_boundaries() -> Result<()> {
        let xml = r#"<mapper namespace="N">
            <sql id="fields">client_id</sql>
            <select id="find">SELECT<include refid="fields"/>FROM clients
                WHERE client_id = #{client&#46;id} AND score &gt; #{threshold}
            </select>
        </mapper>"#;
        let mapper = document(xml)?;
        let [_, statement] = mapper.statements.as_slice() else {
            bail!("Expected two declarations")
        };
        assert!(statement.sql.starts_with("SELECT client_id FROM clients"));
        assert!(!statement.dynamic);
        let [client, threshold] = statement.parameters.as_slice() else {
            bail!("Missing parameter")
        };
        assert_eq!(client.name.value, "client.id");
        assert_eq!(source_at(xml, client.name.range)?, "client&#46;id");
        assert_eq!(source_at(xml, threshold.name.range)?, "threshold");
        Ok(())
    }

    #[test]
    fn token_limits_cover_short_repeated_attributes_and_expanded_parameters() {
        let maps = "a,".repeat(ATTRIBUTE_LIMIT + 1);
        let xml =
            format!(r#"<mapper namespace="N"><select id="find" resultMap="{maps}"/></mapper>"#);
        assert!(parse(&xml).is_err());
        let bindings = "#{x}".repeat(2048);
        let mut xml = format!("<mapper namespace='N'><sql id='filter'>{bindings}</sql>");
        for index in 0..40 {
            xml.push_str(&format!(
                "<select id='s{index}'><include refid='filter'/></select>"
            ));
        }
        xml.push_str("</mapper>");
        assert!(parse(&xml).is_err());

        let mut xml = String::from("<mapper namespace='N'><resultMap id='base' type='Row'>");
        for index in 0..1024 {
            xml.push_str(&format!("<result property='p{index}' column='c{index}'/>"));
        }
        xml.push_str("</resultMap>");
        for index in 0..64 {
            xml.push_str(&format!(
                "<resultMap id='r{index}' type='Row' extends='base'/>"
            ));
        }
        xml.push_str("</mapper>");
        assert!(parse(&xml).is_err());
    }

    #[test]
    fn retained_size_includes_expanded_sql_tokens_and_inherited_fields() -> Result<()> {
        let content = "col, ".repeat(400);
        let xml = format!(
            r#"<mapper namespace="N">
            <sql id="fragment">{content}id</sql>
            <select id="find">select <include refid="fragment"/> from t</select>
            <resultMap id="base" type="Row"><id property="id" column="record_id"/></resultMap>
            <resultMap id="view" type="Row" extends="base"/>
        </mapper>"#
        );
        let mut mapper = document(&xml)?;
        let total = mapper.estimated_bytes();
        mapper.statements.clear();
        assert!(total >= mapper.estimated_bytes() + 2 * content.len());
        let before = mapper.estimated_bytes();
        mapper.maps.clear();
        assert!(before >= mapper.estimated_bytes() + 2 * size_of::<Field>());
        Ok(())
    }

    #[test]
    fn hibernate_associations_and_jpa_defaults_preserve_owners_and_columns() -> Result<()> {
        let legacy = document(
            r#"<hibernate-mapping package="org.acme" schema="crm" catalog="app">
            <class name="Client" table="clients" schema="legacy">
                <many-to-one name="owner" class="Owner"><column name="owner_id"/></many-to-one>
                <set name="orders"><key column="client_id"/><one-to-many class="Order"/></set>
                <sql-query name="clients.all"><return class="Client"/><![CDATA[select * from clients]]></sql-query>
            </class></hibernate-mapping>"#,
        )?;
        let [client] = legacy.entities.as_slice() else {
            bail!("Missing class")
        };
        assert_eq!(value(&client.schema), Some("legacy"));
        assert_eq!(value(&client.catalog), Some("app"));
        let [owner, orders] = client.fields.as_slice() else {
            bail!("Missing relations")
        };
        assert_eq!(value(&owner.target), Some("org.acme.Owner"));
        assert_eq!(value(&owner.column), Some("owner_id"));
        assert_eq!(orders.relation.as_deref(), Some("OneToMany"));
        assert_eq!(value(&orders.column), Some("client_id"));
        let [native] = legacy.statements.as_slice() else {
            bail!("Missing native query")
        };
        assert_eq!(value(&native.owner), Some("org.acme.Client"));
        assert_eq!(native.kind, "native");
        assert_eq!(native.sql, "select * from clients");

        let xml = r#"<p:entity-mappings xmlns:p="https://jakarta.ee/xml/ns/persistence/orm" xmlns:other="urn:unrelated">
            <p:persistence-unit-metadata><p:persistence-unit-defaults><p:schema>unit</p:schema><p:catalog>default</p:catalog></p:persistence-unit-defaults></p:persistence-unit-metadata>
            <p:package>org.acme</p:package><p:schema>app</p:schema>
            <p:named-native-query name="all" result-class="Client"><p:query>SELECT * FROM clients</p:query></p:named-native-query>
            <other:entity class="Bogus"/>
            <p:entity class="Client" name="Customer">
                <p:table name="clients" catalog="local"/>
                <p:named-query name="client.byId"><p:query>FROM Customer c WHERE c.id = :id</p:query></p:named-query>
                <p:attributes>
                    <p:id name="id"><p:column name="client_id"/><p:generated-value strategy="IDENTITY"/></p:id>
                    <p:basic name="label"><p:column name="caption"/></p:basic>
                    <p:one-to-one name="profile" target-entity="other.Profile"><p:join-column name="profile_id"/></p:one-to-one>
                    <p:many-to-many name="tags" target-entity="Tag"/>
                    <other:basic name="secret"/>
                </p:attributes>
            </p:entity></p:entity-mappings>"#;
        let jpa = document(xml)?;
        let [entity] = jpa.entities.as_slice() else {
            bail!("Unexpected entities")
        };
        assert_eq!(entity.class.value, "org.acme.Client");
        assert_eq!(source_at(xml, entity.class.range)?, "Client");
        assert_eq!(value(&entity.name), Some("Customer"));
        assert_eq!(value(&entity.table), Some("clients"));
        assert_eq!(value(&entity.schema), Some("app"));
        assert_eq!(value(&entity.catalog), Some("local"));
        let [id, label, profile, tags] = entity.fields.as_slice() else {
            bail!("Unexpected JPA fields")
        };
        assert!(id.id);
        assert_eq!(id.generated.as_deref(), Some("IDENTITY"));
        assert_eq!(value(&label.column), Some("caption"));
        assert_eq!(value(&profile.target), Some("other.Profile"));
        assert_eq!(value(&profile.column), Some("profile_id"));
        assert_eq!(tags.relation.as_deref(), Some("ManyToMany"));
        assert_eq!(value(&tags.target), Some("org.acme.Tag"));
        let [all, by_id] = jpa.statements.as_slice() else {
            bail!("Unexpected queries")
        };
        assert_eq!(all.kind, "native");
        assert_eq!(value(&all.result_type), Some("org.acme.Client"));
        assert_eq!(by_id.kind, "jpql");
        assert_eq!(by_id.owner.as_ref(), Some(&entity.class));
        Ok(())
    }

    #[test]
    fn unrelated_xml_is_skipped_and_malformed_or_oversized_mappings_are_rejected() -> Result<()> {
        for unrelated in ["", "  \n", "<?xml", "<project", "<!-- ignored -->"] {
            assert!(parse(unrelated)?.is_none());
        }
        assert!(parse("<configuration><mapper namespace='Bogus'/></configuration>")?.is_none());
        assert!(parse("<mapper xmlns='urn:foreign' namespace='Bogus'/>")?.is_none());
        for xml in [
            r#"<!DOCTYPE mapper [<!ENTITY x SYSTEM "file:///unread">]><mapper namespace="N"/>"#,
            r#"<mapper namespace="N"><select id="x">&unknown;</select></mapper>"#,
            r#"<mapper namespace="&unknown;"/>"#,
            r#"<mapper namespace="N" namespace="M"/>"#,
            r#"<mapper namespace="N"><select id="x"></mapper>"#,
            r#"<mapper namespace="N"></mapper><mapper namespace="M"/>"#,
            r#"<mapper namespace="N"><select id="x">SELECT 'hidden'</private>"#,
            r#"<mapper namespace="N"><!--"#,
        ] {
            let error = parse(xml).expect_err("Invalid XML accepted");
            assert!(!format!("{error:?}").contains("private"));
        }
        assert!(parse(&" ".repeat(SOURCE_LIMIT + 1)).is_err());
        let deep = format!(
            "<mapper namespace='N'>{}{}</mapper>",
            "<if>".repeat(DEPTH_LIMIT),
            "</if>".repeat(DEPTH_LIMIT)
        );
        assert!(parse(&deep).is_err());
        let mut expansion = String::from("<mapper namespace='N'><sql id='f0'>text</sql>");
        for index in 1..25 {
            let previous = index - 1;
            expansion.push_str(&format!("<sql id='f{index}'><include refid='f{previous}'/><include refid='f{previous}'/></sql>"));
        }
        expansion.push_str("</mapper>");
        assert!(parse(&expansion).is_err());
        Ok(())
    }
}
