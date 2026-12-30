use super::*;
use std::collections::{BTreeMap, VecDeque};

const MAX_DEPTH: usize = 6;
const MAX_METHODS: usize = 64;
const MAX_CALLS: usize = 512;
const MAX_SOURCE_BYTES: usize = 16 * 1024 * 1024;
const INCOMING: &str = request::CallHierarchyIncomingCalls::METHOD;

struct Source {
    text: Rope,
    declarations: Vec<language::Declaration>,
    module: Option<String>,
    test: bool,
    source_set: Option<String>,
}

#[derive(Clone)]
struct Method {
    site: Site,
    body: Range,
    class: String,
    name: String,
    constructor: bool,
}

impl Source {
    fn offsets(&self, range: Range) -> Outcome<std::ops::Range<usize>> {
        let start = checked_offset(&self.text, range.start).ok_or("jdt_invalid_range")?;
        let end = checked_offset(&self.text, range.end).ok_or("jdt_invalid_range")?;
        Ok(start..end)
    }

    fn method(&self, site: &Site, item: &Value, calls: &[Range]) -> Outcome<Method> {
        let full = self.offsets(range(&item["range"])?)?;
        let selected = self.offsets(site.range)?;
        let mut declarations = self.declarations.iter().filter(|declaration| {
            matches!(
                declaration.kind,
                language::SymbolKind::Method | language::SymbolKind::Constructor
            ) && full.start <= declaration.range.start
                && declaration.range.end <= full.end
        });
        let member = declarations.next().ok_or("jdt_method_unresolved")?;
        let constructor = member.kind == language::SymbolKind::Constructor;
        // JDT LS 1.62 replaces an incoming item's selectionRange with a call
        // site. Only accept that variant when it matches a validated fromRange.
        if declarations.next().is_some()
            || (member.range != selected && !calls.contains(&site.range))
            || symbol_kind(item)? != if constructor { "constructor" } else { "method" }
            || symbol_label(item)?.rsplit('.').next() != Some(&member.name)
        {
            return Err("jdt_method_mismatch");
        }
        // Never infer a test class from a filename, item detail or the server's display name.
        let (container, owner) = member
            .container
            .rsplit_once("::")
            .unwrap_or(("", &member.container));
        let class = member.container.replace("::", ".");
        if !qualified(&class)
            || !self.declarations.iter().any(|declaration| {
                language::is_type_declaration(declaration.kind)
                    && declaration.container == container
                    && declaration.name == owner
            })
        {
            return Err("jdt_class_unresolved");
        }
        let selection = Range::new(
            point_to_lsp(self.text.offset_to_point_utf16(member.range.start)),
            point_to_lsp(self.text.offset_to_point_utf16(member.range.end)),
        );
        Ok(Method {
            body: range(&item["range"])?,
            site: Site {
                path: site.path.clone(),
                range: selection,
            },
            name: member.name.clone(),
            class,
            constructor,
        })
    }

    fn call_site(&self, value: &Value, caller: Range, callee: &str) -> Outcome<Range> {
        let site = range(value)?;
        let offsets = self.offsets(site)?;
        if !within(caller, site) || offsets.len() > 8192 {
            return Err("jdt_invalid_call_site");
        }
        // JDT may select the invocation including its qualifier, or just the identifier.
        let spelling: String = self.text.chunks_in_range(offsets).collect();
        if !spelling
            .split(|ch| !identifier_part(ch))
            .any(|part| part == callee)
        {
            return Err("jdt_call_site_mismatch");
        }
        Ok(site)
    }
}

struct Sources<'a> {
    session: &'a Session,
    files: BTreeMap<PathBuf, Source>,
    remaining: usize,
}

impl Sources<'_> {
    async fn get(&mut self, path: &Path, cx: &mut AsyncApp) -> Outcome<&Source> {
        if !self.files.contains_key(path) {
            if self.files.len() >= MAX_METHODS {
                return Err("jdt_impact_document_limit");
            }
            let scope = &self.session.scope;
            let (module, Some(root)) = scope
                .model
                .as_ref()
                .and_then(|model| model.source_ownership(path))
                .ok_or("java_module_unresolved")?
            else {
                return Err("java_source_set_unresolved");
            };
            let text = self.session.document(path, cx).await?;
            self.remaining = self
                .remaining
                .checked_sub(text.len())
                .ok_or("jdt_impact_source_limit")?;
            let declarations = cx
                .background_spawn({
                    let text = text.clone();
                    let path = path.to_owned();
                    async move { language::declarations(&text.to_string(), None, &path) }
                })
                .await
                .map_err(|_| "java_declarations_unavailable")?;
            self.files.insert(
                path.to_owned(),
                Source {
                    text,
                    declarations,
                    module: module.name.clone(),
                    test: root.test,
                    source_set: root.source_set.clone(),
                },
            );
        }
        self.files.get(path).ok_or("java_document_unavailable")
    }
}

impl Method {
    fn label(&self) -> String {
        let class = self.class.rsplit('.').next().unwrap_or(&self.class);
        format!("{class}.{}", self.name)
    }

    fn candidate(&self, source: &Source, chain: &[Method], root: &Site, batch: &mut Batch) -> Fact {
        let mut path = self.label();
        for step in chain.iter().rev() {
            let label = step.label();
            if path.len() + label.len() + " → ".len() > 508 {
                batch.reasons.insert("jdt_call_path_truncated");
                path.push('…');
                break;
            }
            path.push_str(" → ");
            path.push_str(&label);
        }
        let mut fact = Fact::new(
            "related_test",
            &self.name,
            &self.site.path,
            "jdtls",
            "candidate",
        )
        .with("method", INCOMING)
        .with("class", &self.class)
        .with("scope", "test")
        .with("declaration_start", self.body.start.line.to_string())
        .with("depth", chain.len().to_string())
        .with("call_path", path)
        .with("reason", "test_source_caller_requires_discovery");
        if let Some(set) = source.source_set.as_deref().filter(|set| identifier(set)) {
            fact = fact.with("source_set", set);
        }
        if let Some(declaration) = chain.first() {
            let body = declaration.body;
            let end = body
                .end
                .line
                .saturating_add(u32::from(body.end.character != 0));
            fact = fact
                .with("origin_start", body.start.line.to_string())
                .with("origin_end", end.to_string());
        }
        fact.module = source.module.clone();
        fact.range = Some(self.site.range);
        fact.related = Some(root.location());
        fact
    }
}

impl Session {
    pub(super) fn check_impact_path(&self, path: &Path, cx: &AsyncApp) -> Outcome<()> {
        if self.scope.epoch.impact.is_some()
            && (self
                .scope
                .model
                .as_ref()
                .and_then(|model| model.source_ownership(path))
                .and_then(|(_, root)| root)
                .is_some_and(|root| root.generated.is_some())
                || self
                    .project
                    .read_with(cx, |project, _| project.is_generated_java(path))
                    .map_err(|_| "jdt_changed")?)
        {
            return Err("java_generated_source_withheld");
        }
        Ok(())
    }

    pub(super) async fn impact_callers(
        &self,
        root: &Site,
        item: &Value,
        batch: &mut Batch,
        cx: &mut AsyncApp,
    ) -> Outcome<()> {
        let mut sources = Sources {
            session: self,
            files: BTreeMap::new(),
            remaining: MAX_SOURCE_BYTES,
        };
        let declaration = sources.get(&root.path, cx).await?.method(root, item, &[])?;
        if !batch.push(
            root.fact(
                &self.scope,
                "call_root",
                &declaration.name,
                request::CallHierarchyPrepare::METHOD,
            )
            .with("symbol_kind", symbol_kind(item)?),
        ) {
            return Ok(());
        }
        // Breadth-first order keeps the shortest observed justification. A spelling
        // alone cannot distinguish overloads, including overloads in the same file.
        let mut visited = vec![root.clone()];
        let mut queue = VecDeque::from([(item.clone(), vec![declaration])]);
        let mut calls = MAX_CALLS;
        let mut sites = MAX_CALLS;
        while let Some((item, chain)) = queue.pop_front() {
            let callee = chain.last().ok_or("jdt_method_unresolved")?;
            let results = match self
                .request::<request::CallHierarchyIncomingCalls>(json!({"item":item}), cx)
                .await
            {
                Ok(results) => results,
                Err(reason @ "jdt_request_failed") => {
                    batch.reasons.insert(reason);
                    continue;
                }
                Err(reason) => return Err(reason),
            };
            for mut incoming in results {
                calls = calls.checked_sub(1).ok_or("jdt_impact_call_limit")?;
                let Some(caller) = incoming.get_mut("from").map(Value::take) else {
                    batch.reasons.insert("jdt_caller_missing");
                    continue;
                };
                let site = match hierarchy_site(&self.scope, &caller) {
                    Ok(site) => site,
                    Err(reason) => {
                        batch.reasons.insert(reason);
                        continue;
                    }
                };
                let source = match sources.get(&site.path, cx).await {
                    Ok(source) => source,
                    Err(
                        reason @ ("jdt_changed"
                        | "jdt_document_changed"
                        | "jdt_impact_source_limit"
                        | "jdt_impact_document_limit"),
                    ) => return Err(reason),
                    Err(reason) => {
                        batch.reasons.insert(reason);
                        continue;
                    }
                };
                let Some(ranges) = incoming["fromRanges"]
                    .as_array()
                    .filter(|ranges| !ranges.is_empty())
                else {
                    batch.reasons.insert("jdt_call_site_missing");
                    continue;
                };
                let caller_range = range(&caller["range"])?;
                if sites == 0 {
                    return Err("jdt_impact_site_limit");
                }
                if ranges.len() > sites {
                    batch.reasons.insert("jdt_impact_site_limit");
                }
                let mut locations = Vec::new();
                for value in ranges.iter().take(sites) {
                    sites -= 1;
                    match source.call_site(value, caller_range, &callee.name) {
                        Ok(location) => locations.push(location),
                        Err(reason) => {
                            batch.reasons.insert(reason);
                        }
                    }
                }
                if locations.is_empty() {
                    continue;
                }
                let method = match source.method(&site, &caller, &locations) {
                    Ok(method) => method,
                    Err(reason) => {
                        batch.reasons.insert(reason);
                        continue;
                    }
                };
                for location in locations {
                    let kind = if chain.len() == 1 {
                        "incoming_call"
                    } else {
                        "indirect_call"
                    };
                    let mut fact = site
                        .fact(&self.scope, kind, &method.name, INCOMING)
                        .with("depth", chain.len().to_string())
                        .with("scope", if source.test { "test" } else { "production" });
                    fact.range = Some(location);
                    fact.related = Some(callee.site.location());
                    if !batch.push(fact) {
                        return Ok(());
                    }
                }
                if chain.iter().any(|step| step.site == method.site) {
                    batch.reasons.insert("jdt_call_cycle");
                    continue;
                }
                if visited.contains(&method.site) {
                    continue;
                }
                if visited.len() >= MAX_METHODS {
                    return Err("jdt_impact_method_limit");
                }
                visited.push(method.site.clone());
                if source.module.is_none() {
                    batch.reasons.insert("java_module_unresolved");
                }
                if source.test && !method.constructor {
                    let candidate = method.candidate(source, &chain, root, batch);
                    if !batch.push(candidate) {
                        return Ok(());
                    }
                }
                if chain.len() == MAX_DEPTH {
                    batch.reasons.insert("jdt_impact_depth_limit");
                    continue;
                }
                let mut path = chain.clone();
                path.push(method);
                queue.push_back((caller, path));
            }
        }
        Ok(())
    }
}
