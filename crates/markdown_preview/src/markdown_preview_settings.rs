use gpui::Pixels;
use settings::{IntoGpui, MarkdownOpenMode, RegisterSetting, Settings};

/// The settings for the markdown preview.
#[derive(Clone, Copy, Debug, Default, RegisterSetting)]
pub struct MarkdownPreviewSettings {
    pub show_table_of_contents: bool,
    pub show_selection_toolbar: bool,
    pub default_mode: MarkdownOpenMode,
    /// The maximum width of the rendered markdown content, or `None` to render
    /// content edge to edge.
    pub max_width: Option<Pixels>,
}

impl Settings for MarkdownPreviewSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        let content = content.markdown_preview.clone().unwrap_or_default();
        let max_width = if content.limit_content_width.unwrap_or(true) {
            content.max_width.map(IntoGpui::into_gpui)
        } else {
            None
        };
        Self {
            show_table_of_contents: content.show_table_of_contents.unwrap_or(true),
            show_selection_toolbar: content.show_selection_toolbar.unwrap_or(true),
            default_mode: content.configured_open_mode().copied().unwrap_or_default(),
            max_width,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use settings::MarkdownOpenMode::{Preview, Source, Write};

    #[gpui::test]
    fn markdown_default_mode_respects_explicit_and_legacy_settings(cx: &mut gpui::App) {
        let mut store = settings::SettingsStore::new(cx, &settings::default_settings());
        assert_eq!(
            store.get::<MarkdownPreviewSettings>(None).default_mode,
            Preview
        );
        for (open, writing, legacy_mode) in [
            (None, None, Preview),
            (None, Some(false), Preview),
            (None, Some(true), Write),
            (Some(false), None, Source),
            (Some(false), Some(false), Source),
            (Some(false), Some(true), Source),
            (Some(true), None, Preview),
            (Some(true), Some(false), Preview),
            (Some(true), Some(true), Write),
        ] {
            for mode in [None, Some(Source), Some(Write), Some(Preview)] {
                let user_settings = serde_json::json!({
                    "markdown_preview": {
                        "default_mode": mode,
                        "open_markdown_files_in_preview": open,
                        "start_in_writing_mode": writing,
                    }
                });
                store
                    .set_user_settings(&user_settings.to_string(), cx)
                    .expect("valid Markdown preferences");
                assert_eq!(
                    store.get::<MarkdownPreviewSettings>(None).default_mode,
                    mode.unwrap_or(legacy_mode),
                    "{user_settings}"
                );
            }
        }
    }
}
