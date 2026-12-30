use super::*;
use project::maven::MavenAction;
use ui::ContextMenuEntry;
use workspace::notifications::NotifyTaskExt as _;

struct Reload {
    store: Entity<MavenStore>,
    buffer: Entity<language::Buffer>,
    project: gpui::WeakEntity<project::Project>,
}

pub(super) fn install_reload(
    editor: &mut Editor,
    _: Option<&mut Window>,
    cx: &mut Context<Editor>,
) {
    if !editor.mode().is_full() {
        return;
    }
    let Some(buffer) = editor.buffer().read(cx).as_singleton() else {
        return;
    };
    let Some(file) = buffer.read(cx).file() else {
        return;
    };
    if !file.is_local() || file.is_private() || file.file_name(cx) != "pom.xml" {
        return;
    }
    let Some(project) = editor.project() else {
        return;
    };
    let Some(store) = project.read(cx).maven_store().cloned() else {
        return;
    };
    cx.observe(&store, |_, _, cx| cx.notify()).detach();
    editor.register_addon(Reload {
        store,
        buffer,
        project: project.downgrade(),
    });
}

impl editor::Addon for Reload {
    fn to_any(&self) -> &dyn std::any::Any {
        self
    }

    fn render_document_overlay(&self, cx: &App) -> Option<AnyElement> {
        let project = self.project.upgrade()?;
        let buffer = self.buffer.read(cx);
        let file = buffer.file()?;
        let pom = project
            .read(cx)
            .absolute_path(&project::ProjectPath::from_file(file.as_ref(), cx), cx)?;
        let store = self.store.read(cx);
        let (root, _) = store.target_for_pom(&pom)?;
        if !store.enabled()
            || store.excluded(&root.directory)
            || root.status == MavenStatus::Restricted
            || store.running().is_some()
            || (!buffer.is_dirty() && !root.stale && root.model.is_some())
        {
            return None;
        }
        let label = if buffer.is_dirty() {
            ui::t("Save and load Maven changes")
        } else if root.model.is_none() {
            ui::t("Import Maven project")
        } else {
            ui::t("Load Maven changes")
        };
        let store = self.store.clone();
        Some(
            div()
                .absolute()
                .top_3()
                .right_5()
                .p_0p5()
                .rounded_md()
                .border_1()
                .border_color(cx.theme().colors().border)
                .bg(cx.theme().colors().elevated_surface_background)
                .shadow_sm()
                .occlude()
                .debug_selector(|| "maven-reload-pom".into())
                .child(
                    IconButton::new("maven-reload", IconName::Maven)
                        .icon_color(Color::Accent)
                        .indicator(ui::Indicator::dot().color(Color::Warning))
                        .aria_label(label)
                        .tooltip(Tooltip::text(label))
                        .tab_index(0_isize)
                        .on_click(move |_, window, cx| sync_pom(&store, &pom, window, cx)),
                )
                .into_any_element(),
        )
    }
}

pub(super) fn sync_pom(store: &Entity<MavenStore>, pom: &Path, window: &mut Window, cx: &mut App) {
    let Some(workspace) = Workspace::for_window(window, cx) else {
        return;
    };
    let project = workspace.read(cx).project().clone();
    if project.read(cx).maven_store() != Some(store) {
        return;
    }
    let Some((root, _)) = store.read(cx).target_for_pom(pom) else {
        return;
    };
    if store.read(cx).running().is_some()
        || root.status == MavenStatus::Restricted
        || store.read(cx).excluded(&root.directory)
    {
        return;
    }
    let directory = root.directory.clone();
    let buffer = project
        .read(cx)
        .find_project_path(pom, cx)
        .and_then(|path| project.read(cx).get_open_buffer(&path, cx))
        .filter(|buffer| buffer.read(cx).is_dirty());
    let Some(buffer) = buffer else {
        store.update(cx, |store, cx| store.sync(&directory, cx));
        return;
    };
    let store = store.clone();
    let pom = pom.to_owned();
    window
        .spawn(cx, async move |cx| {
            let task = project.update(cx, |project, cx| {
                anyhow::ensure!(
                    !buffer.read(cx).has_conflict(),
                    "{}",
                    ui::t("Resolve the POM conflict before syncing")
                );
                anyhow::Ok(project.save_buffer(buffer.clone(), cx))
            })?;
            task.await?;
            store.update(cx, |store, cx| {
                anyhow::ensure!(
                    !buffer.read(cx).is_dirty(),
                    "{}",
                    ui::t("Save and load Maven changes")
                );
                if store
                    .target_for_pom(&pom)
                    .is_some_and(|(root, _)| root.directory == directory)
                {
                    store.sync(&directory, cx);
                }
                anyhow::Ok(())
            })
        })
        .detach_and_notify_err(workspace.downgrade(), window, cx);
}

fn open_xml(
    store: &Entity<MavenStore>,
    directory: &Path,
    toolchains: bool,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(workspace) = Workspace::for_window(window, cx) else {
        return;
    };
    let project = workspace.read(cx).project().read(cx);
    if project.maven_store() != Some(store)
        || project.is_shared()
        || !store.read(cx).enabled()
        || store.read(cx).excluded(directory)
        || store
            .read(cx)
            .get(directory)
            .is_none_or(|root| root.status == MavenStatus::Restricted)
    {
        return;
    }
    let path = store.read(cx).user_xml(toolchains);
    let owner = workspace.downgrade();
    window
        .spawn(cx, async move |cx| {
            let path = path?;
            cx.background_spawn({
                let path = path.clone();
                async move {
                    use std::{fs, io::Write as _};
                    if !path.try_exists()? {
                        if let Some(parent) = path.parent() {
                            fs::create_dir_all(parent)?;
                        }
                        let mut options = fs::OpenOptions::new();
                        options.write(true).create_new(true);
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::OpenOptionsExt as _;
                            options.mode(0o600);
                        }
                        let mut file = options.open(path)?;
                        let tag = if toolchains { "toolchains" } else { "settings" };
                        writeln!(
                            file,
                            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<{tag}>\n</{tag}>"
                        )?;
                    }
                    anyhow::Ok(())
                }
            })
            .await?;
            owner
                .update_in(cx, |workspace, window, cx| {
                    anyhow::ensure!(
                        !workspace.project().read(cx).is_shared(),
                        "{}",
                        ui::t("Maven is unavailable in this workspace")
                    );
                    anyhow::Ok(workspace.open_abs_path(
                        path,
                        workspace::OpenOptions {
                            visible: Some(workspace::OpenVisible::None),
                            ..Default::default()
                        },
                        window,
                        cx,
                    ))
                })??
                .await?;
            anyhow::Ok(())
        })
        .detach_and_notify_err(workspace.downgrade(), window, cx);
}

fn change_link(directory: PathBuf, unlink: bool, restore: bool, window: &mut Window, cx: &mut App) {
    let Some(workspace) = Workspace::for_window(window, cx) else {
        return;
    };
    settings::update_settings_file(
        workspace.read(cx).app_state().fs.clone(),
        cx,
        move |settings, _| {
            let maven = settings.project.maven.get_or_insert_default();
            let paths = if unlink {
                &mut maven.unlinked_projects
            } else {
                &mut maven.ignored_projects
            };
            let paths = paths.get_or_insert_default();
            paths.retain(|path| path != &directory);
            if !restore {
                paths.push(directory);
            }
        },
    );
}

pub(super) fn project_links(
    mut menu: ContextMenu,
    panel: &MavenPanel,
    window: &Window,
    cx: &App,
) -> ContextMenu {
    let Some(workspace) = Workspace::for_window(window, cx) else {
        return menu;
    };
    let project = workspace.read(cx).project().read(cx);
    let store = panel.store.read(cx);
    let busy = panel.busy(cx);
    if let Some(root) = panel.current(cx).filter(|_| panel.module.is_none()) {
        let directory = root.directory.clone();
        let ignored = store.excluded(&directory);
        let label = if ignored {
            ui::t("Unignore project")
        } else {
            ui::t("Unlink Maven project")
        };
        menu = menu.item(
            ContextMenuEntry::new(label)
                .icon(if ignored {
                    IconName::Eye
                } else {
                    IconName::Dash
                })
                .disabled(busy)
                .handler(move |window, cx| {
                    change_link(directory.clone(), !ignored, ignored, window, cx)
                }),
        );
    }
    let candidates = store
        .settings()
        .unlinked_projects
        .iter()
        .flatten()
        .filter(|path| {
            project
                .find_project_path(path.join("pom.xml"), cx)
                .and_then(|path| project.entry_for_path(&path, cx))
                .is_some_and(|entry| {
                    entry.is_file() && !entry.is_private && !entry.is_external && !entry.is_ignored
                })
        })
        .cloned()
        .collect::<Vec<_>>();
    if !candidates.is_empty() {
        menu = menu.submenu_with_icon(
            ui::t("Link Maven project"),
            IconName::Plus,
            move |mut menu, _, _| {
                for directory in &candidates {
                    let directory = directory.clone();
                    menu = menu.item(
                        ContextMenuEntry::new(directory.display().to_string())
                            .disabled(busy)
                            .handler(move |window, cx| {
                                change_link(directory.clone(), true, true, window, cx)
                            }),
                    );
                }
                menu
            },
        );
    }
    menu
}

pub(super) fn downloads(
    mut menu: ContextMenu,
    store: &Entity<MavenStore>,
    directory: &Path,
    module: Option<String>,
    dependency: Option<&str>,
    disabled: bool,
) -> ContextMenu {
    for (label, sources, documentation) in [
        (ui::t("Download sources"), true, false),
        (ui::t("Download documentation"), false, true),
        (ui::t("Download sources and documentation"), true, true),
    ] {
        let store = store.clone();
        let directory = directory.to_owned();
        let module = module.clone();
        let dependency = dependency.map(str::to_owned);
        menu = menu.item(
            ContextMenuEntry::new(label)
                .icon(IconName::Download)
                .disabled(disabled)
                .handler(move |_, cx| {
                    store.update(cx, |store, cx| {
                        store.run_action(
                            &directory,
                            module.clone(),
                            MavenAction::Download {
                                sources,
                                documentation,
                                dependency: dependency.as_deref(),
                            },
                            cx,
                        )
                    })
                }),
        );
    }
    menu
}

pub(super) fn pom_menu(
    mut menu: ContextMenu,
    pom: &Path,
    window: &mut Window,
    cx: &mut App,
) -> ContextMenu {
    let Some(workspace) = Workspace::for_window(window, cx) else {
        return menu;
    };
    let project = workspace.read(cx).project().read(cx);
    let Some(store) = project.maven_store().cloned() else {
        return menu;
    };
    let state = store.read(cx);
    let Some(directory) = pom.parent() else {
        return menu;
    };
    if state.excluded(directory) {
        let unlink = state.unlinked(directory);
        let paths = if unlink {
            &state.settings().unlinked_projects
        } else {
            &state.settings().ignored_projects
        };
        if let Some(root) = paths
            .iter()
            .flatten()
            .find(|path| directory.starts_with(path))
            .cloned()
        {
            menu = menu.item(
                ContextMenuEntry::new(if unlink {
                    ui::t("Link Maven project")
                } else {
                    ui::t("Unignore project")
                })
                .icon(IconName::Plus)
                .handler(move |window, cx| change_link(root.clone(), unlink, true, window, cx)),
            );
        }
        return menu;
    }
    let Some((root, module)) = state.target_for_pom(pom) else {
        return menu.item(ContextMenuEntry::new(ui::t("Waiting for Maven…")).disabled(true));
    };
    let disabled = state.running().is_some() || root.status == MavenStatus::Restricted;
    let requires_sync = root.requires_sync() || (root.stale && module.is_some());
    let directory = root.directory.clone();
    let pom = pom.to_owned();
    menu = menu
        .item(
            ContextMenuEntry::new(ui::t("Sync project"))
                .icon(IconName::RotateCw)
                .disabled(disabled)
                .handler({
                    let store = store.clone();
                    move |window, cx| sync_pom(&store, &pom, window, cx)
                }),
        )
        .item(
            ContextMenuEntry::new(ui::t("Generate sources and update folders"))
                .icon(IconName::MavenLifecycle)
                .disabled(disabled || requires_sync)
                .handler({
                    let store = store.clone();
                    let directory = directory.clone();
                    let module = module.clone();
                    move |_, cx| {
                        store.update(cx, |store, cx| {
                            store.run_action(
                                &directory,
                                module.clone(),
                                MavenAction::GenerateSources,
                                cx,
                            )
                        })
                    }
                }),
        );
    if module.is_none() {
        menu = menu.separator();
        for (label, icon, unlink) in [
            (ui::t("Ignore project"), IconName::EyeOff, false),
            (ui::t("Unlink Maven project"), IconName::Dash, true),
        ] {
            let directory = directory.clone();
            menu = menu.item(
                ContextMenuEntry::new(label)
                    .icon(icon)
                    .disabled(state.running().is_some())
                    .handler(move |window, cx| {
                        change_link(directory.clone(), unlink, false, window, cx)
                    }),
            );
        }
    }
    menu = menu.separator();
    for (toolchains, label) in [
        (false, ui::t("Open or create settings.xml")),
        (true, ui::t("Open or create toolchains.xml")),
    ] {
        let store = store.clone();
        let directory = directory.clone();
        menu = menu.item(
            ContextMenuEntry::new(label)
                .disabled(root.status == MavenStatus::Restricted)
                .handler(move |window, cx| open_xml(&store, &directory, toolchains, window, cx)),
        );
    }
    menu = downloads(
        menu.separator(),
        &store,
        &directory,
        module.clone(),
        None,
        disabled || requires_sync || root.offline,
    );
    menu.separator().item(
        ContextMenuEntry::new(ui::t("Show effective POM"))
            .icon(IconName::FileCode)
            .disabled(disabled || root.model.is_none() || root.stale)
            .handler(move |window, cx| {
                let panel = workspace.update(cx, |workspace, cx| {
                    workspace.focus_panel::<MavenPanel>(window, cx)
                });
                if let Some(panel) = panel {
                    panel.update(cx, |this, cx| {
                        this.directory = Some(directory.clone());
                        this.module = module.clone();
                        this.refresh(window, cx);
                        this.show(View::EffectivePom, cx);
                    });
                }
            }),
    )
}
