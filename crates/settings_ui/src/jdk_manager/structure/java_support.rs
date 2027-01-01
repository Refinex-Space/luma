use super::{build_tools::Access, *};
use extension_host::{ExtensionStatus, ExtensionStore};
use futures::StreamExt as _;
use gpui::WindowHandle;
use project::lsp_store::JavaSupport;
use settings::SettingsFile;
use workspace::MultiWorkspace;

const JAVA: &str = "java";

#[derive(Default)]
pub(super) struct State {
    registry: Option<Task<()>>,
    reload: Option<Access>,
    failed: Option<Access>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Setup {
    Install,
    RetryInstall,
    Installing,
    Removing,
    Reload,
    Reloading,
    Disabled,
    Excluded,
    Stopped,
    NoHost,
}

impl Setup {
    fn from_status(
        support: JavaSupport,
        extension: Option<ExtensionStatus>,
        pending: bool,
        failed: bool,
    ) -> Option<Self> {
        match support {
            JavaSupport::Available => None,
            JavaSupport::Disabled => Some(Self::Disabled),
            JavaSupport::Excluded => Some(Self::Excluded),
            JavaSupport::Stopped => Some(Self::Stopped),
            JavaSupport::Missing => Some(match extension {
                None => Self::NoHost,
                Some(ExtensionStatus::Removing) => Self::Removing,
                Some(ExtensionStatus::Installing | ExtensionStatus::Upgrading) => Self::Installing,
                Some(ExtensionStatus::Installed(_)) if pending => Self::Reloading,
                Some(ExtensionStatus::Installed(_)) => Self::Reload,
                Some(ExtensionStatus::NotInstalled) if failed => Self::RetryInstall,
                Some(ExtensionStatus::NotInstalled) => Self::Install,
            }),
        }
    }

    fn message(self) -> (&'static str, Color) {
        match self {
            Self::Install => (
                ui::t("Install the Java extension to load this project."),
                Color::Muted,
            ),
            Self::RetryInstall => (
                ui::t("Java extension installation failed. Check your connection and retry."),
                Color::Error,
            ),
            Self::Installing => (ui::t("Installing Java support…"), Color::Muted),
            Self::Removing => (ui::t("Removing Java support…"), Color::Muted),
            Self::Reload => (
                ui::t("Java is installed, but JDT LS is not registered."),
                Color::Warning,
            ),
            Self::Reloading => (ui::t("Reloading the Java extension…"), Color::Muted),
            Self::Disabled => (
                ui::t("Java language services are disabled in settings."),
                Color::Warning,
            ),
            Self::Excluded => (
                ui::t("JDT LS is excluded by the Java language server list."),
                Color::Warning,
            ),
            Self::Stopped => (
                ui::t("JDT LS was stopped for this session."),
                Color::Warning,
            ),
            Self::NoHost => (
                ui::t("Java support is unavailable. Restart Luma to load extensions."),
                Color::Error,
            ),
        }
    }

    fn action(self) -> Option<(&'static str, IconName)> {
        match self {
            Self::Install => Some((ui::t("Install Java extension"), IconName::Download)),
            Self::RetryInstall => Some((ui::t("Retry installation"), IconName::RotateCw)),
            Self::Reload => Some((ui::t("Reload Java extension"), IconName::RotateCw)),
            Self::Disabled | Self::Excluded => {
                Some((ui::t("Java language settings…"), IconName::Settings))
            }
            Self::Stopped => Some((ui::t("Start JDT LS"), IconName::PlayOutlined)),
            Self::Installing | Self::Removing | Self::Reloading | Self::NoHost => None,
        }
    }
}

impl JdkManager {
    pub(super) fn observe_java_support(&mut self, cx: &mut Context<Self>) {
        if let Some(host) = ExtensionStore::try_global(cx) {
            cx.observe(&host, |_, _, cx| cx.notify()).detach();
        }
        let mut updates = self.project.read(cx).languages().subscribe();
        if let Some(state) = &mut self.structure {
            state.java_support.registry = Some(cx.spawn(async move |this, cx| {
                // Extension metadata becomes visible before the adapter is registered.
                while updates.next().await.is_some() {
                    if this.update(cx, |_, cx| cx.notify()).is_err() {
                        break;
                    }
                }
            }));
        }
    }

    fn java_setup(&self, access: &Access, cx: &App) -> Option<Setup> {
        let state = &self.structure.as_ref()?.java_support;
        let support = self.project.read(cx).java_support(access.tree, cx)?;
        let extension =
            ExtensionStore::try_global(cx).map(|host| host.read(cx).extension_status(JAVA));
        Setup::from_status(
            support,
            extension,
            state.reload.as_ref() == Some(access),
            state.failed.as_ref() == Some(access),
        )
    }

    pub(super) fn java_support_control(
        &self,
        access: &Access,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let setup = self.java_setup(access, cx)?;
        let (message, color) = setup.message();
        let mut row = v_flex().w_full().gap_1().flex_none().child(
            div()
                .id("java-support-status")
                .aria_label(message)
                .role(if color == Color::Error {
                    Role::Alert
                } else {
                    Role::Status
                })
                .child(Label::new(message).color(color)),
        );
        if let Some((action, icon)) = setup.action() {
            let access = access.clone();
            row = row.child(
                h_flex().flex_wrap().gap_2().child(
                    Button::new("java-support-repair", action)
                        .start_icon(Icon::new(icon).size(IconSize::Small))
                        .tab_index(0isize)
                        .aria_label(action)
                        .disabled(
                            self.busy() || (setup == Setup::Stopped && self.settings_modified()),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.repair_java_support(&access, setup, cx)
                        })),
                ),
            );
        }
        Some(self.focus_row("java-support-repair-row", row, window, cx))
    }

    pub(super) fn java_owner(
        &self,
        access: &Access,
        cx: &App,
    ) -> Option<WindowHandle<MultiWorkspace>> {
        let state = self.structure.as_ref()?;
        let owner = state.owner.upgrade()?;
        let handle = state.original.downcast::<MultiWorkspace>()?;
        (self.build_access(cx).as_ref() == Some(access)
            && handle.read(cx).ok()?.workspace() == &owner
            && owner.read(cx).project() == &self.project)
            .then_some(handle)
    }

    fn repair_java_support(&mut self, access: &Access, setup: Setup, cx: &mut Context<Self>) {
        let Some(owner) = self.java_owner(access, cx) else {
            return;
        };
        if self.busy() || self.java_setup(access, cx) != Some(setup) {
            return;
        }
        match setup {
            Setup::Disabled | Setup::Excluded => {
                let access = access.clone();
                let manager = cx.weak_entity();
                crate::open_settings_editor_with(Some(owner), cx, move |settings, window, cx| {
                    let Some(manager) = manager.upgrade() else {
                        return;
                    };
                    let manager = manager.read(cx);
                    if manager.java_owner(&access, cx) != Some(owner)
                        || manager.java_setup(&access, cx) != Some(setup)
                        || settings.active_project(cx).as_ref() != Some(&manager.project)
                    {
                        return;
                    }
                    let (target, path) = settings_target(access.tree, setup, cx);
                    crate::select_settings_file_target(target, settings, window, cx);
                    crate::open_settings_path(path, settings, window, cx);
                });
            }
            Setup::Stopped if !self.settings_modified() => self.resume_java(access, cx),
            Setup::Install | Setup::RetryInstall | Setup::Reload => {
                let Some(host) = ExtensionStore::try_global(cx) else {
                    return;
                };
                let Some(state) = &mut self.structure else {
                    return;
                };
                let reload = setup == Setup::Reload;
                let access = access.clone();
                state.java_support.failed = None;
                state.java_support.reload = reload.then(|| access.clone());
                let task = host.update(cx, |store, cx| {
                    if reload {
                        let reload = store.reload(Some(JAVA.into()), cx);
                        cx.spawn(async move |_, _| {
                            reload.await;
                            Ok(())
                        })
                    } else {
                        store.install_latest_extension_task(JAVA.into(), cx)
                    }
                });
                cx.notify();
                cx.spawn(async move |this, cx| {
                    let result = task.await;
                    if let Some(manager) = this.upgrade() {
                        manager.update(cx, |this, cx| {
                            let current = this.java_owner(&access, cx) == Some(owner)
                                && ExtensionStore::try_global(cx).as_ref() == Some(&host);
                            if let Some(state) = &mut this.structure {
                                if reload && state.java_support.reload.as_ref() == Some(&access) {
                                    state.java_support.reload = None;
                                }
                                if current && result.is_err() {
                                    state.java_support.failed = Some(access);
                                }
                            }
                            cx.notify();
                        });
                    }
                })
                .detach();
            }
            _ => {}
        }
    }
}

fn settings_target(
    tree: WorktreeId,
    setup: Setup,
    cx: &App,
) -> (crate::SettingsFileTarget, &'static str) {
    let disabled = setup == Setup::Disabled;
    let key = if disabled {
        "languages/Java/enable_language_server"
    } else {
        "languages/Java/language_servers"
    };
    let store = cx.global::<SettingsStore>();
    let local = store
        .get_content_for_file(SettingsFile::Project((tree, RelPath::empty().into())))
        .is_some_and(|content| {
            let languages = &content.project.all_languages;
            let java = languages.languages.0.get("Java");
            if disabled {
                java.and_then(|settings| settings.enable_language_server)
                    .or(languages.defaults.enable_language_server)
                    .is_some()
            } else {
                // Language-specific lists survive a later update to the defaults.
                let personal = &store.merged_settings().project.all_languages;
                let inherits = personal
                    .languages
                    .0
                    .get("Java")
                    .is_none_or(|settings| settings.language_servers.is_none());
                java.is_some_and(|settings| settings.language_servers.is_some())
                    || (inherits && languages.defaults.language_servers.is_some())
            }
        });
    (
        if local {
            crate::SettingsFileTarget::Project(tree)
        } else {
            crate::SettingsFileTarget::User
        },
        key,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs::Fs as _;
    use gpui::TestAppContext;
    use project::trusted_worktrees::PathTrust;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    #[test]
    fn java_support_installed_is_not_a_running_language_service() {
        let installed = ExtensionStatus::Installed("1".into());
        let status =
            |extension| Setup::from_status(JavaSupport::Missing, Some(extension), false, false);
        assert_eq!(status(ExtensionStatus::NotInstalled), Some(Setup::Install));
        assert_eq!(status(ExtensionStatus::Installing), Some(Setup::Installing));
        assert_eq!(status(ExtensionStatus::Upgrading), Some(Setup::Installing));
        assert_eq!(status(ExtensionStatus::Removing), Some(Setup::Removing));
        assert_eq!(status(installed.clone()), Some(Setup::Reload));
        assert_eq!(
            Setup::from_status(JavaSupport::Missing, Some(installed), true, false),
            Some(Setup::Reloading)
        );
        assert_eq!(
            Setup::from_status(JavaSupport::Available, None, false, false),
            None
        );
        assert_eq!(
            Setup::from_status(JavaSupport::Stopped, None, false, false),
            Some(Setup::Stopped)
        );
        assert_eq!(
            Setup::from_status(JavaSupport::Missing, None, false, false),
            Some(Setup::NoHost)
        );
    }

    #[gpui::test]
    async fn java_support_settings_point_to_the_responsible_file(cx: &mut TestAppContext) {
        let (project, _) = crate::jdk_manager::tests::project(cx).await;
        let tree = project.read_with(cx, |project, cx| {
            project
                .find_project_path(Path::new("/project"), cx)
                .expect("root")
                .worktree_id
        });
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                let personal = r#"{"languages":{"Java":{"enable_language_server":false}}}"#;
                let local = r#"{"languages":{"Java":{"language_servers":["!jdtls","..."]}}}"#;
                store
                    .set_user_settings(personal, cx)
                    .result()
                    .expect("user");
                store
                    .set_local_settings(
                        tree,
                        settings::LocalSettingsPath::InWorktree(RelPath::empty().into()),
                        settings::LocalSettingsKind::Settings,
                        Some(local),
                        cx,
                    )
                    .expect("project");
            });
            let (target, key) = settings_target(tree, Setup::Disabled, cx);
            assert!(matches!(target, crate::SettingsFileTarget::User));
            assert_eq!(key, "languages/Java/enable_language_server");
            let (target, key) = settings_target(tree, Setup::Excluded, cx);
            assert!(matches!(target, crate::SettingsFileTarget::Project(id) if id == tree));
            assert_eq!(key, "languages/Java/language_servers");
        });
    }

    #[gpui::test]
    async fn java_support_root_defaults_cannot_override_the_users_java_list(
        cx: &mut TestAppContext,
    ) {
        let (project, _) = crate::jdk_manager::tests::project(cx).await;
        let tree = project.read_with(cx, |project, cx| {
            project
                .find_project_path(Path::new("/project"), cx)
                .expect("root")
                .worktree_id
        });
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                let personal = r#"{"languages":{"Java":{"language_servers":["!jdtls","..."]}}}"#;
                store
                    .set_user_settings(personal, cx)
                    .result()
                    .expect("user");
                store
                    .set_local_settings(
                        tree,
                        settings::LocalSettingsPath::InWorktree(RelPath::empty().into()),
                        settings::LocalSettingsKind::Settings,
                        Some(r#"{"language_servers":["..."]}"#),
                        cx,
                    )
                    .expect("project");
            });
            assert_eq!(
                project.read(cx).java_support(tree, cx),
                Some(JavaSupport::Excluded)
            );
            assert!(matches!(
                settings_target(tree, Setup::Excluded, cx).0,
                crate::SettingsFileTarget::User
            ));
        });
    }

    #[gpui::test]
    async fn java_support_inherited_root_exclusion_stays_local(cx: &mut TestAppContext) {
        let (project, _) = crate::jdk_manager::tests::project(cx).await;
        let tree = project.read_with(cx, |project, cx| {
            project
                .find_project_path(Path::new("/project"), cx)
                .expect("root")
                .worktree_id
        });
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                let local = r#"{"language_servers":["!jdtls","..."]}"#;
                store
                    .set_local_settings(
                        tree,
                        settings::LocalSettingsPath::InWorktree(RelPath::empty().into()),
                        settings::LocalSettingsKind::Settings,
                        Some(local),
                        cx,
                    )
                    .expect("project");
            });
            assert_eq!(
                project.read(cx).java_support(tree, cx),
                Some(JavaSupport::Excluded)
            );
            let (target, _) = settings_target(tree, Setup::Excluded, cx);
            assert!(matches!(target,crate::SettingsFileTarget::Project(id) if id==tree));
        });
    }

    #[gpui::test]
    async fn java_support_install_is_explicit_scoped_and_observes_registration(
        cx: &mut TestAppContext,
    ) {
        let (project, fs) = crate::jdk_manager::tests::project(cx).await;
        fs.insert_tree(paths::config_dir(), json!({"settings.json":"{}"}))
            .await;
        let other = Project::test(fs.clone(), [Path::new("/tools")], cx).await;
        let installed = paths::extensions_dir().join("installed");
        fs.create_dir(&installed)
            .await
            .expect("test extension directory");
        let (multi, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let requests = Arc::new(AtomicUsize::new(0));
        let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
        let open = |path: &str, cx: &mut gpui::VisualTestContext| {
            let target = project.read_with(cx, |project, cx| {
                project
                    .find_project_path(Path::new(path), cx)
                    .expect("path")
            });
            workspace.update_in(cx, |workspace, window, cx| {
                open_structure(
                    workspace,
                    &workspace::OpenProjectStructure {
                        target: Some(target),
                        ..Default::default()
                    },
                    window,
                    cx,
                );
            });
            cx.run_until_parked();
            cx.update(|_, cx| {
                cx.windows()
                    .into_iter()
                    .find_map(|window| window.downcast::<JdkManager>())
            })
            .expect("structure")
        };
        cx.update(|_, cx| {
            release_channel::init("0.0.0".parse().expect("version"), cx);
            let app = workspace.read(cx).app_state().clone();
            workspace::AppState::set_global(app.clone(), cx);
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |content| {
                    content
                        .extension
                        .auto_install_extensions
                        .insert("html".into(), false);
                })
            });
            let requests = requests.clone();
            app.client
                .http_client()
                .as_fake()
                .replace_handler(move |_, request| {
                    if request.uri().path().ends_with("/extensions/java/download") {
                        requests.fetch_add(1, AtomicOrdering::SeqCst);
                    }
                    async { anyhow::bail!("offline") }
                });
            extension::init(cx);
            extension_host::init(
                Arc::new(extension::ExtensionHostProxy::new()),
                app.fs.clone(),
                app.client.clone(),
                app.managed_resources.clone(),
                cx,
            );
        });
        let handle = open("/project/api/Main.java", cx);
        let check = |expected, cx: &mut gpui::VisualTestContext| {
            handle
                .update(cx, |manager, _, cx| {
                    let access = manager.build_access(cx).expect("root");
                    assert_eq!(manager.java_setup(&access, cx), expected);
                    access
                })
                .expect("manager")
        };
        let old = check(Some(Setup::Install), cx);
        assert_eq!(requests.load(AtomicOrdering::SeqCst), 0);
        let click = |access: &Access, cx: &mut gpui::VisualTestContext| {
            handle
                .update(cx, |manager, _, cx| {
                    manager.repair_java_support(access, Setup::Install, cx);
                })
                .expect("install")
        };
        open("/tools/App.java", cx);
        click(&old, cx);
        cx.run_until_parked();
        assert_eq!(requests.load(AtomicOrdering::SeqCst), 0);
        let current = check(Some(Setup::Install), cx);
        click(&current, cx);
        check(Some(Setup::Installing), cx);
        click(&current, cx);
        cx.run_until_parked();
        check(Some(Setup::RetryInstall), cx);
        assert_eq!(requests.load(AtomicOrdering::SeqCst), 1);
        let manifest = r#"id = "java"
name = "Java"
version = "0.1.0"
schema_version = 1
"#;
        fs.insert_tree(installed.join(JAVA), json!({"extension.toml":manifest}))
            .await;
        cx.executor()
            .advance_clock(extension_host::RELOAD_DEBOUNCE_DURATION * 3);
        cx.run_until_parked();
        check(Some(Setup::Reload), cx);
        let languages = project.read_with(cx, |project, _| project.languages().clone());
        languages.register_lsp_adapter(
            "Java".into(),
            Arc::new(language::FakeLspAdapter {
                name: "jdtls",
                ..Default::default()
            }),
        );
        cx.run_until_parked();
        check(None, cx);
        let (trust, store) = project.read_with(cx, |project, cx| {
            (
                TrustedWorktrees::try_get_global(cx).expect("trust"),
                project.worktree_store(),
            )
        });
        trust.update(cx, |trust, cx| {
            let paths = || collections::HashSet::from_iter([PathTrust::Worktree(current.tree)]);
            trust.restrict(store.downgrade(), paths(), cx);
            trust.trust(&store, paths(), cx);
        });
        cx.run_until_parked();
        handle
            .update(cx, |manager, _, cx| {
                assert!(manager.java_owner(&current, cx).is_none())
            })
            .expect("stale grant");
        let renewed = check(None, cx);
        multi.update_in(cx, |multi, window, cx| {
            multi.test_add_workspace(other, window, cx)
        });
        cx.run_until_parked();
        handle
            .update(cx, |manager, _, cx| {
                assert!(manager.java_owner(&renewed, cx).is_none());
            })
            .expect("a different workspace is active");
        assert_eq!(
            fs.load(paths::settings_file()).await.expect("settings"),
            "{}"
        );
        project.read_with(cx, |project, cx| {
            assert!(project.java_servers(current.tree, cx).is_empty())
        });
    }
}
