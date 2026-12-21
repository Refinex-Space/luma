use super::*;
use acp_thread::AcpThread;
use gpui::ClipboardItem;

enum MarkdownDestination {
    Editor,
    Clipboard,
}

#[derive(Clone)]
struct ThreadMarkdown {
    target: ThreadMenuTarget,
    workspace: WeakEntity<Workspace>,
    closed_project: Option<ProjectGroupKey>,
    live_thread: Option<WeakEntity<AcpThread>>,
}

impl ThreadMarkdown {
    fn export(&self, destination: MarkdownDestination, window: &mut Window, cx: &mut App) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let Some(metadata) = self.target.metadata(cx) else {
            Sidebar::show_thread_title_toast(
                workspace,
                ui::t("The thread is no longer available."),
                cx,
            );
            return;
        };
        let title = metadata.display_title().to_string();
        let markdown = if let Some(thread) = self.live_thread.as_ref().and_then(WeakEntity::upgrade)
            && thread.read(cx).session_id() == &self.target.session_id
        {
            Task::ready(anyhow::Ok(thread.read(cx).to_markdown(cx)))
        } else if metadata.agent_id.as_ref() == ZED_AGENT_ID.as_ref() {
            let load = ThreadStore::global(cx).update(cx, |store, cx| {
                store.load_thread(self.target.session_id.clone(), cx)
            });
            cx.background_spawn(async move {
                let Some(thread) = load.await? else {
                    anyhow::bail!(ui::t("The thread is no longer available."));
                };
                Ok(thread.to_markdown())
            })
        } else {
            Sidebar::show_thread_title_toast(
                workspace,
                ui::t("The thread is no longer available."),
                cx,
            );
            return;
        };
        let target = workspace.downgrade();
        let closed_project = self.closed_project.clone();
        window
            .spawn(cx, async move |cx| {
                let markdown = markdown.await?;
                anyhow::ensure!(
                    !markdown.trim().is_empty(),
                    ui::t("No messages recorded yet")
                );
                if matches!(destination, MarkdownDestination::Clipboard) {
                    cx.update(|_, cx| cx.write_to_clipboard(ClipboardItem::new_string(markdown)))?;
                    return Ok(());
                }
                // A saved conversation may belong to a closed worktree or a different host.
                // Never put its contents into the unrelated project that happens to be active.
                let workspace = if let Some(project) = closed_project {
                    cx.update(|window, cx| {
                        let Some(multi) = window.root::<MultiWorkspace>().flatten() else {
                            return Task::ready(Err(anyhow::anyhow!(ui::t(
                                "The thread is no longer available."
                            ))));
                        };
                        Sidebar::open_thread_workspace(
                            &multi,
                            metadata.folder_paths().clone(),
                            &project,
                            window,
                            cx,
                        )
                    })?
                    .await?
                } else {
                    workspace
                };
                cx.update(|window, cx| {
                    if let Some(multi) = window.root::<MultiWorkspace>().flatten() {
                        if !multi
                            .read(cx)
                            .workspaces()
                            .any(|candidate| candidate == &workspace)
                        {
                            return Task::ready(Err(anyhow::anyhow!(ui::t(
                                "The thread is no longer available."
                            ))));
                        }
                        if multi.read(cx).workspace() != &workspace {
                            multi.update(cx, |multi, cx| {
                                multi.activate(workspace.clone(), None, window, cx)
                            });
                        }
                    }
                    agent_ui::open_markdown_in_workspace(title, markdown, workspace, window, cx)
                })?
                .await
            })
            .detach_and_notify_err(target, window, cx);
    }
}

impl Sidebar {
    pub(super) fn clear_manual_unread(&mut self, thread_id: ThreadId, cx: &mut Context<Self>) {
        if self.manually_unread_threads.remove(&thread_id) {
            self.serialize(cx);
            self.schedule_update_entries(false, cx);
        }
    }

    pub(super) fn open_thread_entry(
        &mut self,
        metadata: ThreadMetadata,
        workspace: &ThreadEntryWorkspace,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selection = None;
        match workspace {
            ThreadEntryWorkspace::Open(workspace) => {
                self.activate_thread(metadata, workspace, false, window, cx);
            }
            ThreadEntryWorkspace::Closed {
                folder_paths,
                project_group_key,
            } => {
                self.open_workspace_and_activate_thread(
                    metadata,
                    folder_paths.clone(),
                    project_group_key,
                    window,
                    cx,
                );
            }
        }
    }

    pub(super) fn thread_menu(
        sidebar: WeakEntity<Self>,
        thread_id: ThreadId,
        thread_workspace: ThreadEntryWorkspace,
        origin: ThreadMenuOrigin,
        window: &mut Window,
        cx: &mut App,
    ) -> Entity<ContextMenu> {
        ContextMenu::build(window, cx, |menu, _, cx| {
            let Some(owner) = sidebar.upgrade() else {
                return menu;
            };
            let store = ThreadMetadataStore::global(cx);
            let Some(metadata) = store
                .read(cx)
                .entry(thread_id)
                .filter(|thread| !thread.archived)
            else {
                return menu;
            };
            let Some(session_id) = metadata.session_id.clone() else {
                return menu;
            };
            let target = ThreadMenuTarget {
                sidebar,
                thread_id,
                session_id,
            };
            let workspace = match &thread_workspace {
                ThreadEntryWorkspace::Open(workspace) => Some(workspace.clone()),
                ThreadEntryWorkspace::Closed { .. } => None,
            };
            let panel = workspace
                .as_ref()
                .and_then(|workspace| workspace.read(cx).panel::<AgentPanel>(cx));
            let view = panel
                .as_ref()
                .and_then(|panel| panel.read(cx).conversation_view_for_id(&thread_id, cx));
            let root = view.and_then(|view| view.read(cx).root_thread_view());
            let live_thread = root.as_ref().map(|root| root.read(cx).thread.downgrade());
            let is_native = metadata.agent_id.as_ref() == ZED_AGENT_ID.as_ref();
            let title = metadata
                .title_override
                .clone()
                .or_else(|| root.as_ref()?.read(cx).thread.read(cx).title())
                .unwrap_or_else(|| metadata.display_title());
            let markdown = workspace
                .clone()
                .or_else(|| owner.read(cx).active_workspace(cx))
                .filter(|_| live_thread.is_some() || is_native)
                .map(|workspace| ThreadMarkdown {
                    target: target.clone(),
                    workspace: workspace.downgrade(),
                    closed_project: match &thread_workspace {
                        ThreadEntryWorkspace::Closed {
                            project_group_key, ..
                        } => Some(project_group_key.clone()),
                        ThreadEntryWorkspace::Open(_) => None,
                    },
                    live_thread,
                });
            let owner = owner.read(cx);
            let mut menu = menu
                .context(owner.focus_handle.clone())
                .item(target.pin_entry(owner.pinned_threads.contains(&thread_id)));
            match origin {
                ThreadMenuOrigin::Title => {
                    if let Some(panel) = &panel {
                        menu = menu.item(target.title_rename_entry(panel.downgrade()));
                    }
                }
                ThreadMenuOrigin::Sidebar => {
                    menu = menu.item(Self::rename_menu_entry(
                        target.sidebar.clone(),
                        RenameTarget::Thread(thread_id),
                    ));
                }
            }
            if is_native {
                let workspace = workspace.as_ref().map(Entity::downgrade);
                let session_id = target.session_id.clone();
                menu = menu.item(
                    ContextMenuEntry::new(ui::t("Regenerate Thread Title"))
                        .icon(IconName::RefreshTitle)
                        .handler(target.handler(move |sidebar, metadata, _, cx| {
                            sidebar.regenerate_thread_title(
                                &session_id,
                                thread_id,
                                metadata.folder_paths().clone(),
                                workspace.as_ref().and_then(WeakEntity::upgrade),
                                cx,
                            );
                        })),
                );
            }
            menu = menu
                .submenu_with_icon(ui::t("Copy"), IconName::Copy, {
                    let markdown = markdown.clone();
                    let paths = metadata.folder_paths().clone();
                    move |menu, _, _| copy_menu(menu, title.clone(), &paths, markdown.clone())
                })
                .separator()
                .item(target.unread_entry(
                    owner.contents.is_thread_notified(&thread_id)
                        || owner.manually_unread_threads.contains(&thread_id),
                ));
            if matches!(origin, ThreadMenuOrigin::Sidebar)
                && !workspace.as_ref().is_some_and(|workspace| {
                    owner.is_thread_active_in_workspace(&thread_id, workspace, cx)
                })
            {
                menu = menu.item(
                    ContextMenuEntry::new(ui::t("Open Thread"))
                        .icon(IconName::Thread)
                        .handler(target.handler(move |sidebar, metadata, window, cx| {
                            let Some(workspace) =
                                sidebar
                                    .contents
                                    .entries
                                    .iter()
                                    .find_map(|entry| match entry {
                                        ListEntry::Thread(thread)
                                            if thread.metadata.thread_id == thread_id =>
                                        {
                                            Some(thread.workspace.clone())
                                        }
                                        _ => None,
                                    })
                            else {
                                return;
                            };
                            sidebar.open_thread_entry(metadata, &workspace, window, cx);
                        })),
                );
            }
            if let Some(markdown) = markdown {
                menu = menu.item(
                    ContextMenuEntry::new(ui::t("Open Thread as Markdown"))
                        .icon(IconName::FileMarkdown)
                        .handler(move |window, cx| {
                            markdown.export(MarkdownDestination::Editor, window, cx)
                        }),
                );
            }
            if let (Some(panel), Some(view)) = (&panel, view) {
                menu =
                    AgentPanel::add_thread_continuation_actions(menu, panel.downgrade(), view, cx);
            }
            menu = menu.separator();
            if let (Some(panel), Some(view)) = (&panel, view)
                && let Some(entry) = view
                    .read(cx)
                    .close_external_thread_entry(panel.downgrade(), cx)
            {
                menu = menu.item(entry);
            }
            let pending = panel.as_ref().is_some_and(|panel| {
                panel
                    .read(cx)
                    .thread_has_pending_work_or_input(thread_id, cx)
            });
            menu.item(target.archive_entry(pending))
        })
    }
}

#[derive(Clone, Copy)]
pub(super) enum ThreadMenuOrigin {
    Sidebar,
    Title,
}

#[derive(Clone)]
struct ThreadMenuTarget {
    sidebar: WeakEntity<Sidebar>,
    thread_id: ThreadId,
    session_id: acp::SessionId,
}

impl ThreadMenuTarget {
    fn metadata(&self, cx: &App) -> Option<ThreadMetadata> {
        ThreadMetadataStore::global(cx)
            .read(cx)
            .entry(self.thread_id)
            .filter(|metadata| {
                !metadata.archived && metadata.session_id.as_ref() == Some(&self.session_id)
            })
            .cloned()
    }

    fn handler<F>(&self, handle: F) -> impl Fn(&mut Window, &mut App) + use<F>
    where
        F: Fn(&mut Sidebar, ThreadMetadata, &mut Window, &mut Context<Sidebar>) + 'static,
    {
        let target = self.clone();
        move |window, cx| {
            if let Some(metadata) = target.metadata(cx) {
                target
                    .sidebar
                    .update(cx, |sidebar, cx| handle(sidebar, metadata, window, cx))
                    .log_err();
            }
        }
    }

    fn pin_entry(&self, pinned: bool) -> ContextMenuEntry {
        let (label, icon) = if pinned {
            (ui::t("Unpin Thread"), IconName::Unpin)
        } else {
            (ui::t("Pin Thread"), IconName::Pin)
        };
        ContextMenuEntry::new(label)
            .icon(icon)
            .handler(self.handler(move |sidebar, metadata, _, cx| {
                if pinned {
                    sidebar.pinned_threads.remove(&metadata.thread_id);
                } else {
                    sidebar.pinned_threads.insert(metadata.thread_id);
                }
                // The previous keyboard selection is a row index and may now identify another thread.
                sidebar.selection = None;
                sidebar.update_entries(cx);
                sidebar.serialize(cx);
            }))
    }

    fn unread_entry(&self, unread: bool) -> ContextMenuEntry {
        let (label, icon) = if unread {
            (ui::t("Mark as Read"), IconName::Eye)
        } else {
            (ui::t("Mark as Unread"), IconName::EyeOff)
        };
        ContextMenuEntry::new(label)
            .icon(icon)
            .handler(self.handler(move |sidebar, metadata, _, cx| {
                if unread {
                    sidebar.manually_unread_threads.remove(&metadata.thread_id);
                    sidebar
                        .contents
                        .notified_threads
                        .remove(&metadata.thread_id);
                } else {
                    sidebar.manually_unread_threads.insert(metadata.thread_id);
                }
                sidebar.update_entries(cx);
                sidebar.serialize(cx);
            }))
    }

    fn title_rename_entry(&self, panel: WeakEntity<AgentPanel>) -> ContextMenuEntry {
        let thread_id = self.thread_id;
        ContextMenuEntry::new(ui::t("Rename Title"))
            .icon(IconName::Pencil)
            .handler_for_action(Box::new(RenameSelectedThread), move |window, cx| {
                if let Some(panel) = panel.upgrade()
                    && panel.read(cx).active_thread_id(cx) == Some(thread_id)
                    && let Some(view) = panel.read(cx).active_conversation_view()
                    && let Some(root) = view.read(cx).root_thread_view()
                {
                    let editor = root.read(cx).title_editor.clone();
                    editor.update(cx, |editor, cx| {
                        editor.select_all(&editor::actions::SelectAll, window, cx);
                        editor.focus_handle(cx).focus(window, cx);
                    });
                }
            })
    }

    fn archive_entry(&self, pending: bool) -> ContextMenuEntry {
        let target = self.clone();
        let archive = move |window: &mut Window, cx: &mut App| {
            target
                .sidebar
                .update(cx, |sidebar, cx| {
                    sidebar.request_thread_archive(
                        target.thread_id,
                        &target.session_id,
                        window,
                        cx,
                    );
                })
                .log_err();
        };
        ContextMenuEntry::new(ui::t("Archive Thread"))
            .icon(IconName::Archive)
            .handler_for_action(Box::new(ArchiveSelectedThread), archive)
            .disabled(pending)
            .when(pending, |entry| {
                entry.suppress_shortcut().documentation_aside(ui::DocumentationSide::Right, |_| {
                    Label::new(ui::t(
                        "Finish or stop pending work and save or clear unsent input before archiving."
                    )).into_any_element()
                })
            })
    }
}

fn copy_menu(
    mut menu: ContextMenu,
    title: SharedString,
    folder_paths: &PathList,
    markdown: Option<ThreadMarkdown>,
) -> ContextMenu {
    menu = menu.item(
        ContextMenuEntry::new(ui::t("Copy Thread Title"))
            .icon(IconName::Copy)
            .handler(move |_, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(title.to_string()))
            }),
    );
    if let Some(markdown) = markdown {
        menu = menu.item(
            ContextMenuEntry::new(ui::t("Copy as Markdown"))
                .icon(IconName::FileMarkdown)
                .handler(move |window, cx| {
                    markdown.export(MarkdownDestination::Clipboard, window, cx)
                }),
        );
    }
    if !folder_paths.is_empty() {
        let paths = folder_paths
            .ordered_paths()
            .map(|path| path.display().to_string())
            .join("\n");
        menu = menu.item(
            ContextMenuEntry::new(ui::t("Copy Working Directory"))
                .icon(IconName::Folder)
                .handler(move |_, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(paths.clone()))
                }),
        );
    }
    menu
}
