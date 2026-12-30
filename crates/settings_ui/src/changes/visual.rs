use super::*;

#[derive(Debug)]
pub struct SettingsVisualState {
    pub scope: Option<String>,
    pub page: &'static str,
    pub query: String,
    pub search_focused: bool,
    pub section_focused: bool,
    pub project_focused: bool,
    pub dirty: bool,
    pub saving: bool,
    pub error: Option<&'static str>,
    pub guides: Option<bool>,
    pub saved_guides: Option<bool>,
    pub columns: Vec<usize>,
    pub invalid: bool,
}

impl SettingsWindow {
    pub fn test_settings_state(&self, window: &Window, cx: &App) -> SettingsVisualState {
        let guides =
            |content: &SettingsContent| content.project.all_languages.defaults.show_wrap_guides;
        SettingsVisualState {
            scope: self.display_name(&self.current_file),
            page: self.current_page().title,
            query: self.search_bar.read(cx).text(cx),
            search_focused: self
                .search_bar
                .focus_handle(cx)
                .contains_focused(window, cx),
            section_focused: self
                .visible_navbar_entries()
                .any(|(_, entry)| !entry.is_root && entry.focus_handle.is_focused(window)),
            project_focused: self.files.iter().any(|(scope, handle)| {
                matches!(scope, SettingsUiFile::Project(_)) && handle.is_focused(window)
            }),
            dirty: self.changes.modified(&self.current_file),
            saving: self.changes.saving,
            error: self.changes.failed.as_ref().map(|(_, reason)| *reason),
            guides: self.changes.value(&self.current_file, guides, cx).1,
            columns: self
                .changes
                .content(&self.current_file, cx)
                .and_then(|content| content.project.all_languages.defaults.wrap_guides.as_ref())
                .cloned()
                .unwrap_or_default(),
            invalid: !self.changes.invalid.is_empty(),
            saved_guides: SettingsStore::global(cx)
                .get_value_from_file(self.current_file.to_settings(), guides)
                .1,
        }
    }

    pub fn test_terminal_variable(&self, name: &str, expected: &str, cx: &App) -> bool {
        self.changes
            .content(&self.current_file, cx)
            .and_then(page_data::terminal_project)
            .and_then(|terminal| terminal.env.as_ref()?.get(name))
            .is_some_and(|value| value == expected)
    }

    pub fn test_quality_rule(&self, key: &str, cx: &App) -> bool {
        self.changes
            .content(&self.current_file, cx)
            .and_then(|content| content.project.code_quality.as_ref()?.rules.as_ref())
            .is_some_and(|rules| rules.contains_key(key))
    }

    pub fn test_minimum_severity<'a>(&'a self, cx: &'a App) -> Option<&'a str> {
        self.changes
            .content(&self.current_file, cx)?
            .project
            .code_quality
            .as_ref()?
            .minimum_severity
            .as_deref()
    }

    pub fn test_open_language_setting(
        &mut self,
        language: &str,
        field: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let path = setting_path(field, Some(language));
        open_settings_path(&path, self, window, cx);
        self.current_language().as_deref() == Some(language)
    }

    pub fn test_setting_row(&self, path: &str) -> Option<(gpui::Bounds<Pixels>, bool)> {
        let mut items = self.visible_page_items().enumerate();
        let (index, _) = items.find(|(_, (_, item))| {
            matches!(item, SettingsPageItem::SettingItem(item) if item.field.json_path() == Some(path))
        })?;
        let ends_section = items
            .next()
            .is_none_or(|(_, (_, item))| matches!(item, SettingsPageItem::SectionHeader(_)));
        // The heading consumes the first row of the virtual list.
        let bounds = self.list_state.bounds_for_item(index + 1)?;
        let viewport = self.list_state.viewport_bounds();
        viewport
            .contains(&bounds.center())
            .then_some((bounds, ends_section))
    }
}
