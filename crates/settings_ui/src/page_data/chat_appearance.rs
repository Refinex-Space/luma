use crate::{SettingsChanges, SettingsUiFile};
use gpui::App;
use ui::IntoElement;

use super::{
    SettingField, SettingItem, SettingsFieldMetadata, SettingsPageItem, SubPageLink, USER,
};

pub(super) fn link() -> SettingsPageItem {
    SettingsPageItem::SubPageLink(SubPageLink {
        title: "Chat Appearance".into(),
        description: Some("Fonts, text sizes and conversation width.".into()),
        search_aliases: &[
            "agent font",
            "chat font size",
            "text size",
            "chat width",
            "panel width",
            "agent_panel_font_size",
            "agent.workspace_content_width",
            "对话字体",
            "智能体字号",
            "聊天字号",
            "对话宽度",
            "全屏宽度",
            "面板宽度",
        ],
        json_path: Some(agent_settings::CHAT_APPEARANCE_SETTINGS_PATH),
        r#type: Default::default(),
        in_json: false,
        files: USER,
        render: |settings, scroll_handle, window, cx| {
            let items = items(&settings.changes, &settings.current_file, cx);
            settings
                .render_sub_page_items(items.iter().enumerate(), scroll_handle, window, cx)
                .into_any_element()
        },
    })
}

fn items(changes: &SettingsChanges, file: &SettingsUiFile, cx: &App) -> Vec<SettingsPageItem> {
    let limited = changes
        .value(
            file,
            |content| content.agent.as_ref()?.limit_content_width,
            cx,
        )
        .1
        .unwrap_or(true);
    let flexible_panel = changes
        .value(file, |content| content.agent.as_ref()?.flexible, cx)
        .1
        .unwrap_or(true);
    let [limit, panel_width, workspace_width] = reading_width();
    let [flexible, default_width] = dock_width();
    let mut items = Vec::from(fonts());
    items.push(SettingsPageItem::SectionHeader("Conversation Width"));
    items.push(SettingsPageItem::SettingItem(limit));
    if limited {
        items.push(SettingsPageItem::SettingItem(panel_width));
        items.push(SettingsPageItem::SettingItem(workspace_width));
    }
    items.push(SettingsPageItem::SectionHeader("Docked Panel"));
    items.push(SettingsPageItem::SettingItem(flexible));
    if !flexible_panel {
        items.push(SettingsPageItem::SettingItem(default_width));
    }
    items
}

pub(super) fn fonts() -> [SettingsPageItem; 6] {
    // Only the chat key itself should count as an override. Renderers resolve
    // inherited values separately so Reset never targets an editor preference.
    let inherited = || {
        Some(Box::new(SettingsFieldMetadata {
            allow_unset: true,
            ..Default::default()
        }))
    };
    [
        SettingsPageItem::SectionHeader("Agent Panel Font"),
        SettingsPageItem::SettingItem(SettingItem {
            title: "Reply Font",
            description: "Uses the interface font by default.",
            field: Box::new(SettingField {
                organization_override: None,
                json_path: Some("agent_ui_font_family"),
                pick: |content| content.theme.agent_ui_font_family.as_ref(),
                write: |content, value, _| content.theme.agent_ui_font_family = value,
            }),
            metadata: inherited(),
            files: USER,
        }),
        SettingsPageItem::SettingItem(SettingItem {
            title: "Reply Font Size",
            description: "Applies to the agent workspace and panel unless the IDE has its own size.",
            field: Box::new(SettingField {
                organization_override: None,
                json_path: Some("agent_ui_font_size"),
                pick: |content| content.theme.agent_ui_font_size.as_ref(),
                write: |content, value, _| content.theme.agent_ui_font_size = value,
            }),
            metadata: inherited(),
            files: USER,
        }),
        SettingsPageItem::SettingItem(SettingItem {
            title: "IDE Reply Size",
            description: "Only affects replies in the IDE panel. Defaults to a compact size unless you set the reply size.",
            field: Box::new(SettingField {
                organization_override: None,
                json_path: Some("agent_panel_font_size"),
                pick: |content| content.theme.agent_panel_font_size.as_ref(),
                write: |content, value, _| content.theme.agent_panel_font_size = value,
            }),
            metadata: inherited(),
            files: USER,
        }),
        SettingsPageItem::SettingItem(SettingItem {
            title: "Message and Code Font",
            description: "By default, messages use the reply font and code uses the editor font.",
            field: Box::new(SettingField {
                organization_override: None,
                json_path: Some("agent_buffer_font_family"),
                pick: |content| content.theme.agent_buffer_font_family.as_ref(),
                write: |content, value, _| content.theme.agent_buffer_font_family = value,
            }),
            metadata: inherited(),
            files: USER,
        }),
        SettingsPageItem::SettingItem(SettingItem {
            title: "Message and Code Size",
            description: "Font size for the input, your messages and code blocks.",
            field: Box::new(SettingField {
                organization_override: None,
                json_path: Some("agent_buffer_font_size"),
                pick: |content| content.theme.agent_buffer_font_size.as_ref(),
                write: |content, value, _| content.theme.agent_buffer_font_size = value,
            }),
            metadata: inherited(),
            files: USER,
        }),
    ]
}

pub(super) fn reading_width() -> [SettingItem; 3] {
    [
        SettingItem {
            title: "Limit Content Width",
            description: "Center the conversation. Turn off to fill the available width.",
            field: Box::new(SettingField {
                organization_override: None,
                json_path: Some("agent.limit_content_width"),
                pick: |content| content.agent.as_ref()?.limit_content_width.as_ref(),
                write: |content, value, _| {
                    content.agent.get_or_insert_default().limit_content_width = value
                },
            }),
            metadata: None,
            files: USER,
        },
        SettingItem {
            title: "IDE Chat Width",
            description: "Maximum reading width in the IDE panel, including when expanded. Minimum 320 px.",
            field: Box::new(SettingField {
                organization_override: None,
                json_path: Some("agent.max_content_width"),
                pick: |content| content.agent.as_ref()?.max_content_width.as_ref(),
                write: |content, value, _| {
                    content.agent.get_or_insert_default().max_content_width =
                        value.map(|width| settings::PixelSetting(width.0.max(320.)))
                },
            }),
            metadata: None,
            files: USER,
        },
        SettingItem {
            title: "Agent Workspace Width",
            description: "Maximum width of messages and the input in the full-screen agent workspace. Minimum 320 px.",
            field: Box::new(SettingField {
                organization_override: None,
                json_path: Some("agent.workspace_content_width"),
                pick: |content| content.agent.as_ref()?.workspace_content_width.as_ref(),
                write: |content, value, _| {
                    content
                        .agent
                        .get_or_insert_default()
                        .workspace_content_width =
                        value.map(|width| settings::PixelSetting(width.0.max(320.)))
                },
            }),
            metadata: None,
            files: USER,
        },
    ]
}

pub(super) fn dock_width() -> [SettingItem; 2] {
    [
        SettingItem {
            title: "Agent Panel Flexible Sizing",
            description: "Resize the side panel with the window. Turn off to choose a fixed default width.",
            field: Box::new(SettingField {
                organization_override: None,
                json_path: Some("agent.flexible"),
                pick: |content| content.agent.as_ref()?.flexible.as_ref(),
                write: |content, value, _| content.agent.get_or_insert_default().flexible = value,
            }),
            metadata: None,
            files: USER,
        },
        SettingItem {
            title: "Agent Panel Default Width",
            description: "Default fixed width when the agent panel is docked to the left or right and flexible sizing is disabled.",
            field: Box::new(SettingField {
                organization_override: None,
                json_path: Some("agent.default_width"),
                pick: |content| content.agent.as_ref()?.default_width.as_ref(),
                write: |content, value, _| {
                    content.agent.get_or_insert_default().default_width = value
                },
            }),
            metadata: None,
            files: USER,
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::UpdateGlobal as _;
    use settings::SettingsStore;
    use settings::{FontSize, PixelSetting, SettingsContent};

    fn field<T: 'static>(items: &[SettingsPageItem], name: &str) -> Option<SettingField<T>> {
        items.iter().find_map(|item| match item {
            SettingsPageItem::SettingItem(setting) if setting.field.json_path() == Some(name) => {
                setting
                    .field
                    .as_any()
                    .downcast_ref::<SettingField<T>>()
                    .copied()
            }
            _ => None,
        })
    }

    #[gpui::test]
    fn reading_controls_write_distinct_keys_and_reset(cx: &mut App) {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        let controls = items(&SettingsChanges::default(), &SettingsUiFile::User, cx);
        let panel = field::<FontSize>(&controls, "agent_panel_font_size").expect("panel");
        let workspace = field::<FontSize>(&controls, "agent_ui_font_size").expect("workspace");
        let input = field::<FontSize>(&controls, "agent_buffer_font_size").expect("input");
        let mut content = SettingsContent::default();
        content.theme.ui_font_size = Some(FontSize(16.));
        content.theme.buffer_font_size = Some(FontSize(15.));
        assert_eq!((input.pick)(&content), None);
        assert_eq!((workspace.pick)(&content), None);
        (panel.write)(&mut content, Some(FontSize(13.)), cx);
        (workspace.write)(&mut content, Some(FontSize(18.)), cx);
        (input.write)(&mut content, Some(FontSize(15.)), cx);
        assert_eq!((panel.pick)(&content), Some(&FontSize(13.)));
        assert_eq!((workspace.pick)(&content), Some(&FontSize(18.)));
        assert_eq!((input.pick)(&content), Some(&FontSize(15.)));
        (panel.write)(&mut content, None, cx);
        assert_eq!((panel.pick)(&content), None);
        assert_eq!(content.theme.agent_ui_font_size, Some(FontSize(18.)));

        for path in ["agent.max_content_width", "agent.workspace_content_width"] {
            let width = field::<PixelSetting>(&controls, path).expect("width");
            (width.write)(&mut content, Some(PixelSetting(80.)), cx);
            assert_eq!((width.pick)(&content), Some(&PixelSetting(320.)));
            (width.write)(&mut content, None, cx);
            assert_eq!((width.pick)(&content), None);
        }
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |content| {
                let agent = content.agent.get_or_insert_default();
                agent.limit_content_width = Some(false);
                agent.flexible = Some(false);
            })
        });
        let controls = items(&SettingsChanges::default(), &SettingsUiFile::User, cx);
        assert!(field::<PixelSetting>(&controls, "agent.workspace_content_width").is_none());
        assert!(field::<PixelSetting>(&controls, "agent.max_content_width").is_none());
        assert!(field::<PixelSetting>(&controls, "agent.default_width").is_some());
    }
}
