use super::*;
use crate::java_context::{Page, Record};
use futures::{StreamExt as _, stream};
use std::collections::BTreeSet;

#[derive(Clone)]
pub(super) struct PreviewSource {
    pub location: ProjectPath,
    pub document: Document,
    pub range: Range<Anchor>,
    pub position: lsp::Position,
    pub invocation: Invocation,
}

impl PreviewSource {
    fn can_refresh(&self, project: &Project, cx: &App) -> bool {
        let buffer = self.document.buffer.read(cx);
        !project.is_read_only(cx)
            && !project.java_refactoring.is_busy()
            && project
                .refactoring_revision(self.location.worktree_id, cx)
                .is_some()
            && project.get_open_buffer(&self.location, cx).as_ref() == Some(&self.document.buffer)
            && self.document.unchanged(buffer)
            && !buffer.read_only()
            && !buffer.is_dirty()
            && !buffer.has_conflict()
            && buffer.file().is_some_and(|file| file.disk_state().exists())
            && self.range.start.is_valid(buffer.as_text_snapshot())
            && self.range.end.is_valid(buffer.as_text_snapshot())
    }

    fn refresh(&self, project: &Project, cx: &mut Context<Project>) -> Task<Result<Step>> {
        if !self.can_refresh(project, cx) {
            return Task::ready(Err(anyhow::anyhow!(
                "Select the declaration again to start a new refactoring."
            )));
        }
        // Resolve the intention again. An old server command, a previous list
        // of destinations or a form belonging to a different handle is unsafe.
        project.java_refactor(
            self.document.buffer.clone(),
            self.range.clone(),
            None,
            self.invocation.clone(),
            cx,
        )
    }
}

impl Step {
    pub fn invalid_reason(&self, project: &Project, cx: &App) -> Option<&'static str> {
        let (root, generation, analysis) = match self {
            Step::Menu(request, _) | Step::Input(request, _) => {
                (&request.root, request.generation, &request.analysis)
            }
            Step::Preview(preview) => (&preview.root, preview.generation, &preview.analysis),
        };
        if let Some(reason) = root.checkout.invalid_reason(project, cx) {
            return Some(reason);
        }
        if project.is_read_only(cx) || project.java_refactoring.is_busy() {
            return Some("This project is read-only or another refactoring is running.");
        }
        if generation != project.java_refactoring.generation {
            return Some("This preview has expired");
        }
        if !root
            .server
            .upgrade()
            .is_some_and(|server| server.is_connected())
        {
            return Some("JDT LS has restarted");
        }
        if project.java_semantic_state(root.id, None) != root.semantic_state
            || &impact::Revision::capture(project, root.id) != analysis
        {
            return Some("Java project changed. Request another preview");
        }
        match self {
            Step::Menu(request, _) | Step::Input(request, _) => {
                if !request.target.can_refresh(project, cx) {
                    return Some("Select the declaration again to start a new refactoring.");
                }
            }
            Step::Preview(preview) => {
                for (path, document) in &preview.documents {
                    let live = document.buffer.read(cx);
                    if !document.unchanged(live)
                        || live.is_dirty()
                        || live.read_only()
                        || live.has_conflict()
                        || !live.file().is_some_and(|file| {
                            file.disk_state().exists()
                                && file
                                    .as_local()
                                    .is_some_and(|file| file.abs_path(cx) == *path)
                        })
                    {
                        return Some(
                            "A Java refactoring target changed or is not saved. Save and request another preview",
                        );
                    }
                }
            }
        }
        None
    }

    fn source(&self) -> Option<&PreviewSource> {
        match self {
            Step::Menu(request, _) | Step::Input(request, _) => Some(&request.target),
            Step::Preview(preview) => preview.source.as_ref(),
        }
    }

    pub fn can_refresh(&self, project: &Project, cx: &App) -> bool {
        self.source()
            .is_some_and(|target| target.can_refresh(project, cx))
    }

    pub fn refresh(&self, project: &Project, cx: &mut Context<Project>) -> Task<Result<Step>> {
        match self.source() {
            Some(source) => source.refresh(project, cx),
            None => Task::ready(Err(anyhow::anyhow!("This preview has expired"))),
        }
    }
}

/// A JDT source caller in a test root. Discovery confirms the selector,
/// never whether a test passed or executed the line under review.
#[derive(Debug, Clone)]
pub struct RelatedTest {
    pub module: String,
    pub class: String,
    pub method: String,
    pub path: String,
    pub line: u32,
    pub call_path: String,
    pub depth: u32,
    pub discovered: bool,
    pub change: Option<usize>,
}

#[derive(Debug, Default)]
pub struct RelatedTests {
    pub tests: Vec<RelatedTest>,
    pub partial: bool,
}

fn partial_static_search(has_more: bool, reasons: &BTreeSet<&'static str>) -> bool {
    // The impact API also describes runtime coverage. Its standard caveats
    // do not mean that a query for static callers was interrupted.
    has_more
        || reasons.iter().any(|reason| {
            !matches!(
                *reason,
                "refactoring_requires_manual_review"
                    | "no_semantic_match"
                    | "dynamic_usages_unresolved"
            )
        })
}

#[test]
fn java_refactoring_partial_search_distinguishes_empty_from_unavailable() {
    let mut reasons = BTreeSet::from([
        "dynamic_usages_unresolved",
        "refactoring_requires_manual_review",
    ]);
    assert!(!partial_static_search(false, &reasons));
    assert!(partial_static_search(true, &reasons));
    reasons.insert("no_semantic_match");
    assert!(!partial_static_search(false, &reasons));
    reasons.insert("jdt_request_failed");
    assert!(partial_static_search(false, &reasons));
    assert!(partial_static_search(
        false,
        &BTreeSet::from(["jdt_impact_site_limit"])
    ));
}

impl JavaPreview {
    pub fn affected_buffer_ids(&self) -> impl Iterator<Item = gpui::EntityId> + '_ {
        self.documents
            .values()
            .map(|document| document.buffer.entity_id())
    }

    pub fn related_tests(self: &Arc<Self>, cx: &mut App) -> Option<Task<Result<RelatedTests>>> {
        let source = self.source.as_ref()?;
        if self.undo
            || self.root.java.is_none()
            || matches!(&source.invocation, Invocation::Action{kind,..} if kind.starts_with("source."))
        {
            return None;
        }
        let preview = self.clone();
        let location = source.location.clone();
        let position = source.position;
        Some(cx.spawn(async move |cx| {
            let project = preview.root.project.upgrade().context("Project closed")?;
            let query = project.update(cx, |project, cx| {
                preview.validate(project, cx)?;
                anyhow::Ok(project.java_refactoring_impact(location, position, cx))
            })?;
            let page = query.await?;
            let result = preview.verify_tests(&project, &page, cx).await?;
            project.update(cx, |project, cx| preview.validate(project, cx))?;
            Ok(result)
        }))
    }

    async fn verify_tests(
        &self,
        project: &Entity<Project>,
        page: &Page,
        cx: &mut AsyncApp,
    ) -> Result<RelatedTests> {
        let mut related = RelatedTests {
            tests: Vec::new(),
            partial: partial_static_search(page.next_cursor.is_some(), &page.reasons),
        };
        let mut rows = Vec::new();
        let mut seen = BTreeSet::new();
        for record in &page.records {
            let Some(test) = self.related_test(record) else {
                related.partial = true;
                continue;
            };
            if seen.insert((
                test.module.clone(),
                test.path.clone(),
                test.line,
                test.method.clone(),
            )) {
                related.tests.push(test);
                rows.push(record);
            }
        }
        if rows.is_empty() {
            return Ok(related);
        }
        let catalog = project.update(cx, |project, cx| {
            self.validate(project, cx)?;
            anyhow::Ok(project.java_catalog(self.root.id, cx))
        })?;
        let catalog = match catalog.await {
            Ok(catalog) => catalog,
            Err(error) => {
                log::debug!("Test discovery unavailable during refactoring: {error}");
                related.partial = true;
                return Ok(related);
            }
        };
        related.partial |= !catalog.warnings.is_empty();
        let mut by_class = BTreeMap::<usize, Vec<usize>>::new();
        for (index, test) in related.tests.iter().enumerate() {
            let source = self.root.path.join(&test.path);
            let mut classes = catalog.classes.iter().enumerate().filter(|(_, class)| {
                class.module == test.module && class.class == test.class && class.path == source
            });
            if let Some((class, _)) = classes.next()
                && classes.next().is_none()
            {
                by_class.entry(class).or_default().push(index);
            } else {
                related.partial = true;
            }
        }
        let mut pending = stream::iter(by_class)
            .map(|(class, indices)| {
                let task = catalog
                    .classes
                    .get(class)
                    .map(|class| cx.update(|cx| catalog.methods(class, cx)));
                async move {
                    (
                        indices,
                        match task {
                            Some(task) => match task.await {
                                Ok(methods) => Some(methods),
                                Err(error) => {
                                    log::debug!("Could not verify Java test methods: {error:#}");
                                    None
                                }
                            },
                            None => None,
                        },
                    )
                }
            })
            .buffer_unordered(4);
        while let Some((indices, methods)) = pending.next().await {
            let Some(methods) = methods else {
                related.partial = true;
                continue;
            };
            for index in indices {
                if let (Some(record), Some(test)) = (rows.get(index), related.tests.get_mut(index))
                {
                    test.discovered = methods
                        .iter()
                        .filter(|method| {
                            method.name == test.method && record.matches_test_line(method.line)
                        })
                        .count()
                        == 1;
                    related.partial |= !test.discovered;
                }
            }
        }
        Ok(related)
    }

    fn related_test(&self, record: &Record) -> Option<RelatedTest> {
        if record.kind != "related_test" || record.detail.get("scope")? != "test" {
            return None;
        }
        let (_, path) = record.site.path.split_once('/')?;
        let path = RelPath::from_unix_str(path)
            .ok()?
            .as_std_path()
            .display()
            .to_string();
        let change = self
            .files
            .iter()
            .position(|file| file.old_path.as_deref() == Some(&path));
        Some(RelatedTest {
            module: record.site.module.clone()?,
            class: record.detail.get("class")?.clone(),
            method: record.name.clone(),
            path,
            line: record.site.range?.start.line.checked_add(1)?,
            call_path: record.detail.get("call_path")?.clone(),
            depth: record.detail.get("depth")?.parse().ok()?,
            change,
            discovered: false,
        })
    }
}
