use settings::{LanguageModelSelection, RegisterSetting, Settings, SettingsContent, UiLanguage};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GitPromptKind {
    Commit,
    PullRequest,
}

impl GitPromptKind {
    pub fn default_prompt(self, chinese: bool) -> &'static str {
        match (self, chinese) {
            (Self::Commit, false) => include_str!("prompts/commit.en.txt"),
            (Self::Commit, true) => include_str!("prompts/commit.zh-CN.txt"),
            (Self::PullRequest, false) => include_str!("prompts/pull_request.en.txt"),
            (Self::PullRequest, true) => include_str!("prompts/pull_request.zh-CN.txt"),
        }
        .trim_end()
    }

    pub fn variables(self) -> &'static [&'static str] {
        match self {
            Self::Commit => &["{{subject}}", "{{recent_commits}}", "{{diff}}"],
            Self::PullRequest => &[
                "{{base}}",
                "{{head}}",
                "{{commits}}",
                "{{stats}}",
                "{{template}}",
                "{{diff}}",
            ],
        }
    }

    pub fn render(self, template: &str, context: &[(&str, &str)]) -> String {
        // Only scan the user's template. A commit or a diff can contain literal placeholders.
        let mut remaining = template;
        let mut output = String::new();
        while let Some(offset) = remaining.find("{{") {
            let (prefix, tail) = remaining.split_at(offset);
            output.push_str(prefix);
            if let Some((key, value)) = context
                .iter()
                .find(|(key, _)| self.variables().contains(key) && tail.starts_with(key))
            {
                output.push_str(value);
                remaining = &tail[key.len()..];
            } else {
                output.push_str("{{");
                remaining = &tail[2..];
            }
        }
        output.push_str(remaining);
        output
    }
}

#[derive(Clone, Debug, Default, RegisterSetting)]
pub struct GitGenerationSettings {
    pub commit_message_prompt: Option<String>,
    pub commit_message_language: Option<UiLanguage>,
    pub pull_request_prompt: Option<String>,
    pub pull_request_language: Option<UiLanguage>,
    pub pull_request_model: Option<LanguageModelSelection>,
    pub pull_request_include_project_rules: bool,
}

impl Settings for GitGenerationSettings {
    fn from_settings(content: &SettingsContent) -> Self {
        let agent = content.agent.as_ref();
        Self {
            commit_message_prompt: agent
                .and_then(|settings| settings.commit_message_prompt.clone()),
            commit_message_language: agent.and_then(|settings| settings.commit_message_language),
            pull_request_prompt: agent.and_then(|settings| settings.pull_request_prompt.clone()),
            pull_request_language: agent.and_then(|settings| settings.pull_request_language),
            pull_request_model: agent.and_then(|settings| settings.pull_request_model.clone()),
            pull_request_include_project_rules: agent
                .and_then(|settings| settings.pull_request_include_project_rules)
                .unwrap_or(true),
        }
    }
}

impl GitGenerationSettings {
    pub fn prompt(&self, kind: GitPromptKind, chinese: bool) -> &str {
        let custom = match kind {
            GitPromptKind::Commit => &self.commit_message_prompt,
            GitPromptKind::PullRequest => &self.pull_request_prompt,
        };
        custom
            .as_deref()
            .filter(|text| !text.trim().is_empty())
            .unwrap_or_else(|| kind.default_prompt(chinese))
    }

    pub fn output_instruction(&self, kind: GitPromptKind, chinese: bool) -> &'static str {
        let language = match kind {
            GitPromptKind::Commit => self.commit_message_language,
            GitPromptKind::PullRequest => self.pull_request_language,
        };
        if language.map_or(chinese, |lang| lang == UiLanguage::SimplifiedChinese) {
            "请用简体中文撰写，保留代码标识符、提交类型和模板要求的固定字段。"
        } else {
            "Write in English. Preserve code identifiers, commit types and required template headings."
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_follow_display_language_and_overrides_are_independent() {
        let mut content = SettingsContent::default();
        for kind in [GitPromptKind::Commit, GitPromptKind::PullRequest] {
            let defaults = GitGenerationSettings::from_settings(&content);
            assert!(defaults.prompt(kind, false).is_ascii());
            assert!(defaults.prompt(kind, true).contains("变更"));
            assert!(defaults.output_instruction(kind, true).contains("中文"));
            assert!(defaults.output_instruction(kind, false).contains("English"));
        }
        let agent = content.agent.get_or_insert_default();
        agent.commit_message_prompt = Some("  custom  ".into());
        agent.pull_request_prompt = Some("\n ".into());
        agent.pull_request_language = Some(UiLanguage::English);
        let settings = GitGenerationSettings::from_settings(&content);
        assert_eq!(settings.prompt(GitPromptKind::Commit, true), "  custom  ");
        assert_eq!(settings.prompt(GitPromptKind::Commit, false), "  custom  ");
        assert_eq!(
            settings.prompt(GitPromptKind::PullRequest, true),
            GitPromptKind::PullRequest.default_prompt(true)
        );
        assert!(
            settings
                .output_instruction(GitPromptKind::PullRequest, true)
                .contains("English")
        );
        assert!(
            settings
                .output_instruction(GitPromptKind::Commit, true)
                .contains("中文")
        );
    }

    #[test]
    fn variables_are_expanded_once_and_unknown_keys_are_preserved() {
        let result = GitPromptKind::Commit.render(
            "摘要 {{subject}} {{other}}",
            &[("{{subject}}", "{{diff}}"), ("{{diff}}", "changes")],
        );
        assert_eq!(result, "摘要 {{diff}} {{other}}");
    }
}
