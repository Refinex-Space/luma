use std::sync::Arc;

use collections::HashMap;
use context_server::ContextServerId;
use editor::Editor;
use extension_host::{ExtensionStatus, ExtensionStore};
use gpui::{
    Action as _, Entity, Focusable as _, ScrollHandle, WeakEntity, WindowHandle, prelude::*,
};
use project::context_server_store::{
    ContextServerConfiguration, ContextServerStatus, ContextServerStore,
    registry::ContextServerDescriptorRegistry,
};
use project::project_settings::ContextServerSettings;
use settings::{ContextServerCommand, ContextServerSettingsContent, OAuthClientSettings};
use ui::{
    ContextMenu, ContextMenuEntry, Divider, PopoverMenu, Switch, ToggleState, Tooltip, prelude::*,
};
use util::ResultExt as _;
use workspace::MultiWorkspace;

use zed_actions::ExtensionCategoryFilter;

use super::agent_catalog::{self as catalog, CatalogQuery, Filter};
use crate::{PROJECT, SettingField, SettingItem, SettingsPageItem, SettingsWindow, USER};

pub(crate) fn render_mcp_servers_page(
    settings_window: &SettingsWindow,
    scroll_handle: &ScrollHandle,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let server_list = match get_context_server_store(settings_window, cx) {
        Some(store) => render_server_list(settings_window, &store, cx),
        None => catalog::empty(
            IconName::AgentMcp,
            ui::t("No active project found. Open a workspace to manage MCP servers."),
            cx,
        )
        .into_any_element(),
    };
    let timeout_setting = render_context_server_timeout(settings_window, window, cx);
    v_flex()
        .id("mcp-servers-page")
        .track_scroll(scroll_handle)
        .size_full()
        .min_w_0()
        .pb_16()
        .overflow_y_scroll()
        .child(
            v_flex()
                .w_full()
                .min_w_0()
                .px_8()
                .gap_4()
                .child(server_list)
                .child(Divider::horizontal().color(ui::DividerColor::BorderFaded)),
        )
        .child(timeout_setting)
        .into_any_element()
}

fn render_context_server_timeout(
    settings_window: &SettingsWindow,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let item = SettingsPageItem::SettingItem(SettingItem {
        title: "MCP Server Timeout",
        description: "Default timeout in seconds for MCP server tool calls.",
        field: Box::new(SettingField {
            organization_override: None,
            json_path: Some("context_server_timeout"),
            pick: |settings_content| settings_content.project.context_server_timeout.as_ref(),
            write: |settings_content, value, _| {
                settings_content.project.context_server_timeout = value;
            },
        }),
        metadata: None,
        files: USER | PROJECT,
    });

    item.render(settings_window, 0, false, false, window, cx)
}

fn get_context_server_store(
    settings_window: &SettingsWindow,
    cx: &App,
) -> Option<Entity<ContextServerStore>> {
    let project = settings_window.active_project(cx)?;
    Some(project.read(cx).context_server_store())
}

fn render_server_list(
    settings_window: &SettingsWindow,
    store: &Entity<ContextServerStore>,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let query = settings_window.catalog_query(cx);
    let original_window = settings_window.original_window;
    let mut custom = Vec::new();
    let mut plugins = Vec::new();
    let registry = ContextServerDescriptorRegistry::default_global(cx);
    let servers = store.read(cx);
    for id in servers.server_ids() {
        let row = ServerRow::new(id, servers, cx);
        if !row.matches(&query) {
            continue;
        }
        let rows = if row.provided_by_extension {
            &mut plugins
        } else {
            &mut custom
        };
        rows.push(render_context_server(
            row,
            store,
            registry.read(cx),
            original_window,
            cx,
        ));
    }
    let list = v_flex().w_full().min_w_0().gap_4().child(
        h_flex()
            .min_w_0()
            .gap_2()
            .justify_between()
            .flex_wrap()
            .child(
                Label::new(ui::t(
                    "Manage servers connected directly or via extensions.",
                ))
                .size(LabelSize::Small)
                .color(Color::Muted),
            )
            .child(
                Button::new("browse-mcp-plugins", ui::t("Install from Extensions"))
                    .size(ButtonSize::Medium)
                    .tab_index(0_isize)
                    .label_size(LabelSize::Small)
                    .start_icon(Icon::new(IconName::AgentPlugin).color(Color::Muted))
                    .end_icon(
                        Icon::new(IconName::ArrowUpRight)
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    )
                    .on_click(move |_, _, cx| open_extensions(original_window, None, cx)),
            ),
    );
    if servers.server_ids().is_empty() {
        return list
            .child(catalog::empty(
                IconName::AgentMcp,
                ui::t("No MCP servers added yet. Click \"Add Server\" to get started."),
                cx,
            ))
            .into_any_element();
    }
    if custom.is_empty() && plugins.is_empty() {
        return list
            .child(catalog::no_matches(ui::t("No matching servers"), cx))
            .into_any_element();
    }
    list.when(!custom.is_empty(), |this| {
        this.child(catalog::group(ui::t("Custom"), custom, cx))
    })
    .when(!plugins.is_empty(), |this| {
        this.child(catalog::group(ui::t("MCP Plugins"), plugins, cx))
    })
    .into_any_element()
}

struct ServerRow {
    id: ContextServerId,
    display_name: SharedString,
    enabled: bool,
    provided_by_extension: bool,
    extension: Option<(Arc<str>, Arc<extension::ExtensionManifest>)>,
    transport: &'static str,
    status: Option<ContextServerStatus>,
    validation_error: Option<SharedString>,
}

impl ServerRow {
    fn new(id: &ContextServerId, store: &ContextServerStore, cx: &App) -> Self {
        // Disabled servers may have no runtime configuration. Only the stored settings
        // can reliably distinguish a custom transport from an extension in that case.
        let provided_by_extension = store.is_extension_provided(id, cx);
        let settings = store.settings_for_server(id);
        let extension = provided_by_extension
            .then(|| resolve_extension_for_context_server(id, cx))
            .flatten();
        let display_name = extension
            .as_ref()
            .map(|(_, manifest)| {
                let name = manifest.name.as_str();
                let stripped = name
                    .strip_suffix(" MCP Server")
                    .or_else(|| name.strip_suffix(" MCP"))
                    .or_else(|| name.strip_suffix(" Context Server"))
                    .unwrap_or(name);
                SharedString::from(stripped.to_string())
            })
            .unwrap_or_else(|| SharedString::from(id.0.to_string()));
        let transport = match settings {
            Some(ContextServerSettings::Http { .. }) => "HTTP",
            Some(ContextServerSettings::Stdio { remote: true, .. })
                if store.is_remote_project() =>
            {
                ui::t("Remote stdio")
            }
            Some(ContextServerSettings::Stdio { .. }) => "stdio",
            _ if provided_by_extension => ui::t("MCP Plugins"),
            _ => ui::t("Custom"),
        };
        Self {
            id: id.clone(),
            display_name,
            enabled: store.is_server_enabled(id, cx),
            provided_by_extension,
            extension,
            transport,
            status: store.status_for_server(id),
            validation_error: settings_validation_error(settings),
        }
    }

    fn needs_attention(&self) -> bool {
        self.validation_error.is_some()
            || matches!(
                self.status,
                Some(
                    ContextServerStatus::Error(_)
                        | ContextServerStatus::AuthRequired
                        | ContextServerStatus::ClientSecretRequired { .. }
                )
            )
    }

    fn status_label(&self) -> (&'static str, Color) {
        if !self.enabled {
            return (ui::t("Disabled"), Color::Muted);
        }
        if self.validation_error.is_some() {
            return (ui::t("Error"), Color::Error);
        }
        match &self.status {
            Some(ContextServerStatus::Starting) => (ui::t("Starting"), Color::Accent),
            Some(ContextServerStatus::Running) => (ui::t("Running"), Color::Success),
            Some(ContextServerStatus::Stopped) => (ui::t("Stopped"), Color::Muted),
            Some(ContextServerStatus::Error(_)) => (ui::t("Error"), Color::Error),
            Some(ContextServerStatus::AuthRequired) => {
                (ui::t("Authentication Required"), Color::Warning)
            }
            Some(ContextServerStatus::ClientSecretRequired { .. }) => {
                (ui::t("Client secret required"), Color::Warning)
            }
            Some(ContextServerStatus::Authenticating) => (ui::t("Authenticating…"), Color::Accent),
            None => (ui::t("Enabled"), Color::Muted),
        }
    }

    fn matches(&self, query: &CatalogQuery) -> bool {
        let enabled = if self.enabled {
            Filter::Enabled
        } else {
            Filter::Disabled
        };
        (query.includes(enabled)
            || (query.filter == Filter::NeedsAttention && self.needs_attention()))
            && query.matches(&[
                &self.display_name,
                &self.id.0,
                self.transport,
                self.status_label().0,
                enabled.label(),
            ])
    }
}

fn can_remove_server(
    provided_by_extension: bool,
    extension: Option<&extension::ExtensionManifest>,
    protected: bool,
) -> bool {
    if provided_by_extension {
        extension.is_some_and(extension_only_provides_context_server)
    } else {
        !protected
    }
}

fn render_context_server(
    row: ServerRow,
    store: &Entity<ContextServerStore>,
    registry: &ContextServerDescriptorRegistry,
    original_window: Option<WindowHandle<MultiWorkspace>>,
    cx: &Context<SettingsWindow>,
) -> AnyElement {
    let id = &row.id;
    let servers = store.read(cx);
    let should_show_logout = servers.configuration_for_server(id).is_some_and(|config| {
        matches!(config.as_ref(), ContextServerConfiguration::Http { .. })
            && !config.has_static_auth_header()
    });
    let is_transitioning = matches!(
        row.status,
        Some(ContextServerStatus::Starting | ContextServerStatus::Authenticating)
    );
    let (status, status_color) = row.status_label();
    let icon = if row.provided_by_extension {
        IconName::AgentPlugin
    } else {
        IconName::AgentMcp
    };
    let color = if row.enabled {
        Color::Accent
    } else {
        Color::Muted
    };
    let can_remove = can_remove_server(
        row.provided_by_extension,
        row.extension
            .as_ref()
            .map(|(_, manifest)| manifest.as_ref()),
        !row.provided_by_extension && has_server_provider(id, registry, cx),
    );
    let actions = h_flex()
        .gap_1()
        .flex_none()
        .when(!row.provided_by_extension, |this| {
            this.child(render_configure_button(
                id,
                cx.entity().downgrade(),
                servers.settings_for_server(id).cloned(),
            ))
        })
        .when(row.provided_by_extension, |this| {
            let extension_id = row.extension.as_ref().map(|(id, _)| id.to_string());
            this.child(
                IconButton::new(format!("mcp-plugin-{}", id.0), IconName::ArrowUpRight)
                    .size(ButtonSize::Medium)
                    .tab_index(0_isize)
                    .icon_color(Color::Muted)
                    .aria_label(format!(
                        "{} {}",
                        ui::t("Manage Extension"),
                        row.display_name
                    ))
                    .tooltip(Tooltip::text(ui::t("Manage Extension")))
                    .on_click(move |_, _, cx| {
                        open_extensions(original_window, extension_id.clone(), cx)
                    }),
            )
        })
        .when(can_remove, |this| {
            this.child(render_uninstall_button(id, row.extension))
        })
        .child(render_toggle_switch(
            id,
            store,
            row.enabled,
            is_transitioning,
        ));

    let details = match row.validation_error {
        Some(error) => Some(render_form_error(error).into_any_element()),
        None => row
            .status
            .as_ref()
            .and_then(|status| render_status_details(status, id, store, should_show_logout)),
    };
    let subtitle = h_flex()
        .min_w_0()
        .gap_2()
        .flex_wrap()
        .child(catalog::badge(status, status_color, cx))
        .child(
            Label::new(if row.provided_by_extension {
                SharedString::from(id.0.to_string())
            } else {
                row.transport.into()
            })
            .size(LabelSize::Small)
            .color(Color::Muted)
            .truncate(),
        );
    v_flex()
        .id(format!("mcp-server-{}", id.0))
        .debug_selector(|| format!("server-{}", id.0))
        .w_full()
        .min_w_0()
        .child(catalog::row(
            "server-summary",
            catalog::icon_tile(Icon::new(icon), color, cx),
            row.display_name,
            subtitle,
            actions,
            cx,
        ))
        .when_some(details, |this, details| {
            this.child(div().min_w_0().px_2().pb_2().child(details))
        })
        .into_any_element()
}

fn render_configure_button(
    context_server_id: &ContextServerId,
    settings_window: WeakEntity<SettingsWindow>,
    server_settings: Option<ContextServerSettings>,
) -> impl IntoElement {
    let context_server_id = context_server_id.clone();

    IconButton::new(
        format!("mcp-configure-btn-{}", context_server_id.0),
        IconName::Settings,
    )
    .icon_size(IconSize::Medium)
    .size(ButtonSize::Medium)
    .icon_color(Color::Muted)
    .aria_label(format!(
        "{} {}",
        ui::t("Configure MCP Server"),
        context_server_id.0
    ))
    .tab_index(0isize)
    .tooltip(Tooltip::text(ui::t("Configure MCP Server")))
    .on_click(move |_event, window, cx| {
        let transport = match &server_settings {
            Some(ContextServerSettings::Http { .. }) => McpTransport::Http,
            _ => McpTransport::Stdio,
        };
        let existing = server_settings
            .clone()
            .map(|settings| (context_server_id.clone(), settings));
        settings_window
            .update(cx, |this, cx| {
                open_mcp_server_form(this, transport, existing, window, cx);
            })
            .log_err();
    })
}

fn render_uninstall_button(
    context_server_id: &ContextServerId,
    extension: Option<(Arc<str>, Arc<extension::ExtensionManifest>)>,
) -> impl IntoElement {
    let context_server_id = context_server_id.clone();

    IconButton::new(
        format!("mcp-uninstall-btn-{}", context_server_id.0),
        IconName::Trash,
    )
    .icon_size(IconSize::Medium)
    .size(ButtonSize::Medium)
    .icon_color(Color::Muted)
    .hover_color(Color::Error)
    .aria_label(format!(
        "{} {}",
        ui::t("Uninstall MCP Server"),
        context_server_id.0
    ))
    .tab_index(0isize)
    .tooltip(Tooltip::text(ui::t("Uninstall MCP Server")))
    .on_click(move |_, window, cx| {
        let id = context_server_id.clone();
        let title = ui::t("Remove MCP server “{name}”?").replace("{name}", &id.0);
        let detail = match &extension {
            Some((_, manifest)) => ui::t(
                "This uninstalls the “{name}” extension and removes the server configuration.",
            )
            .replace("{name}", &manifest.name),
            None => ui::t(
                "This removes the server configuration and its tools from your user settings.",
            )
            .to_owned(),
        };
        let confirmed = extension.as_ref().map(|(id, _)| id.clone());
        catalog::confirm_removal(&title, &detail, ui::t("Remove"), window, cx, move |cx| {
            uninstall_server(&id, confirmed.is_some(), confirmed, cx)
        });
    })
}

fn render_toggle_switch(
    context_server_id: &ContextServerId,
    store: &Entity<ContextServerStore>,
    is_enabled: bool,
    is_transitioning: bool,
) -> impl IntoElement {
    let context_server_id = context_server_id.clone();
    let store = store.clone();

    Switch::new(
        SharedString::from(format!("mcp-toggle-{}", context_server_id.0)),
        if is_enabled {
            ToggleState::Selected
        } else {
            ToggleState::Unselected
        },
    )
    .aria_label(format!("{} {}", ui::t("MCP Server"), context_server_id.0))
    .disabled(is_transitioning)
    .tab_index(0isize)
    .on_click({
        move |state, _window, cx| {
            let is_enabled = match state {
                ToggleState::Unselected | ToggleState::Indeterminate => {
                    store.update(cx, |this, cx| {
                        this.stop_server(&context_server_id, cx).log_err();
                    });
                    false
                }
                ToggleState::Selected => {
                    store.update(cx, |this, cx| {
                        if let Some(server) = this.get_server(&context_server_id) {
                            this.start_server(server, cx);
                        }
                    });
                    true
                }
            };

            let fs = <dyn fs::Fs>::global(cx);
            settings::update_settings_file(fs, cx, {
                let context_server_id = context_server_id.clone();
                move |settings, _| {
                    settings
                        .project
                        .context_servers
                        .entry(context_server_id.0.clone())
                        .or_insert_with(|| ContextServerSettingsContent::Extension {
                            enabled: is_enabled,
                            remote: false,
                            settings: serde_json::json!({}),
                        })
                        .set_enabled(is_enabled);
                }
            });
        }
    })
}

fn render_status_details(
    server_status: &ContextServerStatus,
    context_server_id: &ContextServerId,
    store: &Entity<ContextServerStore>,
    should_show_logout: bool,
) -> Option<AnyElement> {
    let feedback_base = || {
        h_flex()
            .py_1()
            .min_w_0()
            .w_full()
            .gap_1()
            .flex_wrap()
            .justify_between()
    };

    match server_status {
        ContextServerStatus::Error(error) => {
            let store = store.clone();
            let context_server_id = context_server_id.clone();
            Some(
                feedback_base()
                    .child(
                        h_flex()
                            .min_w_0()
                            .w_full()
                            .gap_2()
                            .child(
                                Icon::new(IconName::XCircle)
                                    .size(IconSize::XSmall)
                                    .color(Color::Error),
                            )
                            .child(
                                div().min_w_0().flex_1().child(
                                    Label::new(error.to_string())
                                        .color(Color::Muted)
                                        .size(LabelSize::Small),
                                ),
                            ),
                    )
                    .when(should_show_logout, |this| {
                        this.child(
                            Button::new("error-logout", ui::t("Log Out"))
                                .style(ButtonStyle::Outlined)
                                .label_size(LabelSize::Small)
                                .on_click({
                                    let store = store.clone();
                                    let context_server_id = context_server_id.clone();
                                    move |_event, _window, cx| {
                                        store.update(cx, |s, cx| {
                                            s.logout_server(&context_server_id, cx).log_err();
                                        });
                                    }
                                }),
                        )
                    })
                    .into_any_element(),
            )
        }
        ContextServerStatus::AuthRequired => {
            let store = store.clone();
            let context_server_id = context_server_id.clone();
            Some(
                feedback_base()
                    .child(
                        h_flex()
                            .min_w_0()
                            .w_full()
                            .gap_2()
                            .child(
                                Icon::new(IconName::Info)
                                    .size(IconSize::XSmall)
                                    .color(Color::Muted),
                            )
                            .child(
                                Label::new(ui::t("Authenticate to connect this server"))
                                    .color(Color::Muted)
                                    .size(LabelSize::Small),
                            ),
                    )
                    .child(
                        Button::new("authenticate-server", ui::t("Authenticate"))
                            .style(ButtonStyle::Outlined)
                            .label_size(LabelSize::Small)
                            .on_click({
                                move |_event, _window, cx| {
                                    store.update(cx, |s, cx| {
                                        s.authenticate_server(&context_server_id, cx).log_err();
                                    });
                                }
                            }),
                    )
                    .into_any_element(),
            )
        }
        ContextServerStatus::ClientSecretRequired { .. } => Some(
            feedback_base()
                .child(
                    h_flex()
                        .min_w_0()
                        .w_full()
                        .gap_2()
                        .child(
                            Icon::new(IconName::Info)
                                .size(IconSize::XSmall)
                                .color(Color::Muted),
                        )
                        .child(
                            Label::new(ui::t("A client secret is required to connect this server"))
                                .color(Color::Muted)
                                .size(LabelSize::Small),
                        ),
                )
                .into_any_element(),
        ),
        ContextServerStatus::Authenticating => Some(
            h_flex()
                .mt_1()
                .min_w_0()
                .w_full()
                .gap_2()
                .child(div().size_3().flex_shrink_0())
                .child(
                    Label::new(ui::t("Authenticating…"))
                        .color(Color::Muted)
                        .size(LabelSize::Small),
                )
                .into_any_element(),
        ),
        ContextServerStatus::Running if should_show_logout => {
            let store = store.clone();
            let context_server_id = context_server_id.clone();
            Some(
                h_flex()
                    .py_1()
                    .w_full()
                    .justify_end()
                    .child(
                        Button::new("running-logout", ui::t("Log Out"))
                            .style(ButtonStyle::Outlined)
                            .label_size(LabelSize::Small)
                            .on_click(move |_event, _window, cx| {
                                store.update(cx, |s, cx| {
                                    s.logout_server(&context_server_id, cx).log_err();
                                });
                            }),
                    )
                    .into_any_element(),
            )
        }
        _ => None,
    }
}

pub(crate) fn render_add_server_popover(
    settings_window: &SettingsWindow,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let original_window = settings_window.original_window;
    // Stable handle so the button keeps focus state across renders and can show a
    // focus ring even when the page is opened (and the button auto-focused) via a
    // mouse click, where `focus_visible` styling is suppressed.
    let focus_handle = settings_window
        .mcp_add_server_focus_handle
        .clone()
        .tab_index(0)
        .tab_stop(true);
    let is_focused = focus_handle.is_focused(window);
    let border_color = if is_focused {
        cx.theme().colors().border_focused
    } else {
        gpui::transparent_black()
    };
    let settings_window = cx.entity().downgrade();

    let popover = PopoverMenu::new("add-mcp-server-popover")
        .trigger(
            Button::new("add-mcp-server", ui::t("Add Server"))
                .size(ButtonSize::Medium)
                .style(ButtonStyle::Outlined)
                .track_focus(&focus_handle)
                .start_icon(
                    Icon::new(IconName::Plus)
                        .size(IconSize::Small)
                        .color(Color::Muted),
                )
                .label_size(LabelSize::Small),
        )
        .anchor(gpui::Anchor::TopRight)
        .menu({
            move |window, cx| {
                let settings_window = settings_window.clone();
                Some(ContextMenu::build(window, cx, move |menu, _window, _cx| {
                    let add_server = |transport, label: &'static str, icon| {
                        let settings_window = settings_window.clone();
                        ContextMenuEntry::new(label)
                            .icon(icon)
                            .handler(move |window, cx| {
                                settings_window
                                    .update(cx, |this, cx| {
                                        open_mcp_server_form(this, transport, None, window, cx);
                                    })
                                    .log_err();
                            })
                    };
                    menu.item(add_server(
                        McpTransport::Stdio,
                        ui::t("Add Local Server"),
                        IconName::Terminal,
                    ))
                    .item(add_server(
                        McpTransport::Http,
                        ui::t("Add Remote Server"),
                        IconName::Server,
                    ))
                    .separator()
                    .item(
                        ContextMenuEntry::new(ui::t("Install from Extensions"))
                            .icon(IconName::AgentPlugin)
                            .disabled(original_window.is_none())
                            .handler(move |_, cx| open_extensions(original_window, None, cx)),
                    )
                }))
            }
        });

    div()
        .rounded_md()
        .border_1()
        .border_color(border_color)
        .child(popover)
}

fn open_extensions(
    original_window: Option<WindowHandle<MultiWorkspace>>,
    id: Option<String>,
    cx: &mut App,
) {
    if let Some(original_window) = original_window {
        cx.activate(true);
        original_window
            .update(cx, |_, window, cx| {
                window.activate_window();
                window.dispatch_action(
                    zed_actions::Extensions {
                        category_filter: Some(ExtensionCategoryFilter::ContextServers),
                        id,
                    }
                    .boxed_clone(),
                    cx,
                );
            })
            .log_err();
    }
}

fn uninstall_server(
    context_server_id: &ContextServerId,
    provided_by_extension: bool,
    confirmed_extension: Option<Arc<str>>,
    cx: &mut App,
) {
    if !provided_by_extension {
        remove_server_settings(context_server_id.clone(), false, cx);
        return;
    }

    // A registry refresh while the prompt was open can replace the provider or
    // add unrelated features to the same extension. Either invalidates consent.
    let Some(confirmed_id) = confirmed_extension else {
        return;
    };
    let Some((current_id, manifest)) = resolve_extension_for_context_server(context_server_id, cx)
    else {
        return;
    };
    let store = ExtensionStore::global(cx);
    if current_id != confirmed_id
        || !extension_only_provides_context_server(&manifest)
        || !matches!(
            store.read(cx).extension_status(&current_id),
            ExtensionStatus::Installed(_)
        )
    {
        return;
    }

    let uninstall = store.update(cx, |store, cx| store.uninstall_extension(current_id, cx));
    let id = context_server_id.clone();
    cx.spawn(async move |cx| {
        uninstall.await?;
        cx.update(|cx| remove_server_settings(id, true, cx));
        anyhow::Ok(())
    })
    .detach_and_log_err(cx);
}

fn remove_server_settings(id: ContextServerId, provided_by_extension: bool, cx: &mut App) {
    let registry = ContextServerDescriptorRegistry::default_global(cx);
    let fs = <dyn fs::Fs>::global(cx);
    settings::update_settings_file(fs, cx, move |settings, cx| {
        // A descriptor without an override is enabled by default. Keep the
        // override until the descriptor is gone, including during a reload.
        if has_server_provider(&id, registry.read(cx), cx) {
            return;
        }
        let servers = &mut settings.project.context_servers;
        if servers.get(&id.0).is_some_and(|settings| {
            matches!(settings, ContextServerSettingsContent::Extension { .. })
                == provided_by_extension
        }) {
            servers.remove(&id.0);
        }
    });
}

fn extension_owners<'a>(
    id: &'a ContextServerId,
    cx: &'a App,
) -> impl Iterator<Item = (&'a Arc<str>, &'a extension_host::ExtensionIndexEntry)> {
    ExtensionStore::try_global(cx)
        .into_iter()
        .flat_map(move |store| store.read(cx).installed_extensions())
        .filter(move |(_, entry)| entry.manifest.context_servers.contains_key(&id.0))
}

fn unique_owner<T>(mut owners: impl Iterator<Item = T>) -> Option<T> {
    let owner = owners.next()?;
    owners.next().is_none().then_some(owner)
}

fn server_settings_protected<T>(registered: bool, mut owners: impl Iterator<Item = T>) -> bool {
    registered || owners.next().is_some()
}

fn has_server_provider(
    id: &ContextServerId,
    registry: &ContextServerDescriptorRegistry,
    cx: &App,
) -> bool {
    server_settings_protected(
        registry.context_server_descriptor(&id.0).is_some(),
        extension_owners(id, cx),
    )
}

fn resolve_extension_for_context_server(
    id: &ContextServerId,
    cx: &App,
) -> Option<(Arc<str>, Arc<extension::ExtensionManifest>)> {
    let (owner, entry) = unique_owner(extension_owners(id, cx))?;
    Some((owner.clone(), entry.manifest.clone()))
}

fn extension_only_provides_context_server(manifest: &extension::ExtensionManifest) -> bool {
    manifest.context_servers.len() == 1
        && manifest.provides().len() == 1
        && manifest.slash_commands.is_empty()
        && manifest.debug_locators.is_empty()
        && manifest.language_model_providers.is_empty()
}

// === Custom (Stdio/HTTP) MCP server add/edit form ===

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum McpTransport {
    /// Local server launched via stdin/stdout.
    Stdio,
    /// Remote server connected over HTTP.
    Http,
}

#[derive(Clone, Copy)]
enum McpKvKind {
    Env,
    Header,
}

impl McpKvKind {
    fn rows_mut(self, form: &mut McpServerForm) -> &mut Vec<KeyValueRow> {
        match self {
            McpKvKind::Env => &mut form.env,
            McpKvKind::Header => &mut form.headers,
        }
    }

    fn remove_id(self) -> &'static str {
        match self {
            McpKvKind::Env => "mcp-env-remove",
            McpKvKind::Header => "mcp-header-remove",
        }
    }

    fn add_id(self) -> &'static str {
        match self {
            McpKvKind::Env => "mcp-env-add",
            McpKvKind::Header => "mcp-header-add",
        }
    }
}

struct KeyValueRow {
    key: Entity<Editor>,
    value: Entity<Editor>,
}

/// Editor-backed state for the custom MCP server add/edit form.
pub(crate) struct McpServerForm {
    transport: McpTransport,
    /// `Some` when editing an existing server (used to remove the old entry on rename).
    original_id: Option<ContextServerId>,
    name: Entity<Editor>,
    command: Entity<Editor>,
    args: Entity<Editor>,
    url: Entity<Editor>,
    timeout: Entity<Editor>,
    oauth_client_id: Entity<Editor>,
    env: Vec<KeyValueRow>,
    headers: Vec<KeyValueRow>,
    error: Option<SharedString>,
}

impl McpServerForm {
    fn new(
        transport: McpTransport,
        existing: Option<(ContextServerId, ContextServerSettings)>,
        window: &mut Window,
        cx: &mut Context<SettingsWindow>,
    ) -> Self {
        let original_id = existing.as_ref().map(|(id, _)| id.clone());
        let settings = existing.map(|(_, settings)| settings);
        let name_initial = original_id.as_ref().map(|id| id.0.to_string());

        let mut command_initial = None;
        let mut args_initial = None;
        let mut url_initial = None;
        let mut timeout_initial = None;
        let mut oauth_initial = None;
        let mut env = Vec::new();
        let mut headers = Vec::new();

        // Pre-fill from the raw settings so invalid values (e.g. a malformed URL
        // the user typed directly into settings.json) still load into the form
        // for correction, rather than being dropped during resolution.
        if let Some(settings) = settings.as_ref() {
            match settings {
                ContextServerSettings::Stdio { command, .. } => {
                    command_initial = Some(command.path.to_string_lossy().to_string());
                    if !command.args.is_empty() {
                        args_initial = Some(command.args.join(" "));
                    }
                    timeout_initial = command.timeout.map(|timeout| timeout.to_string());
                    if let Some(env_map) = &command.env {
                        for (key, value) in sorted_pairs(env_map) {
                            env.push(new_kv_row(Some(&key), Some(&value), window, cx));
                        }
                    }
                }
                ContextServerSettings::Http {
                    url,
                    headers: header_map,
                    timeout,
                    oauth,
                    ..
                } => {
                    url_initial = Some(url.clone());
                    timeout_initial = timeout.map(|timeout| timeout.to_string());
                    for (key, value) in sorted_pairs(header_map) {
                        headers.push(new_kv_row(Some(&key), Some(&value), window, cx));
                    }
                    oauth_initial = oauth.as_ref().map(|oauth| oauth.client_id.clone());
                }
                ContextServerSettings::Extension { .. } => {}
            }
        }

        Self {
            transport,
            original_id,
            name: new_input("my-mcp-server", name_initial.as_deref(), window, cx),
            command: new_input("/path/to/server", command_initial.as_deref(), window, cx),
            args: new_input("--flag value", args_initial.as_deref(), window, cx),
            url: new_input(
                "https://example.com/mcp",
                url_initial.as_deref(),
                window,
                cx,
            ),
            timeout: new_input("60", timeout_initial.as_deref(), window, cx),
            oauth_client_id: new_input(
                ui::t("Optional OAuth client ID"),
                oauth_initial.as_deref(),
                window,
                cx,
            ),
            env,
            headers,
            error: None,
        }
    }
}

fn sorted_pairs(map: &HashMap<String, String>) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = map
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    pairs.sort_by(|a, b| a.0.cmp(&b.0));
    pairs
}

fn new_input(
    placeholder: &str,
    initial: Option<&str>,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> Entity<Editor> {
    let placeholder = placeholder.to_string();
    let initial = initial.map(|text| text.to_string());
    cx.new(|cx| {
        let mut editor = Editor::single_line(window, cx);
        editor.set_placeholder_text(placeholder.as_str(), window, cx);
        if let Some(text) = initial {
            editor.set_text(text, window, cx);
        }
        editor
    })
}

fn new_kv_row(
    key: Option<&str>,
    value: Option<&str>,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> KeyValueRow {
    KeyValueRow {
        key: new_input(ui::t("Key"), key, window, cx),
        value: new_input(ui::t("Value"), value, window, cx),
    }
}

/// Creates the form state and pushes the form sub-page onto the stack.
pub(crate) fn open_mcp_server_form(
    settings_window: &mut SettingsWindow,
    transport: McpTransport,
    existing: Option<(ContextServerId, ContextServerSettings)>,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) {
    let is_edit = existing.is_some();
    settings_window.mcp_server_form = Some(McpServerForm::new(transport, existing, window, cx));

    let title = if is_edit {
        "Configure MCP Server"
    } else {
        match transport {
            McpTransport::Stdio => "Add Local MCP Server",
            McpTransport::Http => "Add Remote MCP Server",
        }
    };

    settings_window.push_dynamic_sub_page(
        title,
        "Agent Configuration",
        Some("context_servers"),
        false,
        render_mcp_server_form_page,
        window,
        cx,
    );
}

fn render_mcp_server_form_page(
    settings_window: &SettingsWindow,
    scroll_handle: &ScrollHandle,
    _window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let Some(form) = settings_window.mcp_server_form.as_ref() else {
        return div().into_any_element();
    };
    let transport = form.transport;
    let error = form.error.clone();

    let fields = v_flex()
        .w_full()
        .gap_4()
        .child(render_form_field(
            settings_window,
            "Server Name",
            "Required. A unique name used to identify this MCP server.",
            &form.name,
            cx,
        ))
        .map(|this| match transport {
            McpTransport::Stdio => this
                .child(render_form_field(
                    settings_window,
                    "Command",
                    "Required. Path to the executable that launches the server.",
                    &form.command,
                    cx,
                ))
                .child(render_form_field(
                    settings_window,
                    "Arguments",
                    "Space-separated arguments passed to the command.",
                    &form.args,
                    cx,
                ))
                .child(render_kv_section(
                    settings_window,
                    "Environment Variables",
                    "Environment variables provided to the server process.",
                    &form.env,
                    McpKvKind::Env,
                    cx,
                ))
                .child(render_form_field(
                    settings_window,
                    "Timeout (seconds)",
                    "How long to wait for the server to respond before timing out.",
                    &form.timeout,
                    cx,
                )),
            McpTransport::Http => this
                .child(render_form_field(
                    settings_window,
                    "URL",
                    "Required. The base URL of the remote MCP server.",
                    &form.url,
                    cx,
                ))
                .child(render_kv_section(
                    settings_window,
                    "Headers",
                    "HTTP headers sent with each request to the server.",
                    &form.headers,
                    McpKvKind::Header,
                    cx,
                ))
                .child(render_form_field(
                    settings_window,
                    "Timeout (seconds)",
                    "How long to wait for the server to respond before timing out.",
                    &form.timeout,
                    cx,
                ))
                .child(render_form_field(
                    settings_window,
                    "OAuth Client ID",
                    "Optional OAuth client ID used to authenticate with the server.",
                    &form.oauth_client_id,
                    cx,
                )),
        })
        .when_some(error, |this, error| this.child(render_form_error(error)))
        .child(render_form_actions(cx));

    v_flex()
        .id("mcp-server-form-page")
        .size_full()
        .pt_2p5()
        .px_8()
        .pb_16()
        .track_scroll(scroll_handle)
        .overflow_y_scroll()
        .child(fields)
        .into_any_element()
}

fn input_box(editor: &Entity<Editor>, cx: &App) -> impl IntoElement {
    let colors = cx.theme().colors();
    // All form inputs share tab index 0, so tab order follows render (insertion)
    // order. Tracking the editor's focus handle makes the field a tab stop and
    // routes keyboard focus into the editor when tabbed to.
    let focus_handle = editor.focus_handle(cx).tab_index(0).tab_stop(true);
    h_flex()
        .min_w_64()
        .py_1()
        .px_2()
        .h_8()
        .rounded_md()
        .border_1()
        .border_color(colors.border)
        .bg(colors.editor_background)
        .track_focus(&focus_handle)
        .focus(|style| style.border_color(colors.border_focused))
        .child(editor.clone())
}

fn render_form_field(
    settings_window: &SettingsWindow,
    title: &'static str,
    description: &'static str,
    editor: &Entity<Editor>,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let control = input_box(editor, cx).into_any_element();
    crate::render_settings_item_layout(
        settings_window,
        title,
        description,
        control,
        None,
        None,
        None,
        false,
        cx,
    )
    .into_any_element()
}

fn render_kv_section(
    settings_window: &SettingsWindow,
    title: &'static str,
    description: &'static str,
    rows: &[KeyValueRow],
    kind: McpKvKind,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let control = v_flex()
        .min_w_64()
        .gap_2()
        .children(rows.iter().enumerate().map(|(ix, row)| {
            v_flex()
                .gap_1()
                .child(
                    h_flex()
                        .gap_1()
                        .items_center()
                        .child(input_box(&row.key, cx))
                        .child(
                            IconButton::new((kind.remove_id(), ix), IconName::Close)
                                .icon_size(IconSize::Small)
                                .icon_color(Color::Muted)
                                .tooltip(Tooltip::text(ui::t("Remove")))
                                .on_click(cx.listener(move |this, _, _window, cx| {
                                    if let Some(form) = this.mcp_server_form.as_mut() {
                                        let rows = kind.rows_mut(form);
                                        if ix < rows.len() {
                                            rows.remove(ix);
                                        }
                                    }
                                    cx.notify();
                                })),
                        ),
                )
                .child(input_box(&row.value, cx))
        }))
        .child(
            Button::new(kind.add_id(), ui::t("Add"))
                .style(ButtonStyle::Outlined)
                .label_size(LabelSize::Small)
                .start_icon(
                    Icon::new(IconName::Plus)
                        .size(IconSize::Small)
                        .color(Color::Muted),
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    let row = new_kv_row(None, None, window, cx);
                    if let Some(form) = this.mcp_server_form.as_mut() {
                        kind.rows_mut(form).push(row);
                    }
                    cx.notify();
                })),
        )
        .into_any_element();

    crate::render_settings_item_layout(
        settings_window,
        title,
        description,
        control,
        None,
        None,
        None,
        false,
        cx,
    )
    .into_any_element()
}

fn render_form_error(error: SharedString) -> impl IntoElement {
    h_flex()
        .w_full()
        .gap_2()
        .items_start()
        .child(
            Icon::new(IconName::XCircle)
                .size(IconSize::Small)
                .color(Color::Error),
        )
        .child(Label::new(error).size(LabelSize::Small).color(Color::Error))
}

fn render_form_actions(cx: &mut Context<SettingsWindow>) -> impl IntoElement {
    h_flex()
        .w_full()
        .gap_2()
        .justify_end()
        .pt_2()
        .child(
            Button::new("mcp-form-cancel", ui::t("Cancel"))
                .style(ButtonStyle::Subtle)
                .on_click(cx.listener(|this, _, window, cx| {
                    this.mcp_server_form = None;
                    this.pop_sub_page(window, cx);
                })),
        )
        .child(
            Button::new("mcp-form-save", ui::t("Save"))
                .style(ButtonStyle::Filled)
                .on_click(cx.listener(|this, _, window, cx| {
                    save_mcp_server_form(this, window, cx);
                })),
        )
}

fn save_mcp_server_form(
    settings_window: &mut SettingsWindow,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) {
    let built = {
        let Some(form) = settings_window.mcp_server_form.as_ref() else {
            return;
        };
        build_settings_from_form(form, cx)
    };

    let (id, original_id, content) = match built {
        Ok(value) => value,
        Err(error) => {
            if let Some(form) = settings_window.mcp_server_form.as_mut() {
                form.error = Some(error);
            }
            cx.notify();
            return;
        }
    };

    // Reject names that would collide with a *different* existing server. This
    // covers both adding a new server and renaming an existing one (where the new
    // name must not clobber another server's configuration).
    let collides_with_other_server =
        get_context_server_store(settings_window, cx).is_some_and(|store| {
            name_collides_with_other_server(&id, original_id.as_ref(), store.read(cx).server_ids())
        });
    if collides_with_other_server {
        if let Some(form) = settings_window.mcp_server_form.as_mut() {
            form.error = Some(
                if ui::is_chinese() {
                    format!("已存在名为“{}”的服务器。", id.0)
                } else {
                    format!("A server named \"{}\" already exists.", id.0)
                }
                .into(),
            );
        }
        cx.notify();
        return;
    }

    let fs = <dyn fs::Fs>::global(cx);
    settings::update_settings_file(fs, cx, move |settings, _| {
        if let Some(original_id) = &original_id
            && original_id.0 != id.0
        {
            settings.project.context_servers.remove(&original_id.0);
        }
        settings
            .project
            .context_servers
            .insert(id.0.clone(), content);
    });

    settings_window.mcp_server_form = None;
    settings_window.pop_sub_page(window, cx);
}

/// Plain (editor-free) snapshot of the form's contents, so the validation /
/// build logic can be exercised without a GPUI context.
struct McpServerFormValues {
    transport: McpTransport,
    original_id: Option<ContextServerId>,
    name: String,
    command: String,
    args: String,
    url: String,
    timeout: String,
    oauth_client_id: String,
    env: Vec<(String, String)>,
    headers: Vec<(String, String)>,
}

fn build_settings_from_form(
    form: &McpServerForm,
    cx: &App,
) -> Result<
    (
        ContextServerId,
        Option<ContextServerId>,
        ContextServerSettingsContent,
    ),
    SharedString,
> {
    let values = McpServerFormValues {
        transport: form.transport,
        original_id: form.original_id.clone(),
        name: form.name.read(cx).text(cx),
        command: form.command.read(cx).text(cx),
        args: form.args.read(cx).text(cx),
        url: form.url.read(cx).text(cx),
        timeout: form.timeout.read(cx).text(cx),
        oauth_client_id: form.oauth_client_id.read(cx).text(cx),
        env: read_kv(&form.env, cx),
        headers: read_kv(&form.headers, cx),
    };
    build_settings_from_values(&values)
}

fn read_kv(rows: &[KeyValueRow], cx: &App) -> Vec<(String, String)> {
    rows.iter()
        .map(|row| (row.key.read(cx).text(cx), row.value.read(cx).text(cx)))
        .collect()
}

fn build_settings_from_values(
    values: &McpServerFormValues,
) -> Result<
    (
        ContextServerId,
        Option<ContextServerId>,
        ContextServerSettingsContent,
    ),
    SharedString,
> {
    let name = values.name.trim().to_string();
    if name.is_empty() {
        return Err(ui::t("Server name is required.").into());
    }

    let timeout = parse_timeout(&values.timeout)?;

    let content = match values.transport {
        McpTransport::Stdio => {
            let command = values.command.trim().to_string();
            if command.is_empty() {
                return Err(ui::t("Command is required.").into());
            }
            let args = values
                .args
                .split_whitespace()
                .map(|arg| arg.to_string())
                .collect::<Vec<_>>();
            let env = collect_kv(&values.env, ui::t("environment variable"))?;
            ContextServerSettingsContent::Stdio {
                enabled: true,
                remote: false,
                command: ContextServerCommand {
                    path: command.into(),
                    args,
                    env: (!env.is_empty()).then_some(env),
                    timeout,
                },
            }
        }
        McpTransport::Http => {
            let url = values.url.trim().to_string();
            if url.is_empty() {
                return Err(ui::t("URL is required.").into());
            }
            // Validate the URL on save (a deliberate action) rather than on every
            // render, so a clearly invalid URL is reported to the user instead of
            // being silently written and failing later when the server starts.
            if let Err(error) = url::Url::parse(&url) {
                return Err(if ui::is_chinese() {
                    format!("URL 无效：{error}")
                } else {
                    format!("Invalid URL: {error}")
                }
                .into());
            }
            let headers = collect_kv(&values.headers, ui::t("header"))?;
            let oauth_client_id = values.oauth_client_id.trim().to_string();
            let oauth = (!oauth_client_id.is_empty()).then(|| OAuthClientSettings {
                client_id: oauth_client_id,
                client_secret: None,
            });
            ContextServerSettingsContent::Http {
                enabled: true,
                url,
                headers,
                timeout,
                oauth,
            }
        }
    };

    Ok((
        ContextServerId(name.into()),
        values.original_id.clone(),
        content,
    ))
}

/// Returns a human-readable error when a server's configured settings are
/// invalid in a way that prevents it from starting (currently: an HTTP server
/// whose URL cannot be parsed). Used to surface misconfiguration in the list.
fn settings_validation_error(settings: Option<&ContextServerSettings>) -> Option<SharedString> {
    match settings? {
        ContextServerSettings::Http { url, .. } if url::Url::parse(url).is_err() => {
            Some(ui::t("Invalid URL in settings.").into())
        }
        _ => None,
    }
}

/// Returns whether saving under `id` would overwrite a *different* existing
/// server. Editing a server in place (`id == original_id`) is allowed.
fn name_collides_with_other_server(
    id: &ContextServerId,
    original_id: Option<&ContextServerId>,
    existing_ids: &[ContextServerId],
) -> bool {
    original_id.is_none_or(|original| original.0 != id.0)
        && existing_ids.iter().any(|existing| existing.0 == id.0)
}

fn parse_timeout(text: &str) -> Result<Option<u64>, SharedString> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    text.parse::<u64>()
        .map(Some)
        .map_err(|_| ui::t("Timeout must be a positive whole number of seconds.").into())
}

fn collect_kv(
    rows: &[(String, String)],
    label: &str,
) -> Result<HashMap<String, String>, SharedString> {
    let mut map = HashMap::default();
    for (key, value) in rows {
        let key = key.trim().to_string();
        if key.is_empty() {
            continue;
        }
        if map.contains_key(&key) {
            return Err(if ui::is_chinese() {
                format!("{label}“{key}”重复。")
            } else {
                format!("Duplicate {label} \"{key}\".")
            }
            .into());
        }
        map.insert(key, value.clone());
    }
    Ok(map)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values(transport: McpTransport) -> McpServerFormValues {
        McpServerFormValues {
            transport,
            original_id: None,
            name: "my-server".into(),
            command: String::new(),
            args: String::new(),
            url: String::new(),
            timeout: String::new(),
            oauth_client_id: String::new(),
            env: Vec::new(),
            headers: Vec::new(),
        }
    }

    fn id(name: &str) -> ContextServerId {
        ContextServerId(name.into())
    }

    #[test]
    fn mcp_removal_hides_delete_for_custom_servers_shadowing_an_extension() {
        assert!(can_remove_server(false, None, false));
        assert!(!can_remove_server(false, None, true));
    }

    #[test]
    fn mcp_removal_distinguishes_ambiguous_ownership_from_no_owner() {
        let owners = ["a", "b"];
        assert!(unique_owner(owners.iter()).is_none());
        assert!(server_settings_protected(false, owners.iter()));
        assert!(server_settings_protected(true, std::iter::empty::<&str>()));
        assert!(!server_settings_protected(
            false,
            std::iter::empty::<&str>()
        ));
    }

    #[gpui::test]
    async fn mcp_removal_keeps_disabled_overrides_and_cancels_stale_extension_removal(
        cx: &mut gpui::TestAppContext,
    ) {
        use fs::Fs as _;
        use workspace::AppState;

        let app = cx.update(|cx| {
            crate::test::register_settings(cx);
            let app = AppState::test(cx);
            AppState::set_global(app.clone(), cx);
            app
        });
        let fs = app.fs.as_fake();
        fs.create_dir(paths::settings_file().parent().expect("settings directory"))
            .await
            .expect("fake settings directory");
        let original = serde_json::json!({
            "context_servers": {
                "shared": { "enabled": false, "remote": true, "settings": { "format": "text" } },
                "changed": { "enabled": false, "settings": { "format": "markdown" } },
                "custom": { "enabled": false, "command": "custom" }
            }
        });
        fs.insert_file(paths::settings_file(), original.to_string().into_bytes())
            .await;
        cx.update(|cx| {
            uninstall_server(&id("shared"), true, None, cx);
            uninstall_server(&id("changed"), true, Some("previous-provider".into()), cx);
            uninstall_server(&id("custom"), false, None, cx);
        });
        cx.run_until_parked();
        let saved = fs
            .load(paths::settings_file())
            .await
            .expect("settings after removal");
        let saved: serde_json::Value = serde_json::from_str(&saved).expect("valid settings");
        let servers = &saved["context_servers"];
        assert!(servers.get("custom").is_none());
        assert_eq!(servers["shared"], original["context_servers"]["shared"]);
        assert_eq!(servers["changed"], original["context_servers"]["changed"]);
    }

    #[test]
    fn mcp_removal_excludes_extensions_that_supply_other_features() {
        let mut manifest = serde_json::json!({
            "id": "provider", "name": "Provider", "version": "1.0.0",
            "schema_version": 1, "context_servers": { "docs": {} }
        });
        let dedicated = |manifest: serde_json::Value| {
            extension_only_provides_context_server(
                &serde_json::from_value(manifest).expect("manifest"),
            )
        };
        assert!(dedicated(manifest.clone()));
        manifest["debug_adapters"] = serde_json::json!({"debugger": {}});
        assert!(!dedicated(manifest.clone()));
        manifest["debug_adapters"] = serde_json::json!({});
        manifest["language_model_providers"] = serde_json::json!({"llm": {"name":"Assistant"}});
        assert!(!dedicated(manifest));
    }

    #[test]
    fn server_filters_distinguish_disabled_and_unavailable_runtime_states() {
        let mut row = ServerRow {
            id: id("docs"),
            display_name: "Documentation".into(),
            enabled: false,
            provided_by_extension: false,
            extension: None,
            transport: "HTTP",
            status: None,
            validation_error: None,
        };
        let mut query = CatalogQuery {
            filter: Filter::Disabled,
            text: "docs http".into(),
        };
        assert!(row.matches(&query));
        query.filter = Filter::Enabled;
        assert!(!row.matches(&query));
        row.enabled = true;
        assert!(row.matches(&query));
        assert_eq!(row.status_label().0, ui::t("Enabled"));
        query.filter = Filter::NeedsAttention;
        assert!(!row.matches(&query));
        row.validation_error = Some("Invalid URL".into());
        assert!(row.matches(&query));
        row.validation_error = None;
        row.status = Some(ContextServerStatus::AuthRequired);
        assert!(row.matches(&query));
        row.status = Some(ContextServerStatus::Running);
        assert!(!row.matches(&query));
    }

    #[test]
    fn parse_timeout_handles_empty_and_invalid() {
        assert_eq!(parse_timeout(""), Ok(None));
        assert_eq!(parse_timeout("   "), Ok(None));
        assert_eq!(parse_timeout("60"), Ok(Some(60)));
        assert_eq!(parse_timeout("  90  "), Ok(Some(90)));
        assert!(parse_timeout("abc").is_err());
        assert!(parse_timeout("-5").is_err());
        assert!(parse_timeout("1.5").is_err());
    }

    #[test]
    fn requires_server_name() {
        let mut values = values(McpTransport::Stdio);
        values.name = "   ".into();
        values.command = "/bin/server".into();
        assert_eq!(
            build_settings_from_values(&values).unwrap_err().as_ref(),
            "Server name is required."
        );
    }

    #[test]
    fn requires_command_for_local_server() {
        let values = values(McpTransport::Stdio);
        assert_eq!(
            build_settings_from_values(&values).unwrap_err().as_ref(),
            "Command is required."
        );
    }

    #[test]
    fn requires_url_for_remote_server() {
        let values = values(McpTransport::Http);
        assert_eq!(
            build_settings_from_values(&values).unwrap_err().as_ref(),
            "URL is required."
        );
    }

    #[test]
    fn rejects_invalid_url() {
        let mut values = values(McpTransport::Http);
        values.url = "not a url".into();
        let error = build_settings_from_values(&values).unwrap_err();
        assert!(
            error.starts_with("Invalid URL"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn rejects_invalid_timeout() {
        let mut values = values(McpTransport::Stdio);
        values.command = "/bin/server".into();
        values.timeout = "soon".into();
        assert_eq!(
            build_settings_from_values(&values).unwrap_err().as_ref(),
            "Timeout must be a positive whole number of seconds."
        );
    }

    #[test]
    fn rejects_duplicate_environment_variables() {
        let mut values = values(McpTransport::Stdio);
        values.command = "/bin/server".into();
        values.env = vec![("FOO".into(), "1".into()), ("FOO".into(), "2".into())];
        assert_eq!(
            build_settings_from_values(&values).unwrap_err().as_ref(),
            "Duplicate environment variable \"FOO\"."
        );
    }

    #[test]
    fn rejects_duplicate_headers() {
        let mut values = values(McpTransport::Http);
        values.url = "https://example.com/mcp".into();
        values.headers = vec![
            ("Authorization".into(), "a".into()),
            ("Authorization".into(), "b".into()),
        ];
        assert_eq!(
            build_settings_from_values(&values).unwrap_err().as_ref(),
            "Duplicate header \"Authorization\"."
        );
    }

    #[test]
    fn builds_local_server() {
        let mut values = values(McpTransport::Stdio);
        values.name = "  local  ".into();
        values.command = "/usr/bin/server".into();
        values.args = "--flag  value".into();
        values.timeout = "30".into();
        // Empty values are kept, but rows with a blank key are ignored.
        values.env = vec![
            ("KEY".into(), "VALUE".into()),
            ("EMPTY".into(), String::new()),
            ("   ".into(), "ignored".into()),
        ];

        let (id, original_id, content) = build_settings_from_values(&values).unwrap();
        assert_eq!(id.0.as_ref(), "local");
        assert_eq!(original_id, None);

        let expected_env = HashMap::from_iter([
            ("KEY".to_string(), "VALUE".to_string()),
            ("EMPTY".to_string(), String::new()),
        ]);
        assert_eq!(
            content,
            ContextServerSettingsContent::Stdio {
                enabled: true,
                remote: false,
                command: ContextServerCommand {
                    path: "/usr/bin/server".into(),
                    args: vec!["--flag".into(), "value".into()],
                    env: Some(expected_env),
                    timeout: Some(30),
                },
            }
        );
    }

    #[test]
    fn builds_remote_server() {
        let mut values = values(McpTransport::Http);
        values.name = "remote".into();
        values.url = "https://example.com/mcp".into();
        values.oauth_client_id = "client-123".into();
        values.headers = vec![("Authorization".into(), "Bearer token".into())];

        let (id, _, content) = build_settings_from_values(&values).unwrap();
        assert_eq!(id.0.as_ref(), "remote");

        let expected_headers =
            HashMap::from_iter([("Authorization".to_string(), "Bearer token".to_string())]);
        assert_eq!(
            content,
            ContextServerSettingsContent::Http {
                enabled: true,
                url: "https://example.com/mcp".into(),
                headers: expected_headers,
                timeout: None,
                oauth: Some(OAuthClientSettings {
                    client_id: "client-123".into(),
                    client_secret: None,
                }),
            }
        );
    }

    #[test]
    fn flags_invalid_url_in_settings() {
        let http = |url: &str| ContextServerSettings::Http {
            enabled: true,
            url: url.into(),
            headers: HashMap::default(),
            timeout: None,
            oauth: None,
        };
        assert_eq!(
            settings_validation_error(Some(&http("not a url")))
                .unwrap()
                .as_ref(),
            "Invalid URL in settings."
        );
        assert!(settings_validation_error(Some(&http("https://example.com/mcp"))).is_none());
        assert!(settings_validation_error(None).is_none());
    }

    #[test]
    fn name_collision_covers_new_and_rename() {
        let existing = vec![id("foo"), id("bar")];

        // New server taking an existing name collides.
        assert!(name_collides_with_other_server(&id("foo"), None, &existing));
        // New server with a free name is fine.
        assert!(!name_collides_with_other_server(
            &id("baz"),
            None,
            &existing
        ));
        // Editing a server in place is allowed even though the name "exists".
        assert!(!name_collides_with_other_server(
            &id("foo"),
            Some(&id("foo")),
            &existing
        ));
        // Renaming onto a different server's name collides.
        assert!(name_collides_with_other_server(
            &id("bar"),
            Some(&id("foo")),
            &existing
        ));
        // Renaming to a free name is fine.
        assert!(!name_collides_with_other_server(
            &id("baz"),
            Some(&id("foo")),
            &existing
        ));
    }
}
