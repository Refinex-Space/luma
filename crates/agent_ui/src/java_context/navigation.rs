use super::*;

pub(super) struct Step {
    pub(super) site: Site,
    session: Session,
    pages: VecDeque<(Query, Arc<Page>)>,
    file: bool,
    selected: usize,
    details: bool,
}

impl Step {
    pub(super) fn current(&self, cx: &mut App) -> bool {
        self.pages
            .back()
            .is_some_and(|(_, page)| self.session.current(page, cx))
    }
}

pub(super) fn operations(extension: Option<&str>) -> &'static [Operation] {
    use Operation::*;
    match extension {
        Some("java") => &[
            BeanGraph,
            Injections,
            Endpoints,
            Configuration,
            PropertyUsages,
            EntityImpact,
        ],
        Some("xml") => &[EntityImpact],
        Some("properties" | "yml" | "yaml") => &[Configuration, PropertyUsages],
        _ => &[],
    }
}

impl Preview {
    pub(super) fn position(&self) -> Option<lsp::Position> {
        if !self.file
            || self.operation == Operation::Symbols
            || (self.operation == Operation::EntityImpact && !self.name.is_empty())
        {
            return None;
        }
        if let Some(step) = self.trail.last() {
            return step.site.range.map(|range| range.start);
        }
        self.cursor.as_ref().map(|cursor| cursor.position)
    }

    pub(super) fn links(
        &self,
        page: &Arc<Page>,
        site: &Site,
        related: bool,
        cx: &Context<Self>,
    ) -> Option<PopoverMenu<ContextMenu>> {
        let extension = site.path.rsplit_once('.')?.1;
        let choices = operations(Some(extension));
        if choices.is_empty() || site.range.is_none() {
            return None;
        }
        let view = cx.weak_entity();
        let page = Arc::downgrade(page);
        let selected = self.selected;
        let id = if related {
            "java-follow-related"
        } else {
            "java-follow-source"
        };
        Some(
            PopoverMenu::new(id)
                .trigger_with_tooltip(
                    icon_button(
                        if related {
                            "java-trace-related"
                        } else {
                            "java-trace-source"
                        },
                        IconName::ListTree,
                        ui::t("Explore from here"),
                    )
                    .disabled(
                        self.opening.is_some() || self.pending.is_some() || self.trail.len() >= 6,
                    ),
                    Tooltip::text(ui::t("Explore from here")),
                )
                .menu(move |window, cx| {
                    Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                        for &operation in choices {
                            let view = view.clone();
                            let page = page.clone();
                            menu = menu.entry(title(operation), None, move |window, cx| {
                                view.update(cx, |this, cx| {
                                    if selected == this.selected
                                        && this.current_page().is_some_and(|current| {
                                            page.ptr_eq(&Arc::downgrade(current))
                                        })
                                    {
                                        this.follow(related, operation, window, cx);
                                    }
                                })
                                .log_err();
                            });
                        }
                        menu
                    }))
                }),
        )
    }

    pub(super) fn follow(
        &mut self,
        related: bool,
        operation: Operation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((_, row)) = self.selected(cx) else {
            return;
        };
        let Some(site) = (if related { row.related } else { Some(row.site) }) else {
            return;
        };
        let extension = site.path.rsplit_once('.').map(|(_, ext)| ext);
        if self.trail.len() >= 6
            || site.range.is_none()
            || !operations(extension).contains(&operation)
        {
            return;
        }
        if self.session.authorized_tree(&site.path, cx).ok() != self.tree {
            return self.stale(cx);
        }
        // Pagination tokens belong to their issuing session. Keep only a short
        // trail so Back can restore the actual row without resolving by name.
        self.trail.push(Step {
            site,
            session: self.session.clone(),
            pages: std::mem::take(&mut self.pages),
            file: self.file,
            selected: self.selected,
            details: self.details,
        });
        self.file = true;
        self.operation = operation;
        self.reset_search(window, cx);
        self.focus.focus(window, cx);
        self.refresh(window, cx);
    }

    pub(super) fn previous(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(step) = self.trail.pop() else { return };
        if !step.current(cx) {
            return self.stale(cx);
        }
        let Some((query, _)) = step.pages.back() else {
            return self.stale(cx);
        };
        self.clear();
        self.operation = query.operation;
        self.file = step.file;
        self.name = query.name.clone().unwrap_or_default();
        self.search.update(cx, |editor, cx| {
            editor.set_text(self.name.clone(), window, cx)
        });
        self.session = step.session;
        self.pages = step.pages;
        self.focus.focus(window, cx);
        self.select(step.selected, step.details, cx);
        self.validate(window, cx);
    }

    pub(super) fn return_to_origin(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(origin) = self.origin.clone() else {
            return;
        };
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let Some(root) = self.root(cx) else { return };
        let path = format!("{root}/{}", origin.path.path.as_unix_str());
        let session = self.session.clone();
        let owner = cx.entity();
        self.opening = None;
        // Activating an existing tab synchronously deactivates this preview.
        window.defer(cx, move |window, cx| {
            if workspace.read(cx).active_item_as::<Preview>(cx).as_ref() != Some(&owner) {
                return;
            }
            let target = origin.editor.upgrade().filter(|editor| {
                let buffer = editor.read(cx).buffer().read(cx);
                let snapshot = buffer.snapshot(cx);
                [origin.selection.start, origin.selection.end]
                    .into_iter()
                    .all(|anchor| {
                        anchor.is_valid(&snapshot)
                            && buffer
                                .text_anchor_for_position(anchor, cx)
                                .is_some_and(|(file, _)| file.downgrade() == origin.buffer)
                    })
            });
            if let Some(editor) = target
                && origin.current(cx)
                && AgentSettings::get_global(cx).enabled(cx)
                && session.authorized_tree(&path, cx).ok() == Some(origin.path.worktree_id)
                && workspace.update(cx, |workspace, cx| {
                    workspace.activate_item(&editor, true, true, window, cx)
                })
            {
                editor.update(cx, |editor, cx| {
                    editor.change_selections(
                        SelectionEffects::scroll(Autoscroll::center()).unfold(),
                        window,
                        cx,
                        |selections| selections.select_anchor_ranges([origin.selection]),
                    )
                });
            } else {
                owner.update(cx, |this, cx| this.stale(cx));
            }
        });
    }
}
