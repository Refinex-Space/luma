use super::*;
use language::DiagnosticSourceKind;
use project::java_context::{Operation, Query, Session, Site};
use sha2::{Digest as _, Sha256};

impl Selection {
    pub(super) fn diagnostics(&self, quality: bool, cx: &AsyncApp) -> Result<Semantic> {
        self.project.read_with(cx, |project, cx| {
            let store = project.lsp_store();
            let store = store.read(cx);
            let buffer = self.buffer.read(cx);
            let snapshot = buffer.snapshot();
            let servers = store.relevant_server_ids_for_capability_check(&self.buffer, cx);
            let current = |server| servers.contains(&server)
                && store.language_server_for_id(server).is_some_and(|server| server.is_connected())
                && store.current_document_version(buffer, server).is_some();
            let mut result = Semantic::default();
            let mut diagnostics = Vec::new();
            let mut truncated = false;
            let mut filtered = false;
            let mut ready = !quality && servers.iter().copied().any(current);
            for (server, entry) in snapshot.diagnostic_entries_in_range_with_server_id(0..snapshot.len(), false) {
                let diagnostic = &entry.diagnostic;
                if !diagnostic.is_primary {
                    continue;
                }
                let local_quality = diagnostic.source_kind == DiagnosticSourceKind::Other
                    && diagnostic.source.as_deref() == Some("Sonar · Luma Code Quality");
                if quality != local_quality || (!quality && !current(server)) {
                    continue;
                }
                ready = true;
                if !entry.range.start.is_valid(&snapshot) || !entry.range.end.is_valid(&snapshot)
                    || (diagnostic.is_disk_based && buffer.is_dirty()) {
                    filtered = true;
                    continue;
                }
                let range = entry.range.start.to_offset(&snapshot)..entry.range.end.to_offset(&snapshot);
                if range.start > range.end || sensitive_context(&snapshot, &range) {
                    filtered = true;
                    continue;
                }
                if diagnostics.len() >= MAX_RESULTS {
                    truncated = true;
                    break;
                }
                let source = diagnostic.source.as_deref().filter(|value| safe_label(value));
                let code = diagnostic.code.as_ref().filter(|code| match code {
                    lsp::NumberOrString::Number(_) => true,
                    lsp::NumberOrString::String(value) => safe_label(value),
                });
                let message = diagnostic.message.as_str();
                let message = (message.len() <= 256 && safe_label(message)).then_some(message);
                let location = language::range_to_lsp(
                    snapshot.offset_to_point_utf16(range.start)..snapshot.offset_to_point_utf16(range.end)
                ).map_err(|_|anyhow!("stale"))?;
                let mut row = json!({
                    "source":source, "code":code, "message":message, "severity":diagnostic.severity,
                    "range":location, "disk_based":diagnostic.is_disk_based
                });
                let digest = Sha256::digest(row.to_string().as_bytes());
                row["id"] = json!(format!("{digest:x}"));
                diagnostics.push(row);
                result.locations.push((self.buffer.clone(), range));
            }
            // Buffer stores published diagnostics, including anchored results, not
            // proof that a server has completed a fresh analysis of this revision.
            result.data = if ready {
                json!({
                    "status": if filtered || truncated {"partial"} else {"published"},
                    "diagnostics":diagnostics, "truncated":truncated, "coordinates":"utf16",
                    "freshness":"latest_published"
                })
            } else {
                json!({"status":"not_ready", "reason": if quality { "no_quality_publication" } else { "no_current_server" }})
            };
            Ok(result)
        })
    }

    pub(super) async fn index(
        &self,
        action: &str,
        value: Option<&str>,
        cx: &mut AsyncApp,
    ) -> Result<Semantic> {
        use Operation::*;
        let operations: &[Operation] = match (action, value) {
            ("java", None) => &[Project, Sdk],
            ("java", Some("project")) => &[Project],
            ("java", Some("modules")) => &[Modules],
            ("java", Some("module_dependencies")) => &[ModuleDependencies],
            ("java", Some("sdk")) => &[Sdk],
            ("java", Some("maven_model")) => &[MavenModel],
            ("java", Some("symbols")) => &[Symbols],
            ("java", Some("type_hierarchy")) => &[TypeHierarchy],
            ("java", Some("unused")) => &[Unused],
            ("spring", None | Some("bean_graph")) => &[BeanGraph],
            ("spring", Some("beans")) => &[Beans],
            ("spring", Some("injections")) => &[Injections],
            ("spring", Some("endpoints")) => &[Endpoints],
            ("spring", Some("configuration")) => &[Configuration],
            ("spring", Some("property_usages")) => &[PropertyUsages],
            _ => bail!("invalid_arguments"),
        };
        let session = Session::new(&self.project);
        let mut pages = Vec::new();
        let root = self.files.root_name_str();
        for &operation in operations {
            self.check(cx)?;
            let build = matches!(
                operation,
                Project | Sdk | Modules | ModuleDependencies | MavenModel
            );
            // The model is scoped to the root. Ask about its saved build data even
            // when the selected Java source has unsaved edits. Framework indexes
            // deliberately disallow dirty documents and cannot answer for them.
            let path = if build {
                root.to_owned()
            } else {
                if self.buffer.read_with(cx, |buffer, _| buffer.is_dirty()) {
                    return Ok(Semantic {
                        data: json!({"status":"not_ready","reason":"unsaved_document_not_indexed"}),
                        ..Default::default()
                    });
                }
                self.files
                    .root_name()
                    .join(&self.path.path)
                    .as_unix_str()
                    .to_owned()
            };
            let mut query = Query::new(operation, path);
            query.limit = Some(12);
            if matches!(operation, TypeHierarchy | Injections | PropertyUsages) {
                query.line = Some(self.range.start.line);
                query.column = Some(self.range.start.character);
            }
            let page =
                cx.update(|cx| session.query(query, cx))
                    .await
                    .map_err(|error| match error.to_string().as_str() {
                        "java_context_stale" => anyhow!("stale"),
                        "java_context_access_denied" => anyhow!("restricted"),
                        _ => anyhow!("failed"),
                    })?;
            pages.push(page);
        }
        let mut locations = Vec::new();
        let mut records = Vec::new();
        let mut reasons = std::collections::BTreeSet::new();
        let mut truncated = false;
        let mut bytes = 0;
        for page in &pages {
            reasons.extend(page.reasons.iter().copied());
            truncated |= page.next_cursor.is_some();
            for record in &page.records {
                let sites = std::iter::once(&record.site).chain(record.related.as_ref());
                let targets = sites
                    .map(|site| self.site(site, cx))
                    .collect::<Result<Vec<_>>>();
                let Ok(targets) = targets else {
                    reasons.insert("filtered_evidence");
                    continue;
                };
                let row = serde_json::to_value(record).map_err(|_| anyhow!("failed"))?;
                let text = row.to_string();
                if sensitive(&text) {
                    reasons.insert("filtered_evidence");
                    continue;
                }
                bytes += text.len();
                if bytes > 12 * 1024 {
                    truncated = true;
                    break;
                }
                records.push(row);
                locations.extend(targets.into_iter().flatten());
            }
        }
        let mut result = self.locations(locations, cx).await?;
        let proof = session.proof(&pages).context("stale")?;
        ensure!(cx.update(|cx| proof.current(cx)), "stale");
        result.proof = Some(Proof::Index(proof));
        ensure!(
            result.data["status"] != "restricted" && result.data["status"] != "partial",
            "restricted"
        );
        let status = if !records.is_empty() {
            if reasons.is_empty() && !truncated {
                "ok"
            } else {
                "partial"
            }
        } else if reasons.iter().any(|reason| reason.contains("filtered")) {
            "restricted"
        } else if reasons.iter().any(|&reason| reason != "no_semantic_match") {
            "not_ready"
        } else {
            "no_match"
        };
        result.data =
            json!({"status":status, "reasons":reasons, "records":records, "truncated":truncated});
        Ok(result)
    }

    fn site(&self, site: &Site, cx: &AsyncApp) -> Result<Option<lsp::Location>> {
        self.project.read_with(cx, |project, cx| {
            let path = project
                .find_project_path(&site.path, cx)
                .context("restricted")?;
            ensure!(
                path.worktree_id == self.path.worktree_id
                    && self.files.root_name().join(&path.path).as_unix_str() == site.path,
                "restricted"
            );
            if !path.path.is_empty() {
                ensure!(super::super::tool_path(&path.path), "restricted");
                if self
                    .files
                    .entry_for_path(&path.path)
                    .is_some_and(|entry| entry.is_file())
                {
                    self.check_path(&path, false, cx)?;
                }
            }
            let Some(range) = site.range else {
                return Ok(None);
            };
            let uri = lsp::Uri::from_file_path(self.files.absolutize(&path.path))
                .map_err(|_| anyhow!("restricted"))?;
            Ok(Some(lsp::Location::new(uri, range)))
        })
    }
}
