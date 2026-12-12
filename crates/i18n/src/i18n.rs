use std::{
    borrow::Cow,
    collections::HashMap,
    sync::{LazyLock, OnceLock},
};

#[derive(Default, Clone, Copy, PartialEq, Eq)]
pub enum Locale {
    #[default]
    English,
    SimplifiedChinese,
}

static LOCALE: OnceLock<Locale> = OnceLock::new();
const CATALOG: &str = include_str!("zh-CN.tsv");

static TRANSLATIONS: LazyLock<HashMap<Cow<'static, str>, Cow<'static, str>>> =
    LazyLock::new(|| {
        fn decode(text: &'static str) -> Cow<'static, str> {
            if text.contains("\\n") {
                Cow::Owned(text.replace("\\n", "\n"))
            } else {
                Cow::Borrowed(text)
            }
        }
        CATALOG
            .lines()
            .filter_map(|line| line.split_once('\t'))
            .map(|(source, translation)| (decode(source), decode(translation)))
            .collect()
    });

/// Menus and search indexes cache their labels for the lifetime of the app.
pub fn init(locale: Locale) {
    LOCALE.get_or_init(|| locale);
}

pub fn is_chinese() -> bool {
    LOCALE.get().copied().unwrap_or_default() == Locale::SimplifiedChinese
}

/// Translate application copy at its source, before inserting user-provided values.
pub fn t(source: &str) -> &str {
    if is_chinese() {
        chinese_translation(source).unwrap_or(source)
    } else {
        source
    }
}

pub fn chinese_translation(source: &str) -> Option<&'static str> {
    TRANSLATIONS.get(source).map(Cow::as_ref)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_catalog() {
        for line in CATALOG.lines() {
            let (key, value) = line.split_once('\t').expect("missing translation");
            assert!(
                !key.trim().is_empty() && !value.trim().is_empty() && !value.contains('\t'),
                "{line}"
            );
            assert_eq!(
                key.matches("{}").count(),
                value.matches("{}").count(),
                "{line}"
            );
        }
        assert_eq!(TRANSLATIONS.len(), CATALOG.lines().count(), "duplicate key");
        assert_eq!(chinese_translation("Display Language"), Some("界面语言"));
        assert_eq!(chinese_translation("Missing translation"), None);
        assert_eq!(t("Display Language"), "Display Language");
    }
}
