use super::*;
use gpui::PathPromptOptions;
use project::maven::environment::{Preview, PreviewInput};

#[derive(Default)]
pub(super) struct State {
    input: Option<PreviewInput>,
    preview: Option<Preview>,
    task: Option<Task<()>>,
    observer: Option<(gpui::EntityId, Subscription)>,
    roots: Vec<PathBuf>,
    selected: Option<PathBuf>,
    editing: HashSet<&'static str>,
    dropped: HashMap<&'static str, String>,
    edit_revision: HashMap<&'static str, usize>,
    picker: ui::PopoverMenuHandle<ContextMenu>,
    pub advanced: bool,
}

impl State {
    fn finish_edit(&mut self, key: &'static str) {
        self.editing.remove(key);
        self.dropped.remove(key);
        *self.edit_revision.entry(key).or_default() += 1;
    }

    pub fn clear_preview(&mut self) {
        self.input = None;
        self.task = None;
        self.preview = None;
        self.observer = None;
    }
}

pub(super) fn is_path(item: &SettingItem) -> bool {
    item.field
        .json_path()
        .is_some_and(|key| key.starts_with("maven.") && key != "maven.threads")
        && item.field.as_any().is::<SettingField<String>>()
}

pub(super) fn is_advanced(item: &SettingsPageItem) -> bool {
    matches!(item, SettingsPageItem::SettingItem(item) if matches!(item.field.json_path(), Some("maven.global_settings" | "maven.toolchains" | "maven.global_toolchains")))
}

fn save(
    key: &'static str,
    window: &mut Window,
    cx: &mut App,
    update: impl FnOnce(&mut settings::MavenSettingsContent) + Send + 'static,
) {
    update_settings_file(
        SettingsUiFile::User,
        Some(key),
        window,
        cx,
        move |content, _| {
            update(content.project.maven.get_or_insert_default());
        },
    )
    .log_err();
}

fn set_home(path: Option<String>, wrapper: bool, window: &mut Window, cx: &mut App) {
    finish_draft("maven.home", window, cx);
    save("maven.home", window, cx, move |maven| {
        maven.require_wrapper = wrapper.then_some(true);
        maven.use_wrapper = path.is_some().then_some(false);
        maven.home = path;
    });
}

fn finish_draft(key: &'static str, window: &Window, cx: &mut App) {
    if let Some(settings) = window.root::<SettingsWindow>().flatten() {
        settings.update(cx, |this, cx| {
            this.maven.finish_edit(key);
            cx.notify();
        });
    }
}

fn browse(
    key: &'static str,
    field: Option<SettingField<String>>,
    window: &mut Window,
    cx: &mut App,
) {
    let files = matches!(
        key,
        "maven.settings" | "maven.global_settings" | "maven.toolchains" | "maven.global_toolchains"
    );
    let selection = cx.prompt_for_paths(PathPromptOptions {
        files,
        directories: !files,
        multiple: false,
        prompt: Some(ui::t("Select Maven path").into()),
    });
    window
        .spawn(cx, async move |cx| -> Result<()> {
            let Some(path) = selection.await??.and_then(|paths| paths.into_iter().next()) else {
                return Ok(());
            };
            cx.update(|window, cx| {
                let text = path.to_string_lossy().into_owned();
                if key == "maven.home" {
                    set_home(Some(text), false, window, cx);
                } else if let Some(field) = field {
                    finish_draft(key, window, cx);
                    update_settings_file(
                        SettingsUiFile::User,
                        Some(key),
                        window,
                        cx,
                        move |content, cx| {
                            (field.write)(content, Some(text), cx);
                        },
                    )
                    .log_err();
                } else {
                    save(key, window, cx, move |config| {
                        let paths = config.installations.get_or_insert_default();
                        if !paths.contains(&path) {
                            paths.push(path);
                        }
                    });
                }
            })?;
            Ok(())
        })
        .detach_and_log_err(cx);
}

fn path_label(key: &'static str, text: String, color: Color) -> impl IntoElement {
    div()
        .id(format!("{key}-path"))
        .min_w_0()
        .flex_1()
        .overflow_hidden()
        .child(
            Label::new(text.clone())
                .size(LabelSize::Small)
                .color(color)
                .truncate_middle(),
        )
        .tooltip(Tooltip::text(text))
}

fn path_action(button: IconButton, cx: &App) -> Div {
    h_flex()
        .flex_none()
        .w(DynamicSpacing::Base32.px(cx) + px(6.))
        .justify_center()
        .child(
            button
                .icon_size(IconSize::Small)
                .icon_color(Color::Muted)
                .tab_index(0_isize),
        )
}

fn installation_entry(
    label: String,
    path: String,
    selected: bool,
    icon: IconName,
    select: impl Fn(&mut Window, &mut App) + 'static,
) -> ui::ContextMenuEntry {
    ui::ContextMenuEntry::new(label)
        .icon(icon)
        .icon_size(IconSize::Small)
        .toggleable(ui::IconPosition::End, selected)
        .documentation_aside(ui::DocumentationSide::Left, move |_| {
            Label::new(path.clone())
                .size(LabelSize::Small)
                .into_any_element()
        })
        .handler(select)
}

impl SettingsWindow {
    #[cfg(feature = "test-support")]
    pub fn test_maven_project_scope(&self) -> bool {
        self.current_page().title == "Maven"
            && matches!(self.current_file, SettingsUiFile::Project(_))
            && self.visible_page_items().all(
                |(_, item)| !matches!(item, SettingsPageItem::SettingItem(item) if is_path(item)),
            )
    }

    #[cfg(feature = "test-support")]
    pub fn test_maven_controls(&self) -> (bool, bool, bool) {
        (
            self.maven.picker.is_deployed(),
            self.maven.advanced,
            self.maven.editing.contains("maven.settings"),
        )
    }

    #[cfg(feature = "test-support")]
    pub fn test_maven_home(&self) -> Option<PathBuf> {
        let preview = self.maven.preview.as_ref()?;
        preview.version.as_ref()?;
        preview.paths.get("maven.home").cloned()
    }

    pub(super) fn refresh_maven_preview(&mut self, cx: &mut Context<Self>) {
        let project = self.active_project(cx);
        let store = project
            .as_ref()
            .and_then(|project| project.read(cx).maven_store().cloned());
        let mut input = None;
        self.maven.roots.clear();
        if let Some(store) = store {
            if self.maven.observer.as_ref().map(|(id, _)| *id) != Some(store.entity_id()) {
                self.maven.observer = Some((
                    store.entity_id(),
                    cx.observe(&store, |_, _, cx| cx.notify()),
                ));
            }
            self.maven.roots = store
                .read(cx)
                .roots()
                .filter(|root| !store.read(cx).excluded(&root.directory))
                .map(|root| root.directory.clone())
                .collect();
            if let Some(root) = self
                .maven
                .selected
                .as_ref()
                .filter(|path| self.maven.roots.contains(path))
                .or_else(|| self.maven.roots.first())
            {
                input = store.update(cx, |store, cx| store.preview_input(root, cx));
            }
        }
        let mut input = input.unwrap_or_else(|| {
            let config = self
                .changes
                .content(&SettingsUiFile::User, cx)
                .and_then(|settings| settings.project.maven.clone())
                .unwrap_or_default();
            let excluded = project
                .iter()
                .flat_map(|project| project.read(cx).visible_worktrees(cx))
                .map(|tree| tree.read(cx).abs_path().to_path_buf())
                .collect();
            PreviewInput::system(config, project::java_runtime::jdk_settings(cx), excluded)
        });
        if self.changes.modified(&SettingsUiFile::User) {
            input.config = self
                .changes
                .content(&SettingsUiFile::User, cx)
                .and_then(|content| content.project.maven.clone())
                .unwrap_or_default();
        }
        if self.maven.input.as_ref() == Some(&input) {
            return;
        }
        self.maven.input = Some(input.clone());
        self.maven.preview = None;
        self.maven.task = Some(cx.spawn(async move |this, cx| {
            let preview = cx.background_spawn(async move { input.inspect() }).await;
            this.update(cx, |this, cx| {
                this.maven.preview = Some(preview);
                cx.notify();
            })
            .log_err();
        }));
    }

    pub(super) fn render_maven_disclosure(&self, cx: &mut Context<Self>) -> AnyElement {
        let expanded = self.maven.advanced;
        h_flex()
            .px_8()
            .py_2()
            .child(
                Button::new("advanced-maven", ui::t("Advanced Maven paths"))
                    .start_icon(
                        Icon::new(if expanded {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .size(IconSize::Small),
                    )
                    .tab_index(0_isize)
                    .on_click(cx.listener(|this, _, _, cx| {
                        let offset = this.list_state.logical_scroll_top();
                        this.maven.advanced = !this.maven.advanced;
                        this.reset_list_state();
                        this.list_state.scroll_to(offset);
                        cx.notify();
                    })),
            )
            .into_any_element()
    }

    fn home_picker(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let preview = self.maven.preview.as_ref();
        let config = self.maven.input.as_ref().map(|input| &input.config);
        let wrapper = config.is_some_and(|config| config.require_wrapper == Some(true));
        let home = config.and_then(|config| config.home.as_deref());
        let automatic = !wrapper
            && home.is_none()
            && config.is_none_or(|config| config.use_wrapper != Some(false));
        let mode = if wrapper {
            ui::t("Use Maven Wrapper")
        } else if automatic {
            ui::t("Automatic")
        } else if home.is_none() {
            ui::t("System")
        } else {
            ui::t("Custom")
        };
        let menu = ContextMenu::build(window, cx, |menu, _, _| {
            let mut menu = menu
                .toggleable_entry(
                    ui::t("Automatic"),
                    automatic,
                    ui::IconPosition::End,
                    None,
                    |window, cx| set_home(None, false, window, cx),
                )
                .toggleable_entry(
                    ui::t("Use Maven Wrapper"),
                    wrapper,
                    ui::IconPosition::End,
                    None,
                    |window, cx| set_home(None, true, window, cx),
                )
                .toggleable_entry(
                    ui::t("System"),
                    !automatic && !wrapper && home.is_none(),
                    ui::IconPosition::End,
                    None,
                    |window, cx| {
                        finish_draft("maven.home", window, cx);
                        save("maven.home", window, cx, |config| {
                            config.home = None;
                            config.require_wrapper = None;
                            config.use_wrapper = Some(false);
                        })
                    },
                );
            if let Some(preview) = preview
                && !preview.installations.is_empty()
            {
                menu = menu.separator();
                for item in &preview.installations {
                    let path = item.home.display().to_string();
                    let mut label = format!("Maven {} · {}", item.version, ui::t(item.source));
                    if preview.installations.iter().any(|other| {
                        other.home != item.home
                            && other.version == item.version
                            && other.source == item.source
                    }) {
                        label.push_str(&format!(
                            " · {}",
                            util::truncate_and_remove_front(&path, 24)
                        ));
                    }
                    menu = menu.item(installation_entry(
                        label,
                        path.clone(),
                        home.is_some()
                            && !wrapper
                            && preview.paths.get("maven.home") == Some(&item.home),
                        IconName::Maven,
                        move |window, cx| set_home(Some(path.clone()), false, window, cx),
                    ));
                }
            }
            menu.separator().item(
                ui::ContextMenuEntry::new(ui::t("Choose Maven installation…"))
                    .icon(IconName::FolderOpen)
                    .icon_size(IconSize::Small)
                    .handler(|window, cx| browse("maven.home", None, window, cx)),
            )
        });
        let label = match preview.and_then(|preview| preview.version.as_ref()) {
            Some(version) => format!("{mode} · Maven {version}"),
            None => mode.to_owned(),
        };
        DropdownMenu::new("maven-home-picker", label, menu)
            .handle(self.maven.picker.clone())
            .aria_label(ui::t("Maven home"))
            .style(DropdownStyle::Outlined)
            .tab_index(0)
            .into_any_element()
    }

    pub(super) fn render_maven_path(
        &self,
        item: &SettingItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let Some(field) = item
            .field
            .as_any()
            .downcast_ref::<SettingField<String>>()
            .copied()
        else {
            return v_flex().id("missing-path");
        };
        let key = field.json_path.unwrap_or_default();
        let title = ui::t(item.title);
        let preview = self.maven.preview.as_ref();
        let current = self.maven.input.as_ref();
        let stored = self
            .changes
            .content(&SettingsUiFile::User, cx)
            .and_then(field.pick)
            .cloned();
        let resolved = preview
            .and_then(|preview| preview.paths.get(key))
            .map(|path| path.display().to_string());
        let error = preview.is_some_and(|preview| preview.errors.contains(&key));
        let home = key == "maven.home";
        let editing = !home && stored.is_some() || self.maven.editing.contains(key);
        let mut heading = h_flex().gap_2().min_w_0().child(Label::new(title));
        let mut controls = h_flex().flex_none().gap_1();
        if home && self.maven.roots.len() > 1 {
            let selected = current.map(|input| input.directory.as_path());
            let this = cx.weak_entity();
            let menu = ContextMenu::build(window, cx, |mut menu, _, _| {
                for root in &self.maven.roots {
                    let this = this.clone();
                    let root = root.clone();
                    menu = menu.toggleable_entry(
                        root.display().to_string(),
                        selected == Some(root.as_path()),
                        ui::IconPosition::End,
                        None,
                        move |_, cx| {
                            this.update(cx, |this, cx| {
                                this.maven.selected = Some(root.clone());
                                cx.notify();
                            })
                            .log_err();
                        },
                    );
                }
                menu
            });
            let label = selected
                .and_then(|root| root.file_name())
                .and_then(|name| name.to_str())
                .unwrap_or(ui::t("Project"));
            heading = heading.child(
                DropdownMenu::new("maven-root", util::truncate_and_trailoff(label, 18), menu)
                    .aria_label(ui::t("Project"))
                    .trigger_tooltip(Tooltip::text(label.to_owned()))
                    .tab_index(0),
            );
        }
        if home {
            controls = controls
                .child(self.home_picker(window, cx))
                .child(path_action(
                    IconButton::new("maven-refresh", IconName::RotateCw)
                        .aria_label(ui::t("Detect again"))
                        .tooltip(Tooltip::text(ui::t("Detect again")))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.maven.clear_preview();
                            cx.notify();
                        })),
                    cx,
                ));
        } else {
            if key.ends_with("_java_home")
                && let Some(preview) = preview
                && !preview.jdks.is_empty()
            {
                let menu = ContextMenu::build(window, cx, |mut menu, _, _| {
                    for jdk in &preview.jdks {
                        let path = jdk.home.display().to_string();
                        menu = menu.item(installation_entry(
                            format!("JDK {} · {}", jdk.version, jdk.vendor),
                            path.clone(),
                            resolved.as_ref() == Some(&path),
                            IconName::Folder,
                            move |window, cx| {
                                let path = path.clone();
                                finish_draft(key, window, cx);
                                update_settings_file(
                                    SettingsUiFile::User,
                                    Some(key),
                                    window,
                                    cx,
                                    move |settings, cx| (field.write)(settings, Some(path), cx),
                                )
                                .log_err();
                            },
                        ));
                    }
                    menu
                });
                controls = controls.child(
                    DropdownMenu::new(format!("{key}-jdk"), ui::t("Detected JDKs"), menu)
                        .aria_label(title)
                        .tab_index(0),
                );
            }
            controls = controls.child(
                Switch::new(
                    format!("{key}-override"),
                    if editing {
                        ToggleState::Selected
                    } else {
                        ToggleState::Unselected
                    },
                )
                .label(ui::t("Override"))
                .label_position(ui::SwitchLabelPosition::Start)
                .label_color(Color::Muted)
                .aria_label(format!("{} · {title}", ui::t("Override")))
                .tab_index(0_isize)
                .label_size(LabelSize::Small)
                .on_click(cx.listener(
                    move |this, state: &ToggleState, window, cx| {
                        if *state == ToggleState::Selected {
                            this.maven.editing.insert(key);
                        } else {
                            this.maven.finish_edit(key);
                            update_settings_file(
                                SettingsUiFile::User,
                                Some(key),
                                window,
                                cx,
                                move |settings, cx| (field.write)(settings, None, cx),
                            )
                            .log_err();
                        }
                        cx.notify();
                    },
                )),
            );
        }
        let mut body = v_flex()
            .id(key)
            .w_full()
            .min_w_0()
            .gap_1()
            .drag_over::<gpui::ExternalPaths>(|style, _, _, cx| {
                style.bg(cx.theme().colors().element_selected)
            })
            .on_drop(
                cx.listener(move |this, paths: &gpui::ExternalPaths, _, cx| {
                    if let [path] = paths.paths()
                        && let Some(value) = path.to_str()
                    {
                        this.maven.dropped.insert(key, value.to_owned());
                        this.maven.editing.insert(key);
                        *this.maven.edit_revision.entry(key).or_default() += 1;
                        cx.notify();
                    }
                }),
            )
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .flex_wrap()
                    .gap_1()
                    .child(heading)
                    .child(controls.ml_auto()),
            );
        let mut path = h_flex().w_full().min_w_0().gap_1();
        if editing {
            path = path.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .on_action(cx.listener(move |this, _: &menu::Cancel, _, cx| {
                        this.maven.finish_edit(key);
                        cx.stop_propagation();
                        cx.notify();
                    }))
                    .child(
                        SettingsInputField::new((
                            key,
                            self.maven
                                .edit_revision
                                .get(key)
                                .copied()
                                .unwrap_or_default(),
                        ))
                        .with_initial_text(
                            self.maven
                                .dropped
                                .get(key)
                                .cloned()
                                .or_else(|| stored.clone())
                                .or_else(|| resolved.clone())
                                .unwrap_or_default(),
                        )
                        .aria_label(title)
                        .tab_index(0)
                        .fill_width()
                        .when(self.maven.editing.contains(key), |input| {
                            input.focus_on_create()
                        })
                        .display_confirm_button()
                        .on_confirm(move |value, window, cx| {
                            if home {
                                set_home(
                                    value.filter(|path| !path.trim().is_empty()),
                                    false,
                                    window,
                                    cx,
                                );
                            } else {
                                finish_draft(key, window, cx);
                                update_settings_file(
                                    SettingsUiFile::User,
                                    Some(key),
                                    window,
                                    cx,
                                    move |settings, cx| (field.write)(settings, value, cx),
                                )
                                .log_err();
                            }
                        }),
                    ),
            );
        } else {
            let text = resolved.clone().or(stored.clone()).unwrap_or_else(|| {
                if preview.is_none() {
                    ui::t("Loading…")
                } else {
                    item.metadata
                        .as_ref()
                        .and_then(|metadata| metadata.placeholder)
                        .unwrap_or_default()
                }
                .to_owned()
            });
            path = path.child(path_label(key, text, Color::Muted));
            let source = if home && stored.is_none() {
                preview.and_then(|preview| preview.source)
            } else if key == "maven.local_repository" {
                preview.map(|preview| preview.repository_source)
            } else {
                None
            };
            if let Some(source) = source {
                path = path.child(
                    Label::new(ui::t(source))
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                );
            }
            if home {
                path = path.child(
                    IconButton::new("edit-maven-home", IconName::Pencil)
                        .icon_size(IconSize::Small)
                        .icon_color(Color::Muted)
                        .aria_label(ui::t("Edit Maven home"))
                        .tab_index(0_isize)
                        .tooltip(Tooltip::text(ui::t("Edit Maven home")))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.maven.editing.insert("maven.home");
                            cx.notify();
                        })),
                );
            }
        }
        body = body.child(
            path.child(path_action(
                IconButton::new(format!("{key}-browse"), IconName::FolderOpen)
                    .aria_label(format!("{} · {title}", ui::t("Select Maven path")))
                    .tooltip(Tooltip::text(ui::t("Select Maven path")))
                    .on_click(move |_, window, cx| browse(key, Some(field), window, cx)),
                cx,
            )),
        );
        if error {
            let warning = if home {
                ui::t("Maven unavailable. Check the installation or Wrapper.")
            } else {
                ui::t("Check the path and file format.")
            };
            body = body.child(
                Label::new(warning)
                    .size(LabelSize::Small)
                    .color(Color::Error),
            );
        }
        if home
            && let Some(preview) = preview
            && !preview.config_options.is_empty()
        {
            body = body.child(
                Label::new(format!(
                    ".mvn/maven.config  ·  {}",
                    preview.config_options.join("  ")
                ))
                .size(LabelSize::Small)
                .color(Color::Muted),
            );
        }
        if key.ends_with("_java_home")
            && stored.is_some()
            && resolved.is_some()
            && stored != resolved
            && !error
        {
            body = body.child(path_label(
                "effective-jdk",
                format!(
                    "{}: {}",
                    ui::t("Effective JDK"),
                    resolved.unwrap_or_default()
                ),
                Color::Accent,
            ));
        }
        body
    }
}

pub(super) fn test_option<T: Copy + PartialEq + Send + Sync>(
    changes: &SettingsChanges,
    field: SettingField<T>,
    file: SettingsUiFile,
    title: &'static str,
    values: &'static [T],
    labels: &'static [&'static str],
    cx: &App,
) -> AnyElement {
    let selected = changes
        .content(&file, cx)
        .and_then(field.pick)
        .and_then(|current| values.iter().position(|value| value == current))
        .map_or(0, |index| index + 1);
    EnumVariantDropdown::new_indexed(
        field.json_path.unwrap_or("maven-test-option"),
        selected,
        labels,
        move |index, window, cx| {
            let value = index
                .checked_sub(1)
                .and_then(|index| values.get(index))
                .copied();
            update_settings_file(
                file.clone(),
                field.json_path,
                window,
                cx,
                move |settings, cx| (field.write)(settings, value, cx),
            )
            .log_err();
        },
    )
    .tab_index(0)
    .title_case(false)
    .aria_label(title)
    .into_any_element()
}

pub(super) fn render_list(
    settings: &SettingsWindow,
    item: &SettingItem,
    field: SettingField<Vec<PathBuf>>,
    _: SettingsUiFile,
    _: Option<&SettingsFieldMetadata>,
    _: bool,
    _: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> Stateful<Div> {
    let key = field.json_path.unwrap_or_default();
    let paths = settings
        .changes
        .content(&SettingsUiFile::User, cx)
        .and_then(field.pick)
        .cloned()
        .unwrap_or_default();
    let installations = key == "maven.installations";
    let mut heading = h_flex()
        .justify_between()
        .child(Label::new(ui::t(item.title)));
    if installations {
        heading = heading.child(
            Button::new("add-installation", ui::t("Add"))
                .tab_index(0_isize)
                .start_icon(Icon::new(IconName::Plus).size(IconSize::Small))
                .on_click(move |_, window, cx| browse(key, None, window, cx)),
        );
    } else if paths.is_empty() {
        heading = heading.child(Label::new(ui::t("No entries")).color(Color::Muted));
    }
    v_flex()
        .id(key)
        .w_full()
        .gap_1()
        .child(heading)
        .children(paths.into_iter().enumerate().map(|(index, path)| {
            h_flex()
                .id((key, index))
                .gap_2()
                .child(path_label(key, path.display().to_string(), Color::Muted))
                .child(
                    Button::new(
                        ("remove-path", index),
                        if installations {
                            ui::t("Remove")
                        } else {
                            ui::t("Restore")
                        },
                    )
                    .tab_index(0_isize)
                    .on_click(move |_, window, cx| {
                        let path = path.clone();
                        update_settings_file(
                            SettingsUiFile::User,
                            Some(key),
                            window,
                            cx,
                            move |settings, cx| {
                                let mut paths = (field.pick)(settings).cloned().unwrap_or_default();
                                paths.retain(|entry| entry != &path);
                                (field.write)(settings, (!paths.is_empty()).then_some(paths), cx);
                            },
                        )
                        .log_err();
                    }),
                )
        }))
}
