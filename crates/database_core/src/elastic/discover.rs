use super::{MAX_WINDOW, check_index, safe_segment};
use crate::{Engine, MAX_ROWS, Operation, Risk, Source};
use anyhow::{Result, bail, ensure};
use serde_json::{Value, json};

#[derive(Clone, Debug)]
pub enum Summary {
    Mapping {
        fields: Vec<Field>,
        incomplete: bool,
    },
    Search {
        index: Option<String>,
        total: u64,
        lower_bound: bool,
        took_ms: u64,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Field {
    pub name: String,
    pub kind: String,
    exact: Option<String>,
    sortable: Option<String>,
    searchable: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operator {
    Match,
    Phrase,
    Equal,
    Greater,
    AtLeast,
    Less,
    AtMost,
    Exists,
    Missing,
}

impl Operator {
    pub fn needs_value(self) -> bool {
        !matches!(self, Self::Exists | Self::Missing)
    }
}

impl Field {
    pub fn sortable(&self) -> bool {
        self.sortable.is_some()
    }

    pub fn numeric(&self) -> bool {
        matches!(
            self.kind.as_str(),
            "byte"
                | "short"
                | "integer"
                | "long"
                | "unsigned_long"
                | "double"
                | "float"
                | "half_float"
                | "scaled_float"
        )
    }

    fn ordered(&self) -> bool {
        self.numeric() || matches!(self.kind.as_str(), "date" | "date_nanos")
    }

    pub fn operators(&self) -> Vec<Operator> {
        use Operator::*;
        if !self.searchable {
            return Vec::new();
        }
        let mut operators = Vec::new();
        if matches!(self.kind.as_str(), "text" | "match_only_text") {
            operators.extend([Match, Phrase]);
        }
        if self.exact.is_some() {
            operators.push(Equal);
        }
        if self.ordered() {
            operators.extend([Greater, AtLeast, Less, AtMost]);
        }
        operators.extend([Exists, Missing]);
        operators
    }

    fn from_mapping(name: String, definition: &Value, nested: bool) -> Option<Self> {
        let kind = definition.get("type")?.as_str()?;
        if kind.len() > 64 || kind.chars().any(char::is_control) {
            return None;
        }
        let mut field = Self {
            name,
            kind: kind.to_owned(),
            exact: None,
            sortable: None,
            searchable: !nested && definition.get("index") != Some(&Value::Bool(false)),
        };
        // A keyword multi-field can be searched or sorted, but is not present in _source.
        if !nested && matches!(kind, "text" | "match_only_text") {
            if let Some((suffix, options)) = definition
                .get("fields")
                .and_then(Value::as_object)
                .and_then(|fields| {
                    fields.iter().find(|(name, options)| {
                        options.get("type").and_then(Value::as_str) == Some("keyword")
                            && safe_segment(name)
                            && name.len() <= 128
                    })
                })
            {
                let keyword = format!("{}.{suffix}", field.name);
                if options.get("index") != Some(&Value::Bool(false)) {
                    field.exact = Some(keyword.clone());
                }
                if options.get("doc_values") != Some(&Value::Bool(false)) {
                    field.sortable = Some(keyword);
                }
            }
        } else if !nested
            && (field.ordered() || matches!(kind, "keyword" | "boolean" | "ip" | "version"))
        {
            field.exact = Some(field.name.clone());
            if definition.get("doc_values") != Some(&Value::Bool(false)) {
                field.sortable = Some(field.name.clone());
            }
        }
        if !safe_segment(&field.name) || field.name.starts_with('_') {
            field.sortable = None;
        }
        Some(field)
    }
}

pub(super) fn mapping(index: &str, response: &Value) -> Option<Summary> {
    let indices = response.as_object()?;
    if indices.len() != 1 {
        return None;
    }
    let mappings = indices.get(index)?.get("mappings")?.as_object()?;
    let mut fields = Vec::new();
    let mut incomplete = false;
    if let Some(properties) = mappings.get("properties") {
        collect_fields(properties, "", false, &mut fields, &mut incomplete);
    }
    fields.sort_by(|left, right| left.name.cmp(&right.name));
    Some(Summary::Mapping { fields, incomplete })
}

fn collect_fields(
    properties: &Value,
    prefix: &str,
    nested: bool,
    fields: &mut Vec<Field>,
    incomplete: &mut bool,
) {
    let Some(properties) = properties.as_object() else {
        *incomplete = true;
        return;
    };
    for (key, definition) in properties {
        if fields.len() == MAX_ROWS {
            *incomplete = true;
            break;
        }
        if key.is_empty() || key.chars().any(char::is_control) || prefix.len() + key.len() > 512 {
            *incomplete = true;
            continue;
        }
        let name = format!("{prefix}{key}");
        if let Some(children) = definition.get("properties") {
            // Nested joins need a separate DSL operator outside the read allowlist.
            let nested = nested || definition.get("type").and_then(Value::as_str) == Some("nested");
            collect_fields(children, &format!("{name}."), nested, fields, incomplete);
        } else if let Some(field) = Field::from_mapping(name, definition, nested) {
            fields.push(field);
        } else {
            *incomplete = true;
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct Condition {
    pub field: Field,
    pub operator: Operator,
    pub value: String,
}

impl Condition {
    fn clause(&self) -> Result<Value> {
        let field = &self.field;
        let name = field.name.as_str();
        ensure!(
            field.operators().contains(&self.operator),
            "Unsupported field condition"
        );
        if !self.operator.needs_value() {
            return Ok(json!({"exists":{"field":name}}));
        }
        ensure!(!self.value.is_empty(), "Enter a filter value");
        // Quoted numbers let Elasticsearch parse with the field's precision, including unsigned_long.
        let value = if field.numeric() {
            ensure!(
                self.value.parse::<f64>().is_ok_and(f64::is_finite),
                "Enter a valid number"
            );
            Value::String(self.value.clone())
        } else if field.kind == "boolean" {
            match self.value.to_ascii_lowercase().as_str() {
                "true" => Value::Bool(true),
                "false" => Value::Bool(false),
                _ => bail!("Enter true or false"),
            }
        } else {
            Value::String(self.value.clone())
        };
        Ok(match self.operator {
            Operator::Match => json!({"match":{(name):value}}),
            Operator::Phrase => json!({"match_phrase":{(name):value}}),
            Operator::Equal => {
                let exact = field
                    .exact
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("Unsupported field condition"))?;
                json!({"term":{(exact):value}})
            }
            operator => {
                let bound = match operator {
                    Operator::Greater => "gt",
                    Operator::AtLeast => "gte",
                    Operator::Less => "lt",
                    Operator::AtMost => "lte",
                    _ => bail!("Unsupported field condition"),
                };
                json!({"range":{(name):{(bound):value}}})
            }
        })
    }
}

#[derive(Clone)]
pub struct Search {
    pub conditions: Vec<Condition>,
    pub sort: Option<(Field, bool)>,
    pub offset: u64,
    pub size: u64,
}

impl Default for Search {
    fn default() -> Self {
        Self {
            conditions: Vec::new(),
            sort: None,
            offset: 0,
            size: 25,
        }
    }
}

impl Search {
    pub fn next(&self, count: usize, total: u64, lower_bound: bool) -> Option<u64> {
        let next = self.offset.checked_add(count as u64)?;
        (count as u64 == self.size
            && count > 0
            && (lower_bound || next < total)
            && next.saturating_add(self.size) <= MAX_WINDOW)
            .then_some(next)
    }

    pub fn dsl(&self, source: &Source, index: &str) -> Result<String> {
        ensure!(
            source.engine == Engine::Elasticsearch,
            "Select an Elasticsearch data source"
        );
        check_index(&source.database, index)?;
        ensure!(
            self.size > 0
                && self.size <= MAX_ROWS as u64
                && self.offset.saturating_add(self.size) <= MAX_WINDOW,
            "Elasticsearch result window exceeds 10000"
        );
        ensure!(self.conditions.len() <= 20, "Use up to 20 filters");
        let mut filters = Vec::new();
        let mut excluded = Vec::new();
        for condition in &self.conditions {
            let clause = condition.clause()?;
            if condition.operator == Operator::Missing {
                excluded.push(clause);
            } else {
                filters.push(clause);
            }
        }
        let query = if self.conditions.is_empty() {
            json!({"match_all":{}})
        } else {
            let mut clauses = json!({});
            if !filters.is_empty() {
                clauses["filter"] = Value::Array(filters);
            }
            if !excluded.is_empty() {
                clauses["must_not"] = Value::Array(excluded);
            }
            json!({"bool":clauses})
        };
        let mut body = json!({"query":query,"from":self.offset,"size":self.size});
        if let Some((field, descending)) = &self.sort {
            let name = field
                .sortable
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("This field cannot be sorted"))?;
            let direction = if *descending { "desc" } else { "asc" };
            body["sort"] = json!([{(name):direction}]);
        }
        let text = format!(
            "POST /{index}/_search\n{}",
            serde_json::to_string_pretty(&body)?
        );
        ensure!(
            source.risk(&Operation::Query(text.clone()))? == Risk::Read,
            "Unsupported search option, query or page size"
        );
        Ok(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context as _;

    fn source() -> Source {
        Source {
            route: Default::default(),
            id: uuid::Uuid::new_v4(),
            name: "Orders".into(),
            engine: Engine::Elasticsearch,
            host: "127.0.0.1".into(),
            port: 9200,
            user: String::new(),
            database: "orders".into(),
            tls: crate::TlsMode::Disabled,
            ca_cert: String::new(),
            read_only: true,
            production: false,
        }
    }

    fn fields() -> Result<Vec<Field>> {
        let response = json!({"orders":{"mappings":{"properties":{
            "title":{"type":"text","fields":{"raw":{"type":"keyword"}}},
            "customer":{"properties":{"city":{"type":"text"}}},
            "lines":{"type":"nested","properties":{"price":{"type":"double"}}},
            "active":{"type":"boolean","doc_values":false},
            "total":{"type":"double"}
        }}}});
        ensure!(mapping("other", &response).is_none());
        let Some(Summary::Mapping {
            fields,
            incomplete: false,
        }) = mapping("orders", &response)
        else {
            bail!("No fields")
        };
        Ok(fields)
    }

    #[test]
    fn field_capabilities_respect_scope_and_nested_boundaries() -> Result<()> {
        let fields = fields()?;
        let find = |name: &str| {
            fields
                .iter()
                .find(|field| field.name == name)
                .context("Missing field")
        };
        assert_eq!(fields.len(), 5);
        assert!(find("title")?.sortable());
        assert!(find("title")?.operators().contains(&Operator::Equal));
        assert!(!find("customer.city")?.sortable());
        assert!(
            !find("customer.city")?
                .operators()
                .contains(&Operator::Equal)
        );
        assert!(!find("active")?.sortable());
        assert!(!find("lines.price")?.sortable());
        assert!(find("lines.price")?.operators().is_empty());
        let response = json!({"orders":{"mappings":{}},"other":{"mappings":{}}});
        assert!(mapping("orders", &response).is_none());
        let properties = (0..=MAX_ROWS)
            .map(|i| (i.to_string(), json!({"type":"long"})))
            .collect::<serde_json::Map<_, _>>();
        let response = json!({"orders":{"mappings":{"properties":properties}}});
        assert!(
            matches!(mapping("orders",&response),Some(Summary::Mapping{fields,incomplete:true}) if fields.len()==MAX_ROWS)
        );
        Ok(())
    }

    #[test]
    fn generated_dsl_is_read_only_and_preserves_user_values() -> Result<()> {
        let fields = fields()?;
        let find = |name: &str| {
            fields
                .iter()
                .find(|field| field.name == name)
                .cloned()
                .context("Missing field")
        };
        let value = "quoted \" and }\nDELETE /orders";
        let search = Search {
            conditions: vec![
                Condition {
                    field: find("title")?,
                    operator: Operator::Equal,
                    value: value.into(),
                },
                Condition {
                    field: find("customer.city")?,
                    operator: Operator::Missing,
                    value: String::new(),
                },
                Condition {
                    field: find("total")?,
                    operator: Operator::AtLeast,
                    value: "123456789012345678.9012".into(),
                },
                Condition {
                    field: find("active")?,
                    operator: Operator::Equal,
                    value: "true".into(),
                },
            ],
            sort: Some((find("title")?, true)),
            offset: 25,
            size: 25,
        };
        let source = source();
        let text = search.dsl(&source, "orders")?;
        let request = super::super::parse("orders", &text)?;
        assert_eq!(request.risk, Risk::Read);
        assert_eq!(request.path, "/orders/_search");
        let body: Value = serde_json::from_str(&request.body.context("Missing query")?)?;
        assert_eq!(body["from"], 25);
        assert_eq!(body["sort"], json!([{"title.raw":"desc"}]));
        let query = &body["query"]["bool"];
        assert_eq!(
            query["must_not"],
            json!([{"exists":{"field":"customer.city"}}])
        );
        assert_eq!(
            query["filter"],
            json!([
                {"term":{"title.raw":value}},
                {"range":{"total":{"gte":"123456789012345678.9012"}}},
                {"term":{"active":true}}
            ])
        );
        for index in [
            "other",
            "orders,other",
            "orders/_doc/1",
            "*",
            "_all",
            "../orders",
        ] {
            assert!(search.dsl(&source, index).is_err());
        }
        Ok(())
    }

    #[test]
    fn invalid_values_result_window_and_filter_limits_are_enforced() -> Result<()> {
        let fields = fields()?;
        let field = fields
            .iter()
            .find(|field| field.name == "total")
            .context("Missing number field")?;
        let condition = |value: &str| Condition {
            field: field.clone(),
            operator: Operator::Equal,
            value: value.into(),
        };
        let mut search = Search::default();
        for value in ["", "not a number", "NaN", "inf", "1e500"] {
            search.conditions = vec![condition(value)];
            assert!(search.dsl(&source(), "orders").is_err());
        }
        search.conditions = vec![condition("5"); 21];
        assert!(search.dsl(&source(), "orders").is_err());
        search.conditions.clear();
        assert_eq!(search.next(25, 25, false), None);
        assert_eq!(search.next(25, 25, true), Some(25));
        assert_eq!(search.next(25, 26, false), Some(25));
        search.offset = 9975;
        assert_eq!(search.next(25, 10000, true), None);
        search.offset = 10000;
        assert!(search.dsl(&source(), "orders").is_err());
        Ok(())
    }
}
