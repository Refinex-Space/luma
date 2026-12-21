use super::*;
use crate::lsp_store::DocumentDiagnosticsUpdate;
use language::{Buffer, DiagnosticSourceKind};
use lsp::{DiagnosticSeverity, LanguageServerId};
use std::borrow::Cow;
use util::ResultExt as _;

impl IssueKind {
    pub(super) fn message(self) -> &'static str {
        match self {
            Self::Type => i18n::t("Property type mismatch"),
            Self::Deprecated => i18n::t("Deprecated key"),
            Self::Parse => i18n::t("Could not parse configuration"),
            Self::Unsupported => i18n::t("Unsupported configuration"),
            Self::Duplicate => i18n::t("Duplicate key"),
            Self::Unknown => i18n::t("Unknown key"),
            Self::Conflict => i18n::t("Conflicts"),
        }
    }
}

fn describe(setting: &Setting) -> String {
    let mut lines = vec![setting.key.clone()];
    if let Some(ty) = &setting.ty {
        lines.push(if ty == "java.lang.Integer" {
            "java.lang.Integer (int)".into()
        } else {
            ty.clone()
        });
    }
    if !setting.sensitive()
        && let Some(text) = &setting.description
    {
        lines.push(text.clone());
    }
    if !setting.sensitive()
        && let Some(value) = &setting.default_value
    {
        lines.push(format!("{} · {value}", i18n::t("Default value")));
    }
    if setting.deprecated {
        lines.push(i18n::t("Deprecated key").to_owned());
        if let Some(replacement) = &setting.replacement {
            lines.push(format!("{} · {replacement}", i18n::t("Replacement key")));
        }
    }
    if let Some(origin) = &setting.metadata {
        lines.push(format!("{} · {origin}", i18n::t("Configuration metadata")));
    }
    if !setting.environment.is_empty() {
        lines.push(setting.environment.clone());
    }
    lines.join("\n")
}

impl ConfigurationIndex {
    fn model(&self, path: &Path) -> Option<&Model> {
        self.models.get(self.module_for(path)?)
    }

    pub(in crate::spring) fn targets(&self, path: &Path, position: Position) -> Vec<Location> {
        let mut targets = Vec::new();
        if let Some(model) = self.model(path) {
            let java = path
                .extension()
                .is_some_and(|extension| extension == "java");
            for name in self.at(path, position) {
                let Some(property) = model.keys.get(&uniform(&name)) else {
                    continue;
                };
                if java {
                    for definition in &property.definitions {
                        if let Some(location) = &definition.source.location
                            && !targets.contains(location)
                        {
                            targets.push(location.clone());
                        }
                    }
                } else {
                    for binding in &property.setting.bindings {
                        if matches!(binding.kind, BindingKind::Field | BindingKind::Value)
                            && !targets.contains(&binding.location)
                        {
                            targets.push(binding.location.clone());
                        }
                    }
                }
                if targets.len() >= 32 {
                    break;
                }
            }
        }
        targets
    }

    pub(in crate::spring) fn hover(&self, path: &Path, position: Position) -> Option<String> {
        let model = self.model(path)?;
        let names = self.at(path, position);
        let [name] = names.as_slice() else {
            return None;
        };
        let property = model.keys.get(&uniform(name))?;
        let mut message = describe(&property.setting);
        let mut locations = Vec::new();
        for definition in &property.definitions {
            let source = &definition.source;
            locations.push(
                format!(
                    "{} #{} {}",
                    source.name,
                    source.document,
                    source.profile.as_deref().unwrap_or_default()
                )
                .trim_end()
                .to_owned(),
            );
            if locations.len() >= 10 {
                break;
            }
        }
        if !locations.is_empty() {
            message.push_str(&format!(
                "\n{} · {}",
                i18n::t("Source"),
                locations.join(", ")
            ));
        }
        Some(message)
    }

    fn messages(&self) -> BTreeMap<PathBuf, Vec<lsp::Diagnostic>> {
        let mut results = BTreeMap::<PathBuf, Vec<lsp::Diagnostic>>::new();
        for model in self.models.values() {
            for property in model.keys.values() {
                for problem in &property.setting.problems {
                    let location = &problem.location;
                    let items = results.entry(location.path.clone()).or_default();
                    let code =
                        lsp::NumberOrString::String(format!("spring.config.{:?}", problem.kind));
                    if items.len() >= 64
                        || items
                            .iter()
                            .any(|d| d.range == location.range && d.code.as_ref() == Some(&code))
                    {
                        continue;
                    }
                    items.push(lsp::Diagnostic {
                        range: location.range,
                        severity: Some(match problem.kind {
                            IssueKind::Parse | IssueKind::Type => DiagnosticSeverity::ERROR,
                            IssueKind::Unknown | IssueKind::Unsupported => {
                                DiagnosticSeverity::INFORMATION
                            }
                            _ => DiagnosticSeverity::WARNING,
                        }),
                        tags: (problem.kind == IssueKind::Deprecated)
                            .then(|| vec![lsp::DiagnosticTag::DEPRECATED]),
                        source: Some("Spring Configuration".into()),
                        code: Some(code),
                        message: lsp::DiagnosticMessage::String(problem.kind.message().to_owned()),
                        ..Default::default()
                    });
                }
            }
        }
        results
    }
}

impl State {
    // A partial key can be typed before the first saved-file analysis finishes.
    // Only inspect the imported libraries here. Never feed a dirty document to
    // the saved-source reader or spawn another JVM for a completion request.
    pub(in crate::spring) fn prepare_completions(
        &self,
        module: &crate::spring::SpringModule,
        root: Arc<Path>,
        cx: &mut Context<Project>,
    ) -> Option<Task<()>> {
        if self.index.is_some() || self.catalogs.lock().contains_key(&module.name) {
            return None;
        }
        let catalogs = self.catalogs.clone();
        let cache = self.cache.clone();
        let lifetime = Arc::downgrade(&self.lifetime);
        let module = module.clone();
        Some(cx.background_spawn(async move {
            let mut model = Model::default();
            if cache
                .populate(&module, &mut model, &lifetime, &root)
                .await
                .is_ok()
                && lifetime.strong_count() > 0
            {
                catalogs.lock().insert(module.name, Arc::new(model));
            }
        }))
    }

    pub(in crate::spring) fn suggestions(
        &self,
        module: &str,
        prefix: &str,
        word: &str,
    ) -> Vec<(String, String)> {
        let cached = self.catalogs.lock().get(module).cloned();
        let Some(model) = self
            .index
            .as_ref()
            .and_then(|index| index.models.get(module))
            .or(cached.as_deref())
        else {
            return Vec::new();
        };
        let parent = uniform(prefix);
        let start = format!("{}{}", parent, uniform(word));
        let skip = prefix.matches('.').count();
        model
            .keys
            .range(start.clone()..)
            .take_while(|(key, _)| key.starts_with(&start))
            .filter_map(|(_, property)| {
                let setting = &property.setting;
                if setting.metadata.is_none()
                    && !setting
                        .bindings
                        .iter()
                        .any(|b| matches!(b.kind, BindingKind::Field | BindingKind::Value))
                {
                    return None;
                }
                let key = setting
                    .key
                    .split('.')
                    .skip(skip)
                    .collect::<Vec<_>>()
                    .join(".");
                (!key.is_empty() && !key.contains('[')).then(|| (key, describe(setting)))
            })
            .take(120)
            .collect()
    }
}

impl Project {
    pub(super) fn publish_configuration(
        &self,
        server: LanguageServerId,
        index: &ConfigurationIndex,
        cx: &mut Context<Self>,
    ) {
        let updates = index
            .messages()
            .into_iter()
            .filter_map(|(path, diagnostics)| {
                let uri = lsp::Uri::from_file_path(path).ok()?;
                Some(DocumentDiagnosticsUpdate {
                    server_id: server,
                    diagnostics: lsp::PublishDiagnosticsParams {
                        uri,
                        diagnostics,
                        version: None,
                    },
                    registration_id: None,
                    result_id: None,
                    disk_based_sources: Cow::Borrowed(&[]),
                })
            })
            .collect();
        self.lsp_store.update(cx, |store, cx| {
            store.clear_local_diagnostic_source(server, cx);
            store
                .merge_lsp_diagnostics(DiagnosticSourceKind::Pushed, updates, |_, _, _| false, cx)
                .log_err();
        });
    }

    pub(in crate::spring) fn refresh_configuration(
        &mut self,
        tree: WorktreeId,
        cx: &mut Context<Self>,
    ) {
        let Some(slot) = self.spring_project(tree) else {
            return;
        };
        if slot.configuration.index.is_some()
            || slot.configuration.loading.is_some()
            || slot.index.is_none()
            || slot.has_unsaved_changes(cx)
        {
            return;
        }
        let generation = slot.configuration.generation;
        let jdt = slot.jdt;
        let Some(slot) = self.spring.slots.get_mut(&jdt) else {
            return;
        };
        slot.configuration.scheduled = Some(cx.spawn(async move |project, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(230))
                .await;
            let task = project
                .update(cx, |project, cx| {
                    let slot = project.spring_project(tree)?;
                    if slot.configuration_generation() != generation || slot.has_unsaved_changes(cx)
                    {
                        return None;
                    }
                    Some(project.spring_configuration(tree, cx))
                })
                .ok()
                .flatten();
            if let Some(task) = task
                && task.await.is_err()
            {
                log::debug!("Spring configuration refresh superseded or unavailable");
            }
        }));
    }

    pub(in crate::spring) fn configuration_changed(
        &mut self,
        jdt: LanguageServerId,
        cx: &mut Context<Self>,
    ) {
        let Some(slot) = self.spring.slots.get_mut(&jdt) else {
            return;
        };
        let tree = slot.tree;
        let observed = slot.configuration.index.is_some()
            || slot.configuration.loading.is_some()
            || slot.configuration.scheduled.is_some();
        slot.configuration.invalidate();
        if let Some(server) = slot.server_id() {
            self.lsp_store.update(cx, |store, cx| {
                store.clear_local_diagnostic_source(server, cx)
            });
        }
        if observed {
            self.refresh_configuration(tree, cx);
        }
        cx.notify();
    }
}

// Parse the unfinished YAML key in a bounded prefix. Events preserve nesting
// without constructing values or expanding anchors. Spring Tools handles forms
// that cannot be established from this incomplete document.
pub(in crate::spring) fn yaml_parent(
    buffer: &Buffer,
    position: Position,
    word: &str,
) -> Option<String> {
    use yaml_rust2::parser::{Event, Parser};
    let point = language::point_from_lsp(position);
    let end = buffer.point_utf16_to_offset(point.0);
    if end > 64 * 1024 {
        return None;
    }
    let mut text = buffer.text_for_range(0..end).collect::<String>();
    text.push_str(": null");
    let mut stack: Vec<Option<String>> = Vec::new();
    let mut parser = Parser::new_from_str(&text);
    for _ in 0..16000 {
        let (event, mark) = parser.next_token().ok()?;
        match event {
            Event::DocumentStart | Event::DocumentEnd => stack.clear(),
            Event::MappingStart(0, None) if stack.len() < 48 => stack.push(None),
            Event::MappingEnd => {
                stack.pop();
                if let Some(key) = stack.last_mut() {
                    *key = None;
                }
            }
            Event::Scalar(value, _, 0, None) => {
                let key = stack.last_mut()?;
                if key.is_some() {
                    *key = None;
                } else if value == word && mark.line() == position.line as usize + 1 {
                    let mut prefix = String::new();
                    for parent in stack.iter().take(stack.len() - 1) {
                        let part = parent.as_deref()?;
                        if !valid_key(part) {
                            return None;
                        }
                        prefix.push_str(part);
                        prefix.push('.');
                    }
                    return Some(prefix);
                } else {
                    *key = Some(value);
                }
            }
            Event::StreamStart => {}
            _ => return None,
        }
    }
    None
}
