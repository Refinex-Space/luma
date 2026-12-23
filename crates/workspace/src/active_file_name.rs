use gpui::{Anchor, ClipboardItem, Empty, EventEmitter, Subscription, WeakEntity, container_query};
use project::ProjectPath;
use settings::Settings;
use ui::{ContextMenu, ContextMenuEntry, PopoverMenu, Tooltip, prelude::*, right_click_menu};
use util::rel_path::RelPath;

use crate::{
    HideStatusItem, StatusItemView, Workspace,
    item::{ItemEvent, ItemHandle, WeakItemHandle},
    notifications::NotifyTaskExt as _,
    workspace_settings::StatusBarSettings,
};

pub struct ActiveFileName {
    workspace: WeakEntity<Workspace>,
    item: Option<Box<dyn WeakItemHandle>>,
    subscription: Option<Subscription>,
    project_path: Option<ProjectPath>,
}

impl ActiveFileName {
    pub fn new(workspace: &Workspace) -> Self {
        Self {
            workspace: workspace.weak_handle(),
            item: None,
            subscription: None,
            project_path: None,
        }
    }
}

fn reveal(workspace: &WeakEntity<Workspace>, path: &ProjectPath, cx: &mut App) {
    let Some(workspace) = workspace.upgrade() else {
        return;
    };
    let project = workspace.read(cx).project().clone();
    project.update(cx, |project, cx| {
        if let Some(entry) = project.entry_for_path(path, cx) {
            cx.emit(project::Event::RevealInProjectPanel(entry.id));
        }
    });
}

fn directory_menu(
    menu: ContextMenu,
    directory: &ProjectPath,
    active: &ProjectPath,
    workspace: &WeakEntity<Workspace>,
    cx: &App,
) -> ContextMenu {
    let Some(owner) = workspace.upgrade() else {
        return menu;
    };
    let project = owner.read(cx).project().read(cx);
    let Some(tree) = project.worktree_for_id(directory.worktree_id, cx) else {
        return menu;
    };
    let tree = tree.read(cx);
    let mut menu = menu.entry(ui::t("Reveal In Project Panel"), None, {
        let workspace = workspace.clone();
        let directory = directory.clone();
        move |_, cx| reveal(&workspace, &directory, cx)
    });
    // Bound menu construction on very large folders. The project tree remains
    // available for the full listing and for directories not yet loaded.
    const LIMIT: usize = 160;
    let mut entries = tree
        .child_entries(&directory.path)
        .take(LIMIT + 1)
        .collect::<Vec<_>>();
    let more = entries.len() > LIMIT;
    entries.truncate(LIMIT);
    if more
        && let Some(next) = active
            .path
            .ancestors()
            .find(|path| path.parent() == Some(directory.path.as_ref()))
        && !entries.iter().any(|entry| entry.path.as_ref() == next)
        && let Some(entry) = tree.entry_for_path(next)
    {
        entries.insert(0, entry);
    }
    entries.sort_by_key(|entry| !entry.is_dir());
    if !entries.is_empty() {
        menu = menu.separator();
    }
    for entry in entries {
        let Some(name) = entry.path.file_name() else {
            continue;
        };
        let path = ProjectPath {
            worktree_id: directory.worktree_id,
            path: entry.path.clone(),
        };
        let current = active.path.starts_with(&path.path);
        let workspace = workspace.clone();
        if entry.is_dir() {
            let active = active.clone();
            menu = menu.submenu_with_colored_icon(
                name.to_owned(),
                if current {
                    IconName::FolderOpen
                } else {
                    IconName::Folder
                },
                if current { Color::Accent } else { Color::Muted },
                move |menu, _, cx| directory_menu(menu, &path, &active, &workspace, cx),
            );
        } else {
            let id = entry.id;
            menu = menu.item(
                ContextMenuEntry::new(name.to_owned())
                    .icon(IconName::File)
                    .toggleable(IconPosition::End, current)
                    .handler(move |window, cx| {
                        let Some(owner) = workspace.upgrade() else {
                            return;
                        };
                        // An open_path on a stale name could create a new buffer.
                        if owner
                            .read(cx)
                            .project()
                            .read(cx)
                            .entry_for_path(&path, cx)
                            .is_some_and(|entry| entry.id == id)
                        {
                            owner
                                .update(cx, |workspace, cx| {
                                    workspace.open_path(path.clone(), None, true, window, cx)
                                })
                                .detach_and_notify_err(workspace.clone(), window, cx);
                        }
                    }),
            );
        }
    }
    if more {
        let directory = directory.clone();
        let workspace = workspace.clone();
        menu = menu
            .separator()
            .entry(ui::t("Show All in Project Panel"), None, move |_, cx| {
                reveal(&workspace, &directory, cx)
            });
    }
    menu
}

fn path_menu(
    menu: ContextMenu,
    path: &ProjectPath,
    workspace: &WeakEntity<Workspace>,
    cx: &App,
) -> ContextMenu {
    let Some(owner) = workspace.upgrade() else {
        return menu;
    };
    let project = owner.read(cx).project().read(cx);
    let mut menu = menu.entry(ui::t("Reveal In Project Panel"), None, {
        let path = path.clone();
        let workspace = workspace.clone();
        move |_, cx| reveal(&workspace, &path, cx)
    });
    if let Some(absolute) = project.absolute_path(path, cx) {
        menu = menu.entry(ui::t("Copy Path"), None, move |_, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(
                absolute.to_string_lossy().into_owned(),
            ));
        });
    }
    if !path.path.is_empty() {
        let relative = path.path.display(project.path_style(cx)).into_owned();
        menu = menu.entry(ui::t("Copy Relative Path"), None, move |_, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(relative.clone()));
        });
    }
    crate::status_bar::add_hide_button_entry(
        menu.separator(),
        HideStatusItem::new(|settings| {
            settings.status_bar.get_or_insert_default().show_active_file = Some(false);
        }),
    )
}

fn segment(
    index: usize,
    path: ProjectPath,
    active: &ProjectPath,
    label: SharedString,
    icon: Option<Icon>,
    tooltip: SharedString,
    workspace: WeakEntity<Workspace>,
) -> impl IntoElement + use<> {
    let file = &path == active;
    let active = active.clone();
    let menu_path = path.clone();
    let menu_workspace = workspace.clone();
    div()
        .debug_selector(|| format!("status-path-{label}"))
        .when(file, |item| item.min_w_0().overflow_hidden())
        .when(!file, |item| item.flex_none())
        .child(
            right_click_menu(("status-path-actions", index))
                .anchor(Anchor::BottomLeft)
                .attach(Anchor::TopLeft)
                .menu(move |window, cx| {
                    ContextMenu::build(window, cx, |menu, _, cx| {
                        path_menu(menu, &menu_path, &menu_workspace, cx)
                    })
                })
                .trigger(move |_, _, _| {
                    let button = Button::new(("status-path-segment", index), label.clone())
                        .tab_index(0_isize)
                        .label_size(LabelSize::Small)
                        .start_icon(icon.clone())
                        .color(if file { Color::Default } else { Color::Muted })
                        .truncate(file);
                    let path = path.clone();
                    let workspace = workspace.clone();
                    if file {
                        button
                            .tooltip(Tooltip::text(tooltip.clone()))
                            .on_click(move |_, _, cx| reveal(&workspace, &path, cx))
                            .into_any_element()
                    } else {
                        let active = active.clone();
                        PopoverMenu::new(("status-folder", index))
                            .anchor(Anchor::BottomLeft)
                            .attach(Anchor::TopLeft)
                            .trigger_with_tooltip(button, Tooltip::text(tooltip.clone()))
                            .menu(move |window, cx| {
                                let menu = ContextMenu::build(window, cx, |menu, _, cx| {
                                    directory_menu(menu, &path, &active, &workspace, cx)
                                });
                                if active.path.parent() == Some(path.path.as_ref()) {
                                    menu.update(cx, |menu, cx| {
                                        menu.select_toggled_or_first(window, cx)
                                    });
                                }
                                Some(menu)
                            })
                            .into_any_element()
                    }
                }),
        )
}

fn display_name<'a>(path: &'a RelPath, root: &'a str) -> &'a str {
    path.file_name().unwrap_or(root)
}

fn separator() -> Icon {
    Icon::new(IconName::ChevronRight)
        .size(IconSize::XSmall)
        .color(Color::Muted)
}

fn folded_directories(
    range: std::ops::Range<usize>,
    workspace: WeakEntity<Workspace>,
    active: ProjectPath,
    root: String,
) -> impl IntoElement {
    PopoverMenu::new("status-path-folded")
        .anchor(Anchor::BottomLeft)
        .attach(Anchor::TopLeft)
        .trigger_with_tooltip(
            IconButton::new("status-path-more", IconName::Ellipsis)
                .icon_size(IconSize::Small)
                .tab_index(0_isize)
                .aria_label(ui::t("Hidden Folders")),
            Tooltip::text(ui::t("Hidden Folders")),
        )
        .menu(move |window, cx| {
            Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                for path in active
                    .path
                    .ancestors()
                    .rev()
                    .take(range.end)
                    .skip(range.start)
                {
                    let name = display_name(path, &root).to_owned();
                    let path = ProjectPath {
                        worktree_id: active.worktree_id,
                        path: path.into(),
                    };
                    let active = active.clone();
                    let workspace = workspace.clone();
                    menu = menu.submenu_with_icon(name, IconName::Folder, move |menu, _, cx| {
                        directory_menu(menu, &path, &active, &workspace, cx)
                    });
                }
                menu
            }))
        })
}

// Each directory includes button padding and the following chevron. Reserve
// the overflow button before admitting ancestors so the extension stays visible.
fn folded_range(
    paths: &[&RelPath],
    root: &str,
    width: Pixels,
    window: &Window,
    cx: &App,
) -> std::ops::Range<usize> {
    let Some((file, directories)) = paths.split_last() else {
        return 0..0;
    };
    let font_size = TextSize::Small.rems(cx).to_pixels(window.rem_size());
    let unit = |n: f32| rems_from_px(n).to_pixels(window.rem_size());
    let measure = |path: &RelPath| {
        let name = display_name(path, root);
        window
            .text_system()
            .shape_line(
                name.to_owned().into(),
                font_size,
                &[window.text_style().to_run(name.len())],
                None,
            )
            .width
    };
    let mut remaining = width - measure(file) - unit(36.);
    let mut widths = directories
        .iter()
        .map(|path| measure(path) + unit(if path.is_empty() { 44. } else { 26. }));
    let Some(root_width) = widths.next() else {
        return 0..0;
    };
    let tail = widths.collect::<Vec<_>>();
    if root_width + tail.iter().copied().sum::<Pixels>() <= remaining {
        return 0..0;
    }
    remaining -= unit(38.);
    let keep_root = directories.len() > 1 && remaining >= root_width;
    if keep_root {
        remaining -= root_width;
    }
    let mut end = directories.len();
    for width in tail.into_iter().rev() {
        if width > remaining {
            break;
        }
        remaining -= width;
        end -= 1;
    }
    usize::from(keep_root)..end
}

impl Render for ActiveFileName {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !StatusBarSettings::get_global(cx).show_active_file {
            return Empty.into_any_element();
        }
        let Some(item) = self.item.as_ref().and_then(|item| item.upgrade()) else {
            return Empty.into_any_element();
        };
        let Some(active) = self.project_path.clone() else {
            return Empty.into_any_element();
        };
        let Some(owner) = self.workspace.upgrade() else {
            return Empty.into_any_element();
        };
        let Some(tree) = owner
            .read(cx)
            .project()
            .read(cx)
            .worktree_for_id(active.worktree_id, cx)
        else {
            return Empty.into_any_element();
        };
        let workspace = self.workspace.clone();
        let file_icon = item
            .tab_icon(window, cx)
            .unwrap_or_else(|| Icon::new(IconName::File))
            .size(IconSize::Small);
        div()
            .flex_1()
            .min_w_0()
            .h(ButtonSize::Default.rems())
            .overflow_hidden()
            .id(("active-file-path", item.item_id()))
            .child(container_query(move |size, window, cx| {
                let tree = tree.read(cx);
                let root = tree.root_name_str();
                let paths = active.path.ancestors().rev().collect::<Vec<_>>();
                let hidden = folded_range(&paths, root, size.width, window, cx);
                let mut row = h_flex().size_full().overflow_hidden();
                let mut needs_separator = false;
                for (index, path) in paths.into_iter().enumerate() {
                    if hidden.contains(&index) {
                        if index == hidden.start
                            && size.width >= rems_from_px(90_f32).to_pixels(window.rem_size())
                        {
                            if needs_separator {
                                row = row.child(separator());
                            }
                            row = row.child(folded_directories(
                                hidden.clone(),
                                workspace.clone(),
                                active.clone(),
                                root.to_owned(),
                            ));
                            needs_separator = true;
                        }
                        continue;
                    }
                    if needs_separator {
                        row = row.child(separator());
                    }
                    needs_separator = true;
                    let icon = if path == active.path.as_ref() {
                        Some(file_icon.clone())
                    } else if path.is_empty() {
                        Some(
                            Icon::new(IconName::Folder)
                                .size(IconSize::Small)
                                .color(Color::Accent),
                        )
                    } else {
                        None
                    };
                    row = row.child(segment(
                        index,
                        ProjectPath {
                            worktree_id: active.worktree_id,
                            path: path.into(),
                        },
                        &active,
                        display_name(path, root).to_owned().into(),
                        icon,
                        tree.absolutize(path).to_string_lossy().into_owned().into(),
                        workspace.clone(),
                    ));
                }
                row
            }))
            .into_any_element()
    }
}

impl EventEmitter<crate::ToolbarItemEvent> for ActiveFileName {}

impl StatusItemView for ActiveFileName {
    fn set_active_pane_item(
        &mut self,
        item: Option<&dyn ItemHandle>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let path = item.and_then(|item| item.project_path(cx));
        if self.item.as_ref().map(|item| item.id()) == item.map(|item| item.item_id()) {
            if self.project_path != path {
                self.project_path = path;
                cx.notify();
            }
            return;
        }
        self.item = item.map(|item| item.downgrade_item());
        self.project_path = path;
        self.subscription = item.map(|item| {
            let this = cx.weak_entity();
            item.subscribe_to_item_events(
                window,
                cx,
                Box::new(move |event, _, cx| {
                    if matches!(event, ItemEvent::UpdateTab | ItemEvent::UpdateBreadcrumbs)
                        && let Some(view) = this.upgrade()
                    {
                        view.update(cx, |this, cx| {
                            let path = this
                                .item
                                .as_ref()
                                .and_then(|item| item.upgrade())
                                .and_then(|item| item.project_path(cx));
                            if path != this.project_path {
                                this.project_path = path;
                                cx.notify();
                            }
                        });
                    }
                }),
            )
        });
        cx.notify();
    }

    fn hide_setting(&self, _: &App) -> Option<HideStatusItem> {
        // Each path segment offers Hide Button alongside its own copy actions.
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Workspace,
        item::test::{TestItem, TestProjectItem},
    };
    use gpui::{Modifiers, TestAppContext};
    use project::{FakeFs, Project};
    use settings::SettingsStore;

    #[gpui::test]
    async fn switching_worktrees_and_untitled_items_clears_previous_segments(
        cx: &mut TestAppContext,
    ) {
        crate::tests::init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let roots = [util::path!("/orders"), util::path!("/billing")];
        for root in roots {
            fs.insert_tree(root, serde_json::json!({"src":{"Main.java":""}}))
                .await;
        }
        let project = Project::test(fs, roots.map(|root| root.as_ref()), cx).await;
        let trees = project.read_with(cx, |project, cx| {
            project
                .visible_worktrees(cx)
                .map(|tree| {
                    (
                        tree.read(cx).id(),
                        tree.read(cx).root_name_str().to_string(),
                    )
                })
                .collect::<Vec<_>>()
        });
        assert_eq!(trees.len(), 2);
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        workspace.update_in(cx, |workspace, window, cx| {
            let path = cx.new(|_| ActiveFileName::new(workspace));
            workspace
                .status_bar()
                .update(cx, |bar, cx| bar.add_left_item(path, window, cx));
        });
        for (index, (tree, root)) in trees.into_iter().enumerate() {
            workspace.update_in(cx, |workspace, window, cx| {
                let file =
                    TestProjectItem::new_in_worktree(index as u64 + 1, "src/Main.java", tree, cx);
                let item = cx.new(|cx| TestItem::new(cx).with_project_items(&[file]));
                workspace.add_item_to_active_pane(Box::new(item), None, true, window, cx);
            });
            cx.run_until_parked();
            assert_eq!(
                cx.debug_bounds("status-path-orders").is_some(),
                root == "orders"
            );
            assert_eq!(
                cx.debug_bounds("status-path-billing").is_some(),
                root == "billing"
            );
            assert!(cx.debug_bounds("status-path-Main.java").is_some());
        }
        workspace.update_in(cx, |workspace, window, cx| {
            let item = cx.new(TestItem::new);
            workspace.add_item_to_active_pane(Box::new(item), None, true, window, cx);
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("status-path-Main.java").is_none());
    }

    #[gpui::test]
    async fn active_path_follows_the_item_and_opens_directory_entries(cx: &mut TestAppContext) {
        crate::tests::init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            util::path!("/orders"),
            serde_json::json!({"src":{"main":{"App.java":"","Other.java":""}}}),
        )
        .await;
        let project = Project::test(fs, [util::path!("/orders").as_ref()], cx).await;
        let tree = project.read_with(cx, |project, cx| {
            project
                .visible_worktrees(cx)
                .next()
                .expect("tree")
                .read(cx)
                .id()
        });
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        let (item, file) = workspace.update_in(cx, |workspace, window, cx| {
            let path = cx.new(|_| ActiveFileName::new(workspace));
            workspace
                .status_bar()
                .update(cx, |bar, cx| bar.add_left_item(path, window, cx));
            let file = TestProjectItem::new_in_worktree(1, "src/main/App.java", tree, cx);
            let item =
                cx.new(|cx| TestItem::new(cx).with_project_items(std::slice::from_ref(&file)));
            workspace.add_item_to_active_pane(Box::new(item.clone()), None, true, window, cx);
            (item, file)
        });
        cx.simulate_resize(gpui::size(px(1200.), px(700.)));
        cx.run_until_parked();
        let root = cx
            .debug_bounds("status-path-orders")
            .expect("worktree root");
        let folder = cx.debug_bounds("status-path-main").expect("parent");
        let leaf = cx
            .debug_bounds("status-path-App.java")
            .expect("active file");
        assert!(root.right() < folder.left() && folder.right() < leaf.left());
        cx.simulate_click(folder.center(), Modifiers::none());
        cx.run_until_parked();
        assert!(cx.debug_bounds("MENU_ITEM-Other.java").is_some());
        cx.simulate_click(
            leaf.center() - gpui::point(px(0.), px(210.)),
            Modifiers::none(),
        );
        cx.run_until_parked();
        file.update(cx, |file, _| {
            file.project_path = Some((tree, util::rel_path::rel_path("src/main/Other.java")).into())
        });
        item.update(cx, |_, cx| cx.emit(crate::item::ItemEvent::UpdateTab));
        cx.run_until_parked();
        assert!(cx.debug_bounds("status-path-App.java").is_none());
        assert!(cx.debug_bounds("status-path-Other.java").is_some());
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.status_bar.get_or_insert_default().show_active_file = Some(false);
            })
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("status-path-Other.java").is_none());
    }
}
