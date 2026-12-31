use super::declaration::{Declaration, Kind, method_signatures, unique_member};
use super::*;
use std::{
    cell::Cell,
    collections::{BTreeSet, VecDeque},
    time::{Duration, Instant},
};

const MAX_NODES: usize = 256;
const MAX_REQUESTS: usize = 48;

#[derive(Clone, Default)]
pub(super) struct Budget {
    started: Cell<Option<Instant>>,
    sent: Cell<usize>,
    exhausted: Cell<bool>,
}

impl Budget {
    fn claim(&self, timeout: Duration) -> Option<Duration> {
        let start = self.started.get().unwrap_or_else(Instant::now);
        self.started.set(Some(start));
        let remaining = timeout.saturating_sub(start.elapsed());
        if self.sent.get() >= MAX_REQUESTS || remaining.is_zero() {
            self.exhausted.set(true);
            return None;
        }
        self.sent.set(self.sent.get() + 1);
        Some(remaining)
    }
}

const MAX_IMPLEMENTATIONS: usize = 32;

pub(super) struct SuperLinks;
impl Request for SuperLinks {
    type Params = Value;
    type Result = Option<Vec<Value>>;
    const METHOD: &'static str = "java/findLinks";
}

pub(super) type Members = HierarchyRequest<lsp::request::DocumentSymbolRequest>;
pub(super) type Implementations = HierarchyRequest<lsp::request::GotoImplementation>;
pub(super) type Definition = HierarchyRequest<lsp::request::GotoDefinition>;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Site(String, lsp::Position, lsp::Position);

fn same_uri(left: &Uri, right: &Uri) -> bool {
    left == right
        || (left.scheme() == "file"
            && right.scheme() == "file"
            && left.to_file_path().ok() == right.to_file_path().ok())
}

impl TypeItem {
    fn key(&self) -> Site {
        let identity = if self.uri.scheme() == "file" {
            self.uri
                .to_file_path()
                .ok()
                .and_then(|file| file.into_os_string().into_string().ok())
        } else {
            None
        };
        Site(
            identity.unwrap_or_else(|| self.uri.as_str().to_string()),
            self.selection.start,
            self.selection.end,
        )
    }

    pub(super) fn method(&self) -> Option<&str> {
        self.raw["data"]["method_name"].as_str().filter(|name| {
            !name.is_empty()
                && name.len() <= 512
                && !name.chars().any(char::is_control)
                && self.raw["data"]["method"]
                    .as_str()
                    .is_some_and(|handle| !handle.is_empty())
        })
    }

    fn inherited(&self) -> bool {
        self.raw["kind"].as_u64() == Some(21)
    }

    fn at(&self, uri: &Uri, position: lsp::Position) -> bool {
        same_uri(&self.uri, uri) && (self.selection.start..self.selection.end).contains(&position)
    }

    pub(super) fn is_object(&self) -> bool {
        self.name.as_ref() == "Object" && self.detail.as_deref() == Some("java.lang")
    }
}

#[derive(Default)]
pub(super) struct Page {
    pub root: Option<TypeItem>,
    pub items: Vec<TypeItem>,
    pub partial: bool,
    pub above: usize,
}

impl Page {
    fn insert(&mut self, item: TypeItem) {
        if self.items.len() >= MAX_NODES {
            self.partial = true;
        } else if !self
            .items
            .iter()
            .any(|existing| existing.key() == item.key())
        {
            self.items.push(item);
        }
    }
}

fn location(raw: &Value) -> Option<(Uri, lsp::Range)> {
    let uri = parse_java_uri(raw.get("uri").or_else(|| raw.get("targetUri"))?.as_str()?)?;
    let range: lsp::Range = serde_json::from_value(
        raw.get("range")
            .or_else(|| raw.get("targetSelectionRange"))?
            .clone(),
    )
    .ok()?;
    (range.start < range.end).then_some((uri, range))
}

fn params(uri: &Uri, position: lsp::Position) -> Value {
    json!({"textDocument":{"uri":uri},"position":position})
}

impl Source {
    pub(super) async fn wire<R: Request<Params = Value, Result = Option<Vec<Value>>>>(
        &self,
        params: Value,
        cx: &mut AsyncWindowContext,
    ) -> Result<Vec<Value>> {
        let (server, timeout) = cx.update(|_, cx| {
            (
                self.current_server(cx),
                ProjectSettings::get_global(cx)
                    .global_lsp_settings
                    .get_request_timeout(),
            )
        })?;
        let server = server.context("JDT LS changed")?;
        // A method page can follow several undeclared types and verify further
        // candidates in reverse. All branches share the same deadline and quota.
        let Some(timeout) = self.budget.claim(timeout) else {
            return Ok(Vec::new());
        };
        let mut items = server
            .request::<R>(params, timeout)
            .await
            .into_response()?
            .unwrap_or_default();
        ensure!(
            cx.update(|_, cx| self
                .current_server(cx)
                .is_some_and(|active| Arc::ptr_eq(&active, &server)))?,
            "Java project changed"
        );
        let limit = if R::METHOD == Members::METHOD {
            8192
        } else {
            MAX_NODES
        };
        if items.len() > limit {
            self.budget.exhausted.set(true);
            items.truncate(limit);
        }
        Ok(items)
    }

    pub(super) async fn page(
        &self,
        root: Option<TypeItem>,
        direction: Direction,
        mode: Mode,
        cx: &mut AsyncWindowContext,
    ) -> Result<Page> {
        let mut page = if mode == Mode::Types {
            let (root, items) = self.fetch(root, direction, cx).await?;
            Page {
                root,
                items,
                ..Page::default()
            }
        } else {
            self.method_page(root, direction, mode, cx).await?
        };
        // Only use display signatures backed by JDT's exact method selection.
        // Keep opaque handles untouched, including when the file is unopened.
        if mode == Mode::Methods || (mode == Mode::Super && page.items.len() > 1) {
            self.signatures(&mut page, cx).await?;
        }
        page.partial |= self.budget.exhausted.get();
        cx.update(|_, cx| {
            if page
                .root
                .as_ref()
                .is_some_and(|item| !self.visible(item, cx))
            {
                return Page {
                    partial: true,
                    ..Page::default()
                };
            }
            let mut offset = 0;
            let mut above = 0;
            page.items.retain(|item| {
                let visible = self.visible(item, cx);
                if !visible {
                    page.partial = true;
                }
                if visible && offset < page.above {
                    above += 1;
                }
                offset += 1;
                visible
            });
            page.above = above;
            page
        })
    }

    pub(super) async fn signatures(
        &self,
        page: &mut Page,
        cx: &mut AsyncWindowContext,
    ) -> Result<()> {
        let start = Instant::now();
        let wait = Duration::from_millis(160);
        let mut files = Vec::new();
        for item in page.root.iter().chain(&page.items) {
            if files.len() == 8 {
                break;
            }
            if item.method().is_some()
                && item.uri.scheme() == "file"
                && !files.iter().any(|uri| same_uri(uri, &item.uri))
                && cx.update(|_, cx| self.visible(item, cx))?
            {
                files.push(item.uri.clone());
            }
        }
        for uri in files {
            if self.budget.exhausted.get()
                || self.budget.sent.get() >= MAX_REQUESTS
                || start.elapsed() >= wait
            {
                break;
            }
            self.validate_target(&uri, cx).await?;
            let (server, timeout) = cx.update(|_, cx| {
                (
                    self.current_server(cx),
                    ProjectSettings::get_global(cx)
                        .global_lsp_settings
                        .get_request_timeout(),
                )
            })?;
            let Some(remaining) = self.budget.claim(timeout) else {
                break;
            };
            let timeout = wait.saturating_sub(start.elapsed()).min(remaining);
            if timeout.is_zero() {
                break;
            }
            let response = server
                .context("JDT LS changed")?
                .request::<Members>(json!({"textDocument":{"uri":uri}}), timeout)
                .await
                .into_response();
            match response {
                Ok(Some(symbols)) if symbols.len() <= 8192 => {
                    let signatures = cx
                        .background_spawn(async move { method_signatures(symbols) })
                        .await;
                    for target in page.root.iter_mut().chain(&mut page.items) {
                        if same_uri(&uri, &target.uri)
                            && let Some(method) = target.method()
                            && let Some(Some(signature)) =
                                signatures.get(&(target.selection.start, target.selection.end))
                            && signature
                                .strip_prefix(method)
                                .is_some_and(|params| params.starts_with('('))
                        {
                            target.signature = Some(signature.clone());
                        }
                    }
                }
                Ok(_) => {}
                Err(error) => {
                    if matches!(
                        State::request_error(&error),
                        State::Stale | State::Cancelled
                    ) {
                        return Err(error);
                    }
                    break;
                }
            }
        }
        Ok(())
    }

    async fn prepared(
        &self,
        uri: &Uri,
        position: lsp::Position,
        cx: &mut AsyncWindowContext,
    ) -> Result<Option<TypeItem>> {
        self.validate_target(uri, cx).await?;
        let mut candidates = self.request::<Prepare>(params(uri, position), cx).await?;
        if candidates.len() != 1 {
            return Ok(None);
        }
        Ok(candidates
            .pop()
            .filter(|item| !item.inherited() && item.at(uri, position)))
    }

    async fn resolved(
        &self,
        target: &Value,
        cx: &mut AsyncWindowContext,
    ) -> Result<Option<TypeItem>> {
        let Some((uri, range)) = location(target) else {
            return Ok(None);
        };
        let item = self.prepared(&uri, range.start, cx).await?;
        Ok(item.filter(|item| item.selection == range))
    }

    pub(super) async fn enclosing_class(
        &self,
        cx: &mut AsyncWindowContext,
    ) -> Result<Option<TypeItem>> {
        let Some(position) = self
            .declaration_at(self.position, cx)
            .await?
            .and_then(|source| source.owner)
        else {
            return Ok(None);
        };
        Ok(self
            .prepared(self.query.symbol().uri(), position, cx)
            .await?
            .filter(|item| item.method().is_none()))
    }

    pub(super) async fn edge_items(
        &self,
        item: &TypeItem,
        direction: Direction,
        cx: &mut AsyncWindowContext,
    ) -> Result<Vec<TypeItem>> {
        self.validate_target(&item.uri, cx).await?;
        let params = json!({"item":item.raw});
        match direction {
            Direction::Both => anyhow::bail!("A single hierarchy edge needs a direction"),
            Direction::Supertypes => self.request::<Supertypes>(params, cx).await,
            Direction::Subtypes => self.request::<Subtypes>(params, cx).await,
        }
    }

    pub(super) fn visible(&self, item: &TypeItem, cx: &App) -> bool {
        self.query
            .target(self.project.read(cx), &item.uri, item.selection, cx)
            .is_some()
    }

    async fn declared_neighbors(
        &self,
        root: &TypeItem,
        direction: Direction,
        cx: &mut AsyncWindowContext,
    ) -> Result<Page> {
        let mut page = Page::default();
        let mut pending = VecDeque::from([root.clone()]);
        let mut seen = BTreeSet::from([root.key()]);
        let mut expanded = 0usize;
        while let Some(current) = pending.pop_front() {
            if self.budget.exhausted.get() || expanded >= MAX_REQUESTS {
                page.partial = true;
                break;
            }
            expanded += 1;
            let items = self.edge_items(&current, direction, cx).await?;
            for item in items {
                if seen.len() > MAX_NODES {
                    page.partial = true;
                    return Ok(page);
                }
                if !seen.insert(item.key()) {
                    continue;
                }
                if item.method() != root.method()
                    || item.raw["data"]["method"] != root.raw["data"]["method"]
                    || !cx.update(|_, cx| self.visible(&item, cx))?
                {
                    page.partial = true;
                    continue;
                }
                // JDT reports SymbolKind.Null for a class which inherits but
                // does not declare this method. Its range is a type identifier.
                if item.inherited() {
                    pending.push_back(item);
                } else {
                    page.insert(item);
                }
            }
        }
        Ok(page)
    }

    async fn parents(&self, root: &TypeItem, cx: &mut AsyncWindowContext) -> Result<Page> {
        let mut result = self
            .declared_neighbors(root, Direction::Supertypes, cx)
            .await?;
        let request =
            json!({"type":"superImplementation","position":params(&root.uri,root.selection.start)});
        let links = match self.wire::<SuperLinks>(request, cx).await {
            Ok(links) => links,
            Err(error) if State::request_error(&error) == State::Unsupported => {
                result.partial = true;
                return Ok(result);
            }
            Err(error) => return Err(error),
        };
        if links.len() > MAX_NODES {
            result.partial = true;
        }
        for link in links.into_iter().take(MAX_NODES) {
            if self.budget.exhausted.get() {
                result.partial = true;
                break;
            }
            let Some((uri, range)) = location(&link) else {
                result.partial = true;
                continue;
            };
            if result
                .items
                .iter()
                .any(|item| same_uri(&item.uri, &uri) && item.selection == range)
            {
                continue;
            }
            if link["kind"] != "method"
                || !cx.update(|_, cx| {
                    self.query
                        .target(self.project.read(cx), &uri, range, cx)
                        .is_some()
                })?
            {
                result.partial = true;
                continue;
            }
            if let Some(item) = self.resolved(&link, cx).await?
                && item.method() == root.method()
                && item.key() != root.key()
            {
                result.insert(item);
            } else {
                result.partial = true;
            }
        }
        Ok(result)
    }

    async fn children(&self, root: &TypeItem, cx: &mut AsyncWindowContext) -> Result<Page> {
        let mut result = self
            .declared_neighbors(root, Direction::Subtypes, cx)
            .await?;
        // Generic substitution may produce Null on the entire JDT branch.
        // Implementation results include indirect descendants and lambdas of
        // other contracts; only a proven reverse edge is a direct child.
        let implementations = match self
            .wire::<Implementations>(params(&root.uri, root.selection.start), cx)
            .await
        {
            Ok(items) => items,
            Err(error) if State::request_error(&error) == State::Unsupported => {
                result.partial = true;
                return Ok(result);
            }
            Err(error) => return Err(error),
        };
        let mut checked = 0;
        for value in implementations {
            let Some((uri, range)) = location(&value) else {
                result.partial = true;
                continue;
            };
            if root.at(&uri, range.start)
                || result
                    .items
                    .iter()
                    .any(|item| same_uri(&item.uri, &uri) && item.selection == range)
            {
                continue;
            }
            if self.budget.exhausted.get() || checked >= MAX_IMPLEMENTATIONS {
                result.partial = true;
                break;
            }
            checked += 1;
            if !cx.update(|_, cx| {
                self.query
                    .target(self.project.read(cx), &uri, range, cx)
                    .is_some()
            })? {
                result.partial = true;
                continue;
            }
            let Some(item) = self.resolved(&value, cx).await? else {
                continue;
            };
            if item.method() != root.method() {
                continue;
            }
            let parents = self.parents(&item, cx).await?;
            result.partial |= parents.partial;
            if parents
                .items
                .iter()
                .any(|parent| parent.key() == root.key())
            {
                result.insert(item);
            }
        }
        Ok(result)
    }

    async fn definition(
        &self,
        position: lsp::Position,
        cx: &mut AsyncWindowContext,
    ) -> Result<Option<TypeItem>> {
        let reply = self
            .wire::<Definition>(params(self.query.symbol().uri(), position), cx)
            .await?;
        let [target] = reply.as_slice() else {
            return Ok(None);
        };
        let Some((uri, selection)) = location(target) else {
            return Ok(None);
        };
        if !cx.update(|_, cx| {
            self.query
                .target(self.project.read(cx), &uri, selection, cx)
                .is_some()
        })? {
            return Ok(None);
        }
        self.resolved(target, cx).await
    }

    async fn declared_member(
        &self,
        owner: &TypeItem,
        constructor: bool,
        cx: &mut AsyncWindowContext,
    ) -> Result<Option<TypeItem>> {
        self.validate_target(&owner.uri, cx).await?;
        let symbols = self
            .wire::<Members>(json!({"textDocument":{"uri":owner.uri}}), cx)
            .await?;
        let Some(selection) = unique_member(symbols, owner, constructor) else {
            return Ok(None);
        };
        let member = self.prepared(&owner.uri, selection.start, cx).await?;
        Ok(member.filter(|item| {
            item.selection == selection && item.name == owner.name && item.method().is_some()
        }))
    }

    async fn constructor_target(
        &self,
        mut declaration: Declaration,
        cx: &mut AsyncWindowContext,
    ) -> Result<Option<TypeItem>> {
        let mut seen = BTreeSet::new();
        while seen.len() < MAX_REQUESTS && seen.insert(declaration.position) {
            match declaration.kind {
                Kind::Delegation => {
                    let Some(next) = self.definition(declaration.position, cx).await? else {
                        return Ok(None);
                    };
                    if !same_uri(&next.uri, self.query.symbol().uri())
                        || next.method() != Some(next.name.as_ref())
                    {
                        return Ok(None);
                    }
                    let Some(target) = self.declaration_at(next.selection.start, cx).await? else {
                        return Ok(None);
                    };
                    if target.owner.is_none() || target.owner != declaration.owner {
                        return Ok(None);
                    }
                    declaration = target;
                }
                Kind::SuperCall => {
                    return Ok(self
                        .definition(declaration.position, cx)
                        .await?
                        .filter(|item| item.method() == Some(item.name.as_ref())));
                }
                Kind::Constructor => {
                    let Some(owner) = declaration.owner else {
                        return Ok(None);
                    };
                    let Some(child) = self.prepared(self.query.symbol().uri(), owner, cx).await?
                    else {
                        return Ok(None);
                    };
                    let mut parents = self
                        .edge_items(&child, Direction::Supertypes, cx)
                        .await?
                        .into_iter()
                        .filter(|item| {
                            item.raw["kind"] == 5 && !item.is_object() && item.method().is_none()
                        });
                    let Some(parent) = parents.next() else {
                        return Ok(None);
                    };
                    if parents.next().is_some() {
                        return Ok(None);
                    }
                    return self.declared_member(&parent, true, cx).await;
                }
                _ => return Ok(None),
            }
        }
        Ok(None)
    }

    async fn functional_method(
        &self,
        declaration: Declaration,
        cx: &mut AsyncWindowContext,
    ) -> Result<Option<TypeItem>> {
        match declaration.kind {
            Kind::Functional => Ok(self
                .definition(declaration.position, cx)
                .await?
                .filter(|item| item.method().is_some())),
            Kind::MethodReference(Some(expected)) => {
                // Resolving the identifier after :: selects the implementation,
                // not the method of the functional interface at this site.
                let Some(interface) = self.definition(expected, cx).await? else {
                    return Ok(None);
                };
                if interface.raw["kind"] != 11
                    || interface.method().is_some()
                    || !self
                        .edge_items(&interface, Direction::Supertypes, cx)
                        .await?
                        .is_empty()
                {
                    return Ok(None);
                }
                self.declared_member(&interface, false, cx).await
            }
            _ => Ok(None),
        }
    }

    async fn method_page(
        &self,
        root: Option<TypeItem>,
        direction: Direction,
        mode: Mode,
        cx: &mut AsyncWindowContext,
    ) -> Result<Page> {
        let item = if let Some(item) = root {
            self.prepared(&item.uri, item.selection.start, cx)
                .await?
                .filter(|bound| bound.key() == item.key())
        } else {
            let Some(declaration) = self.declaration_at(self.position, cx).await? else {
                return Ok(Page::default());
            };
            match declaration.kind {
                Kind::Constructor | Kind::SuperCall | Kind::Delegation if mode == Mode::Super => {
                    let mut page = Page::default();
                    if let Some(target) = self.constructor_target(declaration, cx).await? {
                        page.insert(target);
                    }
                    return Ok(page);
                }
                Kind::Functional | Kind::MethodReference(_) => {
                    let interface = self.functional_method(declaration, cx).await?;
                    if mode == Mode::Super {
                        let Some(method) = interface else {
                            return Ok(Page::default());
                        };
                        let mut page = self.parents(&method, cx).await?;
                        page.insert(method);
                        return Ok(page);
                    }
                    interface
                }
                Kind::Class if mode == Mode::Super => {
                    let Some(root) = self
                        .prepared(self.query.symbol().uri(), declaration.position, cx)
                        .await?
                    else {
                        return Ok(Page::default());
                    };
                    ensure!(root.method().is_none(), "Expected a Java type");
                    let parents = self.edge_items(&root, Direction::Supertypes, cx).await?;
                    let mut page = Page {
                        root: Some(root),
                        ..Page::default()
                    };
                    for parent in parents {
                        if parent.is_object() {
                            continue;
                        }
                        if parent.method().is_some()
                            || parent.inherited()
                            || !cx.update(|_, cx| self.visible(&parent, cx))?
                        {
                            page.partial = true;
                            continue;
                        }
                        page.insert(parent);
                    }
                    return Ok(page);
                }
                Kind::Method => {
                    self.prepared(self.query.symbol().uri(), declaration.position, cx)
                        .await?
                }
                _ => return Ok(Page::default()),
            }
        };
        let Some(root) = item.filter(|item| item.method().is_some()) else {
            return Ok(Page::default());
        };
        let mut page = match direction {
            Direction::Both => {
                let mut parents = self.parents(&root, cx).await?;
                parents.above = parents.items.len();
                let children = self.children(&root, cx).await?;
                parents.partial |= children.partial;
                for child in children.items {
                    parents.insert(child);
                }
                parents
            }
            Direction::Supertypes => self.parents(&root, cx).await?,
            Direction::Subtypes => self.children(&root, cx).await?,
        };
        page.root = Some(root);
        Ok(page)
    }
}
