use super::automation::{Range, configure};
use super::*;
use gpui::DismissEvent;
use workspace::ModalView;

struct Permissions {
    panel: WeakEntity<ServerPanel>,
    host: Host,
    target: Target,
    alias: Entity<Editor>,
    service: Entity<Editor>,
    root: Entity<Editor>,
    logs: Entity<Editor>,
    minutes: Entity<Editor>,
    downloads: Entity<Editor>,
    days: Entity<Editor>,
    error: Option<String>,
}
impl ModalView for Permissions {}
impl EventEmitter<DismissEvent> for Permissions {}
impl Focusable for Permissions {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.alias.focus_handle(cx)
    }
}

pub(super) fn show(
    panel: WeakEntity<ServerPanel>,
    target: Target,
    host: Host,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(owner) = panel
        .upgrade()
        .and_then(|panel| panel.read(cx).workspace.upgrade())
    else {
        return;
    };
    let current = panel
        .upgrade()
        .and_then(|panel| panel.read(cx).diagnostic_range(&target, host.id, cx));
    owner.update(cx, |owner, cx| {
        owner.toggle_modal(window, cx, |window, cx| {
            let directory = current
                .as_ref()
                .and_then(|scope| scope.root.as_deref())
                .unwrap_or(&host.directory);
            let logs = current
                .as_ref()
                .map(|scope| {
                    scope
                        .logs
                        .iter()
                        .map(|path| path.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            Permissions {
                panel,
                target,
                alias: connection::field(
                    current
                        .as_ref()
                        .and_then(|scope| scope.alias.as_deref())
                        .unwrap_or_default(),
                    &host.name,
                    window,
                    cx,
                ),
                service: connection::field(
                    current
                        .as_ref()
                        .and_then(|scope| scope.service.as_deref())
                        .unwrap_or_default(),
                    "knowledge",
                    window,
                    cx,
                ),
                root: connection::field(directory, "/var/log", window, cx),
                logs: connection::field(&logs, "knowledge.log, nginx/error.log", window, cx),
                minutes: connection::field(
                    &current
                        .as_ref()
                        .map_or(15, |scope| scope.minutes)
                        .to_string(),
                    "1–120",
                    window,
                    cx,
                ),
                downloads: connection::field(
                    current
                        .as_ref()
                        .and_then(|scope| scope.downloads.as_deref())
                        .unwrap_or_default(),
                    t("Ask every time"),
                    window,
                    cx,
                ),
                days: connection::field("30", "1–90", window, cx),
                host,
                error: None,
            }
        })
    });
}

impl Permissions {
    fn read(&self, cx: &App) -> Result<(Range, u64)> {
        let read = |editor: &Entity<Editor>| editor.read(cx).text(cx).trim().to_owned();
        let mut host = self.host.clone();
        host.directory = read(&self.root);
        ensure!(host.directory != "/", "Choose a narrower directory.");
        let service = read(&self.service);
        let mut range = Range::new(
            &host,
            (!service.is_empty()).then_some(service.as_str()),
            read(&self.minutes).parse()?,
        )?;
        let alias = read(&self.alias);
        if !alias.is_empty() {
            ensure!(
                server_core::host::valid_label(&alias, 96)
                    && resources::safe(&alias)
                    && !policy::contains_credential(&alias),
                "invalid_arguments"
            );
            range.alias = Some(alias);
        }
        let logs = read(&self.logs);
        if !logs.is_empty() {
            range.logs = logs
                .split(',')
                .map(|item| range.path(item.trim()))
                .collect::<Result<_>>()?;
            ensure!(range.logs.len() <= 4, "Choose up to four logs.");
        } else {
            range.logs.clear();
        }
        let folder = read(&self.downloads);
        if !folder.is_empty() {
            super::artifacts::log_destination(&format!("{folder}/test.log"))?;
            range.downloads = Some(folder);
        }
        let days = read(&self.days).parse::<u64>()?;
        ensure!((1..=90).contains(&days), "invalid_arguments");
        Ok((range, days))
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Ok((scope, days)) = self.read(cx) else {
            self.error=Some(t("Check the service, log paths and limits. Use a project subfolder for downloads.").into());
            cx.notify();
            return;
        };
        let panel = self.panel.clone();
        let target = self.target.clone();
        let host = self.host.clone();
        let handle = window.window_handle();
        cx.emit(DismissEvent);
        cx.spawn(async move |_, cx| {
            if let Err(error) =
                configure(panel.clone(), host, target, scope, days, false, handle, cx).await
            {
                panel
                    .update(cx, |panel, cx| panel.failed(&error.to_string(), cx))
                    .log_err();
            }
        })
        .detach();
    }
}
impl Render for Permissions {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let host = &self.host;
        let location = self
            .panel
            .upgrade()
            .map(|panel| panel.read(cx).initial_local(cx).display().to_string())
            .unwrap_or_default();
        v_flex().elevation_3(cx).p_4().gap_2().w(px(560.).min(window.viewport_size().width*0.92))
            .max_h(window.viewport_size().height*0.92).id("ssh-permissions").overflow_y_scroll()
            .on_action(cx.listener(|_,_:&menu::Cancel,_,cx|cx.emit(DismissEvent)))
            .child(h_flex().gap_2().child(Icon::new(IconName::Server)).child(Label::new(t("Project diagnostics")).weight(gpui::FontWeight::SEMIBOLD)))
            .child(Label::new(format!("{} · {} · {}",host.name,host.target(),if host.production {t("Production")} else {t("Non-production")})).color(if host.production {Color::Warning}else{Color::Default}))
            .child(Label::new(format!("{} · {}",self.target.recipient(),location)).size(LabelSize::Small).color(Color::Muted))
            .children([(t("Project alias"),&self.alias),(t("Service or container"),&self.service),(t("Read-only directory"),&self.root),(t("Log files (comma separated)"),&self.logs),
                (t("Log window (minutes)"),&self.minutes),(t("Redacted logs · project folder"),&self.downloads),(t("Expires in days"),&self.days)]
                .into_iter().map(|(label,editor)|h_flex().gap_2().child(div().w(px(192.)).child(Label::new(label).size(LabelSize::Small))).child(connection::input(editor,cx))))
            .child(div().text_sm().child(t("Allow this Agent to connect and receive system diagnostics and selected logs in future conversations. Commands and changes still require review.")))
            .when_some(self.error.clone(),|view,message|view.child(Label::new(message).color(Color::Error)))
            .child(h_flex().justify_end().gap_2().child(Button::new("cancel-diagnostics",t("Cancel")).on_click(cx.listener(|_,_,_,cx|cx.emit(DismissEvent))))
                .child(Button::new("allow-diagnostics",t("Verify and authorize")).style(ButtonStyle::Tinted(TintColor::Accent)).on_click(cx.listener(|this,_,window,cx|this.submit(window,cx)))))
    }
}

struct VerifiedHosts {
    panel: WeakEntity<ServerPanel>,
    target: Target,
    choices: Vec<Host>,
    selected: std::collections::HashSet<Uuid>,
    focus: FocusHandle,
}

impl ModalView for VerifiedHosts {}
impl EventEmitter<DismissEvent> for VerifiedHosts {}
impl Focusable for VerifiedHosts {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

pub(crate) fn show_verified(panel: Entity<ServerPanel>, window: &mut Window, cx: &mut App) {
    let state = panel.read(cx);
    let Ok(target) = state.selected_target(cx) else {
        return;
    };
    let Some(owner) = state.workspace.upgrade() else {
        return;
    };
    let mut choices = state
        .registry
        .read(cx)
        .catalog
        .hosts
        .iter()
        .map(|host| state.registry.read(cx).catalog.resolved(host))
        .filter(|host| {
            !host.name.is_empty()
                && !host.user.is_empty()
                && host.auth != Auth::Alias
                && state.can_bind_connected(host)
                && state.diagnostic_range(&target, host.id, cx).is_none()
        })
        .collect::<Vec<_>>();
    choices.sort_by(|left, right| {
        (left.production, &left.group, &left.name).cmp(&(
            right.production,
            &right.group,
            &right.name,
        ))
    });
    owner.update(cx, |owner, cx| {
        owner.toggle_modal(window, cx, |_, cx| VerifiedHosts {
            panel: panel.downgrade(),
            target,
            choices,
            selected: Default::default(),
            focus: cx.focus_handle(),
        })
    });
}

impl VerifiedHosts {
    fn submit(&self, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected.is_empty() {
            return;
        }
        let panel = self.panel.clone();
        let selected = self
            .choices
            .iter()
            .filter(|host| self.selected.contains(&host.id))
            .cloned()
            .collect::<Vec<_>>();
        let target = self.target.clone();
        let handle = window.window_handle();
        cx.emit(DismissEvent);
        cx.spawn(async move |_, cx| {
            for profile in selected {
                let scope = Range::system();
                if let Err(error) = configure(
                    panel.clone(),
                    profile.clone(),
                    target.clone(),
                    scope,
                    30,
                    true,
                    handle,
                    cx,
                )
                .await
                {
                    panel
                        .update(cx, |state, cx| {
                            state.failed(&format!("{} · {}", profile.name, error), cx)
                        })
                        .log_err();
                    break;
                }
            }
        })
        .detach();
    }
}

impl Render for VerifiedHosts {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut rows = v_flex()
            .id("verified-rows")
            .max_h(window.viewport_size().height * 0.5)
            .overflow_y_scroll();
        let mut production = false;
        for (index, host) in self.choices.iter().enumerate() {
            let id = host.id;
            if host.production && !production {
                rows = rows.child(Label::new(t("Production")).color(Color::Warning));
                production = true;
            }
            let checked = self.selected.contains(&id);
            rows = rows.child(
                h_flex()
                    .gap_2()
                    .h_8()
                    .child(
                        ui::Checkbox::new(("bind", index), checked.into())
                            .fill()
                            .tooltip(Tooltip::text(host.name.clone()))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if checked {
                                    this.selected.remove(&id);
                                } else {
                                    this.selected.insert(id);
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        Label::new(format!(
                            "{} · {} · {}",
                            groups::label(&host.group),
                            host.name,
                            host.target()
                        ))
                        .color(if production {
                            Color::Warning
                        } else {
                            Color::Default
                        })
                        .truncate(),
                    ),
            );
        }
        v_flex()
            .elevation_3(cx)
            .w(px(560.).min(window.viewport_size().width * 0.92))
            .p_4()
            .gap_2()
            .track_focus(&self.focus)
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| cx.emit(DismissEvent)))
            .child(Label::new(t("Verified servers")).weight(gpui::FontWeight::SEMIBOLD))
            .child(Label::new(format!(
                "{} · {}",
                self.target.recipient(),
                t("System diagnostics only")
            )))
            .child(Label::new(t("Auto-diagnose this project for 30 days")).color(Color::Muted))
            .child(
                Label::new(t(
                    "Check connected servers only. No connections will be opened.",
                ))
                .size(LabelSize::Small),
            )
            .when(self.choices.is_empty(), |view| {
                view.child(Label::new(t("No matching items")).color(Color::Muted))
            })
            .child(rows)
            .child(
                h_flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("cancel", t("Cancel"))
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                    )
                    .child(
                        Button::new(
                            "approve",
                            format!(
                                "{} ({})",
                                t("Authorize selected servers"),
                                self.selected.len()
                            ),
                        )
                        .disabled(self.selected.is_empty())
                        .style(ButtonStyle::Tinted(TintColor::Accent))
                        .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
                    ),
            )
    }
}
