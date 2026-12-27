use super::*;
use crate::ops::GrantIntent;
use file_icons::FileIcons;
use gpui::{DragMoveEvent, EntityInputHandler, ExternalPaths, KeyDownEvent, canvas, uniform_list};
use ui::{Checkbox, ContextMenu, ContextMenuEntry, PopoverMenu, right_click_menu};

pub(super) fn size(bytes: u64) -> String {
    for (scale, unit) in [
        (1_u64 << 40, "TiB"),
        (1 << 30, "GiB"),
        (1 << 20, "MiB"),
        (1 << 10, "KiB"),
    ] {
        if bytes >= scale {
            return format!("{:.1} {unit}", bytes as f64 / scale as f64);
        }
    }
    format!("{bytes} B")
}

pub(super) fn modified(entry: &Entry) -> String {
    entry
        .modified
        .and_then(|timestamp| chrono::DateTime::from_timestamp(timestamp, 0))
        .map(|date| {
            date.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|| "—".into())
}

pub(super) fn kind(entry: &Entry) -> &'static str {
    match entry.kind {
        Kind::Directory => t("Folder"),
        Kind::File => t("File"),
        Kind::Symlink => t("Symbolic link"),
        Kind::Other => t("Special file"),
    }
}

pub(super) fn icon(entry: &Entry, cx: &App) -> Icon {
    let lookup = match entry.kind {
        Kind::Directory => FileIcons::get_folder_icon(false, &entry.path, cx),
        Kind::File => FileIcons::get_icon(&entry.path, cx),
        Kind::Symlink => return Icon::new(IconName::Link).color(Color::Muted),
        Kind::Other => return Icon::new(IconName::Info).color(Color::Muted),
    };
    lookup.map(Icon::from_path).unwrap_or_else(|| {
        Icon::new(if entry.kind == Kind::Directory {
            IconName::Folder
        } else {
            IconName::File
        })
        .color(Color::Muted)
    })
}

pub(super) fn caption(text: impl Into<SharedString>) -> Label {
    Label::new(text)
        .single_line()
        .truncate()
        .size(LabelSize::Small)
        .color(Color::Muted)
}

pub(super) fn tool(
    side: Side,
    id: &'static str,
    name: IconName,
    label: &'static str,
) -> IconButton {
    IconButton::new((id, side.key()), name)
        .aria_label(label)
        .tooltip(Tooltip::text(label))
        .icon_size(IconSize::Small)
}

fn transfer_label(source: &Endpoint, destination: &Endpoint) -> &'static str {
    match (source.is_local(), destination.is_local()) {
        (true, false) => t("Upload"),
        (false, true) => t("Download"),
        (false, false) if source.id() != destination.id() => t("Transfer via this computer"),
        _ => t("Copy"),
    }
}

struct Drag {
    owner: WeakEntity<FileBrowser>,
    side: Side,
    generation: u64,
    endpoint: Endpoint,
    item: Entry,
    items: std::cell::OnceCell<Vec<Entry>>,
}

struct DragPreview(String);
impl Render for DragPreview {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .gap_1()
            .bg(cx.theme().colors().elevated_surface_background)
            .rounded_md()
            .p_1()
            .max_w(px(320.))
            .child(Icon::new(IconName::FileMultiple))
            .child(Label::new(self.0.clone()).truncate())
    }
}

#[derive(Clone, Copy)]
enum Action {
    Open,
    OpenFolderTab,
    Transfer,
    Sync,
    CopyPath,
    Favorite,
    Search,
    Swap,
    Single,
    Terminal,
    Project,
    Grant(GrantIntent),
    Edit(Operation),
}

impl FileBrowser {
    fn perform(&mut self, side: Side, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        let pane = self.pane(side);
        let items = pane.listing.selected();
        let first = items.first();
        let folder = first
            .filter(|item| item.kind == Kind::Directory && items.len() == 1)
            .map(|item| item.path.clone())
            .unwrap_or_else(|| pane.folder.clone());
        let id = pane.endpoint.id().to_owned();
        match action {
            Action::CopyPath => {
                let paths = if items.is_empty() {
                    vec![pane.folder.as_path()]
                } else {
                    items.iter().map(|item| item.path.as_path()).collect()
                };
                if let Some(paths) = paths
                    .iter()
                    .map(|path| endpoint_path(&pane.endpoint, path))
                    .collect::<Option<Vec<_>>>()
                {
                    cx.write_to_clipboard(ClipboardItem::new_string(paths.join("\n")));
                } else {
                    self.notice = Some((
                        t("This path cannot be copied as UTF-8.").into(),
                        Color::Warning,
                    ));
                    cx.notify();
                }
            }
            Action::Swap => {
                // Keep logical sides stable: subscriptions, searches and pending directory
                // reads are bound to their original pane, not its screen position.
                self.swapped = !self.swapped;
                window.focus(&self.focus, cx);
                cx.notify();
            }
            Action::Single => {
                self.active = side;
                self.single = !self.single;
                window.focus(&self.focus, cx);
                cx.notify();
            }
            Action::Sync if pane.ready() && self.pane(side.other()).ready() => {
                self.preview_sync(side, folder, cx);
            }
            Action::Search => self.open_search(side, folder, window, cx),
            Action::Open => {
                if let Some(item) = first {
                    self.open_entry(side, item.clone(), window, cx)
                }
            }
            Action::OpenFolderTab if pane.ready() && !pane.endpoint.is_local() => {
                super::open(
                    self.panel.clone(),
                    pane.endpoint.clone(),
                    Some(folder),
                    window,
                    cx,
                );
            }
            Action::Transfer if pane.ready() => {
                self.transfer(pane.endpoint.clone(), items, side.other(), window, cx)
            }
            Action::Edit(operation) => self.form(side, operation, window, cx),
            Action::Favorite | Action::Project | Action::Terminal | Action::Grant(_)
                if pane.endpoint.active() =>
            {
                self.panel
                    .update(cx, |panel, cx| match action {
                        Action::Favorite => panel.toggle_bookmark(&id, folder, cx),
                        Action::Grant(intent) if id != "local" => {
                            intent.apply(panel, Some(folder), window, cx)
                        }
                        Action::Terminal => panel.open_terminal_for(&id, Some(folder), window, cx),
                        Action::Project => panel.open_project_for(&id, folder, window, cx),
                        _ => {}
                    })
                    .log_err();
            }
            _ => {}
        }
    }

    fn context(
        view: WeakEntity<Self>,
        side: Side,
        row: Option<PathBuf>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Entity<ContextMenu>> {
        let entity = view.upgrade()?;
        if let Some(path) = row {
            entity.update(cx, |this, cx| {
                this.active = side;
                let listing = &mut this.pane_mut(side).listing;
                if !listing.selection.contains(&path)
                    && let Some(index) = listing.index_of(&path)
                {
                    listing.select(index, false, false);
                }
                cx.notify();
            });
        }
        let browser = entity.read(cx);
        let single = browser.single;
        let allow_single = browser.layout != Layout::Narrow;
        let pane = browser.pane(side);
        let count = pane.listing.selection.len();
        let writable = pane.ready() && !browser.working;
        let remote = !pane.endpoint.is_local();
        let folder_target = count == 0
            || (count == 1
                && pane
                    .listing
                    .selected()
                    .first()
                    .is_some_and(|item| item.kind == Kind::Directory));
        let connected = pane.endpoint.active();
        let grant = browser
            .panel
            .upgrade()
            .and_then(|panel| GrantIntent::for_endpoint(panel.read(cx), pane.endpoint.id(), cx));
        let generation = pane.generation;
        let destination = browser.pane(side.other());
        let target_generation = destination.generation;
        let transfer = transfer_label(&pane.endpoint, &destination.endpoint);
        let can_transfer = pane.ready() && destination.ready();
        let selection = Arc::new(pane.listing.selection.clone());
        let entry = move |label: &'static str, icon: IconName, action: Action, enabled: bool| {
            let view = view.clone();
            let selection = selection.clone();
            ContextMenuEntry::new(label)
                .icon(icon)
                .disabled(!enabled)
                .handler(move |window, cx| {
                    view.update(cx, |this, cx| {
                        if this.pane(side).generation == generation
                            && this.pane(side).listing.selection == *selection
                            && (!matches!(action, Action::Transfer | Action::Sync)
                                || this.pane(side.other()).generation == target_generation)
                        {
                            this.perform(side, action, window, cx);
                        } else {
                            this.notice = Some((
                                t("The folder changed. Review the selection again.").into(),
                                Color::Warning,
                            ));
                            cx.notify();
                        }
                    })
                    .log_err();
                })
        };
        let edit = |operation: Operation, icon| {
            entry(operation.title(), icon, Action::Edit(operation), writable)
        };
        Some(ContextMenu::build(window, cx, |mut menu, _, _| {
            if count == 1 {
                menu = menu.item(entry(
                    t("Open"),
                    IconName::FolderOpen,
                    Action::Open,
                    writable,
                ));
            }
            if remote && folder_target {
                menu = menu.item(entry(
                    t("Open in new tab"),
                    IconName::Plus,
                    Action::OpenFolderTab,
                    writable,
                ));
            }
            if folder_target {
                menu = menu.item(entry(
                    t("Preview one-way sync"),
                    IconName::Diff,
                    Action::Sync,
                    can_transfer,
                ));
            }
            if count > 0 {
                menu = menu
                    .item(entry(
                        transfer,
                        IconName::ArrowRightLeft,
                        Action::Transfer,
                        can_transfer,
                    ))
                    .separator();
            }
            menu = menu
                .item(entry(
                    t("Find in subfolders…"),
                    IconName::FolderSearch,
                    Action::Search,
                    writable,
                ))
                .item(edit(Operation::Folder, IconName::FolderAdd))
                .item(edit(Operation::File, IconName::File))
                .item(entry(
                    t("Copy path"),
                    IconName::Copy,
                    Action::CopyPath,
                    true,
                ))
                .item(entry(
                    t("Toggle folder bookmark"),
                    IconName::Bookmark,
                    Action::Favorite,
                    writable,
                ));
            if remote {
                if let Some(intent) = grant {
                    menu = menu.item(entry(
                        intent.label(),
                        IconName::Sparkle,
                        Action::Grant(intent),
                        connected,
                    ));
                }
                menu = menu
                    .item(entry(
                        t("Open in terminal"),
                        IconName::Terminal,
                        Action::Terminal,
                        connected,
                    ))
                    .item(entry(
                        t("Open remote project"),
                        IconName::FolderShare,
                        Action::Project,
                        connected,
                    ));
            }
            if count > 0 {
                menu = menu.separator();
                if count == 1 {
                    menu = menu
                        .item(edit(Operation::Properties, IconName::Info))
                        .item(edit(Operation::Rename, IconName::Pencil));
                }
                menu = menu
                    .item(edit(Operation::Move, IconName::Folder))
                    .item(edit(Operation::Delete, IconName::Trash));
            }
            menu.separator()
                .item(entry(
                    t("Swap panes"),
                    IconName::ArrowRightLeft,
                    Action::Swap,
                    true,
                ))
                .item(entry(
                    if single {
                        t("Show both panes")
                    } else {
                        t("Focus this pane")
                    },
                    if single {
                        IconName::Minimize
                    } else {
                        IconName::Maximize
                    },
                    Action::Single,
                    allow_single,
                ))
        }))
    }

    fn hosts(&self, side: Side, cx: &Context<Self>) -> impl IntoElement {
        let pane = self.pane(side);
        let panel = self.panel.clone();
        let view = cx.weak_entity();
        let title = machine(&pane.endpoint);
        let production = production(&self.panel, &pane.endpoint, cx);
        let generation = pane.generation;
        PopoverMenu::new(("host", side.key()))
            .trigger_with_tooltip(
                Button::new(("machine", side.key()), title.clone())
                    .truncate(true)
                    .start_icon(
                        Icon::new(if pane.endpoint.is_local() {
                            IconName::FileTree
                        } else {
                            IconName::Server
                        })
                        .size(IconSize::Small)
                        .color(if production {
                            Color::Error
                        } else if pane.endpoint.active() {
                            Color::Accent
                        } else {
                            Color::Warning
                        }),
                    )
                    .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall)),
                Tooltip::text(title),
            )
            .menu(move |window, cx| {
                let panel = panel.upgrade()?;
                let endpoints = panel.read(cx).endpoints();
                Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                    for endpoint in std::iter::once(Endpoint::local()).chain(endpoints) {
                        let view = view.clone();
                        menu = menu.entry(machine(&endpoint), None, move |window, cx| {
                            view.update(cx, |this, cx| {
                                if this.pane(side).generation == generation && endpoint.active() {
                                    this.switch(side, endpoint.clone(), window, cx);
                                }
                            })
                            .log_err();
                        });
                    }
                    menu
                }))
            })
    }

    fn bookmarks(&self, side: Side, cx: &Context<Self>) -> impl IntoElement {
        let pane = self.pane(side);
        let folder = pane.folder.clone();
        let home = pane.endpoint.home().to_owned();
        let id = pane.endpoint.id().to_owned();
        let panel = self.panel.clone();
        let view = cx.weak_entity();
        let favorites = panel
            .upgrade()
            .map(|panel| panel.read(cx).bookmarks(&id))
            .unwrap_or_default();
        let saved = favorites.contains(&folder);
        PopoverMenu::new(("places", side.key()))
            .trigger_with_tooltip(
                tool(
                    side,
                    "star",
                    if saved {
                        IconName::StarFilled
                    } else {
                        IconName::Star
                    },
                    t("Bookmarks"),
                ),
                Tooltip::text(t("Bookmarks")),
            )
            .menu(move |window, cx| {
                let entity = view.upgrade()?;
                let browser = entity.read(cx);
                let generation = browser.pane(side).generation;
                let generations = (browser.left.generation, browser.right.generation);
                let can_save = browser.left.ready() && browser.right.ready();
                let connected = browser.left.endpoint.active() && browser.right.endpoint.active();
                let pending = browser.pair_job.is_some() || browser.working;
                Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                    menu = menu
                        .entry(
                            if saved {
                                t("Remove bookmark")
                            } else {
                                t("Bookmark this folder")
                            },
                            None,
                            {
                                let id = id.clone();
                                let panel = panel.clone();
                                let folder = folder.clone();
                                let view = view.clone();
                                move |_, cx| {
                                    if !view.upgrade().is_some_and(|view| {
                                        view.read(cx).pane(side).generation == generation
                                    }) {
                                        return;
                                    }
                                    panel
                                        .update(cx, |panel, cx| {
                                            panel.toggle_bookmark(&id, folder.clone(), cx)
                                        })
                                        .log_err();
                                }
                            },
                        )
                        .separator();
                    for (restore, label, enabled) in [
                        (false, t("Save folder pair"), can_save),
                        (true, t("Restore folder pair"), connected),
                    ] {
                        let view = view.clone();
                        menu = menu.item(
                            ContextMenuEntry::new(label)
                                .disabled(!enabled || pending)
                                .handler(move |window, cx| {
                                    view.update(cx, |this, cx| {
                                        if generations
                                            == (this.left.generation, this.right.generation)
                                        {
                                            this.folder_pair(restore, window, cx);
                                        }
                                    })
                                    .log_err();
                                }),
                        );
                    }
                    menu = menu.separator();
                    for (label, path) in
                        std::iter::once((t("Home folder").to_owned(), home.clone()))
                            .chain(favorites.iter().map(|path| (display(path), path.clone())))
                    {
                        let view = view.clone();
                        menu = menu.entry(label, None, move |_, cx| {
                            view.update(cx, |this, cx| {
                                if this.pane(side).generation == generation {
                                    this.navigate(side, path.clone(), cx);
                                }
                            })
                            .log_err();
                        });
                    }
                    menu
                }))
            })
    }

    fn start_address(&mut self, side: Side, window: &mut Window, cx: &mut Context<Self>) {
        self.active = side;
        let pane = self.pane_mut(side);
        pane.editing = true;
        pane.address.update(cx, |editor, cx| {
            editor.set_text(
                endpoint_path(&pane.endpoint, &pane.folder).unwrap_or_default(),
                window,
                cx,
            );
            editor.select_all(&editor::actions::SelectAll, window, cx);
        });
        window.focus(&pane.address.focus_handle(cx), cx);
        cx.notify();
    }

    fn submit_address(&mut self, side: Side, window: &mut Window, cx: &mut Context<Self>) {
        let pane = self.pane(side);
        let text = pane.address.read(cx).text(cx);
        match absolute(&pane.endpoint, &text) {
            Ok(path) => {
                self.navigate(side, path, cx);
                window.focus(&self.focus, cx);
            }
            Err(error) => {
                self.notice = Some((message(&error), Color::Warning));
                cx.notify();
            }
        }
    }

    fn filter(&mut self, side: Side, window: &mut Window, cx: &mut Context<Self>) {
        self.active = side;
        let pane = self.pane_mut(side);
        pane.filtering = !pane.filtering;
        if pane.filtering {
            window.focus(&pane.filter.focus_handle(cx), cx);
        } else {
            pane.filter
                .update(cx, |editor, cx| editor.set_text("", window, cx));
            window.focus(&self.focus, cx);
        }
        cx.notify();
    }

    fn toolbar(&self, side: Side, cx: &Context<Self>) -> impl IntoElement {
        let pane = self.pane(side);
        let view = cx.weak_entity();
        let destination = self.pane(side.other());
        let offline = !pane.endpoint.active();
        let transfer = transfer_label(&pane.endpoint, &destination.endpoint);
        let tooltip = format!(
            "{} → {} · {}",
            transfer,
            machine(&destination.endpoint),
            display_path(&destination.endpoint, &destination.folder)
        );
        let transfer_icon = if side == self.visual_order()[0] {
            IconName::ArrowRight
        } else {
            IconName::ArrowLeft
        };
        v_flex()
            .w_full()
            .flex_none()
            .pb_1()
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .bg(cx.theme().colors().panel_background)
            .child(
                h_flex()
                    .w_full()
                    .h_8()
                    .px_1()
                    .gap_1()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .child(self.hosts(side, cx)),
                    )
                    .child(
                        tool(side, "new", IconName::FolderAdd, t("New folder"))
                            .disabled(!pane.ready() || self.working)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.form(side, Operation::Folder, window, cx)
                            })),
                    )
                    .child(
                        tool(
                            side,
                            "hidden",
                            if pane.listing.hidden {
                                IconName::Eye
                            } else {
                                IconName::EyeOff
                            },
                            t("Show hidden files"),
                        )
                        .toggle_state(pane.listing.hidden)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let pane = this.pane_mut(side);
                            pane.listing.hidden = !pane.listing.hidden;
                            pane.listing.refilter();
                            cx.notify();
                        })),
                    )
                    .child(
                        tool(side, "filter", IconName::Filter, t("Filter this folder"))
                            .toggle_state(pane.filtering)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.filter(side, window, cx)
                            })),
                    )
                    .child(
                        PopoverMenu::new(("actions", side.key()))
                            .trigger_with_tooltip(
                                tool(side, "more", IconName::Ellipsis, t("More actions")),
                                Tooltip::text(t("More actions")),
                            )
                            .menu(move |window, cx| {
                                Self::context(view.clone(), side, None, window, cx)
                            }),
                    )
                    .child(
                        Button::new(
                            ("transfer", side.key()),
                            if transfer == t("Transfer via this computer") {
                                t("Transfer")
                            } else {
                                transfer
                            },
                        )
                        .start_icon(Icon::new(transfer_icon).size(IconSize::Small))
                        .label_size(LabelSize::Small)
                        .style(ButtonStyle::Filled)
                        .color(Color::Accent)
                        .tooltip(Tooltip::text(tooltip))
                        .disabled(
                            !pane.ready()
                                || pane.listing.selection.is_empty()
                                || !destination.ready(),
                        )
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                this.perform(side, Action::Transfer, window, cx)
                            },
                        )),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .px_1()
                    .gap_0p5()
                    .child(
                        tool(side, "back", IconName::ChevronLeft, t("Back"))
                            .disabled(offline || pane.back.is_empty())
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.history(side, true, cx)),
                            ),
                    )
                    .child(
                        tool(side, "forward", IconName::ChevronRight, t("Forward"))
                            .disabled(offline || pane.forward.is_empty())
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.history(side, false, cx)),
                            ),
                    )
                    .child(
                        tool(side, "up", IconName::ArrowUp, t("Parent folder"))
                            .disabled(offline || pane.folder.parent().is_none())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(parent) = this.pane(side).folder.parent() {
                                    this.navigate(side, parent.to_owned(), cx);
                                }
                            })),
                    )
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .h_6()
                            .px_1()
                            .overflow_hidden()
                            .rounded_sm()
                            .bg(cx.theme().colors().editor_background)
                            .when_else(
                                pane.editing,
                                |row| {
                                    row.child(div().flex_1().min_w_0().child(pane.address.clone()))
                                        .child(
                                            tool(side, "go", IconName::Check, t("Open folder"))
                                                .on_click(cx.listener(
                                                    move |this, _, window, cx| {
                                                        this.submit_address(side, window, cx)
                                                    },
                                                )),
                                        )
                                },
                                |row| {
                                    row.children(
                                        pane.folder
                                            .ancestors()
                                            .take(if self.layout == Layout::Detailed {
                                                5
                                            } else {
                                                3
                                            })
                                            .collect::<Vec<_>>()
                                            .into_iter()
                                            .rev()
                                            .enumerate()
                                            .map(|(index, path)| {
                                                let path = path.to_owned();
                                                h_flex()
                                                    .min_w_0()
                                                    .when(index > 0, |row| {
                                                        row.child(
                                                            Icon::new(IconName::ChevronRight)
                                                                .size(IconSize::XSmall)
                                                                .color(Color::Muted),
                                                        )
                                                    })
                                                    .child(
                                                        Button::new(
                                                            ("crumb", index),
                                                            basename(&path),
                                                        )
                                                        .size(ButtonSize::Compact)
                                                        .label_size(LabelSize::Small)
                                                        .truncate(true)
                                                        .tooltip(Tooltip::text(display(&path)))
                                                        .disabled(offline)
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                this.navigate(
                                                                    side,
                                                                    path.clone(),
                                                                    cx,
                                                                )
                                                            },
                                                        )),
                                                    )
                                            }),
                                    )
                                },
                            ),
                    )
                    .child(
                        tool(
                            side,
                            "edit",
                            if pane.editing {
                                IconName::Close
                            } else {
                                IconName::Pencil
                            },
                            t("Edit path"),
                        )
                        .disabled(offline)
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                if this.pane(side).editing {
                                    this.pane_mut(side).editing = false;
                                    window.focus(&this.focus, cx);
                                    cx.notify();
                                } else {
                                    this.start_address(side, window, cx);
                                }
                            },
                        )),
                    )
                    .child(self.bookmarks(side, cx))
                    .child(
                        tool(side, "refresh", IconName::RotateCw, t("Refresh"))
                            .disabled(offline)
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.refresh(side, false, cx)),
                            ),
                    ),
            )
            .when(pane.filtering, |column| {
                column.child(
                    h_flex()
                        .mx_2()
                        .mt_1()
                        .px_1()
                        .gap_1()
                        .h_6()
                        .rounded_sm()
                        .bg(cx.theme().colors().editor_background)
                        .child(
                            Icon::new(IconName::MagnifyingGlass)
                                .size(IconSize::Small)
                                .color(Color::Muted),
                        )
                        .child(caption(t("This folder")))
                        .child(div().flex_1().min_w_0().child(pane.filter.clone()))
                        .child(
                            tool(side, "clear", IconName::Close, t("Clear filter")).on_click(
                                cx.listener(move |this, _, window, cx| {
                                    this.filter(side, window, cx)
                                }),
                            ),
                        ),
                )
            })
    }

    fn heading(&self, side: Side, cx: &Context<Self>) -> impl IntoElement {
        let listing = &self.pane(side).listing;
        let all = !listing.rows.is_empty() && listing.selection.len() == listing.rows.len();
        let toggle = if !all && !listing.selection.is_empty() {
            ToggleState::Indeterminate
        } else {
            all.into()
        };
        h_flex()
            .w_full()
            .flex_none()
            .h_7()
            .gap_1()
            .px_2()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                Checkbox::new(("select-all", side.key()), toggle)
                    .tooltip(Tooltip::text(t("Select all")))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        let listing = &mut this.pane_mut(side).listing;
                        if all {
                            listing.deselect();
                        } else {
                            listing.select_all();
                        }
                        this.active = side;
                        window.focus(&this.focus, cx);
                        cx.notify();
                    })),
            )
            .children(self.headings(side, cx))
    }

    fn row(&self, side: Side, index: usize, cx: &Context<Self>) -> Option<AnyElement> {
        let pane = self.pane(side);
        let entry = pane.listing.row(index)?;
        let selected = pane.listing.selection.contains(&entry.path);
        let colors = cx.theme().colors();
        let path = entry.path.clone();
        let menu = cx.weak_entity();
        let view = cx.weak_entity();
        let row = h_flex()
            .id(("entry", index))
            .w_full()
            .h_7()
            .px_2()
            .gap_1()
            .cursor_pointer()
            .when_else(
                selected,
                |row| row.bg(colors.element_selected),
                |row| row.hover(|style| style.bg(colors.element_hover)),
            )
            .child(
                Checkbox::new(("check", index), selected.into())
                    .tooltip(Tooltip::text(basename(&path)))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.active = side;
                        window.focus(&this.focus, cx);
                        this.pane_mut(side).listing.select(index, true, false);
                        cx.notify();
                    })),
            )
            .child(icon(entry, cx).size(IconSize::Small))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .child(search::highlight(basename(&path), &pane.listing.filter)),
            )
            .children(
                pane.columns
                    .visible(self.pane_width(side))
                    .into_iter()
                    .map(|column| {
                        h_flex()
                            .flex_none()
                            .justify_end()
                            .w(pane.columns.width(column))
                            .overflow_hidden()
                            .child(caption(column.value(entry)))
                    }),
            )
            .child({
                let menu = menu.clone();
                let path = path.clone();
                let actions = IconButton::new(("entry-actions", index), IconName::Ellipsis)
                    .icon_size(IconSize::Small)
                    .aria_label(t("More actions"));
                PopoverMenu::new(("entry-menu", index))
                    .trigger_with_tooltip(actions, Tooltip::text(t("More actions")))
                    .menu(move |window, cx| {
                        Self::context(menu.clone(), side, Some(path.clone()), window, cx)
                    })
            })
            .tooltip(Tooltip::text(format!(
                "{} · {}\n{}",
                kind(entry),
                modified(entry),
                display(&path)
            )))
            .on_click(
                cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                    this.active = side;
                    window.focus(&this.focus, cx);
                    let modifiers = event.modifiers();
                    let listing = &mut this.pane_mut(side).listing;
                    listing.select(index, modifiers.secondary(cx), modifiers.shift);
                    if event.click_count() == 2
                        && let Some(entry) = listing.row(index).cloned()
                    {
                        this.open_entry(side, entry, window, cx);
                    }
                    cx.notify();
                }),
            )
            .when(
                pane.ready() && matches!(entry.kind, Kind::File | Kind::Directory),
                |row| {
                    row.on_drag(
                        Drag {
                            owner: cx.weak_entity(),
                            side,
                            generation: pane.generation,
                            endpoint: pane.endpoint.clone(),
                            item: entry.clone(),
                            items: Default::default(),
                        },
                        move |drag, _, _, cx| {
                            let items = drag.items.get_or_init(|| {
                                if let Some(view) = view.upgrade() {
                                    let listing = &view.read(cx).pane(side).listing;
                                    if listing.selection.contains(&drag.item.path) {
                                        return listing.selected();
                                    }
                                }
                                vec![drag.item.clone()]
                            });
                            let label = if items.len() > 1 {
                                format!("{} · {}", items.len(), t("Selected"))
                            } else {
                                basename(&drag.item.path)
                            };
                            cx.new(|_| DragPreview(label))
                        },
                    )
                },
            );
        Some(
            right_click_menu(("row-menu", index))
                .trigger(move |_, _, _| row)
                .maybe_menu(move |window, cx| {
                    Self::context(menu.clone(), side, Some(path.clone()), window, cx)
                })
                .into_any_element(),
        )
    }

    pub(super) fn pane_view(&self, side: Side, cx: &Context<Self>) -> impl IntoElement {
        let pane = self.pane(side);
        let count = pane.listing.rows.len();
        let colors = cx.theme().colors();
        let id = pane.endpoint.id().to_owned();
        let offline = !pane.endpoint.active();
        let selected = pane.listing.selection.len();
        let folder = display_path(&pane.endpoint, &pane.folder);
        let status = if offline {
            format!(
                "{} · {}",
                t("Disconnected"),
                pane.snapshot.as_deref().unwrap_or("—")
            )
        } else if pane.loading.is_some() {
            format!("{} · {count}", t("Loading…"))
        } else if selected > 0 {
            format!("{} {selected} / {count}", t("Selected"))
        } else {
            format!(
                "{count} {}",
                if count == 1 { t("item") } else { t("items") }
            )
        };
        v_flex()
            .id(("pane", side.key()))
            .w(self.pane_width(side))
            .flex_none()
            .min_w_0()
            .h_full()
            .overflow_hidden()
            .when(side == self.active, |column| {
                column.border_t_1().border_color(colors.border_focused)
            })
            .when(side != self.active, |column| {
                column.border_t_1().border_color(colors.border_variant)
            })
            .child(self.toolbar(side, cx))
            .when(self.compact(), |column| {
                let destination = self.pane(side.other());
                let target = format!(
                    "→ {} · {}",
                    machine(&destination.endpoint),
                    display_path(&destination.endpoint, &destination.folder)
                );
                column.child(
                    div()
                        .id("destination")
                        .w_full()
                        .px_2()
                        .py_1()
                        .overflow_hidden()
                        .tooltip(Tooltip::text(target.clone()))
                        .child(caption(target)),
                )
            })
            .child(self.heading(side, cx))
            .when(offline, |column| {
                column.child(
                    h_flex()
                        .w_full()
                        .px_2()
                        .py_1()
                        .gap_1()
                        .child(
                            caption(t("Disconnected · Read-only snapshot")).color(Color::Warning),
                        )
                        .child(
                            Button::new(("reconnect", side.key()), t("Reconnect")).on_click(
                                cx.listener(move |this, _, window, cx| {
                                    this.panel
                                        .update(cx, |panel, cx| panel.reconnect(&id, window, cx))
                                        .log_err();
                                }),
                            ),
                        ),
                )
            })
            .when_some(pane.error.clone(), |column, error| {
                column.child(
                    div()
                        .w_full()
                        .px_2()
                        .py_1()
                        .child(Label::new(error).size(LabelSize::Small).color(Color::Error)),
                )
            })
            .child(
                v_flex()
                    .id(("drop", side.key()))
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .when(pane.ready(), |column| {
                        column
                            .drag_over::<Drag>(|style, _, _, cx| {
                                style.bg(cx.theme().colors().drop_target_background)
                            })
                            .drag_over::<ExternalPaths>(|style, _, _, cx| {
                                style.bg(cx.theme().colors().drop_target_background)
                            })
                            .drag_over::<DraggedSelection>(|style, _, _, cx| {
                                style.bg(cx.theme().colors().drop_target_background)
                            })
                    })
                    .on_drag_move::<Drag>(cx.listener(
                        move |this, event: &DragMoveEvent<Drag>, _, cx| {
                            this.edge_scroll(side, event, cx)
                        },
                    ))
                    .on_drag_move::<ExternalPaths>(cx.listener(
                        move |this, event: &DragMoveEvent<ExternalPaths>, _, cx| {
                            this.edge_scroll(side, event, cx)
                        },
                    ))
                    .on_drag_move::<DraggedSelection>(cx.listener(
                        move |this, event: &DragMoveEvent<DraggedSelection>, _, cx| {
                            this.edge_scroll(side, event, cx)
                        },
                    ))
                    .on_drop(cx.listener(move |this, drag: &Drag, window, cx| {
                        cx.stop_propagation();
                        let current = if drag.owner.entity_id() == cx.entity_id() {
                            this.pane(drag.side).generation == drag.generation
                        } else {
                            drag.owner.upgrade().is_some_and(|owner| {
                                owner.read(cx).pane(drag.side).generation == drag.generation
                            })
                        };
                        if !current {
                            this.notice = Some((
                                t("The folder changed. Review the selection again.").into(),
                                Color::Warning,
                            ));
                            cx.notify();
                        } else if let Some(items) = drag.items.get() {
                            this.transfer(drag.endpoint.clone(), items.clone(), side, window, cx);
                        }
                    }))
                    .on_drop(
                        cx.listener(move |this, external: &ExternalPaths, window, cx| {
                            cx.stop_propagation();
                            this.external_drop(side, external.paths().to_vec(), window, cx);
                        }),
                    )
                    .on_drop(
                        cx.listener(move |this, selection: &DraggedSelection, window, cx| {
                            cx.stop_propagation();
                            this.project_drop(side, selection, window, cx);
                        }),
                    )
                    .when(count > 0, |column| {
                        column.child(
                            uniform_list(
                                ("files", side.key()),
                                count,
                                cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
                                    range
                                        .filter_map(|index| this.row(side, index, cx))
                                        .collect()
                                }),
                            )
                            .track_scroll(&pane.scroll)
                            .size_full(),
                        )
                    })
                    .when(count == 0 && pane.error.is_none() && !offline, |column| {
                        column
                            .justify_center()
                            .items_center()
                            .child(
                                Icon::new(IconName::FolderOpen)
                                    .size(IconSize::XLarge)
                                    .color(Color::Muted),
                            )
                            .child(caption(if pane.loading.is_some() {
                                t("Loading…")
                            } else if !pane.listing.entries.is_empty() {
                                t("No visible items")
                            } else {
                                t("Empty folder")
                            }))
                    }),
            )
            .child(
                h_flex()
                    .id(("path-status", side.key()))
                    .w_full()
                    .h_7()
                    .px_2()
                    .gap_2()
                    .flex_none()
                    .border_t_1()
                    .border_color(colors.border_variant)
                    .when(pane.origin.is_some(), |row| {
                        row.child(
                            Button::new(
                                ("return-to-origin", side.key()),
                                t("Return to original folder"),
                            )
                            .size(ButtonSize::Compact)
                            .label_size(LabelSize::Small)
                            .on_click(cx.listener(
                                move |this, _, window, cx| this.return_to_origin(side, window, cx),
                            )),
                        )
                    })
                    .child(caption(status))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .child(caption(folder.clone())),
                    )
                    .tooltip(Tooltip::text(folder)),
            )
    }

    fn edge_scroll<T: 'static>(
        &mut self,
        side: Side,
        event: &DragMoveEvent<T>,
        cx: &mut Context<Self>,
    ) {
        let pane = self.pane_mut(side);
        pane.edge_scroll = None;
        if !event.bounds.contains(&event.event.position) || event.bounds.size.height <= px(0.) {
            return;
        }
        let fraction = (event.event.position.y - event.bounds.top()) / event.bounds.size.height;
        let adjustment = if fraction < 0.12 {
            px(12.)
        } else if fraction > 0.88 {
            px(-12.)
        } else {
            return;
        };
        pane.edge_scroll = Some(cx.spawn(async move |this, cx| {
            loop {
                if this
                    .update(cx, |this, cx| {
                        if !cx.has_active_drag() {
                            return false;
                        }
                        let scroll = this.pane(side).scroll.0.borrow();
                        let offset = scroll.base_handle.offset();
                        scroll
                            .base_handle
                            .set_offset(offset + gpui::point(px(0.), adjustment));
                        cx.notify();
                        true
                    })
                    .ok()
                    != Some(true)
                {
                    break;
                }
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(32))
                    .await;
            }
        }));
    }

    fn form_view(&self, form: &Form, cx: &Context<Self>) -> impl IntoElement {
        let pane = self.pane(form.side);
        let property = form.operation == Operation::Properties;
        let item = form.items.first();
        let can_chmod = item.is_some_and(|item| {
            item.mode.is_some_and(|mode| mode <= 0o777)
                && matches!(item.kind, Kind::File | Kind::Directory)
        });
        let enabled = !property || (can_chmod && item.and_then(|item| item.mode) != form.mode);
        let machine = machine(&pane.endpoint);
        let count = form.items.len();
        let title = if count == 0 {
            format!("{} · {machine}", form.operation.title())
        } else {
            format!("{} · {machine} · {count}", form.operation.title())
        };
        let mut body = v_flex()
            .id("file-action")
            .flex_1()
            .w_full()
            .min_h_0()
            .overflow_y_scroll()
            .p_3()
            .gap_2()
            .child(Label::new(title));
        if count < 2 {
            let path = item.map(|entry| &entry.path).unwrap_or(&pane.folder);
            body = body.child(Label::new(display(path)).size(LabelSize::Small));
        } else {
            let targets = uniform_list(
                "action-targets",
                count,
                cx.processor(|this, range: std::ops::Range<usize>, _, cx| {
                    range
                        .filter_map(|index| {
                            let entry = this.form.as_ref()?.items.get(index)?;
                            let name = display(&entry.path);
                            Some(
                                h_flex()
                                    .id(("target", index))
                                    .h_6()
                                    .w_full()
                                    .gap_1()
                                    .child(icon(entry, cx).size(IconSize::Small))
                                    .child(caption(name.clone()))
                                    .tooltip(Tooltip::text(name)),
                            )
                        })
                        .collect()
                }),
            );
            body = body.child(
                targets
                    .h(px(24. * count.min(6) as f32))
                    .flex_none()
                    .w_full(),
            );
        }
        if let Some(editor) = form.input.clone() {
            body = body.child(
                div()
                    .p_1()
                    .rounded_md()
                    .border_1()
                    .border_color(cx.theme().colors().border_focused)
                    .bg(cx.theme().colors().editor_background)
                    .child(editor),
            );
        }
        if property && let Some(entry) = item {
            let number = |value: Option<u32>| {
                value
                    .map(|number| number.to_string())
                    .unwrap_or_else(|| "—".into())
            };
            let mode = entry
                .mode
                .map(|mode| format!("{mode:04o}"))
                .unwrap_or_else(|| "—".into());
            body = body
                .child(caption(format!(
                    "{} · {} · {}",
                    kind(entry),
                    if entry.kind == Kind::File {
                        size(entry.size)
                    } else {
                        "—".to_owned()
                    },
                    modified(entry)
                )))
                .child(caption(format!(
                    "UID {} · GID {} · {} {}",
                    number(entry.uid),
                    number(entry.gid),
                    t("Permissions"),
                    mode
                )));
            if entry.kind == Kind::Symlink {
                body = body.child(caption(t("Symbolic links are not followed.")));
            }
            if entry.mode.is_some_and(|mode| mode > 0o777) {
                body = body.child(caption(t("Special permissions cannot be changed here.")));
            }
            if let Some(mode) = form.mode {
                if entry.mode.is_some_and(|original| original != mode) && can_chmod {
                    body = body.child(
                        caption(format!(
                            "{} · {} → {mode:04o}",
                            t("Permissions"),
                            entry
                                .mode
                                .map(|value| format!("{value:04o}"))
                                .unwrap_or_default()
                        ))
                        .color(Color::Warning),
                    );
                }
                for (row, user) in [t("Owner"), t("Owning group"), t("Others")]
                    .into_iter()
                    .enumerate()
                {
                    let mut permissions = h_flex()
                        .w_full()
                        .gap_2()
                        .flex_wrap()
                        .child(div().w(px(72.)).child(caption(user)));
                    for (column, label) in [t("Read"), t("Write"), t("Execute")]
                        .into_iter()
                        .enumerate()
                    {
                        let bit = 1u32 << (8 - row * 3 - column);
                        let checkbox =
                            Checkbox::new(("mode", bit as usize), (mode & bit != 0).into())
                                .label(label)
                                .disabled(!can_chmod)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(mode) =
                                        this.form.as_mut().and_then(|form| form.mode.as_mut())
                                    {
                                        *mode ^= bit;
                                    }
                                    cx.notify();
                                }));
                        permissions = permissions.child(checkbox);
                    }
                    body = body.child(permissions);
                }
            }
        }
        let changed = !pane.ready() || form.generation != pane.generation;
        let mut buttons = h_flex().gap_1().child(
            Button::new("cancel", t("Cancel"))
                .on_click(cx.listener(|this, _, window, cx| this.dismiss(window, cx))),
        );
        if !property || can_chmod {
            let label = if property {
                t("Apply permissions")
            } else {
                form.operation.title()
            };
            buttons = buttons.child(
                Button::new("apply", label)
                    .style(ButtonStyle::Filled)
                    .disabled(!enabled || changed)
                    .color(if form.operation == Operation::Delete {
                        Color::Error
                    } else {
                        Color::Accent
                    })
                    .on_click(cx.listener(|this, _, window, cx| this.apply(window, cx))),
            );
        }
        if form.operation == Operation::Delete {
            let warning = t(
                "Files and empty folders will be removed without using the Trash. This cannot be undone.",
            );
            body = body.child(
                Label::new(warning)
                    .size(LabelSize::Small)
                    .color(Color::Warning),
            );
        }
        if changed {
            body = body.child(
                caption(t("The folder changed. Review the selection again.")).color(Color::Warning),
            );
        }
        body.when_some(form.error.clone(), |column, error| {
            column.child(Label::new(error).color(Color::Error).size(LabelSize::Small))
        })
        .child(buttons)
    }

    pub(super) fn dismiss(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.form.take().is_none() && self.search.take().is_none() {
            let side = self.active;
            let pane = self.pane_mut(side);
            if pane.editing {
                pane.editing = false;
            } else if pane.filtering {
                pane.reset_filter(window, cx);
            } else if self.single {
                self.single = false;
            }
        }
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(input) = self
            .search
            .as_ref()
            .map(|search| &search.query)
            .or_else(|| self.form.as_ref().and_then(|form| form.input.as_ref()))
            .or_else(|| {
                Side::ALL
                    .iter()
                    .map(|side| &self.pane(*side).address)
                    .find(|editor| editor.focus_handle(cx).is_focused(window))
            })
            && input.update(cx, |editor, cx| {
                editor.marked_text_range(window, cx).is_some()
            })
        {
            return;
        }
        if self.search.is_some() {
            self.run_search(cx);
            return;
        }
        if let Some(form) = &self.form {
            if form.input.is_some() {
                self.apply(window, cx);
            }
        } else if let Some(side) = Side::ALL
            .into_iter()
            .find(|side| self.pane(*side).address.focus_handle(cx).is_focused(window))
        {
            self.submit_address(side, window, cx);
        } else if self.focus.is_focused(window) {
            self.perform(self.active, Action::Open, window, cx);
        } else {
            window.focus(&self.focus, cx);
        }
    }

    fn key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let modifiers = event.keystroke.modifiers;
        let side = self.active;
        let key = event.keystroke.key.as_str();
        if key == "escape" {
            self.dismiss(window, cx);
        } else if !self.focus.is_focused(window) || self.form.is_some() || self.search.is_some() {
            return;
        } else if modifiers.alt && matches!(key, "left" | "right") {
            self.history(side, key == "left", cx);
        } else if modifiers.secondary(cx) {
            match key {
                "a" => self.pane_mut(side).listing.select_all(),
                "c" => self.perform(side, Action::CopyPath, window, cx),
                "f" => self.filter(side, window, cx),
                "l" => self.start_address(side, window, cx),
                _ => return,
            }
        } else {
            match key {
                "home" | "end" => {
                    let pane = self.pane_mut(side);
                    let last = pane.listing.rows.len().saturating_sub(1);
                    let index = if key == "home" { 0 } else { last };
                    pane.listing.select(index, false, modifiers.shift);
                    pane.scroll.scroll_to_item(index, ScrollStrategy::Nearest);
                }
                "up" | "down" => {
                    let pane = self.pane_mut(side);
                    let listing = &mut pane.listing;
                    let index = listing
                        .cursor
                        .as_deref()
                        .and_then(|path| listing.index_of(path))
                        .map(|index| {
                            if key == "up" {
                                index.saturating_sub(1)
                            } else {
                                (index + 1).min(listing.rows.len().saturating_sub(1))
                            }
                        })
                        .unwrap_or_default();
                    listing.select(index, false, modifiers.shift);
                    pane.scroll.scroll_to_item(index, ScrollStrategy::Nearest);
                }
                "enter" => self.confirm(window, cx),
                "backspace" => {
                    if let Some(parent) = self.pane(side).folder.parent() {
                        self.navigate(side, parent.to_owned(), cx);
                    }
                }
                "f2" if self.pane(side).listing.selection.len() == 1 => {
                    self.form(side, Operation::Rename, window, cx)
                }
                "f5" => self.refresh(side, false, cx),
                "delete" if !self.pane(side).listing.selection.is_empty() => {
                    self.form(side, Operation::Delete, window, cx)
                }
                "tab" => self.active = side.other(),
                _ => return,
            }
        }
        cx.stop_propagation();
        cx.notify();
    }
}

impl Render for FileBrowser {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.weak_entity();
        let width = self.width;
        v_flex()
            .relative()
            .size_full()
            .overflow_hidden()
            .track_focus(&self.focus)
            .key_context("ServerFiles")
            .bg(cx.theme().colors().editor_background)
            .on_key_down(cx.listener(Self::key))
            .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| this.confirm(window, cx)))
            .on_action(cx.listener(|this, _: &menu::Cancel, window, cx| this.dismiss(window, cx)))
            .child(
                canvas(
                    move |bounds, window, cx| {
                        let next = Layout::for_width(bounds.size.width);
                        if bounds.size.width != width {
                            window.defer(cx, move |_, cx| {
                                view.update(cx, |this, cx| {
                                    this.layout = next;
                                    this.width = bounds.size.width;
                                    cx.notify();
                                })
                                .log_err();
                            });
                        }
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .w_full()
                .h_0(),
            )
            .when_else(
                self.form.is_some() || self.search.is_some(),
                |column| {
                    column
                        .children(self.form.as_ref().map(|form| self.form_view(form, cx)))
                        .children(
                            self.search
                                .as_ref()
                                .map(|search| self.search_view(search, cx)),
                        )
                },
                |column| {
                    column
                        .when(self.compact(), |column| {
                            column.child(h_flex().w_full().px_1().py_1().gap_1().children(
                                self.visual_order().map(|side| {
                                    div().flex_1().min_w_0().overflow_hidden().child(
                                        Button::new(
                                            ("side", side.key()),
                                            machine(&self.pane(side).endpoint),
                                        )
                                        .truncate(true)
                                        .toggle_state(self.active == side)
                                        .on_click(
                                            cx.listener(move |this, _, window, cx| {
                                                this.active = side;
                                                window.focus(&this.focus, cx);
                                                cx.notify();
                                            }),
                                        ),
                                    )
                                }),
                            ))
                        })
                        .child(self.panes(cx))
                },
            )
            .when(self.working || self.pair_job.is_some(), |column| {
                column.child(div().px_2().child(caption(if self.working {
                    t("Applying changes…")
                } else {
                    t("Working…")
                })))
            })
            .when_some(self.notice.clone(), |column, (notice, color)| {
                column.child(
                    h_flex()
                        .w_full()
                        .px_2()
                        .gap_1()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(Label::new(notice).size(LabelSize::Small).color(color)),
                        )
                        .child(
                            tool(Side::Left, "dismiss", IconName::Close, t("Dismiss")).on_click(
                                cx.listener(|this, _, _, cx| {
                                    this.notice = None;
                                    cx.notify();
                                }),
                            ),
                        ),
                )
            })
            .child(self.queue.read(cx).render_bar(cx.entity_id(), window, cx))
    }
}
