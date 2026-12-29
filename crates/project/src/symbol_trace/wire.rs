use super::{LIMIT, OriginKind, ProjectPath, Reply, TraceGap};
use futures::{FutureExt, future::LocalBoxFuture};
use lsp::{request, request::Request};
use percent_encoding::percent_decode_str;
use serde_json::{Value, json};
use std::marker::PhantomData;
use util::rel_path::RelPath;

// Preserve the exact bytes until the host has checked the URI and both UTF-16
// ranges. Ordinary navigation can open external files and clip invalid positions.
struct Wire<R>(PhantomData<R>);
impl<R: Request> Request for Wire<R> {
    type Params = Value;
    type Result = Value;
    const METHOD: &'static str = R::METHOD;
}

pub(super) fn query(
    kind: OriginKind,
    server: &lsp::LanguageServer,
    uri: &lsp::Uri,
    position: lsp::Position,
) -> LocalBoxFuture<'static, Reply> {
    fn send<R: Request + 'static>(
        kind: OriginKind,
        server: &lsp::LanguageServer,
        params: Value,
    ) -> LocalBoxFuture<'static, Reply> {
        let response = server.request::<Wire<R>>(params, LIMIT);
        async move {
            let value = match response.await {
                util::ConnectionResult::Timeout => Err(TraceGap::Timeout),
                reply => reply.into_response().map_err(|_| TraceGap::Unavailable),
            };
            Reply::Language(kind, value)
        }
        .boxed_local()
    }

    let mut params = json!({"textDocument":{"uri":uri},"position":position});
    match kind {
        OriginKind::Definition => send::<request::GotoDefinition>(kind, server, params),
        OriginKind::TypeDefinition => send::<request::GotoTypeDefinition>(kind, server, params),
        OriginKind::Implementation => send::<request::GotoImplementation>(kind, server, params),
        OriginKind::Reference => {
            params["context"] = json!({"includeDeclaration":false});
            send::<request::References>(kind, server, params)
        }
        OriginKind::Contribution => {
            async move { Reply::Provider(Err(TraceGap::Unavailable)) }.boxed_local()
        }
    }
}

pub(crate) fn path(raw: &str, tree: &worktree::Snapshot) -> Option<ProjectPath> {
    if raw.len() > 4096 || raw.trim() != raw || raw.contains(['?', '#']) {
        return None;
    }
    // The URL parser resolves dot segments and can turn network paths or
    // escaped separators into apparently local files.
    let parts = raw
        .strip_prefix("file:///")
        .or_else(|| raw.strip_prefix("file:/"))?;
    for segment in parts.split('/') {
        let decoded = percent_decode_str(segment).decode_utf8().ok()?;
        if matches!(decoded.as_ref(), "" | "." | "..")
            || decoded.contains(['/', '\\'])
            || decoded.chars().any(char::is_control)
        {
            return None;
        }
    }
    let uri: lsp::Uri = raw.parse().ok()?;
    if uri.host().is_some() {
        return None;
    }
    let absolute = uri.to_file_path().ok()?;
    let relative = RelPath::new(
        absolute.strip_prefix(tree.abs_path()).ok()?,
        tree.path_style(),
    )
    .ok()?;
    (tree.absolutize(&relative) == absolute).then(|| ProjectPath {
        worktree_id: tree.id(),
        path: relative.into(),
    })
}

#[derive(Clone)]
pub(super) struct Target {
    pub selection: lsp::Range,
    pub extent: lsp::Range,
}

impl Target {
    pub fn parse(value: &Value, tree: &worktree::Snapshot) -> Option<(ProjectPath, Self)> {
        let (uri, selection, extent) = if let Some(target) = value.get("targetUri") {
            (
                target,
                value.get("targetSelectionRange")?,
                value.get("targetRange")?,
            )
        } else {
            let range = value.get("range")?;
            (value.get("uri")?, range, range)
        };
        let path = path(uri.as_str()?, tree)?;
        let selection = serde_json::from_value(selection.clone()).ok()?;
        let extent = serde_json::from_value(extent.clone()).ok()?;
        Some((path, Self { selection, extent }))
    }

    pub fn offsets(self, text: &text::Rope) -> Option<(usize, usize)> {
        use crate::java_project::source::checked_offset;
        let start = checked_offset(text, self.selection.start)?;
        let end = checked_offset(text, self.selection.end)?;
        (start < end
            && start >= checked_offset(text, self.extent.start)?
            && end <= checked_offset(text, self.extent.end)?
            && end - start <= 8192
            && text.line_len(self.selection.start.line) <= 16384)
            .then_some((start, end))
    }
}
