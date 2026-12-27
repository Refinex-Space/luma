use super::*;
use gpui::{EntityId, Subscription, WeakEntity};
use std::collections::HashSet;
use ui::{ListItem, t};

#[derive(Default)]
pub(crate) struct QueryWindows {
    last: u64,
    pub(super) split: Option<(f32, f32)>,
    save_split: Option<Task<()>>,
    entries: Vec<Entry>,
    folded: HashSet<uuid::Uuid>,
}

struct Entry {
    view: Entity<Console>,
    _changes: Subscription,
}

pub(super) fn title(view: &Console, _: &App) -> Option<SharedString> {
    let number = view.query_number?;
    let label = view.query_name.as_deref().unwrap_or_else(|| t("Query"));
    let source = &view.source;
    let target = if matches!(source.engine, Engine::Mysql | Engine::Mariadb)
        && !source.database.is_empty()
    {
        format!("{} / {}", source.database, source.name)
    } else {
        source.name.clone()
    };
    Some(format!("{label} {number} · {target}").into())
}

pub(super) fn register(view: &Entity<Console>, initial: &Operation, _: &mut Window, cx: &mut App) {
    let console = view.read(cx);
    if !console.source.engine.is_sql()
        || !matches!(initial, Operation::Query(_))
        || console.page.is_some()
        || !console.target_active(cx)
    {
        return;
    }
    let panel = console.panel.clone();
    let Some(windows) = panel.read(cx).queries.upgrade() else {
        return;
    };
    let source = console.source.clone();
    windows.update(cx, |windows, cx| {
        windows.last += 1;
        let number = windows.last;
        windows.folded.remove(&source.id);
        view.update(cx, |view, _| view.query_number = Some(number));
        let mut old = source;
        let mut old_name = view.read(cx).query_name.clone();
        let mut transaction = false;
        let mut active = true;
        let changes = cx.observe(view, move |this, view, cx| {
            let view = view.read(cx);
            let connected = view.target_active(cx);
            if old != view.source
                || transaction != view.execution.manual()
                || active != connected
                || old_name != view.query_name
            {
                active = connected;
                old_name.clone_from(&view.query_name);
                old = view.source.clone();
                transaction = view.execution.manual();
                this.folded.remove(&old.id);
                cx.notify();
            }
        });
        windows.entries.push(Entry {
            view: view.clone(),
            _changes: changes,
        });
        cx.notify();
    });
}

impl QueryWindows {
    pub(crate) fn restore_split(&mut self, key: &str, cx: &mut Context<Self>) {
        let store = db::kvp::KeyValueStore::global(cx);
        let key = format!("{key}.split");
        let read = cx.background_spawn(async move {
            let Some(json) = store.read_kvp(&key)? else {
                return anyhow::Ok(None);
            };
            let (editor, detail): (f32, f32) = serde_json::from_str(&json)?;
            Ok(Some((editor.clamp(0.12, 0.75), detail.clamp(0.2, 0.8))))
        });
        cx.spawn(async move |registry, cx| {
            let Some(split) = read.await.log_err().flatten() else {
                return;
            };
            registry
                .update(cx, |registry, _| {
                    registry.split.get_or_insert(split);
                })
                .log_err();
        })
        .detach();
    }

    pub(crate) fn prune(&mut self, panel: &Entity<DatabasePanel>, cx: &mut Context<Self>) {
        let previous = self.entries.len();
        // Closing a tab parks its SQL here. Disconnecting a source must not
        // silently delete a parked draft or rebind it to the next connection.
        self.entries.retain(|entry| {
            let id = entry.view.read(cx).source.id;
            panel
                .read(cx)
                .sources
                .iter()
                .any(|saved| saved.source.id == id)
        });
        self.folded
            .retain(|id| panel.read(cx).connections.contains_key(id));
        if self.entries.len() != previous {
            cx.notify();
        }
    }

    fn show(window_id: EntityId, registry: &WeakEntity<Self>, window: &mut Window, cx: &mut App) {
        let Some(store) = registry.upgrade() else {
            return;
        };
        let Some(view) = store
            .read(cx)
            .entries
            .iter()
            .find(|entry| entry.view.entity_id() == window_id)
            .map(|entry| entry.view.clone())
        else {
            return;
        };
        let Some(workspace) = view.read(cx).panel.read(cx).workspace.upgrade() else {
            return;
        };
        workspace.update(cx, |workspace, cx| {
            if !workspace.activate_item(&view, true, true, window, cx) {
                workspace.add_item_to_active_pane(Box::new(view), None, true, window, cx);
            }
        });
    }

    fn close(window_id: EntityId, registry: &WeakEntity<Self>, window: &mut Window, cx: &mut App) {
        let Some(store) = registry.upgrade() else {
            return;
        };
        let Some(entry) = store
            .read(cx)
            .entries
            .iter()
            .find(|entry| entry.view.entity_id() == window_id)
        else {
            return;
        };
        let Some(workspace) = entry.view.read(cx).panel.read(cx).workspace.upgrade() else {
            return;
        };
        let pane = workspace.read(cx).pane_for_item_id(window_id);
        if let Some(pane) = pane {
            pane.update(cx, |pane, cx| {
                pane.remove_item(window_id, false, false, window, cx)
            });
        }
    }

    fn delete(window_id: EntityId, registry: &WeakEntity<Self>, window: &mut Window, cx: &mut App) {
        let Some(store) = registry.upgrade() else {
            return;
        };
        let Some(entry) = store
            .read(cx)
            .entries
            .iter()
            .find(|entry| entry.view.entity_id() == window_id)
        else {
            return;
        };
        let view = entry.view.read(cx);
        let Some(name) = title(view, cx) else { return };
        let source = view.source.clone();
        let revision = view.editor.read(cx).buffer().read(cx).read(cx).edit_count();
        let warning = t(
            "The SQL draft and results will be discarded. Any open transaction will be rolled back. This cannot be undone.",
        );
        let prompt = window.prompt(
            gpui::PromptLevel::Warning,
            t("Delete query window?"),
            Some(&format!("{name}\n\n{warning}")),
            &[t("Cancel"), t("Delete")],
            cx,
        );
        let registry = registry.clone();
        window
            .spawn(cx, async move |cx| {
                if prompt.await != Ok(1) {
                    return;
                }
                let rollback = cx
                    .update(|window, cx| {
                        Self::discard(window_id, &source, revision, &registry, window, cx)
                    })
                    .log_err()
                    .flatten();
                if let Some(rollback) = rollback
                    && rollback.await.is_err()
                {
                    cx.update(|window, cx| {
                        let error = t(
                            "Query deleted. Rollback could not be confirmed. Check the database.",
                        );
                        drop(window.prompt(
                            gpui::PromptLevel::Warning,
                            error,
                            None,
                            &[t("OK")],
                            cx,
                        ));
                    })
                    .log_err();
                }
            })
            .detach();
    }

    fn discard(
        window_id: EntityId,
        source: &Source,
        revision: usize,
        registry: &WeakEntity<Self>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Task<anyhow::Result<()>>> {
        let store = registry.upgrade()?;
        let view = store
            .read(cx)
            .entries
            .iter()
            .find(|entry| entry.view.entity_id() == window_id)?
            .view
            .clone();
        if &view.read(cx).source != source
            || view
                .read(cx)
                .editor
                .read(cx)
                .buffer()
                .read(cx)
                .read(cx)
                .edit_count()
                != revision
            || view.read(cx).has_drafts()
        {
            drop(window.prompt(
                gpui::PromptLevel::Warning,
                t("This draft has changed. Review it before deleting."),
                None,
                &[t("OK")],
                cx,
            ));
            return None;
        }
        if view.read(cx).running.is_some() || view.read(cx).exporting.is_some() {
            let message = t("Stop the running operation before deleting this query.");
            drop(window.prompt(gpui::PromptLevel::Info, message, None, &[t("OK")], cx));
            return None;
        }
        let panel = view.read(cx).panel.clone();
        let workspace = panel.read(cx).workspace.upgrade()?;
        let pane = workspace.read(cx).pane_for_item_id(window_id);
        if let Some(pane) = pane {
            pane.update(cx, |pane, cx| {
                pane.remove_item(window_id, false, false, window, cx)
            });
        }
        store.update(cx, |store, cx| {
            store
                .entries
                .retain(|entry| entry.view.entity_id() != window_id);
            cx.notify();
        });
        let (binding, rollback) = view.update(cx, |view, cx| {
            let rollback = view.execution.manual().then(|| view.execution.controller());
            view.execution = Default::default();
            view.page = None;
            view.edit = None;
            view.detail = None;
            view.operation = Operation::Query(String::new());
            view.editor
                .update(cx, |editor, cx| editor.set_text("", window, cx));
            (view.binding.take().as_deref().copied(), rollback)
        });
        panel.update(cx, |panel, cx| {
            if let Some(id) = binding
                && panel
                    .query_targets
                    .get(&id)
                    .is_some_and(|target| target.owners.strong_count() == 0)
            {
                panel.query_targets.remove(&id);
                panel.catalogs.remove(&id);
            }
            cx.notify();
        });
        rollback.map(|controller| {
            gpui_tokio::Tokio::spawn_result(cx, async move { controller.finish(false).await })
        })
    }
}

impl Console {
    pub(super) fn remember_split(&self, cx: &mut Context<Self>) {
        let panel = self.panel.read(cx);
        let Some(registry) = panel.queries.upgrade() else {
            return;
        };
        let key = format!("{}.split", panel.storage_key);
        let split = (self.editor_ratio, self.detail_width);
        registry.update(cx, |registry, cx| {
            registry.split = Some(split);
            let store = db::kvp::KeyValueStore::global(cx);
            let delay = cx
                .background_executor()
                .timer(std::time::Duration::from_millis(250));
            registry.save_split = Some(cx.spawn(async move |_, cx| {
                delay.await;
                cx.background_spawn(async move {
                    let serialized = serde_json::to_string(&split)?;
                    store.write_kvp(key, serialized).await
                })
                .await
                .log_err();
            }));
        });
    }
}

impl DatabasePanel {
    pub(crate) fn query_windows(&self, source: &Source, cx: &App) -> Option<AnyElement> {
        if !source.engine.is_sql() {
            return None;
        }
        let workspace = self.workspace.upgrade()?;
        let workspace = workspace.read(cx);
        let active = workspace.active_item(cx).map(|item| item.item_id());
        let store = self.queries.upgrade()?;
        let registry = store.read(cx);
        let mut entries = registry
            .entries
            .iter()
            .filter(|entry| {
                let view = entry.view.read(cx);
                view.source.id == source.id && view.query_number.is_some()
            })
            .collect::<Vec<_>>();
        if entries.is_empty() {
            return None;
        }
        entries.sort_by(|a, b| {
            a.view
                .read(cx)
                .source
                .database
                .cmp(&b.view.read(cx).source.database)
        });
        let folded = registry.folded.contains(&source.id);
        let expand = || {
            let registry = self.queries.clone();
            let source = source.id;
            move |_: &gpui::ClickEvent, _: &mut Window, cx: &mut App| {
                cx.stop_propagation();
                registry
                    .update(cx, |registry, cx| {
                        let key = source;
                        if !registry.folded.remove(&key) {
                            registry.folded.insert(key);
                        }
                        cx.notify();
                    })
                    .log_err();
            }
        };
        let mut group = v_flex().w_full().flex_none().pl(px(14.)).child(
            ListItem::new("query-windows")
                .indent_level(1)
                .indent_step_size(px(14.))
                .height(rems(1.75))
                .toggle(!folded)
                .always_show_disclosure_icon(true)
                .on_toggle(expand())
                .on_click(expand())
                .start_slot(
                    Icon::new(IconName::Terminal)
                        .size(IconSize::Small)
                        .color(Color::Muted),
                )
                .child(Label::new(t("Query windows")).size(LabelSize::Small))
                .end_slot(
                    Label::new(entries.len().to_string())
                        .size(LabelSize::XSmall)
                        .color(Color::Muted),
                ),
        );
        if !folded {
            let mut rows = v_flex()
                .w_full()
                .id("query-window-list")
                .max_h(rems(10.5))
                .overflow_y_scroll();
            for entry in entries {
                let view = entry.view.read(cx);
                let id = entry.view.entity_id();
                let number = view.query_number?;
                let opened = workspace.pane_for_item_id(id).is_some();
                let state = if !view.target_active_in(self) {
                    t("Disconnected")
                } else if view.execution.manual() {
                    t("Transaction")
                } else if opened {
                    t("Tab open")
                } else {
                    t("Closed")
                };
                let name = if view.source.database.is_empty() {
                    t("Select database")
                } else {
                    &view.source.database
                };
                let caption = view.query_name.as_deref().unwrap_or_else(|| t("Query"));
                let label = if matches!(source.engine, Engine::Mysql | Engine::Mariadb) {
                    format!("{name} · {caption} {number}")
                } else {
                    format!("{caption} {number}")
                };
                let title = format!("{label} · {state}");
                let show = self.queries.clone();
                let action = self.queries.clone();
                let (icon, hint) = if opened {
                    (IconName::Close, t("Close Tab"))
                } else {
                    (IconName::Trash, t("Delete query window"))
                };
                let row = ListItem::new(("query-window", id))
                    .height(rems(1.75))
                    .indent_level(2)
                    .indent_step_size(px(14.))
                    .toggle_state(active == Some(id))
                    .aria_label(SharedString::from(title.clone()))
                    .start_slot(Icon::new(IconName::Terminal).size(IconSize::Small).color(
                        if view.execution.manual() {
                            Color::Warning
                        } else if opened {
                            Color::Accent
                        } else {
                            Color::Muted
                        },
                    ))
                    .child(
                        Label::new(label)
                            .truncate()
                            .single_line()
                            .size(LabelSize::Small),
                    )
                    .end_slot(
                        Label::new(state)
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    )
                    .end_slot_on_hover(
                        h_flex().w(rems(4.5)).justify_end().child(
                            IconButton::new(("query-action", id), icon)
                                .aria_label(hint)
                                .tooltip(Tooltip::text(hint))
                                .icon_size(IconSize::Small)
                                .on_click(move |_, window, cx| {
                                    cx.stop_propagation();
                                    if opened {
                                        QueryWindows::close(id, &action, window, cx)
                                    } else {
                                        QueryWindows::delete(id, &action, window, cx)
                                    }
                                }),
                        ),
                    )
                    .tooltip(Tooltip::text(title))
                    .on_click(move |_, window, cx| QueryWindows::show(id, &show, window, cx));
                let registry = self.queries.clone();
                let draft = entry.view.downgrade();
                rows = rows.child(
                    ui::right_click_menu(("query-actions", id))
                        .trigger(move |_, _, _| row)
                        .menu(move |window, cx| {
                            let show = registry.clone();
                            let delete = registry.clone();
                            let close = registry.clone();
                            ui::ContextMenu::build(window, cx, |menu, _, _| {
                                let menu = menu.item(
                                    ui::ContextMenuEntry::new(t("Open query window"))
                                        .icon(IconName::Terminal)
                                        .handler(move |window, cx| {
                                            QueryWindows::show(id, &show, window, cx)
                                        }),
                                );
                                drafts::window_entries(menu, draft.clone())
                                    .when(opened, |menu| {
                                        menu.item(
                                            ui::ContextMenuEntry::new(t("Close Tab"))
                                                .icon(IconName::Close)
                                                .handler(move |window, cx| {
                                                    QueryWindows::close(id, &close, window, cx)
                                                }),
                                        )
                                    })
                                    .separator()
                                    .item(
                                        ui::ContextMenuEntry::new(t("Delete query window"))
                                            .icon(IconName::Trash)
                                            .icon_color(Color::Error)
                                            .handler(move |window, cx| {
                                                QueryWindows::delete(id, &delete, window, cx)
                                            }),
                                    )
                            })
                        }),
                );
            }
            group = group.child(rows);
        }
        Some(group.into_any_element())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    async fn closing_reopens_the_same_query_deleting_releases_only_its_own_window(
        cx: &mut gpui::TestAppContext,
    ) {
        let directory = tempfile::tempdir().expect("temporary database");
        let (first, cx) =
            execution::tests::sqlite_console(cx, &directory, database_core::Grant::None).await;
        let (panel, source, editor) = first.read_with(cx, |view, _| {
            (view.panel.clone(), view.source.clone(), view.editor.clone())
        });
        let (workspace, registry) = panel.read_with(cx, |state, _| {
            (
                state.workspace.upgrade().expect("workspace"),
                state.queries.clone(),
            )
        });
        panel.update(cx, |panel, cx| {
            assert!(panel.query_windows(&source, cx).is_some());
        });
        let id = first.entity_id();
        editor.update_in(cx, |editor, window, cx| {
            editor.set_text("SELECT 'draft'", window, cx)
        });
        panel.update_in(cx, |panel, window, cx| {
            panel.new_query(source.clone(), window, cx)
        });
        cx.run_until_parked();
        let second = workspace
            .read_with(cx, |workspace, cx| workspace.active_item_as::<Console>(cx))
            .expect("new query");
        assert_ne!(id, second.entity_id());
        assert!(second.read_with(cx, |view, cx| view.editor.read(cx).text(cx).is_empty()));
        let count = |cx: &mut gpui::VisualTestContext| {
            registry
                .read_with(cx, |store, _| store.entries.len())
                .expect("query directory")
        };
        assert_eq!(count(cx), 2);
        cx.update(|window, cx| QueryWindows::close(id, &registry, window, cx));
        assert!(workspace.read_with(cx, |workspace, _| workspace.pane_for_item_id(id).is_none()));
        let weak = first.downgrade();
        drop(first);
        drop(editor);
        cx.run_until_parked();
        assert_eq!(count(cx), 2);
        assert!(weak.upgrade().is_some());
        cx.update(|window, cx| QueryWindows::show(id, &registry, window, cx));
        cx.run_until_parked();
        assert!(workspace.read_with(cx, |workspace, cx| {
            workspace.active_item_as::<Console>(cx).is_some_and(|item| {
                item.entity_id() == id && item.read(cx).editor.read(cx).text(cx) == "SELECT 'draft'"
            })
        }));
        cx.update(|window, cx| QueryWindows::delete(id, &registry, window, cx));
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        assert_eq!(count(cx), 2);
        let view = weak.upgrade().expect("restored query");
        view.update_in(cx, |view, window, cx| view.start_transaction(window, cx));
        let deadline = Instant::now() + std::time::Duration::from_secs(10);
        while view.read_with(cx, |view, _| view.running.is_some()) {
            cx.run_until_parked();
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        assert!(view.read_with(cx, |view, _| view.execution.manual()));
        drop(view);
        cx.update(|window, cx| QueryWindows::delete(id, &registry, window, cx));
        cx.simulate_prompt_answer("Delete");
        cx.run_until_parked();
        assert_eq!(count(cx), 1);
        assert!(weak.upgrade().is_none());
        assert!(second.read_with(cx, |view, cx| view.target_active(cx)));
        assert!(workspace.read_with(cx, |workspace, _| workspace.pane_for_item_id(id).is_none()));
        while !std::fs::read_to_string(directory.path().join("audit.log"))
            .expect("audit")
            .contains("rolled-back")
        {
            cx.run_until_parked();
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
impl DatabasePanel {
    pub(crate) fn visual_queries(
        workspace: &Entity<workspace::Workspace>,
        cx: &mut gpui::HeadlessAppContext,
        handle: gpui::AnyWindowHandle,
        output: &std::path::Path,
    ) -> anyhow::Result<()> {
        use crate::search::visual::{capture, click, pump};
        use anyhow::{Context as _, ensure};
        use gpui::MouseButton;
        let current = workspace
            .read_with(&*cx, |workspace, cx| {
                workspace.active_item_as::<Console>(cx)
            })
            .context("Missing second window")?;
        ensure!(
            current.read_with(&*cx, |view, cx| view.query_number == Some(2)
                && view.editor.read(cx).text(cx).is_empty()),
            "New query reused a previous window"
        );
        click(cx, handle, 385., 40., MouseButton::Left)?;
        capture(cx, handle, output, "database-picker")?;
        click(cx, handle, 755., 125., MouseButton::Left)?;
        capture(cx, handle, output, "database-picker-dismissed")?;
        cx.update_window(handle, |_, window, cx| {
            current.update(cx, |view, cx| {
                view.switch_target("warehouse".into(), window, cx)
            })
        })?;
        pump(cx, |cx| current.read(cx).running.is_none())?;
        ensure!(
            current.read_with(&*cx, |view, _| view.source.database == "warehouse"),
            "Switch database did not move the query"
        );
        let statement = "SELECT * FROM def_user WHERE NATIVE_NAME = '李尧';";
        cx.update_window(handle, |_, window, cx| {
            current.update(cx, |view, cx| {
                view.editor
                    .update(cx, |editor, cx| editor.set_text(statement, window, cx));
                view.run(false, false, window, cx);
            })
        })?;
        cx.advance_clock(std::time::Duration::from_millis(220));
        pump(cx, |cx| {
            current.read(cx).running.is_none()
                && !current.read(cx).navigation.symbols.tables.is_empty()
        })?;
        capture(cx, handle, output, "mysql-literal")?;
        ensure!(
            current.read_with(&*cx, |view, _| view.navigation.issues.is_empty()
                && view.error.is_none()
                && view.page.as_ref().is_some_and(|page| page
                    .rows
                    .iter()
                    .flatten()
                    .flatten()
                    .any(|value| value == "李尧"))),
            "Literal did not resolve to its matching row"
        );
        let id = current.entity_id();
        let pane = workspace
            .read_with(&*cx, |workspace, _| workspace.pane_for_item_id(id))
            .context("Missing query tab")?;
        cx.update_window(handle, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                pane.remove_item(id, false, false, window, cx)
            })
        })?;
        drop(current);
        capture(cx, handle, output, "query-closed")?;
        click(cx, handle, 141., 153., MouseButton::Left)?;
        cx.run_until_parked();
        ensure!(
            workspace.read_with(&*cx, |workspace, cx| workspace
                .active_item_as::<Console>(cx)
                .is_some_and(|view| view.entity_id() == id
                    && view.read(cx).editor.read(cx).text(cx) == statement
                    && view.read(cx).page.is_some())),
            "Sidebar did not reopen the original query with results"
        );
        capture(cx, handle, output, "query-reopened")?;
        click(cx, handle, 141., 153., MouseButton::Right)?;
        capture(cx, handle, output, "query-menu")?;
        click(cx, handle, 216., 254., MouseButton::Left)?;
        super::drafts::visual_rename(workspace, cx, handle, output)?;
        ensure!(
            workspace.read_with(&*cx, |workspace, cx| workspace
                .active_item_as::<Console>(cx)
                .is_some_and(|view| view.entity_id() == id
                    && view.read(cx).query_name.as_deref() == Some("客户核对")
                    && view.read(cx).editor.read(cx).text(cx) == statement
                    && view.read(cx).page.is_some())),
            "Query identity or SQL changed during rename"
        );
        capture(cx, handle, output, "query-renamed")?;
        Ok(())
    }
}
