use super::*;
use gpui::DismissEvent;
use ui::{ContextMenu, PopoverMenu};
use workspace::ModalView;

pub(super) fn label(group: &str) -> String {
    if group.is_empty() {
        t("Default group").into()
    } else {
        group.into()
    }
}

struct GroupForm {
    panel: WeakEntity<ServerPanel>,
    old: Option<String>,
    name: Entity<Editor>,
    via: Entity<Editor>,
    error: Option<String>,
}
impl ModalView for GroupForm {}
impl EventEmitter<DismissEvent> for GroupForm {}
impl Focusable for GroupForm {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.name.focus_handle(cx)
    }
}
pub(super) fn show(
    panel: Entity<ServerPanel>,
    old: Option<String>,
    window: &mut Window,
    cx: &mut App,
) {
    window.defer(cx, move |window, cx| {
        let state = panel.read(cx);
        let owner = state.workspace.clone();
        let route = old
            .as_ref()
            .and_then(|name| state.registry.read(cx).catalog.routes.get(name))
            .cloned()
            .unwrap_or_default();
        owner
            .update(cx, |workspace, cx| {
                workspace.toggle_modal(window, cx, |window, cx| GroupForm {
                    panel: panel.downgrade(),
                    name: connection::field(
                        old.as_deref().unwrap_or_default(),
                        t("Group name"),
                        window,
                        cx,
                    ),
                    via: connection::field(&route, t("Optional jump chain or proxy"), window, cx),
                    old,
                    error: None,
                })
            })
            .log_err();
    });
}

impl GroupForm {
    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if connection::composing(&self.name, cx) || connection::composing(&self.via, cx) {
            return;
        }
        let Some(panel) = self.panel.upgrade() else {
            return;
        };
        let name = self.name.read(cx).text(cx).trim().to_owned();
        let via = self.via.read(cx).text(cx).trim().to_owned();
        let registry = panel.read(cx).registry.clone();
        let original = &registry.read(cx).catalog;
        let mut updated = original.clone();
        if let Err(error) = updated
            .edit_group(self.old.as_deref(), &name, &via)
            .and_then(|_| updated.validate())
            .and_then(|_| {
                updated
                    .hosts
                    .iter()
                    .filter(|host| host.group == name)
                    .try_for_each(|host| connection::validate_jumps(&updated.resolved(host)))
            })
        {
            self.error = Some(t(&error.to_string()).to_owned());
            cx.notify();
            return;
        }
        let affected = original
            .hosts
            .iter()
            .zip(&updated.hosts)
            .filter(|(before, after)| before.revision != after.revision)
            .count();
        let generation = registry.read(cx).generation;
        let answer = (affected > 0).then(|| {
            let route = if via.is_empty() { t("Direct") } else { &via };
            let warning =
                t("Affected servers will disconnect and their saved passwords will be removed.");
            window.prompt(
                PromptLevel::Warning,
                t("Change the inherited route?"),
                Some(&format!("{name} · {affected}\n{route}\n{warning}")),
                &[t("Cancel"), t("Continue")],
                cx,
            )
        });
        cx.spawn(async move |this, cx| {
            if let Some(answer) = answer
                && answer.await != Ok(1)
            {
                return;
            }
            let result = registry.update(cx, |registry, cx| {
                ensure!(
                    registry.generation == generation,
                    "Server list changed. Try again."
                );
                registry.change(|catalog| *catalog = updated, cx)
            });
            this.update(cx, |this, cx| {
                if let Err(error) = result {
                    this.error = Some(t(&error.to_string()).to_owned());
                    cx.notify()
                } else {
                    panel.update(cx, |panel, cx| {
                        panel.recent = false;
                        panel.interface.favorites = false;
                        panel.connected_only = false;
                        panel.folded.remove(&name);
                        panel.folded_results.remove(&name);
                        cx.notify();
                    });
                    cx.emit(DismissEvent)
                }
            })
            .log_err();
        })
        .detach()
    }
}
impl Render for GroupForm {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .w(px(430.).min(window.viewport_size().width * 0.92))
            .elevation_3(cx)
            .p_4()
            .gap_2()
            .key_context("ServerGroup")
            .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| this.save(window, cx)))
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| cx.emit(DismissEvent)))
            .child(
                h_flex()
                    .mb_1()
                    .gap_2()
                    .child(Icon::new(IconName::Folder).color(Color::Accent))
                    .child(
                        Label::new(if self.old.is_some() {
                            t("Edit group")
                        } else {
                            t("New group")
                        })
                        .weight(gpui::FontWeight::SEMIBOLD),
                    ),
            )
            .child(
                Label::new(t("Group name"))
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .child(h_flex().child(connection::input(&self.name, cx)))
            .child(
                Label::new(t("Group route"))
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .child(h_flex().child(connection::input(&self.via, cx)))
            .when_some(self.error.as_ref(), |view, e| {
                view.child(Label::new(e.clone()).color(Color::Error))
            })
            .child(
                h_flex()
                    .mt_2()
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new("cancel-group", t("Cancel"))
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                    )
                    .child(
                        Button::new("save-group", t("Save"))
                            .style(ButtonStyle::Tinted(TintColor::Accent))
                            .on_click(cx.listener(|this, _, window, cx| this.save(window, cx))),
                    ),
            )
    }
}

pub(super) fn picker(
    panel: &WeakEntity<ServerPanel>,
    editor: &Entity<Editor>,
    cx: &App,
) -> impl IntoElement + use<> {
    let names = panel
        .upgrade()
        .map(|p| p.read(cx).registry.read(cx).catalog.group_names())
        .unwrap_or_default();
    let editor = editor.clone();
    let name = label(editor.read(cx).text(cx).trim());
    PopoverMenu::new("host-group-picker")
        .trigger_with_tooltip(
            Button::new("host-group", name.clone())
                .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall))
                .truncate(true),
            Tooltip::text(name),
        )
        .menu(move |window, cx| {
            let target = editor.clone();
            Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                for group in std::iter::once(String::new()).chain(names.iter().cloned()) {
                    let field = target.clone();
                    menu = menu.entry(label(&group), None, move |window, cx| {
                        field.update(cx, |editor, cx| editor.set_text(group.clone(), window, cx));
                    });
                }
                menu
            }))
        })
}

impl ServerPanel {
    pub(super) fn move_to_group(
        &mut self,
        id: Uuid,
        group: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let book = &self.registry.read(cx).catalog;
        let Some(host) = book.hosts.iter().find(|h| h.id == id).cloned() else {
            return;
        };
        if host.group == group {
            return;
        }
        let before = book.resolved(&host);
        let mut updated = host;
        updated.group = group.clone();
        let mut after = book.resolved(&updated);
        if before.via != after.via {
            after.remember = false;
        }
        if let Err(error) = after
            .validate()
            .and_then(|_| connection::validate_jumps(&after))
        {
            self.failed(&error.to_string(), cx);
            return;
        }
        let generation = self.registry.read(cx).generation;
        let question = if before.via != after.via {
            updated.remember = false;
            updated.revision = Uuid::new_v4();
            let detail = format!(
                "{} · {}\n{} → {}\n{}",
                before.target(),
                label(&group),
                route(&before),
                route(&after),
                t("Affected servers will disconnect and their saved passwords will be removed.")
            );
            Some(window.prompt(
                PromptLevel::Warning,
                t("Change the inherited route?"),
                Some(&detail),
                &[t("Cancel"), t("Move")],
                cx,
            ))
        } else {
            None
        };
        cx.spawn(async move |this, cx| {
            if let Some(question) = question
                && question.await != Ok(1)
            {
                return;
            }
            this.update(cx, |panel, cx| {
                if panel.registry.read(cx).generation != generation {
                    panel.failed("Server list changed. Try again.", cx);
                    return;
                }
                panel.folded.remove(&group);
                panel.folded_results.remove(&group);
                panel.recent = false;
                panel.interface.favorites = false;
                panel.connected_only = false;
                panel.change(
                    |book| {
                        if let Some(item) = book.hosts.iter_mut().find(|item| item.id == id) {
                            *item = updated
                        }
                    },
                    cx,
                );
            })
            .log_err();
        })
        .detach();
    }
    pub(super) fn is_folded(&self, name: &str, cx: &App) -> bool {
        if self.search.read(cx).text(cx).trim().is_empty() {
            self.folded.contains(name)
        } else {
            self.folded_results.contains(name)
        }
    }

    fn confirm_remove_group(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        let registry = self.registry.read(cx);
        if name.is_empty() || !registry.catalog.group_names().contains(&name) {
            return;
        }
        let generation = registry.generation;
        let total = registry
            .catalog
            .hosts
            .iter()
            .filter(|host| host.group == name)
            .count();
        let warning = t(
            "Servers move to the default group and keep their routes. No server or file will be deleted.",
        );
        let answer = window.prompt(
            PromptLevel::Warning,
            t("Delete group?"),
            Some(&format!("{name} · {total}\n{warning}")),
            &[t("Cancel"), t("Delete group")],
            cx,
        );
        cx.spawn(async move |this, cx| {
            if answer.await == Ok(1) {
                this.update(cx, |panel, cx| {
                    if panel.registry.read(cx).generation != generation {
                        panel.failed("Server list changed. Try again.", cx);
                        return;
                    }
                    panel.change(|book| book.remove_group(&name), cx);
                })
                .log_err();
            }
        })
        .detach();
    }

    pub(super) fn group_row(&self, name: &str, total: usize, cx: &Context<Self>) -> AnyElement {
        let default = name.is_empty();
        let group_id = format!("server-group-{name}");
        let label = label(name);
        let name = name.to_owned();
        let fold = name.clone();
        let add = name.clone();
        let folded = self.is_folded(&name, cx);
        let folder = file_icons::FileIcons::get_folder_icon(!folded, Path::new(""), cx)
            .map(Icon::from_path)
            .unwrap_or_else(|| {
                Icon::new(if folded {
                    IconName::Folder
                } else {
                    IconName::FolderOpen
                })
                .color(Color::Muted)
            });
        let owner = cx.weak_entity();
        let actions = PopoverMenu::new("server-group-actions")
            .trigger_with_tooltip(
                IconButton::new("group-more", IconName::Ellipsis).icon_size(IconSize::Small),
                Tooltip::text(t("Group actions")),
            )
            .menu(move |window, cx| {
                let panel = owner.upgrade()?;
                let edit = panel.clone();
                let original = name.clone();
                let remove = name.clone();
                Some(ContextMenu::build(window, cx, move |menu, _, _| {
                    menu.entry(t("Edit group"), None, move |window, cx| {
                        show(edit.clone(), Some(original.clone()), window, cx)
                    })
                    .entry(t("Delete group"), None, move |window, cx| {
                        panel.update(cx, |panel, cx| {
                            panel.confirm_remove_group(remove.clone(), window, cx)
                        });
                    })
                }))
            });
        h_flex()
            .id(group_id)
            .group("server-group")
            .w_full()
            .flex_none()
            .h_7()
            .pl_2()
            .pr_1()
            .gap_1()
            .child(
                h_flex()
                    .id("server-group")
                    .cursor_pointer()
                    .min_w_0()
                    .flex_1()
                    .gap_1p5()
                    .hover(|s| s.bg(cx.theme().colors().element_hover))
                    .rounded_sm()
                    .child(
                        Icon::new(if folded {
                            IconName::ChevronRight
                        } else {
                            IconName::ChevronDown
                        })
                        .size(IconSize::XSmall)
                        .color(Color::Muted),
                    )
                    .child(folder.size(IconSize::Small))
                    .child(
                        Label::new(label)
                            .truncate()
                            .size(LabelSize::Small)
                            .weight(gpui::FontWeight::MEDIUM),
                    )
                    .child(
                        Label::new(total.to_string())
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    )
                    .on_click(cx.listener(move |panel, _, _, cx| {
                        let folded = if panel.search.read(cx).text(cx).trim().is_empty() {
                            &mut panel.folded
                        } else {
                            &mut panel.folded_results
                        };
                        if !folded.remove(&fold) {
                            folded.insert(fold.clone());
                        }
                        cx.notify()
                    })),
            )
            .child(
                div()
                    .debug_selector(|| format!("create-server-in-{add}"))
                    .child(
                        IconButton::new("group-create", IconName::Plus)
                            .icon_size(IconSize::Small)
                            .tooltip(Tooltip::text(t("New server in this group")))
                            .aria_label(t("New server in this group"))
                            .on_click(cx.listener(move |panel, _, window, cx| {
                                panel.folded.remove(&add);
                                panel.folded_results.remove(&add);
                                connection::in_group(cx.entity(), add.clone(), window, cx);
                            })),
                    ),
            )
            .when(!default, |row| row.child(actions))
            .when(default, |row| {
                row.child(
                    div().invisible().child(
                        IconButton::new("default-group-spacer", IconName::Ellipsis)
                            .icon_size(IconSize::Small),
                    ),
                )
            })
            .into_any_element()
    }
}
fn route(host: &Host) -> &str {
    if host.via.is_empty() {
        t("Direct")
    } else {
        &host.via
    }
}
