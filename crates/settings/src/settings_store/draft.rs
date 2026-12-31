use std::{fmt, sync::Arc};

use anyhow::{Context as _, Result, ensure};
use serde_json::{Map, Value};
use settings_content::{
    ParseStatus, ProfileBase, RootUserSettings, SettingsContent, UserSettingsContent,
};
use settings_json::{
    find_value_range_in_json_text, infer_json_indent_size, parse_json_with_comments,
    replace_value_in_json_text, to_pretty_json,
};

type Object = Map<String, Value>;

/// Safe to report across the asynchronous settings queue without exposing file contents.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SettingsDraftError {
    Invalid,
    Conflict,
}

impl fmt::Display for SettingsDraftError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Invalid => "Fix invalid settings before applying changes.",
            Self::Conflict => {
                "A modified setting also changed on disk. Review the latest settings."
            }
        })
    }
}

impl std::error::Error for SettingsDraftError {}

/// These overrides live in the personal file, but own a separate, sparse set of fields.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum UserSettingsLayer {
    Preview,
    Profile { name: String, base: ProfileBase },
}

impl fmt::Display for UserSettingsLayer {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Preview => "Could not update preview settings",
            Self::Profile { .. } => "Could not update the selected profile",
        })
    }
}

impl UserSettingsLayer {
    pub fn content<'a>(&self, user: &'a UserSettingsContent) -> Option<&'a SettingsContent> {
        match self {
            Self::Preview => user.release_channel_overrides.preview.as_deref(),
            Self::Profile { name, base } => user
                .profiles
                .get(name)
                .filter(|profile| profile.base == *base)
                .map(|profile| profile.settings.as_ref()),
        }
    }

    fn update(
        &self,
        user: &UserSettingsContent,
        output: &mut Object,
        base: &Object,
        edited: &Object,
    ) -> Result<()> {
        let current = self.content(user);
        // Do not recreate profiles removed elsewhere or apply a draft after
        // the profile's inheritance mode changed.
        let (parent, key) = match self {
            Self::Preview => (output, "preview"),
            Self::Profile { name, .. } => {
                let current = current.context(SettingsDraftError::Conflict)?;
                let profile = output
                    .get_mut("profiles")
                    .and_then(|profiles| profiles.get_mut(name))
                    .and_then(Value::as_object_mut)
                    .context(SettingsDraftError::Conflict)?;
                // The profile migration wraps a flat profile only in memory.
                // Patch its original fields without moving other preferences.
                if !profile.contains_key("settings") && !profile.contains_key("base") {
                    return merge_fields(base, edited, &fields(current)?, profile, false);
                }
                (profile, "settings")
            }
        };
        let current = current.map(fields).transpose()?.unwrap_or_default();
        let mut settings = match parent.get(key) {
            Some(Value::Object(settings)) => settings.clone(),
            Some(Value::Null) | None => Object::new(),
            _ => anyhow::bail!(SettingsDraftError::Invalid),
        };
        merge_fields(base, edited, &current, &mut settings, false)?;
        // Without either marker a modern profile would be read as a flat one.
        if settings.is_empty() && (matches!(self, Self::Preview) || parent.contains_key("base")) {
            parent.remove(key);
        } else {
            parent.insert(key.to_owned(), Value::Object(settings));
        }
        Ok(())
    }
}

/// Uncommitted settings for one file, excluding values inherited from other scopes.
#[derive(Clone)]
pub struct SettingsDraft {
    base: Result<Arc<Object>, SettingsDraftError>,
    content: Arc<SettingsContent>,
    layer: Option<UserSettingsLayer>,
    modified: bool,
}

impl SettingsDraft {
    pub fn new(base: &SettingsContent) -> Self {
        Self {
            content: Arc::new(base.clone()),
            layer: None,
            // Each keystroke updates the draft. The immutable baseline only
            // needs to be serialized once, even when a save is retried.
            base: fields(base).map(Arc::new),
            modified: false,
        }
    }

    pub fn for_layer(layer: UserSettingsLayer, user: Option<&UserSettingsContent>) -> Self {
        let mut draft = user
            .and_then(|user| layer.content(user))
            .map(Self::new)
            .unwrap_or_else(|| Self::new(&SettingsContent::default()));
        draft.layer = Some(layer);
        draft
    }

    pub fn content(&self) -> &SettingsContent {
        &self.content
    }

    pub fn edit(&mut self, update: impl FnOnce(&mut SettingsContent)) {
        update(Arc::make_mut(&mut self.content));
        self.modified = !matches!(self.field_changes(), Ok((base, edited)) if base == &edited);
    }

    pub fn is_modified(&self) -> bool {
        self.modified
    }

    fn field_changes(&self) -> Result<(&Object, Object)> {
        let base = self.base.as_deref().map_err(|error| *error)?;
        let mut edited = fields(&self.content)?;
        remove_new_empty_sections(base, &mut edited);
        Ok((base, edited))
    }

    pub fn merge_text(&self, text: &str) -> Result<String> {
        Self::merge_file(std::slice::from_ref(self), text)
    }

    // The personal file may own several independently edited layers. Check
    // every layer against the same disk snapshot before generating any edits.
    pub(super) fn merge_file(drafts: &[Self], text: &str) -> Result<String> {
        let source = if text.trim().is_empty() { "{}" } else { text };
        let raw: Object =
            parse_json_with_comments(source).map_err(|_| SettingsDraftError::Invalid)?;
        let (current, migrated) = effective_settings(source)?;
        let mut merged = raw.clone();
        Self::apply_fields(drafts, &current, &mut merged)?;
        if raw == merged {
            return Ok(text.to_owned());
        }

        let indent = infer_json_indent_size(source);
        let mut result = source.to_owned();
        edit_object(&mut result, &mut Vec::new(), indent, &raw, &merged)?;
        // The JSONC editor uses byte ranges. Reject ambiguous keys or malformed
        // edits before even a partial update can reach the filesystem.
        let checked: Object =
            parse_json_with_comments(&result).map_err(|_| SettingsDraftError::Invalid)?;
        ensure!(checked == merged, SettingsDraftError::Invalid);
        if migrated {
            // Removing a current key can make a legacy alias take effect
            // again. A successful save must be idempotent after migration.
            let (reloaded, _) = effective_settings(&result)?;
            let mut replay = checked;
            Self::apply_fields(drafts, &reloaded, &mut replay)?;
            ensure!(replay == merged, SettingsDraftError::Conflict);
        } else {
            serde_json::from_value::<UserSettingsContent>(Value::Object(checked))
                .map_err(|_| SettingsDraftError::Invalid)?;
        }
        Ok(result)
    }

    fn apply_fields(
        drafts: &[Self],
        current: &UserSettingsContent,
        merged: &mut Object,
    ) -> Result<()> {
        for draft in drafts {
            let (base, edited) = draft.field_changes()?;
            if let Some(layer) = &draft.layer {
                layer
                    .update(current, merged, base, &edited)
                    .with_context(|| layer.clone())?;
            } else {
                merge_fields(base, &edited, &fields(&current.content)?, merged, false)?;
            }
        }
        Ok(())
    }
}

fn fields(settings: &SettingsContent) -> Result<Object, SettingsDraftError> {
    let Value::Object(object) =
        serde_json::to_value(settings).map_err(|_| SettingsDraftError::Invalid)?
    else {
        return Err(SettingsDraftError::Invalid);
    };
    Ok(object)
}

fn remove_new_empty_sections(base: &Object, edited: &mut Object) {
    // Renderers call get_or_insert_default before resetting a field. Ignore
    // only containers this created. An existing empty map is itself resettable.
    let empty = Object::new();
    edited.retain(|key, value| {
        let Value::Object(section) = value else {
            return true;
        };
        let original = base.get(key);
        // These maps contain arbitrary JSON. An empty object inside an
        // option or a language-server configuration is a user value.
        if !matches!(key.as_str(), "prettier" | "lsp") {
            remove_new_empty_sections(
                original.and_then(Value::as_object).unwrap_or(&empty),
                section,
            );
        }
        original.is_some() || !section.is_empty()
    });
}

fn effective_settings(text: &str) -> Result<(UserSettingsContent, bool)> {
    let migrated = migrator::migrate_settings(text).map_err(|_| SettingsDraftError::Invalid)?;
    let (settings, status) = UserSettingsContent::parse_json(migrated.as_deref().unwrap_or(text));
    ensure!(status == ParseStatus::Success, SettingsDraftError::Invalid);
    Ok((
        settings.context(SettingsDraftError::Invalid)?,
        migrated.is_some(),
    ))
}

fn has_unknown_members(raw: &Value, typed: &Value) -> bool {
    if let Some(entries) = raw.as_array() {
        return entries.iter().enumerate().any(|(index, item)| {
            has_unknown_members(item, typed.get(index).unwrap_or(&Value::Null))
        });
    }
    raw.as_object().is_some_and(|object| {
        object.iter().any(|(key, raw_value)| {
            typed
                .get(key)
                .is_none_or(|known| has_unknown_members(raw_value, known))
        })
    })
}

fn merge_fields(
    base: &Object,
    edited: &Object,
    current: &Object,
    output: &mut Object,
    option_values: bool,
) -> Result<()> {
    let empty = Object::new();
    let added = edited.keys().filter(|key| !base.contains_key(*key));
    for key in base.keys().chain(added) {
        let before = base.get(key);
        let after = edited.get(key);
        let latest = current.get(key);
        if before == after || latest == after {
            continue;
        }

        // A complete reset can include implicit members, e.g. an omitted
        // theme mode. Only remove the whole section if nothing else lives there.
        if after.is_none()
            && before == latest
            && let (Some(raw), Some(known)) = (output.get(key), latest)
            && !has_unknown_members(raw, known)
        {
            output.remove(key);
            continue;
        }

        // Each Prettier option is one value, even if it is a JSON object.
        // A rename must not combine it with another writer's destination.
        if !option_values
            && before.is_none_or(Value::is_object)
            && after.is_none_or(Value::is_object)
        {
            ensure!(
                latest.is_none_or(Value::is_object),
                SettingsDraftError::Conflict
            );
            let section = output
                .entry(key.clone())
                .or_insert_with(|| Value::Object(Object::new()));
            if section.is_null() {
                *section = Value::Object(Object::new());
            }
            let section = section
                .as_object_mut()
                .context(SettingsDraftError::Conflict)?;
            merge_fields(
                before.and_then(Value::as_object).unwrap_or(&empty),
                after.and_then(Value::as_object).unwrap_or(&empty),
                latest.and_then(Value::as_object).unwrap_or(&empty),
                section,
                key == "prettier",
            )?;
            if after.is_none() && section.is_empty() {
                output.remove(key);
            }
        } else {
            ensure!(latest == before, SettingsDraftError::Conflict);
            if let (Some(raw), Some(known)) = (output.get(key), latest) {
                ensure!(
                    !has_unknown_members(raw, known),
                    SettingsDraftError::Conflict
                );
            }
            match after {
                Some(value) => {
                    output.insert(key.clone(), value.clone());
                }
                None => {
                    // A migrated alias with no corresponding raw key would
                    // reappear on reload. Do not report a successful reset.
                    ensure!(output.remove(key).is_some(), SettingsDraftError::Conflict);
                }
            }
        }
    }
    Ok(())
}

fn edit_object<'a>(
    text: &mut String,
    path: &mut Vec<&'a str>,
    indent: usize,
    old: &'a Object,
    new: &'a Object,
) -> Result<()> {
    if old.is_empty() && !new.is_empty() {
        // With no existing keys, the shared editor replaces the entire object,
        // including comments and, at the root, any preamble. Insert inside it.
        let range =
            find_value_range_in_json_text(text, path).context(SettingsDraftError::Invalid)?;
        ensure!(
            text.as_bytes().get(range.start) == Some(&b'{'),
            SettingsDraftError::Invalid
        );
        let body = to_pretty_json(new, indent, indent * path.len());
        let body = body
            .strip_prefix('{')
            .and_then(|body| body.strip_suffix('}'))
            .context(SettingsDraftError::Invalid)?;
        text.insert_str(range.start + 1, body);
        return Ok(());
    }
    // Insert before removing the last old key, otherwise an empty-object
    // rewrite would swallow comments. None removes a key, Some(Null) sets it.
    let removed = old.keys().filter(|key| !new.contains_key(*key));
    for key in new.keys().chain(removed) {
        let before = old.get(key);
        let after = new.get(key);
        if before == after {
            continue;
        }
        path.push(key);
        if let (Some(Value::Object(previous)), Some(Value::Object(next))) = (before, after) {
            edit_object(text, path, indent, previous, next)?;
        } else {
            let (range, replacement) = replace_value_in_json_text(text, path, indent, after, None);
            text.replace_range(range, &replacement);
        }
        path.pop();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RootUserSettings, SettingsFile, SettingsStore};
    use fs::{FakeFs, Fs as _};
    use serde_json::{Value, json};
    use settings_json::parse_json_with_comments;

    #[gpui::test]
    fn settings_draft_regression_legacy_profile_edits_stay_flat(cx: &mut gpui::App) {
        let original = r#"{
            "vim_mode": false,
            "profiles": {
                "work": { /* keep */ "vim_mode": true, "custom": 1 },
                "other": { "vim_mode": true, "base_keymap": "None" }
            }
        }"#;
        let mut store = SettingsStore::test(cx);
        store
            .set_user_settings(original, cx)
            .expect("load legacy profiles");
        let layer = UserSettingsLayer::Profile {
            name: "work".into(),
            base: ProfileBase::User,
        };
        let mut reset = SettingsDraft::for_layer(layer.clone(), store.raw_user_settings());
        assert_eq!(reset.content().vim_mode, Some(true));
        reset.edit(|settings| settings.vim_mode = None);
        let result = reset.merge_text(original).expect("reset legacy field");
        let json: Value = parse_json_with_comments(&result).expect("JSONC");
        assert_eq!(json["profiles"]["work"], json!({"custom":1}));
        assert_eq!(json["vim_mode"], false);
        assert!(result.contains("/* keep */"));
        assert!(result.contains(r#""other": { "vim_mode": true, "base_keymap": "None" }"#));
        store.set_user_settings(&result, cx).expect("reload");
        assert_eq!(
            layer
                .content(store.raw_user_settings().expect("user"))
                .expect("profile")
                .vim_mode,
            None
        );
        assert_eq!(reset.merge_text(&result).expect("retry"), result);

        let mut add = SettingsDraft::for_layer(layer, store.raw_user_settings());
        add.edit(|settings| settings.helix_mode = Some(true));
        let next = add.merge_text(&result).expect("add in old layout");
        let json: Value = parse_json_with_comments(&next).expect("JSONC");
        assert_eq!(
            json["profiles"]["work"],
            json!({"custom":1,"helix_mode":true})
        );
        let conflict = add
            .merge_text(&result.replace(r#""custom": 1"#, r#""helix_mode": false"#))
            .expect_err("same legacy key");
        assert_eq!(conflict.downcast_ref(), Some(&SettingsDraftError::Conflict));
    }

    #[test]
    fn settings_draft_regression_switching_the_last_key_keeps_comments() {
        let text = "// header\n{ /* keep */ \"vim_mode\":false }\n// footer";
        let mut draft =
            SettingsDraft::new(&SettingsContent::parse_json_with_comments(text).expect("settings"));
        draft.edit(|settings| {
            settings.vim_mode = None;
            settings.helix_mode = Some(true);
        });
        let merged = draft.merge_text(text).expect("replace last key");
        assert!(merged.starts_with("// header\n{"));
        assert!(merged.contains("/* keep */"));
        assert!(merged.ends_with("}\n// footer"));
        assert_eq!(
            parse_json_with_comments::<Value>(&merged).expect("JSONC"),
            json!({"helix_mode":true})
        );
    }

    #[test]
    fn settings_draft_regression_scalar_replacement_preserves_unknown_members() {
        let text = r#"{"theme":{"mode":"system","light":"Light","dark":"Dark"}}"#;
        let mut draft =
            SettingsDraft::new(&SettingsContent::parse_json_with_comments(text).expect("settings"));
        draft.edit(|settings| {
            settings.theme.theme = Some(crate::ThemeSelection::Static(crate::ThemeName(
                "Light".into(),
            )));
        });
        let with_extra = text.replace(r#""mode":"system""#, r#""mode":"system","custom":1"#);
        let error = draft
            .merge_text(&with_extra)
            .expect_err("unknown sibling would be lost");
        assert_eq!(error.downcast_ref(), Some(&SettingsDraftError::Conflict));
        let updated = draft.merge_text(text).expect("replace known fields");
        assert_eq!(
            parse_json_with_comments::<Value>(&updated).expect("JSONC"),
            json!({"theme":"Light"})
        );
    }

    fn add_prettier_option(value: Value) -> SettingsDraft {
        let mut draft = SettingsDraft::new(&SettingsContent::default());
        draft.edit(|settings| {
            settings
                .project
                .all_languages
                .defaults
                .prettier
                .get_or_insert_default()
                .options
                .get_or_insert_default()
                .insert("custom".to_owned(), value);
        });
        draft
    }

    #[test]
    fn settings_draft_regression_typed_map_null_is_a_value() {
        let draft = add_prettier_option(Value::Null);
        assert!(draft.is_modified());
        for original in [
            r#"{"vim_mode":false}"#,
            r#"{"prettier":{"parser":"babel"}}"#,
        ] {
            let updated = draft.merge_text(original).expect("insert explicit null");
            let json: Value = parse_json_with_comments(&updated).expect("JSONC");
            assert_eq!(json.pointer("/prettier/custom"), Some(&Value::Null));
            assert_eq!(draft.merge_text(&updated).expect("idempotent"), updated);
        }
    }

    #[test]
    fn settings_draft_regression_renamed_prettier_option_keeps_nested_objects() {
        for original in [
            r#"{"prettier":{"old":{},"semi":false}}"#,
            r#"{"prettier":{"old":{"extra":{},"n":1},"semi":false}}"#,
        ] {
            let mut draft = SettingsDraft::new(
                &SettingsContent::parse_json_with_comments(original).expect("settings"),
            );
            draft.edit(|settings| {
                let options = settings
                    .project
                    .all_languages
                    .defaults
                    .prettier
                    .as_mut()
                    .expect("prettier")
                    .options
                    .as_mut()
                    .expect("options");
                let value = options.remove("old").expect("entry");
                options.insert("new".to_owned(), value);
            });
            let updated = draft.merge_text(original).expect("rename");
            assert_eq!(
                parse_json_with_comments::<Value>(&updated).expect("JSONC"),
                parse_json_with_comments::<Value>(&original.replace("\"old\"", "\"new\""))
                    .expect("expected")
            );
        }
    }

    #[test]
    fn settings_draft_regression_language_option_rename_rejects_an_occupied_target() {
        let original = r#"{"languages":{"Rust":{"prettier":{"old":{"extra":{},"n":1}}}}}"#;
        let mut draft = SettingsDraft::new(
            &SettingsContent::parse_json_with_comments(original).expect("language settings"),
        );
        draft.edit(|settings| {
            let options = settings
                .languages_mut()
                .get_mut("Rust")
                .expect("Rust")
                .prettier
                .as_mut()
                .expect("prettier")
                .options
                .as_mut()
                .expect("options");
            let old = options.remove("old").expect("source");
            options.insert("new".into(), old);
        });
        let merged = draft.merge_text(original).expect("rename");
        assert_eq!(
            parse_json_with_comments::<Value>(&merged).expect("result"),
            json!({"languages":{"Rust":{"prettier":{"new":{"extra":{},"n":1}}}}})
        );
        for external in [
            r#"{"languages":{"Rust":{"prettier":{"old":{"extra":{},"n":1},"new":{"external":true}}}}}"#,
            r#"{"languages":{"Rust":{"prettier":{"old":{"extra":{},"n":1,"external":true}}}}}"#,
        ] {
            let error = draft.merge_text(external).expect_err("changed option");
            assert_eq!(error.downcast_ref(), Some(&SettingsDraftError::Conflict));
        }
    }

    #[gpui::test]
    fn settings_draft_regression_profile_reset_does_not_promote_unrelated_keys(cx: &mut gpui::App) {
        let text = r#"{"profiles":{"work":{"settings":{"vim_mode":true},"helix_mode":true}}}"#;
        let layer = UserSettingsLayer::Profile {
            name: "work".into(),
            base: ProfileBase::User,
        };
        let mut store = SettingsStore::test(cx);
        store.set_user_settings(text, cx).expect("settings");
        let mut draft = SettingsDraft::for_layer(layer.clone(), store.raw_user_settings());
        draft.edit(|content| content.vim_mode = None);
        let merged = draft.merge_text(text).expect("clear last preference");
        let json = parse_json_with_comments::<Value>(&merged).expect("JSONC");
        assert_eq!(
            json["profiles"]["work"],
            json!({"settings":{},"helix_mode":true})
        );
        store.set_user_settings(&merged, cx).expect("reload");
        let settings = layer
            .content(store.raw_user_settings().expect("user"))
            .expect("profile");
        assert!(settings.vim_mode.is_none() && settings.helix_mode.is_none());
    }

    #[gpui::test]
    fn settings_draft_regression_legacy_profile_alias_does_not_falsely_reset(cx: &mut gpui::App) {
        let text = r#"{"profiles":{"work":{"project_panel":{"folder_icons":true}}}}"#;
        let layer = UserSettingsLayer::Profile {
            name: "work".into(),
            base: ProfileBase::User,
        };
        let mut store = SettingsStore::test(cx);
        store.set_user_settings(text, cx).expect("migrate");
        let mut draft = SettingsDraft::for_layer(layer.clone(), store.raw_user_settings());
        draft.edit(|content| {
            let panel = content.project_panel.as_mut().expect("panel");
            assert!(panel.folder_indicator.take().is_some());
        });
        match draft.merge_text(text) {
            Ok(merged) => {
                store.set_user_settings(&merged, cx).expect("reload");
                let current = layer
                    .content(store.raw_user_settings().expect("user"))
                    .expect("profile");
                assert!(
                    current
                        .project_panel
                        .as_ref()
                        .and_then(|panel| panel.folder_indicator.as_ref())
                        .is_none()
                );
            }
            Err(error) => assert_eq!(error.downcast_ref(), Some(&SettingsDraftError::Conflict)),
        }
    }

    #[gpui::test]
    fn settings_draft_mixed_legacy_and_current_keys_cannot_resurrect_a_reset(cx: &mut gpui::App) {
        let original =
            r#"{"project_panel":{"folder_icons":true,"folder_indicator":"chevron","custom":7}}"#;
        let mut store = SettingsStore::test(cx);
        store
            .set_user_settings(original, cx)
            .expect("read mixed settings");
        let mut draft =
            SettingsDraft::new(&store.raw_user_settings().expect("user settings").content);
        draft.edit(|settings| {
            settings
                .project_panel
                .as_mut()
                .expect("panel")
                .folder_indicator = None
        });
        match draft.merge_text(original) {
            Ok(merged) => {
                store
                    .set_user_settings(&merged, cx)
                    .expect("read edited settings");
                assert!(
                    store
                        .raw_user_settings()
                        .expect("file")
                        .content
                        .project_panel
                        .as_ref()
                        .and_then(|panel| panel.folder_indicator.as_ref())
                        .is_none()
                );
                assert_eq!(
                    parse_json_with_comments::<Value>(&merged).expect("valid")["project_panel"]["custom"],
                    7
                );
            }
            Err(error) => assert_eq!(error.downcast_ref(), Some(&SettingsDraftError::Conflict)),
        }
    }

    #[test]
    fn settings_draft_unknown_array_members_survive_replacement_and_reset() {
        let text = r#"{"formatter":[{"external":{"command":"fmt","arguments":["a"],"custom":7}},"prettier"]}"#;
        let base = SettingsContent::parse_json_with_comments(text).expect("formatters");
        for reset in [false, true] {
            let mut draft = SettingsDraft::new(&base);
            draft.edit(|content| {
                let formatter = &mut content.project.all_languages.defaults.formatter;
                if reset {
                    *formatter = None;
                } else {
                    let Some(settings_content::FormatterList::Vec(steps)) = formatter else {
                        panic!("typed steps")
                    };
                    let Some(settings_content::Formatter::External { arguments, .. }) =
                        steps.first_mut()
                    else {
                        panic!("external formatter")
                    };
                    *arguments = Some(vec!["b".into()]);
                }
            });
            match draft.merge_text(text) {
                Ok(merged) => assert_eq!(
                    parse_json_with_comments::<Value>(&merged).expect("valid")["formatter"][0]["external"]
                        ["custom"],
                    7
                ),
                Err(error) => assert_eq!(error.downcast_ref(), Some(&SettingsDraftError::Conflict)),
            }
        }
    }

    #[test]
    fn settings_draft_regression_typed_map_empty_values_are_not_resets() {
        for value in [json!([]), json!({}), json!({"nested":{},"related":null})] {
            let draft = add_prettier_option(value.clone());
            assert!(
                draft.is_modified(),
                "explicit value must be staged: {value}"
            );
            let updated = draft
                .merge_text(r#"{"prettier":{"parser":"babel"}}"#)
                .expect("insert value");
            let json: Value = parse_json_with_comments(&updated).expect("JSONC");
            assert_eq!(json.pointer("/prettier/custom"), Some(&value));
            assert_eq!(json["prettier"]["parser"], "babel");
            let base = SettingsContent::parse_json_with_comments(&updated).expect("settings");
            let mut clear = SettingsDraft::new(&base);
            clear.edit(|settings| {
                settings
                    .project
                    .all_languages
                    .defaults
                    .prettier
                    .as_mut()
                    .expect("prettier")
                    .options
                    .as_mut()
                    .expect("options")
                    .remove("custom");
            });
            let removed = clear.merge_text(&updated).expect("remove exact key");
            assert_eq!(
                parse_json_with_comments::<Value>(&removed).expect("JSONC"),
                json!({"prettier":{"parser":"babel"}})
            );
        }
    }

    #[test]
    fn settings_draft_scoped_edits_preserve_personal_and_sibling_values() {
        let original = r#"{
          // Keep this header and the inactive profile.
          "tab_size": 2,
          "profiles": {
            "work.x": {"settings": {"tab_size": 4, "other": 23}},
            "second": {"settings": {"tab_size": 6}}
          }
        }"#;
        let user = UserSettingsContent::parse_json_with_comments(original).expect("user");
        let mut preview = SettingsDraft::for_layer(UserSettingsLayer::Preview, Some(&user));
        preview.edit(|content| {
            content.project.all_languages.defaults.tab_size = std::num::NonZeroU32::new(8)
        });
        let mut work = SettingsDraft::for_layer(
            UserSettingsLayer::Profile {
                name: "work.x".to_owned(),
                base: ProfileBase::User,
            },
            Some(&user),
        );
        work.edit(|content| {
            content.project.all_languages.defaults.tab_size = std::num::NonZeroU32::new(3)
        });
        let next = preview.merge_text(original).expect("add preview");
        let next = work.merge_text(&next).expect("edit profile");
        assert!(next.contains("// Keep this header and the inactive profile."));
        let json = parse_json_with_comments::<Value>(&next).expect("valid");
        assert_eq!(json["tab_size"], 2);
        assert_eq!(json["preview"]["tab_size"], 8);
        assert_eq!(
            json["profiles"]["work.x"]["settings"],
            json!({"tab_size":3,"other":23})
        );
        assert_eq!(json["profiles"]["second"]["settings"]["tab_size"], 6);
        assert_eq!(work.merge_text(&next).expect("already applied"), next);
        for replacement in [
            r#"{"profiles":{}}"#,
            r#"{"profiles":{"work.x":{"base":"default","settings":{"tab_size":4}}}}"#,
            r#"{"profiles":{"work.x":{"settings":{"tab_size":9}}}}"#,
        ] {
            let error = work.merge_text(replacement).expect_err("changed profile");
            assert_eq!(error.downcast_ref(), Some(&SettingsDraftError::Conflict));
        }
    }

    fn line_length_draft(initial: &str, length: Option<u32>) -> SettingsDraft {
        let base = SettingsContent::parse_json_with_comments(initial).expect("base settings");
        let mut draft = SettingsDraft::new(&base);
        draft.edit(|content| content.project.all_languages.defaults.preferred_line_length = length);
        draft
    }

    #[test]
    fn settings_draft_preserves_unrelated_jsonc_and_nested_external_edits() {
        fn assert_thread_safe<T: Clone + Send>() {}
        assert_thread_safe::<SettingsDraft>();
        let mut draft = SettingsDraft::new(&SettingsContent::default());
        assert!(!draft.is_modified());
        draft.edit(|content| content.tabs.get_or_insert_default().git_status = Some(true));
        let saved = draft.clone();
        draft.edit(|content| content.tabs.get_or_insert_default().git_status = None);
        assert!(saved.is_modified());
        assert!(
            !draft.is_modified(),
            "resetting a new section leaves no edits"
        );
        let text = r#"{
            // Preserve this preference and all overrides verbatim.
            "base_keymap": "VSCode",
            "profiles": {"local": {"settings": {"vim_mode": true}}},
            "macos": {"auto_update": false},
            "tabs": {"close_position": "left", /* local */ "other": 5},
        }"#;
        assert_eq!(draft.merge_text(text).expect("no edit"), text);
        let merged = saved.merge_text(text).expect("merge another field");
        assert!(merged.contains(r#""close_position": "left", /* local */ "other": 5"#));
        assert!(merged.contains(r#""base_keymap": "VSCode","#));
        assert!(merged.contains("// Preserve this preference"));
        assert!(merged.contains(r#""profiles": {"local": {"settings": {"vim_mode": true}}}"#));
        assert!(merged.contains(r#""macos": {"auto_update": false}"#));
        let value: Value = parse_json_with_comments(&merged).expect("JSONC");
        assert_eq!(value["tabs"]["git_status"], true);
        assert_eq!(saved.merge_text(&merged).expect("retry"), merged);
    }

    #[test]
    fn settings_draft_keeps_empty_section_comments_and_resets_only_known_fields() {
        let mut draft = SettingsDraft::new(&SettingsContent::default());
        draft.edit(|settings| settings.tabs.get_or_insert_default().git_status = Some(true));
        for text in [
            "// Header\n{ /* reserved */ }\n// Footer\n",
            "// Header\n{ \"tabs\": { /* reserved */ } }\n// Footer\n",
        ] {
            let merged = draft.merge_text(text).expect("edit empty object");
            assert!(merged.starts_with("// Header\n"));
            assert!(merged.ends_with("\n// Footer\n"));
            assert!(merged.contains("/* reserved */"));
            assert_eq!(
                parse_json_with_comments::<Value>(&merged).expect("JSONC"),
                json!({"tabs":{"git_status":true}})
            );
        }

        let original = r#"{"tabs":{"git_status":true}}"#;
        let mut reset = SettingsDraft::new(
            &SettingsContent::parse_json_with_comments(original).expect("settings"),
        );
        reset.edit(|settings| settings.tabs = None);
        let changed =
            r#"{"tabs":{"git_status":true,/* external */"custom":1,"close_position":"left"}}"#;
        let merged = reset.merge_text(changed).expect("reset only known keys");
        assert!(merged.contains(r#"/* external */"custom":1,"close_position":"left""#));
        assert_eq!(
            parse_json_with_comments::<Value>(&merged).expect("JSONC"),
            json!({"tabs":{"custom":1,"close_position":"left"}})
        );
        assert!(
            reset
                .merge_text(r#"{"tabs":{"git_status":false}}"#)
                .is_err()
        );
    }

    #[test]
    fn settings_draft_can_reset_an_explicitly_empty_map() {
        let text = r#"{"ui_font_features":{},"auto_update":false}"#;
        let mut draft = SettingsDraft::new(
            &SettingsContent::parse_json_with_comments(text).expect("empty font feature map"),
        );
        draft.edit(|content| content.theme.ui_font_features = None);
        assert!(draft.is_modified());
        let reset = draft.merge_text(text).expect("reset font features");
        assert_eq!(
            parse_json_with_comments::<Value>(&reset).expect("JSONC"),
            json!({"auto_update":false})
        );
    }

    #[test]
    fn settings_draft_reset_removes_an_empty_theme_selection() {
        let original = r#"{
            "theme":{"mode":"system","light":"Luma Light","dark":"Luma Dark"},
            // Another scope must survive a reset.
            "linux":{"theme":"Luma Light"}
        }"#;
        let base = SettingsContent::parse_json_with_comments(original).expect("dynamic theme");
        let mut draft = SettingsDraft::new(&base);
        draft.edit(|settings| settings.theme.theme = None);
        let merged = draft
            .merge_text(original)
            .expect("reset to inherited theme");
        assert!(merged.contains("// Another scope must survive a reset."));
        assert_eq!(
            parse_json_with_comments::<Value>(&merged).expect("JSONC"),
            json!({"linux":{"theme":"Luma Light"}})
        );
        assert_eq!(draft.merge_text(&merged).expect("retry"), merged);
    }

    #[test]
    fn settings_draft_conflicts_with_replacements_deletions_and_whole_arrays() {
        let base = r#"{"preferred_line_length":90,"wrap_guides":[80,100]}"#;
        let draft = line_length_draft(base, Some(100));
        let removed = line_length_draft(base, None);
        let concurrent = r#"{"preferred_line_length":110}"#;
        assert_eq!(
            draft
                .merge_text(concurrent)
                .expect_err("simultaneous edit")
                .downcast_ref::<SettingsDraftError>(),
            Some(&SettingsDraftError::Conflict)
        );
        assert!(draft.merge_text("{}").is_err());
        assert!(removed.merge_text(concurrent).is_err());
        assert_eq!(removed.merge_text("{}").expect("already reset"), "{}");
        let result = removed.merge_text(base).expect("reset one setting");
        assert_eq!(
            parse_json_with_comments::<Value>(&result).expect("JSONC"),
            json!({"wrap_guides":[80,100]})
        );
        let mut array = SettingsDraft::new(
            &SettingsContent::parse_json_with_comments(base).expect("base settings"),
        );
        array.edit(|value| value.project.all_languages.defaults.wrap_guides = Some(vec![80, 120]));
        assert!(array.merge_text(r#"{"wrap_guides":[60,100]}"#).is_err());
        let merged = array
            .merge_text(r#"{"preferred_line_length":110,"wrap_guides":[80,100]}"#)
            .expect("different setting changed");
        assert_eq!(
            parse_json_with_comments::<Value>(&merged).expect("JSONC"),
            json!({"preferred_line_length":110,"wrap_guides":[80,120]})
        );
    }

    #[test]
    fn settings_draft_rejects_invalid_text_without_disclosing_contents() {
        let draft = line_length_draft("{}", Some(100));
        for text in [
            r#"{"preferred_line_length": "synthetic-private-value"}"#,
            r#"{"unknown":"synthetic-private-value""#,
            r#"{} synthetic-private-value"#,
            "[]",
            "null",
        ] {
            let error = draft.merge_text(text).expect_err("reject invalid settings");
            assert_eq!(
                error.downcast_ref::<SettingsDraftError>(),
                Some(&SettingsDraftError::Invalid)
            );
            assert!(!format!("{error:?}").contains("synthetic-private-value"));
        }
    }

    fn store(cx: &mut gpui::TestAppContext) -> Arc<FakeFs> {
        let fs = FakeFs::new(cx.background_executor.clone());
        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
        });
        fs
    }

    #[gpui::test]
    async fn settings_draft_serializes_writes_and_retries_without_rewriting(
        cx: &mut gpui::TestAppContext,
    ) {
        let fs = store(cx);
        let path = paths::settings_file();
        let base = r#"{"auto_update":false,"preferred_line_length":91}"#;
        fs.create_dir(paths::config_dir())
            .await
            .expect("config dir");
        fs.insert_file(path, base.as_bytes().to_vec()).await;
        let before = fs.write_count_for_path(path);
        let draft = line_length_draft(base, Some(93));
        let concurrent = line_length_draft(base, Some(95));
        let (ordinary, apply, retry, conflict) = cx.update(|cx| {
            let store = cx.global::<SettingsStore>();
            let ordinary = store.update_settings_file_with_completion(fs.clone(), |settings, _| {
                settings.auto_update = Some(true);
            });
            let apply = store.apply_user_draft(fs.clone(), draft.clone());
            let retry = store.apply_user_draft(fs.clone(), draft);
            let conflict = store.apply_user_draft(fs.clone(), concurrent);
            (ordinary, apply, retry, conflict)
        });
        for result in [ordinary, apply, retry] {
            result.await.expect("queue alive").expect("applied");
        }
        let conflict = conflict
            .await
            .expect("queue alive")
            .expect_err("conflicting write");
        assert_eq!(
            conflict.downcast_ref::<SettingsDraftError>(),
            Some(&SettingsDraftError::Conflict)
        );
        assert_eq!(fs.write_count_for_path(path), before + 2);
        let content = fs.load(path).await.expect("config");
        assert_eq!(
            parse_json_with_comments::<Value>(&content).expect("JSONC"),
            json!({"auto_update":true,"preferred_line_length":93})
        );
        cx.read(|cx| {
            let user = cx
                .global::<SettingsStore>()
                .get_content_for_file(SettingsFile::User)
                .expect("applied before completion");
            assert_eq!(user.auto_update, Some(true));
            assert_eq!(
                user.project.all_languages.defaults.preferred_line_length,
                Some(93)
            );
        });
    }

    #[gpui::test]
    async fn settings_draft_missing_file_and_cancelled_receiver(cx: &mut gpui::TestAppContext) {
        let fs = store(cx);
        let path = paths::settings_file();
        let draft = line_length_draft("{}", Some(99));
        cx.update(|cx| {
            drop(
                cx.global::<SettingsStore>()
                    .apply_user_draft(fs.clone(), draft.clone()),
            );
        });
        cx.run_until_parked();
        assert_eq!(fs.write_count_for_path(path), 0);
        assert!(!fs.is_file(path).await);
        cx.update(|cx| {
            cx.global::<SettingsStore>()
                .apply_user_draft(fs.clone(), draft)
        })
        .await
        .expect("queue alive")
        .expect("create settings");
        let content = fs.load(path).await.expect("new settings");
        assert_eq!(
            parse_json_with_comments::<Value>(&content).expect("JSONC"),
            json!({"preferred_line_length":99})
        );
        assert_eq!(fs.write_count_for_path(path), 1);

        // The legacy fire-and-forget API intentionally drops its own receipt.
        cx.update(|cx| {
            cx.global::<SettingsStore>()
                .update_settings_file(fs.clone(), |content, _| {
                    content.auto_update = Some(false);
                });
        });
        cx.run_until_parked();
        assert_eq!(fs.write_count_for_path(path), 2);
        let content = fs.load(path).await.expect("ordinary update");
        assert_eq!(
            parse_json_with_comments::<Value>(&content).expect("JSONC"),
            json!({"preferred_line_length":99,"auto_update":false})
        );
    }

    #[gpui::test]
    async fn settings_draft_failed_access_returns_a_safe_error_and_accepts_retry(
        cx: &mut gpui::TestAppContext,
    ) {
        let fs = store(cx);
        let path = paths::settings_file();
        let draft = line_length_draft("{}", Some(98));
        fs.create_dir(path).await.expect("blocked destination");
        let apply = |cx: &mut gpui::TestAppContext| {
            cx.update(|cx| {
                cx.global::<SettingsStore>()
                    .apply_user_draft(fs.clone(), draft.clone())
            })
        };
        let error = apply(cx)
            .await
            .expect("queue alive")
            .expect_err("cannot open a directory as settings");
        assert!(!format!("{error:?}").contains("settings.json"));
        assert_eq!(fs.write_count_for_path(path), 0);
        cx.read(|cx| assert!(cx.global::<SettingsStore>().raw_user_settings().is_none()));

        fs.remove_dir(path, Default::default())
            .await
            .expect("remove blocker");
        let destination = paths::config_dir().join("synthetic-preferences.json");
        fs.insert_file(&destination, b"{}".to_vec()).await;
        let before = fs.write_count_for_path(&destination);
        fs.create_symlink(path, destination.clone())
            .await
            .expect("redirected file");
        apply(cx).await.expect("queue alive").expect("retry");
        assert!(fs.is_symlink(path).await.expect("keep symlink"));
        assert_eq!(fs.write_count_for_path(path), 0);
        assert_eq!(fs.write_count_for_path(&destination), before + 1);
        assert_eq!(
            parse_json_with_comments::<Value>(&fs.load(&destination).await.expect("saved"))
                .expect("JSONC"),
            json!({"preferred_line_length":98})
        );
    }

    #[gpui::test]
    async fn settings_draft_atomic_write_failure_does_not_apply_to_the_store(
        cx: &mut gpui::TestAppContext,
    ) {
        let fs = store(cx);
        let directory = paths::config_dir();
        let path = paths::settings_file();
        fs.create_dir(directory.parent().expect("configuration parent"))
            .await
            .expect("parent");
        // The destination is absent, but its parent cannot hold a new file.
        fs.insert_file(directory, b"blocker".to_vec()).await;
        let draft = line_length_draft("{}", Some(98));
        let apply = |cx: &mut gpui::TestAppContext| {
            cx.update(|cx| {
                cx.global::<SettingsStore>()
                    .apply_user_draft(fs.clone(), draft.clone())
            })
        };
        let error = apply(cx)
            .await
            .expect("queue alive")
            .expect_err("write failed");
        assert_eq!(error.to_string(), "Could not write the settings file.");
        assert!(error.downcast_ref::<SettingsDraftError>().is_none());
        assert!(!format!("{error:?}").contains(directory.to_string_lossy().as_ref()));
        assert!(!fs.is_file(path).await);
        cx.read(|cx| assert!(cx.global::<SettingsStore>().raw_user_settings().is_none()));

        fs.remove_file(directory, Default::default())
            .await
            .expect("unblock");
        fs.create_dir(directory).await.expect("config dir");
        let before = fs.write_count_for_path(path);
        apply(cx).await.expect("queue alive").expect("retry");
        assert_eq!(fs.write_count_for_path(path), before + 1);
        cx.read(|cx| {
            let user = cx
                .global::<SettingsStore>()
                .raw_user_settings()
                .expect("applied");
            assert_eq!(
                user.content
                    .project
                    .all_languages
                    .defaults
                    .preferred_line_length,
                Some(98)
            );
        });
    }

    #[gpui::test]
    async fn settings_draft_closed_queue_never_reports_success(cx: &mut gpui::TestAppContext) {
        let fs = store(cx);
        let receipt = cx.update(|cx| {
            let store = cx.global::<SettingsStore>();
            store.setting_file_updates_tx.close_channel();
            store.apply_user_draft(fs.clone(), line_length_draft("{}", Some(99)))
        });
        assert!(receipt.await.is_err());
        assert_eq!(fs.write_count_for_path(paths::settings_file()), 0);
    }

    #[gpui::test]
    async fn settings_draft_invalid_file_never_writes_and_can_retry(cx: &mut gpui::TestAppContext) {
        let fs = store(cx);
        let path = paths::settings_file();
        let invalid = r#"{"auto_update":"synthetic-private-value"}"#;
        fs.create_dir(paths::config_dir())
            .await
            .expect("config dir");
        fs.insert_file(path, invalid.as_bytes().to_vec()).await;
        let before = fs.write_count_for_path(path);
        let draft = line_length_draft("{}", Some(99));
        let apply = |cx: &mut gpui::TestAppContext| {
            cx.update(|cx| {
                cx.global::<SettingsStore>()
                    .apply_user_draft(fs.clone(), draft.clone())
            })
        };
        let error = apply(cx)
            .await
            .expect("queue alive")
            .expect_err("invalid file");
        assert_eq!(
            error.downcast_ref::<SettingsDraftError>(),
            Some(&SettingsDraftError::Invalid)
        );
        assert!(!format!("{error:?}").contains("synthetic-private-value"));
        assert_eq!(fs.write_count_for_path(path), before);
        assert_eq!(fs.load(path).await.expect("preserved"), invalid);
        fs.insert_file(path, b"{}".to_vec()).await;
        let repaired = fs.write_count_for_path(path);
        apply(cx).await.expect("queue alive").expect("retry");
        assert_eq!(fs.write_count_for_path(path), repaired + 1);
        assert!(draft.is_modified());
    }
}
