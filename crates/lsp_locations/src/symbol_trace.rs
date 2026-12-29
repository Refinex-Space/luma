use super::{
    Anchor, Buffer, LocationMatch, LspLocationsDelegate, LspLocationsPicker, LspPickerKind,
    build_location_matches,
};
use editor::{Editor, actions::TraceSymbolOrigins};
use gpui::{DismissEvent, Entity, Subscription, Task, WeakEntity};
use project::{
    Project,
    symbol_trace::{OriginKind, SymbolTrace},
};
use std::{cell::RefCell, rc::Rc};
use ui::prelude::*;
use util::ResultExt as _;
use workspace::{Toast, Workspace, notifications::NotificationId};

type Cursor = (Entity<Buffer>, Anchor);

pub(super) fn cursor(editor: &Editor, cx: &App) -> Option<Cursor> {
    editor
        .buffer()
        .read(cx)
        .text_anchor_for_position(editor.selections.newest_anchor().head(), cx)
}

fn message(workspace: &mut Workspace, text: impl ToString, cx: &mut Context<Workspace>) {
    workspace.show_toast(
        Toast::new(
            NotificationId::unique::<TraceSymbolOrigins>(),
            text.to_string(),
        )
        .autohide(),
        cx,
    );
}

pub(super) fn register(editor: &mut Editor, cx: &mut Context<Editor>) {
    let editor_handle = cx.weak_entity();
    let pending = RefCell::new(None);
    editor
        .register_action(move |_: &TraceSymbolOrigins, window, cx| {
            let Some(editor) = editor_handle.upgrade() else {
                return;
            };
            let Some(workspace) = editor.read(cx).workspace() else {
                return;
            };
            // Repeating the command cancels both the pending query and its future modal.
            *pending.borrow_mut() =
                workspace.update(cx, |workspace, cx| open(editor, workspace, window, cx));
        })
        .detach();
}

fn open(
    editor: Entity<Editor>,
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> Option<Task<()>> {
    let Some(source) = cursor(editor.read(cx), cx) else {
        message(
            workspace,
            ui::t("Place the cursor on a symbol to trace its origins."),
            cx,
        );
        return None;
    };
    let project = workspace.project().clone();
    let query = project.update(cx, |project, cx| {
        project.trace_symbol_origins(source.0.clone(), source.1, cx)
    });
    let editor = editor.downgrade();
    Some(cx.spawn_in(window, async move |workspace, cx| {
        let result = query.await;
        workspace
            .update_in(cx, |workspace, window, cx| {
                if workspace.has_active_modal(window, cx)
                    || workspace.active_item_as::<Editor>(cx) != editor.upgrade()
                    || editor
                        .upgrade()
                        .and_then(|editor| cursor(editor.read(cx), cx))
                        .as_ref()
                        != Some(&source)
                {
                    return;
                }
                let trace = match result {
                    Ok(trace) => trace,
                    Err(error) => return message(workspace, error, cx),
                };
                let origins = match trace.origins(&project, cx) {
                    Ok(origins) => origins,
                    Err(error) => return message(workspace, error, cx),
                };
                if origins.is_empty() {
                    let reason = trace
                        .gaps()
                        .first()
                        .map(ToString::to_string)
                        .unwrap_or_else(|| ui::t("No symbol origins found").to_owned());
                    return message(workspace, reason, cx);
                }
                let locations = origins
                    .iter()
                    .map(|origin| origin.location.clone())
                    .collect::<Vec<_>>();
                let matches = build_location_matches(&locations, cx);
                let labels = origins
                    .iter()
                    .map(|origin| {
                        let kinds = origin
                            .kinds
                            .iter()
                            .map(|kind| match kind {
                                OriginKind::Definition => ui::t("Definition"),
                                OriginKind::TypeDefinition => ui::t("Type definition"),
                                OriginKind::Implementation => ui::t("Implementation"),
                                OriginKind::Reference => ui::t("Reference"),
                                OriginKind::Contribution => ui::t("Contributed location"),
                            })
                            .collect::<Vec<_>>();
                        SharedString::from(kinds.join(" · "))
                    })
                    .collect();
                workspace.toggle_modal(window, cx, |window, cx| {
                    let mut delegate = LspLocationsDelegate::new(
                        LspPickerKind::Definition,
                        matches,
                        project.clone(),
                        editor,
                        None,
                    );
                    let trace = Trace::new(trace, labels, source, &project, cx);
                    delegate.navigation = project::navigation::NavigationQuery::capture(
                        &project,
                        &trace.source.0,
                        cx,
                    )
                    .and_then(|query| query.resolve(locations, cx))
                    .map(|positions| {
                        let positions = if trace.results.gaps().is_empty() {
                            positions
                        } else {
                            let reason = trace
                                .results
                                .gaps()
                                .iter()
                                .map(ToString::to_string)
                                .collect::<Vec<_>>()
                                .join(" · ");
                            positions.with_incomplete_reason(reason.into())
                        };
                        let proof = trace.results.clone();
                        let owner = project.downgrade();
                        positions.with_guard(move |cx| {
                            owner
                                .upgrade()
                                .is_some_and(|project| proof.current(&project, cx))
                        })
                    });
                    delegate.trace = Some(trace);
                    LspLocationsPicker::with_delegate(delegate, window, cx)
                });
            })
            .log_err();
    }))
}

pub(super) struct Trace {
    results: Rc<SymbolTrace>,
    source: Cursor,
    pub labels: Vec<SharedString>,
    _subscriptions: Vec<Subscription>,
    _cancel: Task<()>,
}

impl Trace {
    fn new(
        results: SymbolTrace,
        labels: Vec<SharedString>,
        source: Cursor,
        project: &Entity<Project>,
        cx: &mut Context<LspLocationsPicker>,
    ) -> Self {
        let cancelled = results.cancelled();
        let cancel = cx.spawn(async move |picker, cx| {
            cancelled.await;
            if let Some(picker) = picker.upgrade() {
                picker.update(cx, |_, cx| cx.emit(DismissEvent));
            }
        });
        let check = |picker: &LspLocationsPicker, cx: &mut Context<LspLocationsPicker>| {
            let delegate = &picker.picker.read(cx).delegate;
            if !delegate.trace_current(cx) {
                cx.emit(DismissEvent);
            }
        };
        let subscriptions = vec![
            cx.subscribe(project, move |picker, _, _: &project::Event, cx| {
                check(picker, cx)
            }),
            cx.observe(project, move |picker, _, cx| check(picker, cx)),
        ];
        Self {
            results: Rc::new(results),
            source,
            labels,
            _subscriptions: subscriptions,
            _cancel: cancel,
        }
    }

    pub fn header(&self, cx: &App) -> AnyElement {
        let language = self
            .source
            .0
            .read(cx)
            .language()
            .map(|language| language.name().to_string());
        h_flex()
            .w_full()
            .min_w_0()
            .px_3()
            .py_1()
            .gap_2()
            .child(Label::new(ui::t("Trace Symbol Origins")).weight(gpui::FontWeight::SEMIBOLD))
            .when_some(language, |row, language| {
                row.child(Label::new(language).color(Color::Muted))
            })
            .when(!self.results.gaps().is_empty(), |row| {
                let gaps = self
                    .results
                    .gaps()
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(" ");
                row.child(
                    Label::new(format!("{} · {gaps}", ui::t("Partial results")))
                        .color(Color::Warning)
                        .size(LabelSize::Small)
                        .truncate(),
                )
            })
            .into_any_element()
    }

    pub fn open(
        &self,
        editor: WeakEntity<Editor>,
        item: &LocationMatch,
        split: bool,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some(workspace) = editor
            .upgrade()
            .and_then(|editor| editor.read(cx).workspace())
        else {
            return;
        };
        let trace = self.results.clone();
        let source = self.source.clone();
        let location = item.location();
        // Recheck after modal dismissal. A deferred ordinary navigation could
        // otherwise resolve the old offsets against a changed document.
        window.defer(cx, move |window, cx| {
            workspace.update(cx, |workspace, cx| {
                if workspace.active_item_as::<Editor>(cx) != editor.upgrade()
                    || editor
                        .upgrade()
                        .and_then(|editor| cursor(editor.read(cx), cx))
                        .as_ref()
                        != Some(&source)
                    || !trace.current(workspace.project(), cx)
                {
                    message(
                        workspace,
                        ui::t("Symbol locations changed. Trace the symbol again."),
                        cx,
                    );
                    return;
                }
                editor::semantic_results::open(workspace, location, split, window, cx);
            });
        });
    }
}

impl LspLocationsDelegate {
    pub(super) fn trace_current(&self, cx: &App) -> bool {
        self.navigation
            .as_ref()
            .is_none_or(|results| results.current(cx))
            && self.trace.as_ref().is_none_or(|trace| {
                trace.results.current(&self.project, cx)
                    && self
                        .editor
                        .upgrade()
                        .and_then(|editor| cursor(editor.read(cx), cx))
                        .as_ref()
                        == Some(&trace.source)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use editor::test::editor_lsp_test_context::EditorLspTestContext;
    use gpui::TestAppContext;
    use picker::PickerDelegate as _;
    use project::trusted_worktrees::{self, PathTrust, TrustedWorktrees};

    const SOURCE: &str = "trait Cost {}\nfn apply<T: Coˇst>() {}";

    async fn fixture(cx: &mut TestAppContext) -> EditorLspTestContext {
        cx.update(crate::init);
        let mut cx = EditorLspTestContext::new_rust(
            lsp::ServerCapabilities {
                text_document_sync: Some(lsp::TextDocumentSyncCapability::Kind(
                    lsp::TextDocumentSyncKind::INCREMENTAL,
                )),
                definition_provider: Some(lsp::OneOf::Left(true)),
                ..Default::default()
            },
            cx,
        )
        .await;
        let workspace = cx.workspace.clone();
        cx.update(|_, cx| {
            trusted_worktrees::init(Default::default(), cx);
            let project = workspace.read(cx).project().read(cx);
            let store = project.worktree_store();
            let tree = project
                .visible_worktrees(cx)
                .next()
                .expect("tree")
                .read(cx)
                .id();
            trusted_worktrees::track_worktree_trust(store.clone(), None, None, None, cx);
            TrustedWorktrees::try_get_global(cx)
                .expect("trust")
                .update(cx, |trust, cx| {
                    trust.trust(
                        &store,
                        [PathTrust::Worktree(tree)].into_iter().collect(),
                        cx,
                    );
                });
        });
        cx.set_state(SOURCE);
        cx.lsp
            .set_request_handler::<lsp::request::GotoDefinition, _, _>(async move |params, _| {
                let uri = params.text_document_position_params.text_document.uri;
                let range = lsp::Range::new(lsp::Position::new(0, 6), lsp::Position::new(0, 10));
                Ok(Some(lsp::GotoDefinitionResponse::Scalar(
                    lsp::Location::new(uri, range),
                )))
            });
        cx.run_until_parked();
        cx.dispatch_action(TraceSymbolOrigins);
        cx.run_until_parked();
        cx
    }

    fn active(cx: &mut EditorLspTestContext) -> Option<Entity<LspLocationsPicker>> {
        let workspace = cx.workspace.clone();
        cx.update(|_, cx| workspace.read(cx).active_modal::<LspLocationsPicker>(cx))
    }

    #[gpui::test]
    async fn semantic_picker_only_navigates_on_confirm(cx: &mut TestAppContext) {
        let mut cx = fixture(cx).await;
        cx.assert_editor_state(SOURCE);
        let modal = active(&mut cx).expect("symbol picker");
        cx.update(|window, cx| {
            modal.read(cx).picker.clone().update(cx, |picker, cx| {
                let trace = picker.delegate.trace.as_ref().expect("trace");
                assert_eq!(
                    trace.labels.first().expect("kind").as_ref(),
                    ui::t("Definition")
                );
                assert!(picker.delegate.try_get_preview_data_for_match(cx).is_some());
                picker.delegate.confirm(false, window, cx);
            });
        });
        cx.run_until_parked();
        cx.assert_editor_state("trait «Costˇ» {}\nfn apply<T: Cost>() {}");
        cx.dispatch_action(workspace::ReopenLastPicker);
        cx.run_until_parked();
        assert!(active(&mut cx).is_none());
    }

    #[gpui::test]
    async fn semantic_picker_expires_without_showing_or_opening_stale_source(
        cx: &mut TestAppContext,
    ) {
        let mut cx = fixture(cx).await;
        let modal = active(&mut cx).expect("symbol picker");
        let changed = "// changed\ntrait Cost {}\nfn apply<T: Coˇst>() {}";
        cx.set_state(changed);
        cx.run_until_parked();
        assert!(active(&mut cx).is_none());
        cx.update(|window, cx| {
            modal.read(cx).picker.clone().update(cx, |picker, cx| {
                assert!(picker.delegate.try_get_preview_data_for_match(cx).is_none());
                picker.delegate.confirm(false, window, cx);
            });
        });
        cx.run_until_parked();
        cx.assert_editor_state(changed);
    }
}
