use super::*;
use gpui::PathPromptOptions;
use project::maven::{
    MavenStatus,
    environment::{Preview, PreviewInput},
};
use project::trusted_worktrees::{TrustedWorktrees, TrustedWorktreesEvent, WorktreeTrustVersion};
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PreviewIssue {
    Unavailable,
    Restricted,
}

impl PreviewIssue {
    fn message(self) -> &'static str {
        match self {
            Self::Unavailable => {
                ui::t("Maven project unavailable. Reopen it from Project Structure.")
            }
            Self::Restricted => ui::t("Trust this project to preview its Maven environment."),
        }
    }
}

pub(super) struct Target {
    owner: WeakEntity<Workspace>,
    tree: Option<WeakEntity<Worktree>>,
    directory: PathBuf,
    reactor: Option<PathBuf>,
}

impl Target {
    pub(super) fn capture(
        owner: WeakEntity<Workspace>,
        project: &Project,
        directory: PathBuf,
        cx: &App,
    ) -> Self {
        // Opening a settings window is deferred. A worktree reopened at the same
        // path, or another workspace in the same window, is a different target.
        let pom = directory.join("pom.xml");
        let tree = directory
            .is_absolute()
            .then(|| project.find_project_path(&pom, cx))
            .flatten()
            .and_then(|path| project.worktree_for_id(path.worktree_id, cx))
            .map(|tree| tree.downgrade());
        let reactor = project
            .maven_store()
            .and_then(|store| store.read(cx).target_for_pom(&pom))
            .map(|(root, _)| root.directory.clone());
        Self {
            owner,
            tree,
            directory,
            reactor,
        }
    }

    fn project(&self, cx: &App) -> Option<Entity<Project>> {
        Some(self.owner.upgrade()?.read(cx).project().clone())
    }

    fn preview_input(
        &mut self,
        cx: &mut App,
    ) -> Result<(PreviewInput, WorktreeTrustVersion), PreviewIssue> {
        let project = self.project(cx).ok_or(PreviewIssue::Unavailable)?;
        let project = project.read(cx);
        let tree = self
            .tree
            .as_ref()
            .and_then(|tree| tree.upgrade())
            .ok_or(PreviewIssue::Unavailable)?;
        let worktree = tree.read(cx);
        let id = worktree.id();
        let has_pom = |directory: &Path| {
            project
                .find_project_path(directory.join("pom.xml"), cx)
                .filter(|path| path.worktree_id == id)
                .is_some_and(|path| {
                    worktree
                        .entry_for_path(&path.path)
                        .is_some_and(|entry| entry.is_file())
                        && path.path.ancestors().all(|ancestor| {
                            worktree.entry_for_path(ancestor).is_some_and(|entry| {
                                !entry.is_ignored
                                    && !entry.is_private
                                    && !entry.is_hidden
                                    && !entry.is_external
                                    && entry.canonical_path.is_none()
                            })
                        })
                })
        };
        if !project.is_local()
            || project.is_shared()
            || !worktree.is_local()
            || !worktree.is_visible()
            || worktree.is_single_file()
            || project.worktree_for_id(id, cx).as_ref() != Some(&tree)
            || !has_pom(&self.directory)
        {
            return Err(PreviewIssue::Unavailable);
        }
        let access = changes::ProjectSettingsTarget::grant(project, id, cx)
            .ok_or(PreviewIssue::Restricted)?;
        let store = project.maven_store().map(|store| store.read(cx));
        let reactor = store.and_then(|model| {
            model
                .target_for_pom(&self.directory.join("pom.xml"))
                .map(|(reactor, _)| reactor)
        });
        let directory = match reactor {
            Some(root) => {
                if root.status == MavenStatus::Restricted {
                    return Err(PreviewIssue::Restricted);
                }
                if self
                    .reactor
                    .as_ref()
                    .is_some_and(|previous| previous != &root.directory)
                    || root.directory != self.directory && !has_pom(&root.directory)
                {
                    return Err(PreviewIssue::Unavailable);
                }
                self.reactor
                    .get_or_insert_with(|| root.directory.clone())
                    .as_path()
            }
            None if self.reactor.is_some() => return Err(PreviewIssue::Unavailable),
            None => self.directory.as_path(),
        };
        let input = project
            .maven_preview_input(id, directory, cx)
            .filter(|input| input.root == tree.read(cx).abs_path())
            .ok_or(PreviewIssue::Unavailable)?;
        Ok((input, access))
    }
}

#[derive(Default)]
pub(super) struct State {
    input: Option<PreviewInput>,
    preview: Option<Preview>,
    task: Option<Task<()>>,
    target: Option<Target>,
    access: Option<WorktreeTrustVersion>,
    issue: Option<PreviewIssue>,
    target_subscriptions: Vec<Subscription>,
    observer: Option<(gpui::EntityId, Subscription)>,
    roots: Vec<PathBuf>,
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

    fn cancel_preview(&mut self) {
        self.input = None;
        self.task = None;
        self.preview = None;
        self.access = None;
    }

    pub fn clear_preview(&mut self) {
        self.cancel_preview();
        self.issue = None;
        self.observer = None;
        self.roots.clear();
    }

    pub(super) fn reset_target(&mut self) {
        if self.target.take().is_some() {
            self.target_subscriptions.clear();
            self.clear_preview();
        }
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
    pub fn test_maven_target(&self) -> Option<&Path> {
        self.maven
            .target
            .as_ref()
            .map(|target| target.directory.as_path())
    }

    #[cfg(feature = "test-support")]
    pub fn test_maven_home(&self) -> Option<PathBuf> {
        let preview = self.maven.preview.as_ref()?;
        preview.version.as_ref()?;
        preview.paths.get("maven.home").cloned()
    }

    pub(super) fn select_maven_target(&mut self, target: Target, cx: &mut Context<Self>) {
        self.maven.clear_preview();
        self.maven.picker.hide(cx);
        let subscriptions = &mut self.maven.target_subscriptions;
        subscriptions.clear();
        if let Some(owner) = target.owner.upgrade() {
            subscriptions.push(cx.observe_release(&owner, |this, _, cx| {
                this.maven.clear_preview();
                cx.notify();
            }));
            let project = owner.read(cx).project().clone();
            // Maven discovery is debounced and may not even be running yet.
            // Do not retain results while waiting for its next notification.
            subscriptions.push(cx.subscribe(&project, |_, _, event, cx| {
                if matches!(
                    event,
                    project::Event::WorktreeRemoved(_)
                        | project::Event::RemoteIdChanged(_)
                        | project::Event::Closed
                ) {
                    cx.notify();
                }
            }));
            if let Some(trust) = TrustedWorktrees::try_get_global(cx) {
                let store = project.read(cx).worktree_store().downgrade();
                subscriptions.push(cx.subscribe(&trust, move |_, _, event, cx| {
                    let (TrustedWorktreesEvent::Restricted(changed, _)
                    | TrustedWorktreesEvent::Trusted(changed, _)) = event;
                    if *changed == store {
                        cx.notify();
                    }
                }));
            }
        }
        self.maven.target = Some(target);
        cx.notify();
    }

    pub(super) fn refresh_maven_preview(&mut self, cx: &mut Context<Self>) {
        let project = match &self.maven.target {
            Some(target) => target.project(cx),
            None => self.active_project(cx),
        };
        let store = project
            .as_ref()
            .and_then(|project| project.read(cx).maven_store().cloned());
        self.maven.roots.clear();
        if let Some(store) = &store {
            if self.maven.observer.as_ref().map(|(id, _)| *id) != Some(store.entity_id()) {
                self.maven.observer =
                    Some((store.entity_id(), cx.observe(store, |_, _, cx| cx.notify())));
            }
            self.maven.roots = store
                .read(cx)
                .roots()
                .filter(|root| !store.read(cx).excluded(&root.directory))
                .map(|root| root.directory.clone())
                .collect();
        } else {
            self.maven.observer = None;
        }
        let (input, access) = if let Some(target) = &mut self.maven.target {
            match target.preview_input(cx) {
                Ok((input, access)) => (Some(input), Some(access)),
                Err(issue) => {
                    self.maven.cancel_preview();
                    if self.maven.issue != Some(issue) {
                        self.maven.picker.hide(cx);
                    }
                    self.maven.issue = Some(issue);
                    return;
                }
            }
        } else {
            let input = store.and_then(|store| {
                let root = self.maven.roots.first()?;
                store.update(cx, |store, cx| store.preview_input(root, cx))
            });
            (input, None)
        };
        self.maven.issue = None;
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
        if self.maven.input.as_ref() == Some(&input) && self.maven.access == access {
            return;
        }
        self.maven.access = access;
        self.maven.input = Some(input.clone());
        self.maven.preview = None;
        self.maven.task = Some(cx.spawn(async move |this, cx| {
            let preview = cx.background_spawn(async move { input.inspect() }).await;
            this.update(cx, |this, cx| {
                // A revoke followed by a grant may be coalesced into a single frame.
                if let Some(target) = &mut this.maven.target
                    && !target
                        .preview_input(cx)
                        .is_ok_and(|(_, current)| Some(current) == access)
                {
                    this.maven.cancel_preview();
                } else {
                    this.maven.preview = Some(preview);
                }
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
        let config = self
            .maven
            .input
            .as_ref()
            .map(|input| &input.config)
            .or_else(|| {
                self.changes
                    .content(&SettingsUiFile::User, cx)?
                    .project
                    .maven
                    .as_ref()
            });
        let wrapper = config.is_some_and(|config| config.require_wrapper == Some(true));
        let has_home = config.is_some_and(|config| config.home.is_some());
        let automatic =
            !wrapper && !has_home && config.is_none_or(|config| config.use_wrapper != Some(false));
        let mode = if wrapper {
            ui::t("Use Maven Wrapper")
        } else if automatic {
            ui::t("Automatic")
        } else if !has_home {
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
                    !automatic && !wrapper && !has_home,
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
                        has_home && !wrapper && preview.paths.get("maven.home") == Some(&item.home),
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
        if home
            && (self.maven.roots.len() > 1
                || (self.maven.issue.is_some() && !self.maven.roots.is_empty()))
        {
            let selected = current
                .map(|input| input.directory.as_path())
                .filter(|path| !path.as_os_str().is_empty());
            let this = cx.weak_entity();
            let owner = match &self.maven.target {
                Some(target) => Some(target.owner.clone()),
                None => self.original_window.and_then(|handle| {
                    handle
                        .read(cx)
                        .ok()
                        .map(|multi| multi.workspace().downgrade())
                }),
            };
            let menu = ContextMenu::build(window, cx, |mut menu, _, _| {
                for root in &self.maven.roots {
                    let this = this.clone();
                    let root = root.clone();
                    let owner = owner.clone();
                    menu = menu.toggleable_entry(
                        root.display().to_string(),
                        selected == Some(root.as_path()),
                        ui::IconPosition::End,
                        None,
                        move |_, cx| {
                            this.update(cx, |this, cx| {
                                if let Some(owner) =
                                    owner.as_ref().and_then(|owner| owner.upgrade())
                                {
                                    let target = Target::capture(
                                        owner.downgrade(),
                                        owner.read(cx).project().read(cx),
                                        root.clone(),
                                        cx,
                                    );
                                    this.select_maven_target(target, cx);
                                }
                            })
                            .log_err();
                        },
                    );
                }
                menu
            });
            let label = selected
                .map(|root| root.display().to_string())
                .unwrap_or_else(|| ui::t("Choose a project root").to_owned());
            heading = heading.child(
                DropdownMenu::new(
                    "maven-root",
                    util::truncate_and_remove_front(&label, 24),
                    menu,
                )
                .aria_label(ui::t("Project"))
                .aria_value(label.clone())
                .trigger_tooltip(Tooltip::text(label))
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
        if home && let Some(issue) = self.maven.issue {
            let message = issue.message();
            body = body.child(
                div()
                    .id("maven-preview-issue")
                    .role(Role::Alert)
                    .aria_label(message)
                    .child(
                        Label::new(message)
                            .size(LabelSize::Small)
                            .color(Color::Warning),
                    ),
            );
        } else if home
            && self.maven.target.is_some()
            && self.maven.roots.len() <= 1
            && let Some(input) = current
        {
            let root = input.directory.display().to_string();
            body = body.child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .gap_2()
                    .child(
                        Label::new(ui::t("Build root"))
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .child(path_label("maven-root", root, Color::Default)),
            );
        }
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
                if self.maven.issue.is_some() || error {
                    ui::t("Unavailable")
                } else if preview.is_none() {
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

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use project::trusted_worktrees::{self, PathTrust};

    struct Fixture {
        source: WindowHandle<MultiWorkspace>,
        owner: Entity<Workspace>,
        project: Entity<Project>,
        settings: WindowHandle<SettingsWindow>,
        directory: PathBuf,
        tree: WorktreeId,
    }

    impl Fixture {
        async fn new(cx: &mut TestAppContext) -> Self {
            let (source, _) = crate::test::keymap_settings_source(cx).await;
            let app = cx.update(|cx| {
                trusted_worktrees::init(Default::default(), cx);
                AppState::global(cx)
            });
            let first = Path::new(util::path!("/first/service"));
            let second = Path::new(util::path!("/second/service"));
            for root in [first, second] {
                app.fs
                    .as_fake()
                    .insert_tree(root, serde_json::json!({"pom.xml": "<project/>"}))
                    .await;
            }
            let project =
                Project::test_with_worktree_trust(app.fs.clone(), [first, second], cx).await;
            let tree = project.read_with(cx, |project, cx| {
                project
                    .find_project_path(second, cx)
                    .expect("second root")
                    .worktree_id
            });
            let owner = source
                .update(cx, |multi, window, cx| {
                    let owner = cx.new(|cx| Workspace::new(None, project.clone(), app, window, cx));
                    multi.add(owner.clone(), window, cx);
                    assert_ne!(multi.workspace(), &owner);
                    owner
                })
                .expect("source workspace");
            let settings =
                cx.add_window(|window, cx| SettingsWindow::new(Some(source), window, cx));
            settings
                .update(cx, |settings, window, cx| {
                    settings.stage(
                        SettingsUiFile::User,
                        |content, _| {
                            let config = content.project.maven.get_or_insert_default();
                            config.require_wrapper = Some(true);
                            config.settings = Some(util::path!("/fixture/settings.xml").into());
                            config.global_settings =
                                Some(util::path!("/fixture/global.xml").into());
                            config.toolchains = Some(util::path!("/fixture/toolchains.xml").into());
                            config.global_toolchains =
                                Some(util::path!("/fixture/tools.xml").into());
                        },
                        cx,
                    );
                    select_settings_file_target(
                        SettingsFileTarget::Project(tree),
                        settings,
                        window,
                        cx,
                    );
                    assert!(matches!(settings.current_file, SettingsUiFile::Project(_)));
                })
                .expect("unapplied draft");
            let fixture = Self {
                source,
                owner,
                project,
                settings,
                directory: second.to_owned(),
                tree,
            };
            fixture.set_trust(true, cx);
            fixture
        }

        fn set_trust(&self, granted: bool, cx: &mut TestAppContext) {
            let store = self
                .project
                .read_with(cx, |project, _| project.worktree_store());
            let trust = cx.read(|cx| TrustedWorktrees::try_get_global(cx).expect("trust store"));
            trust.update(cx, |trusted, cx| {
                let paths = collections::HashSet::from_iter([PathTrust::Worktree(self.tree)]);
                if granted {
                    trusted.trust(&store, paths, cx);
                } else {
                    trusted.restrict(store.downgrade(), paths, cx);
                }
            });
            cx.run_until_parked();
        }

        fn discover(&self, cx: &mut TestAppContext) {
            self.project.update(cx, |project, cx| project.maven(cx));
            cx.run_until_parked();
            cx.executor().advance_clock(Duration::from_millis(500));
            cx.run_until_parked();
        }

        fn open(&self, cx: &mut TestAppContext) {
            self.source
                .update(cx, |_, window, cx| {
                    self.owner.update(cx, |workspace, cx| {
                        open_maven_settings_for_root(workspace, self.directory.clone(), window, cx);
                    });
                })
                .expect("source window");
            cx.run_until_parked();
        }

        fn check(&self, issue: Option<PreviewIssue>, cx: &TestAppContext) {
            self.settings
                .read_with(cx, |settings, cx| {
                    assert_eq!(settings.current_page().title, "Maven");
                    assert_eq!(settings.current_file, SettingsUiFile::User);
                    assert!(settings.changes.modified(&SettingsUiFile::User));
                    assert!(!settings.changes.saving);
                    assert_eq!(settings.maven.issue, issue);
                    if issue.is_some() {
                        assert!(settings.maven.input.is_none());
                        assert!(settings.maven.preview.is_none());
                        assert!(settings.maven.task.is_none());
                    } else {
                        let input = settings.maven.input.as_ref().expect("targeted preview");
                        assert_eq!(input.directory, self.directory);
                        assert_eq!(input.config.require_wrapper, Some(true));
                        assert!(settings.maven.preview.is_some());
                    }
                    assert!(
                        self.project
                            .read(cx)
                            .maven_store()
                            .is_none_or(|store| store.read(cx).running().is_none())
                    );
                })
                .expect("existing settings window");
        }
    }

    #[gpui::test]
    async fn maven_anchor_keeps_the_source_reactor_and_draft_across_trust_changes(
        cx: &mut TestAppContext,
    ) {
        let fixture = Fixture::new(cx).await;
        fixture.discover(cx);
        fixture.open(cx);
        fixture.check(None, cx);
        fixture.set_trust(false, cx);
        fixture.check(Some(PreviewIssue::Restricted), cx);
        fixture.set_trust(true, cx);
        fixture.check(None, cx);
        fixture
            .project
            .update(cx, |project, cx| project.remove_worktree(fixture.tree, cx));
        cx.run_until_parked();
        fixture.check(Some(PreviewIssue::Unavailable), cx);
        let (reopened, _) = fixture
            .project
            .update(cx, |project, cx| {
                project.find_or_create_worktree(&fixture.directory, true, cx)
            })
            .await
            .expect("reopen the same path");
        assert_ne!(reopened.read_with(cx, |tree, _| tree.id()), fixture.tree);
        fixture.discover(cx);
        fixture.check(Some(PreviewIssue::Unavailable), cx);
    }

    #[gpui::test]
    async fn maven_anchor_does_not_start_discovery_or_fall_back_to_the_first_root(
        cx: &mut TestAppContext,
    ) {
        let mut fixture = Fixture::new(cx).await;
        fixture.open(cx);
        fixture.check(None, cx);
        assert!(
            fixture
                .project
                .read_with(cx, |project, _| project.maven_store().is_none())
        );
        fixture.discover(cx);
        fixture.open(cx);
        fixture.check(None, cx);
        fixture.directory.push("missing");
        fixture.open(cx);
        fixture.check(Some(PreviewIssue::Unavailable), cx);
        cx.update(|cx| {
            open_settings_editor_to_page(
                "Maven",
                Some(SettingsFileTarget::User),
                Some(fixture.source),
                cx,
            );
        });
        cx.run_until_parked();
        fixture
            .settings
            .read_with(cx, |settings, _| {
                assert!(settings.maven.target.is_none());
                assert!(settings.maven.issue.is_none());
                let input = settings
                    .maven
                    .input
                    .as_ref()
                    .expect("ordinary system preview");
                assert!(input.directory.as_os_str().is_empty());
                assert_eq!(input.config.require_wrapper, Some(true));
            })
            .expect("normal settings reopen");
    }
}
