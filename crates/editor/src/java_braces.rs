use gpui::App;
use language::BufferSnapshot;
use settings::SettingsStore;

pub(crate) struct BlockLayout {
    pub opening: String,
    pub body_indent: String,
    pub closing_indent: String,
}

impl BlockLayout {
    pub(crate) fn new(
        buffer: &BufferSnapshot,
        offset: usize,
        indent: &str,
        wrapped: bool,
        cx: &App,
    ) -> Self {
        let step = buffer
            .language_indent_size_at(offset, cx)
            .chars()
            .collect::<String>();
        let properties = buffer.file().and_then(|file| {
            cx.try_global::<SettingsStore>()?
                .editorconfig_store
                .read(cx)
                .properties(file.worktree_id(cx), file.path())
        });
        let style = properties
            .as_ref()
            .and_then(|values| {
                ["ij_java_brace_style", "ij_brace_style"]
                    .into_iter()
                    .find_map(|key| values.get_raw_for_key(key).filter_unset().into_option())
            })
            .map(str::to_ascii_lowercase);
        let (next_line, shift_braces, shift_body) = match style.as_deref() {
            Some("next_line") => (true, false, false),
            Some("next_line_if_wrapped") => (wrapped, false, false),
            Some("whitesmiths") => (true, true, false),
            Some("gnu") => (true, true, true),
            _ => (false, false, false),
        };

        let mut body_indent = format!("{indent}{step}");
        let closing_indent = if shift_braces {
            body_indent.clone()
        } else {
            indent.to_owned()
        };
        if shift_body {
            body_indent.push_str(&step);
        }
        let opening = if next_line {
            format!("\n{closing_indent}{{")
        } else {
            " {".to_owned()
        };
        Self {
            opening,
            body_indent,
            closing_indent,
        }
    }
}
