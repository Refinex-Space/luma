use super::{
    AsyncWindowContext, Call, CallDisplay, CallHierarchyItem, CallHierarchyMode, Entity, Location,
    Project, attach_labels, compute_call_display, item_location,
};
use anyhow::{Context as _, Result};
use gpui::App;
use language::ToOffset;
use project::{
    lsp_command::CallHierarchyResponse,
    navigation::{NavigationQuery, NavigationResults},
};
use std::collections::{HashMap, HashSet};

pub(super) type Edge = (CallHierarchyItem, Vec<Location>);

pub(super) struct CallBatch {
    pub calls: Vec<Call>,
    pub results: Option<NavigationResults>,
}

pub(super) fn same_item(left: &CallHierarchyItem, right: &CallHierarchyItem) -> bool {
    left.server_id == right.server_id
        && left.buffer == right.buffer
        && left.selection_range == right.selection_range
        && left.name == right.name
        && left.kind == right.kind
        && left.range == right.range
        && left.detail == right.detail
        && left.data == right.data
}

pub(super) async fn request(
    item: &CallHierarchyItem,
    project: &Entity<Project>,
    mode: CallHierarchyMode,
    cx: &mut AsyncWindowContext,
) -> Result<CallHierarchyResponse<Edge>> {
    let local = project.read_with(cx, |project, _| {
        project.is_local().then(|| project.lsp_store())
    });
    Ok(match mode {
        CallHierarchyMode::Incoming => {
            let response = if let Some(store) = local {
                store
                    .update(cx, |store, cx| {
                        store.incoming_calls_with_status(item.clone(), cx)
                    })
                    .await?
            } else {
                CallHierarchyResponse {
                    items: project
                        .update(cx, |project, cx| project.incoming_calls(item.clone(), cx))
                        .await?
                        .context("Incoming calls unavailable")?,
                    omitted: 0,
                }
            };
            CallHierarchyResponse {
                items: response
                    .items
                    .into_iter()
                    .map(|call| (call.from, call.from_ranges))
                    .collect(),
                omitted: response.omitted,
            }
        }
        CallHierarchyMode::Outgoing => {
            let response = if let Some(store) = local {
                store
                    .update(cx, |store, cx| {
                        store.outgoing_calls_with_status(item.clone(), cx)
                    })
                    .await?
            } else {
                CallHierarchyResponse {
                    items: project
                        .update(cx, |project, cx| project.outgoing_calls(item.clone(), cx))
                        .await?
                        .context("Outgoing calls unavailable")?,
                    omitted: 0,
                }
            };
            CallHierarchyResponse {
                items: response
                    .items
                    .into_iter()
                    .map(|call| (call.to, call.from_ranges))
                    .collect(),
                omitted: response.omitted,
            }
        }
    })
}

impl CallBatch {
    pub fn resolve(
        response: CallHierarchyResponse<Edge>,
        route: &[Location],
        query: Option<&NavigationQuery>,
        mode: CallHierarchyMode,
        cx: &App,
    ) -> Option<Self> {
        let edges = response.items;
        let results = if let Some(query) = query {
            let locations = edges.iter().flat_map(|(item, sites)| {
                std::iter::once(item_location(item)).chain(sites.iter().cloned())
            });
            Some(
                query
                    .resolve(route.iter().cloned().chain(locations), cx)?
                    .with_omitted(response.omitted),
            )
        } else {
            None
        };
        let accepted = match &results {
            Some(results) => Some(results.checked(cx)?.iter().collect::<HashSet<_>>()),
            None => None,
        };
        let authorized =
            |location: &Location| accepted.as_ref().is_none_or(|set| set.contains(location));
        if !route.iter().all(authorized) {
            return None;
        }

        // Two overloads can share the same declaration range. Only coalesce
        // records whose complete server-issued item can be used interchangeably.
        let mut groups = HashMap::new();
        let mut calls = Vec::<Call>::new();
        for (item, mut sites) in edges {
            let declaration = item_location(&item);
            if !authorized(&declaration) {
                continue;
            }
            let has_sites = !sites.is_empty();
            sites.retain(authorized);
            if has_sites && sites.is_empty() {
                continue;
            }
            let bucket: &mut Vec<usize> = groups
                .entry((item.server_id, declaration.clone()))
                .or_default();
            if let Some(existing) = bucket
                .iter()
                .find(|&&index| {
                    calls
                        .get(index)
                        .is_some_and(|call| same_item(&item, &call.item))
                })
                .and_then(|&index| calls.get_mut(index))
            {
                existing.sites.extend(sites);
                continue;
            }
            bucket.push(calls.len());
            calls.push(Call {
                item,
                target: declaration,
                sites,
                site_count: 1,
                label: None,
                label_includes_detail: false,
                display: CallDisplay::default(),
            });
        }

        for call in &mut calls {
            call.sites.sort_by_cached_key(|site| {
                let buffer = site.buffer.read(cx);
                (
                    site.buffer.entity_id(),
                    site.range.start.to_offset(buffer),
                    site.range.end.to_offset(buffer),
                )
            });
            call.sites.dedup();
            // An implicit call can have a declaration but no source range. It
            // remains navigable as a single node, never as a synthetic call site.
            call.site_count = call.sites.len().max(1);
            if (mode == CallHierarchyMode::Incoming || query.is_none())
                && let Some(first) = call.sites.first()
            {
                call.target = first.clone();
            }
        }
        Some(Self { calls, results })
    }

    pub async fn prepare_display(
        &mut self,
        project: &Entity<Project>,
        cx: &mut AsyncWindowContext,
    ) -> Result<()> {
        attach_labels(&mut self.calls, project, cx).await;
        cx.update(|_, cx| {
            if self
                .results
                .as_ref()
                .is_some_and(|results| !results.current(cx))
            {
                anyhow::bail!("Call hierarchy changed while preparing labels");
            }
            for call in &mut self.calls {
                call.display = compute_call_display(call, cx);
            }
            self.calls.sort_by_cached_key(|call| {
                let offset = call
                    .target
                    .range
                    .start
                    .to_offset(call.target.buffer.read(cx));
                (
                    super::call_display_path(call.target.buffer.read(cx), cx),
                    offset,
                    call.item.server_id,
                )
            });
            Ok(())
        })?
    }
}
