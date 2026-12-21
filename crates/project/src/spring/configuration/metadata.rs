use super::*;
use crate::spring::{SpringModule, classpath};
use parking_lot::Mutex;
use serde_json::Value;
use std::sync::Weak;

#[derive(Default)]
pub(super) struct Catalog {
    properties: Vec<Field>,
    pub(super) incomplete: bool,
}

#[derive(Default, PartialEq, Eq, PartialOrd, Ord)]
struct Field {
    name: String,
    ty: Option<String>,
    description: Option<String>,
    default_value: Option<String>,
    deprecated: bool,
    replacement: Option<String>,
}

type Cached = Arc<Mutex<BTreeMap<PathBuf, (classpath::Stamp, Arc<Catalog>)>>>;
#[derive(Clone, Default)]
pub(super) struct Cache(Cached);

fn safe_text(value: &str) -> bool {
    !value
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
        && !value.contains("://")
        && !value.contains("-----BEGIN ")
        && !value.contains("${")
}

fn scalar(key: &str, value: &Value) -> Option<String> {
    if sensitive(key) {
        return None;
    }
    match value {
        Value::Bool(_) | Value::Number(_) => Some(value.to_string()),
        Value::String(text)
            if text.len() <= 128
                && safe_text(text)
                && text
                    .chars()
                    .all(|c| c.is_alphanumeric() || ".-_ /+*,:".contains(c)) =>
        {
            Some(text.clone())
        }
        _ => None,
    }
}

impl Catalog {
    pub(super) fn parse(bytes: &[u8]) -> Self {
        let mut catalog = Self::default();
        catalog.add(bytes);
        catalog
    }
    fn add(&mut self, bytes: &[u8]) {
        let Ok(Value::Object(document)) = serde_json::from_slice::<Value>(bytes) else {
            self.incomplete = true;
            return;
        };
        let Some(entries) = document.get("properties").and_then(Value::as_array) else {
            self.incomplete |= document.contains_key("properties")
                || (!document.contains_key("groups") && !document.contains_key("hints"));
            return;
        };
        let mut padded = Vec::new();
        for item in entries {
            if self.properties.len() + padded.len() >= 16_384 {
                self.incomplete = true;
                break;
            }
            let Some(raw) = item["name"].as_str() else {
                self.incomplete = true;
                continue;
            };
            let name = raw.trim_end_matches(' ');
            if !valid_key(name) {
                self.incomplete = true;
                continue;
            }
            let ty = item["type"]
                .as_str()
                .filter(|ty| ty.len() <= 512 && safe_text(ty))
                .map(str::to_owned);
            let description = item["description"]
                .as_str()
                .filter(|s| !sensitive(name) && s.len() <= 2048 && safe_text(s))
                .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "));
            let field = Field {
                name: name.to_owned(),
                ty,
                description,
                default_value: scalar(name, &item["defaultValue"]),
                deprecated: item["deprecated"] == true || item["deprecation"].is_object(),
                replacement: item["deprecation"]["replacement"]
                    .as_str()
                    .filter(|s| valid_key(s))
                    .map(str::to_owned),
            };
            if name.len() == raw.len() {
                self.properties.push(field);
            } else {
                padded.push(field);
            }
        }
        // Spring Cloud Commons 4.3 repeats a valid key with trailing spaces in
        // both metadata files. A padded spelling never creates or overrides a
        // property, and remains a gap unless all indexed attributes agree.
        if !padded.is_empty() {
            let known = self.properties.iter().collect::<BTreeSet<_>>();
            self.incomplete |= padded.iter().any(|field| !known.contains(field));
        }
    }

    pub(super) fn apply(&self, model: &mut Model, origin: &str) {
        model.incomplete |= self.incomplete;
        for entry in &self.properties {
            if model.keys.len() >= 32768 {
                model.incomplete = true;
                break;
            }
            let row = &mut model.property(&entry.name).setting;
            row.key.clone_from(&entry.name);
            row.environment = environment_name(&entry.name);
            if let Some(ty) = &entry.ty {
                if row.ty.as_ref().is_some_and(|current| current != ty) {
                    row.uncertain = true;
                }
                row.ty = Some(ty.clone());
            }
            if entry.description.is_some() {
                row.description.clone_from(&entry.description);
            }
            if entry.default_value.is_some() {
                row.default_value.clone_from(&entry.default_value);
            }
            let previous = row.metadata.take();
            row.metadata = Some(match previous {
                Some(name) if name != origin && name.len() <= 1024 => format!("{name} · {origin}"),
                Some(name) => name,
                None => origin.to_owned(),
            });
            if row.sensitive() {
                row.default_value = None;
                row.description = None;
            }
            row.deprecated |= entry.deprecated;
            if entry.replacement.is_some() {
                row.replacement.clone_from(&entry.replacement);
            }
        }
    }
}

impl Cache {
    pub(super) async fn populate(
        &self,
        module: &SpringModule,
        model: &mut Model,
        lifetime: &Weak<()>,
        root: &Path,
    ) -> Result<()> {
        let mut budget = 64 * 1024 * 1024;
        let mut accumulated = 0usize;
        for (id, (path, stamp)) in module.metadata_archives().enumerate() {
            ensure!(lifetime.strong_count() > 0, "Spring configuration expired");
            if id >= 512 || budget == 0 || accumulated > 24 * 1024 * 1024 {
                model.incomplete = true;
                break;
            }
            // The compiler's local classpath can include arbitrary files in the
            // worktree. Project metadata is read through checked resource roots.
            if path.starts_with(root) {
                model.incomplete = true;
                continue;
            }
            let cached = self
                .0
                .lock()
                .get(path)
                .filter(|(old, _)| *old == stamp)
                .map(|(_, value)| value.clone());
            let catalog = if let Some(cached) = cached {
                cached
            } else {
                let docs = match classpath::configuration_metadata(path, stamp, &mut budget).await {
                    Ok(docs) => docs,
                    Err(_) => {
                        model.incomplete = true;
                        continue;
                    }
                };
                let mut catalog = Catalog::default();
                for bytes in docs {
                    accumulated += bytes.len();
                    if accumulated > 24 * 1024 * 1024 {
                        catalog.incomplete = true;
                        break;
                    }
                    catalog.add(&bytes);
                }
                let catalog = Arc::new(catalog);
                let mut cache = self.0.lock();
                if cache.len() >= 1024 {
                    cache.clear();
                }
                cache.insert(path.to_owned(), (stamp, catalog.clone()));
                catalog
            };
            if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
                catalog.apply(model, name);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_padded_metadata_duplicate_does_not_mark_a_complete_catalog_partial() {
        let sample=br#"{"properties":[
            {"name":"spring.cloud.loadbalancer.health-check.interval ","type":"java.time.Duration","defaultValue":"25s"},
            {"name":"spring.cloud.loadbalancer.health-check.interval","type":"java.time.Duration","defaultValue":"25s"}
        ]}"#;
        let mut catalog = Catalog::parse(sample);
        catalog.add(br#"{"properties":[{"name":"spring.cloud.loadbalancer.health-check.interval ","type":"java.time.Duration","defaultValue":"25s"}]}"#);
        assert!(!catalog.incomplete);
        assert_eq!(catalog.properties.len(), 1);
        let conflicting=br#"{"properties":[{"name":"spring.cloud.loadbalancer.health-check.interval ","type":"java.time.Duration","defaultValue":"26s"}]}"#;
        assert!(Catalog::parse(conflicting).incomplete);
        catalog.add(conflicting);
        assert!(catalog.incomplete);
        assert_eq!(catalog.properties.len(), 1);
        assert!(Catalog::parse(br#"{"properties":[{"name":"broken key"}]}"#).incomplete);
    }
}
