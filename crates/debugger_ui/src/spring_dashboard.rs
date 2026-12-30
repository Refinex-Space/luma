mod services;

use crate::{debugger_panel::DebugPanel, java::parameters};
use anyhow::{Context as _, Result, ensure};
use gpui::{
    Entity, EventEmitter, FocusHandle, Focusable, FontWeight, KeyDownEvent,
    ListHorizontalSizingBehavior, PromptButton, PromptLevel, ScrollHandle, ScrollStrategy,
    UniformListScrollHandle, WeakEntity, actions, canvas, uniform_list,
};
use project::{
    Project,
    spring::dashboard::{
        BootApp, BootConfig, BootKey, BootLogUpdate, BootMode, BootOrigin, BootState, BootTarget,
        Health, SpringDashboard,
    },
};
pub(super) use services::register;
use std::{
    collections::BTreeMap,
    path::{Component, Path, PathBuf},
    rc::Rc,
};
use ui::{
    ContextMenu, ListItem, PopoverMenu, ScrollAxes, Scrollbars, Tooltip, WithScrollbar, prelude::*,
};
use ui_input::InputField;
use util::ResultExt as _;
use workspace::Workspace;

actions!(
    spring,
    [
        /// Shows the Spring Boot applications, launch configurations and logs for this workspace.
        ShowBootDashboard,
        /// Opens the selected service's main method in the editor.
        OpenServiceSource,
        /// Runs the selected service again using its previous run or debug mode.
        RerunService,
    ]
);

fn mode_label(mode: BootMode) -> &'static str {
    match mode {
        BootMode::Java => "Java",
        BootMode::Maven => "Maven",
        BootMode::Gradle => "Gradle",
    }
}

fn status(state: &BootState) -> (String, Color, IconName) {
    match state {
        BootState::Stopped => (ui::t("Stopped").into(), Color::Muted, IconName::Circle),
        BootState::Starting => (ui::t("Starting…").into(), Color::Accent, IconName::Clock),
        BootState::Running => (
            ui::t("Running").into(),
            Color::Success,
            IconName::PlayFilled,
        ),
        BootState::Stopping => (ui::t("Stopping…").into(), Color::Warning, IconName::Clock),
        BootState::Exited(code) => (
            format!("{} {code}", ui::t("Exit code")),
            if *code == 0 {
                Color::Muted
            } else {
                Color::Error
            },
            if *code == 0 {
                IconName::Check
            } else {
                IconName::XCircle
            },
        ),
        BootState::Failed => (ui::t("Failed").into(), Color::Error, IconName::XCircle),
    }
}

fn dashboard_message(message: &str) -> String {
    if let Some(port) = message
        .strip_prefix("Port ")
        .and_then(|text| text.strip_suffix(" is already in use"))
        .and_then(|value| value.parse::<u16>().ok())
    {
        return ui::t("Port {} is already in use").replace("{}", &port.to_string());
    }
    if let Some(names) = message.strip_prefix("Enter session values for ") {
        return ui::t("Enter session values for {}").replace("{}", names);
    }
    if let Some(name) = message.strip_prefix("Missing environment variable ") {
        return ui::t("Missing environment variable {}").replace("{}", name);
    }
    ui::t(message).to_owned()
}

fn health_status(health: &Health) -> (String, Color) {
    match health {
        Health::Unchecked => (ui::t("Not checked").into(), Color::Muted),
        Health::Checking => (ui::t("Checking…").into(), Color::Accent),
        Health::Available(status) => (
            status.clone(),
            match status.as_str() {
                "UP" => Color::Success,
                "DOWN" | "OUT_OF_SERVICE" => Color::Error,
                _ => Color::Muted,
            },
        ),
        Health::Denied(code) => (
            format!("{} · HTTP {code}", ui::t("Access denied")),
            Color::Warning,
        ),
        Health::Unavailable => (ui::t("Health endpoint unavailable").into(), Color::Muted),
        Health::Failed => (ui::t("Health check failed").into(), Color::Error),
    }
}

fn health_port(app: &BootApp, port: u16) -> bool {
    app.state == BootState::Running
        && app.pid.is_some()
        && app.health != Health::Checking
        && port != 0
        && app.ports.contains(&port)
        && app
            .config
            .management_port
            .is_none_or(|configured| configured == port)
}

struct HealthTarget {
    key: BootKey,
    generation: u64,
    pid: Option<u32>,
    port: u16,
    path: String,
}

impl HealthTarget {
    fn new(app: &BootApp, port: u16) -> Self {
        Self {
            key: app.key.clone(),
            generation: app.generation,
            pid: app.pid,
            port,
            path: app.config.health_path.clone(),
        }
    }

    fn still_current(&self, app: &BootApp) -> bool {
        app.key == self.key
            && app.generation == self.generation
            && app.pid == self.pid
            && app.config.health_path == self.path
            && health_port(app, self.port)
    }
}

fn environment(text: &str) -> Result<BTreeMap<String, String>> {
    let mut values = BTreeMap::new();
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        // A missing value means inheritance. Keep literal whitespace and extra '=' in values.
        let (name, value) = line.split_once('=').unwrap_or((line, ""));
        let name = name.trim();
        ensure!(
            !name.is_empty()
                && name.bytes().enumerate().all(|(index, byte)| {
                    byte == b'_'
                        || byte.is_ascii_alphabetic()
                        || (index > 0 && byte.is_ascii_digit())
                }),
            ui::t("Enter one environment variable per line as KEY or KEY=value.")
        );
        ensure!(
            values.insert(name.to_owned(), value.to_owned()).is_none(),
            ui::t("Environment variable names must be unique.")
        );
    }
    Ok(values)
}

fn arguments(text: &str, label: &str) -> Result<Vec<String>> {
    parameters::parse(text).map_err(|error| anyhow::anyhow!("{label} · {error}"))
}

pub(crate) fn port(text: &str, management: bool) -> Result<Option<u16>> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    let value = text.parse::<u16>().ok().filter(|number| {
        text.bytes().all(|byte| byte.is_ascii_digit()) && (!management || *number != 0)
    });
    Ok(Some(value.context(if management {
        ui::t("Management port must be between 1 and 65535.")
    } else {
        ui::t("Server port must be between 0 and 65535.")
    })?))
}

struct Form {
    mode: BootMode,
    stop_on_entry: bool,
    order: project::spring::dashboard::BootOptionOrder,
    jdk: Option<PathBuf>,
    name: Entity<InputField>,
    profiles: Entity<InputField>,
    environment: Entity<InputField>,
    vm_args: Entity<InputField>,
    args: Entity<InputField>,
    cwd: Entity<InputField>,
    port: Entity<InputField>,
    management_port: Entity<InputField>,
    health_path: Entity<InputField>,
}

impl Form {
    fn new(
        name: &str,
        config: &BootConfig,
        window: &mut Window,
        cx: &mut Context<BootWorkspace>,
    ) -> Self {
        let environment = config
            .env
            .iter()
            .map(|(name, value)| {
                if value.is_empty() {
                    name.clone()
                } else {
                    format!("{name}={value}")
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let mut field = |label: &str, placeholder: &str, value: &str, masked: bool| {
            cx.new(|cx| {
                let field = InputField::new(window, cx, placeholder)
                    .label(label)
                    .tab_index(0);
                let field = if masked {
                    field.editor().set_multiline(Some(4), window, cx);
                    field.masked(true)
                } else {
                    field
                };
                if !value.is_empty() {
                    field.set_text(value, window, cx);
                }
                field
            })
        };
        let name = field(
            ui::t("Configuration name"),
            ui::t("Change the name to save a copy"),
            name,
            false,
        );
        let inputs = Self {
            mode: config.mode,
            stop_on_entry: config.stop_on_entry,
            order: config.order,
            jdk: config.jdk.clone(),
            name,
            profiles: field(
                ui::t("Active profiles"),
                "local, dev",
                &config.profiles.join(", "),
                false,
            ),
            environment: field(
                ui::t("Environment variables"),
                "KEY=value",
                &environment,
                true,
            ),
            vm_args: field(
                ui::t("JVM arguments"),
                "-Xmx512m",
                &parameters::display(&config.vm_args),
                false,
            ),
            args: field(
                ui::t("Program arguments"),
                "--debug",
                &parameters::display(&config.args),
                false,
            ),
            cwd: field(
                ui::t("Working directory"),
                ui::t("Module directory"),
                &config
                    .cwd
                    .as_ref()
                    .map(|path| path.display().to_string())
                    .unwrap_or_default(),
                false,
            ),
            port: field(
                ui::t("Server port"),
                ui::t("Default or 0 for a random port"),
                &config
                    .port
                    .map(|number| number.to_string())
                    .unwrap_or_default(),
                false,
            ),
            management_port: field(
                ui::t("Management port"),
                ui::t("Choose a listening port at runtime"),
                &config
                    .management_port
                    .map(|number| number.to_string())
                    .unwrap_or_default(),
                false,
            ),
            health_path: field(
                ui::t("Health endpoint"),
                "/actuator/health",
                &config.health_path,
                false,
            ),
        };
        let owner = cx.weak_entity();
        inputs
            .name
            .read(cx)
            .editor()
            .clone()
            .subscribe(
                Box::new(move |_, _, cx| {
                    owner.update(cx, |_, cx| cx.notify()).log_err();
                }),
                window,
                cx,
            )
            .detach();
        inputs
    }

    fn config(&self, cx: &App) -> Result<BootConfig> {
        let text = |field: &Entity<InputField>| field.read(cx).text(cx);
        let cwd = text(&self.cwd);
        let cwd = Path::new(cwd.trim());
        ensure!(
            cwd.components()
                .all(|part| matches!(part, Component::Normal(_) | Component::CurDir)),
            ui::t("Enter a directory relative to the project root.")
        );
        let path = text(&self.health_path);
        let path = path.trim();
        Ok(BootConfig {
            mode: self.mode,
            stop_on_entry: self.stop_on_entry,
            order: self.order,
            jdk: self.jdk.clone(),
            profiles: text(&self.profiles)
                .split(',')
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .collect(),
            env: environment(&text(&self.environment))?,
            vm_args: arguments(&text(&self.vm_args), ui::t("JVM arguments"))?,
            args: arguments(&text(&self.args), ui::t("Program arguments"))?,
            cwd: (!cwd.as_os_str().is_empty()).then(|| cwd.to_path_buf()),
            port: port(&text(&self.port), false)?,
            management_port: port(&text(&self.management_port), true)?,
            health_path: if path.is_empty() {
                BootConfig::default().health_path
            } else {
                path.to_owned()
            },
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Configuration,
    Logs,
}

pub(crate) struct BootWorkspace {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    dashboard: Entity<SpringDashboard>,
    focus: FocusHandle,
    selected: Option<BootKey>,
    follow: Option<(project::WorktreeId, PathBuf)>,
    targets: BTreeMap<BootKey, BootTarget>,
    zoomed: bool,
    navigation: Option<gpui::Task<()>>,
    page: Page,
    compact: bool,
    forms: BTreeMap<BootKey, Form>,
    messages: BTreeMap<BootKey, (String, Color)>,
    pending: BTreeMap<BootKey, Rc<()>>,
    prompting: bool,
    service_scroll: UniformListScrollHandle,
    log_scroll: UniformListScrollHandle,
    form_scroll: ScrollHandle,
}

#[derive(Clone, Copy)]
enum Command {
    Restart,
    Reset,
    Run,
    Debug,
    Stop,
    Save,
    Remove,
    Health(u16),
}

impl BootWorkspace {
    fn new(
        workspace: WeakEntity<Workspace>,
        project: Entity<Project>,
        dashboard: Entity<SpringDashboard>,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe(&dashboard, |this, _, cx| {
            this.sync(cx);
            this.sync_toolbar(cx);
            cx.notify();
        })
        .detach();
        cx.subscribe(&dashboard, |this, _, event: &BootLogUpdate, cx| {
            if this.page == Page::Logs && this.selected.as_ref() == Some(&event.0) {
                this.follow_tail();
                cx.notify();
            }
        })
        .detach();
        let mut this = Self {
            workspace,
            project,
            dashboard,
            focus: cx.focus_handle().tab_index(0).tab_stop(true),
            selected: None,
            follow: None,
            targets: BTreeMap::new(),
            zoomed: false,
            navigation: None,
            page: Page::Configuration,
            compact: false,
            forms: BTreeMap::new(),
            messages: BTreeMap::new(),
            pending: BTreeMap::new(),
            prompting: false,
            service_scroll: UniformListScrollHandle::new(),
            log_scroll: UniformListScrollHandle::new(),
            form_scroll: ScrollHandle::new(),
        };
        this.sync(cx);
        this
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        // A refreshed saved configuration must replace an untouched form. Keep unsaved and
        // invalid edits intact, including a new name the user hasn't saved yet.
        let apps = self.dashboard.read(cx).apps(cx);
        self.forms.retain(|key, form| {
            let Some(app) = apps.iter().find(|app| app.key == *key) else {
                return self
                    .targets
                    .get(key)
                    .is_some_and(|target| self.dashboard.read(cx).refreshing(target, cx));
            };
            app.state.active()
                || form.name.read(cx).text(cx) != key.name
                || !form.config(cx).is_ok_and(|draft| draft == app.config)
        });
        self.dashboard
            .update(cx, |dashboard, cx| dashboard.refresh(cx));
    }

    fn busy(&self, app: &BootApp, cx: &App) -> bool {
        self.pending.contains_key(&app.key) || self.dashboard.read(cx).loading()
    }

    // The same key can be reused while the view is waiting for an old write
    // or shutdown. Only the matching completion may unblock the next command.
    fn begin_request(&mut self, key: &BootKey) -> Rc<()> {
        let pending = Rc::new(());
        self.pending.insert(key.clone(), pending.clone());
        pending
    }

    fn finish_request(&mut self, key: &BootKey, request: &Rc<()>) -> bool {
        if !self
            .pending
            .get(key)
            .is_some_and(|pending| Rc::ptr_eq(pending, request))
        {
            return false;
        }
        self.pending.remove(key);
        true
    }

    fn sync(&mut self, cx: &App) {
        let apps = self.dashboard.read(cx).apps(cx);
        let dashboard = self.dashboard.read(cx);
        let mut targets = apps
            .iter()
            .filter_map(|app| Some((app.key.clone(), dashboard.target(app, cx)?)))
            .collect::<BTreeMap<_, _>>();
        // Indexing can temporarily remove every entry. Keep fields only for
        // the same uninterrupted trust grant and unchanged launch definition.
        for (key, target) in &self.targets {
            if !targets.contains_key(key) && dashboard.refreshing(target, cx) {
                targets.insert(key.clone(), target.clone());
            }
        }
        self.forms.retain(|key, _| {
            self.targets
                .get(key)
                .is_some_and(|old| targets.get(key) == Some(old))
        });
        self.messages.retain(|key, _| {
            self.targets
                .get(key)
                .is_some_and(|old| targets.get(key) == Some(old))
        });
        self.pending.retain(|key, _| targets.contains_key(key));
        self.targets = targets;
        if let Some((tree, path)) = &self.follow
            && let Some(app) = dashboard.for_source(*tree, path, cx)
        {
            self.select(&app.key, &apps);
        }
        if self
            .selected
            .as_ref()
            .is_none_or(|key| !self.targets.contains_key(key))
        {
            self.selected = None;
            if let Some(app) = apps
                .iter()
                .find(|app| app.state.active())
                .or_else(|| apps.first())
            {
                let follow = self.follow.take();
                self.select(&app.key, &apps);
                self.follow = follow;
            }
        }
        self.follow_tail();
    }

    fn follow_tail(&self) {
        if self.page == Page::Logs && self.log_scroll.is_scrolled_to_end().unwrap_or(true) {
            self.log_scroll.scroll_to_bottom();
        }
    }

    fn select(&mut self, key: &BootKey, apps: &[BootApp]) {
        let Some(index) = apps.iter().position(|app| app.key == *key) else {
            return;
        };
        self.follow = None;
        self.service_scroll
            .scroll_to_item(index, ScrollStrategy::Nearest);
        if self.selected.as_ref() == Some(key) {
            return;
        }
        self.navigation = None;
        self.selected = Some(key.clone());
        self.page = if apps.get(index).is_some_and(|app| {
            app.state.active() || matches!(app.state, BootState::Failed | BootState::Exited(_))
        }) {
            Page::Logs
        } else {
            Page::Configuration
        };
        self.log_scroll = UniformListScrollHandle::new();
        self.log_scroll.scroll_to_bottom();
        self.form_scroll = ScrollHandle::new();
    }

    fn active(&self, cx: &App) -> Option<BootApp> {
        let key = self.selected.as_ref()?;
        self.dashboard
            .read(cx)
            .apps(cx)
            .into_iter()
            .find(|app| app.key == *key)
    }

    fn switch(&mut self, page: Page, window: &mut Window, cx: &mut Context<Self>) {
        self.page = page;
        self.focus.focus(window, cx);
        if page == Page::Logs {
            self.log_scroll.scroll_to_bottom();
        }
        cx.notify();
    }

    fn report(&mut self, key: BootKey, error: anyhow::Error, cx: &mut Context<Self>) {
        self.messages
            .insert(key, (dashboard_message(&error.to_string()), Color::Error));
        cx.notify();
    }

    fn perform_for(
        &mut self,
        target: &(BootKey, u64),
        command: Command,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .active(cx)
            .is_some_and(|app| app.key == target.0 && app.generation == target.1)
        {
            self.perform(command, window, cx);
        }
    }

    fn perform(&mut self, command: Command, window: &mut Window, cx: &mut Context<Self>) {
        let Some(app) = self.active(cx) else { return };
        if self.prompting
            || (self.busy(&app, cx) && !matches!(command, Command::Stop | Command::Health(_)))
        {
            return;
        }
        self.messages.remove(&app.key);
        if !matches!(command, Command::Stop | Command::Reset)
            && self
                .targets
                .get(&app.key)
                .is_none_or(|target| !self.dashboard.read(cx).is_current(target, cx))
        {
            return self.report(
                app.key,
                anyhow::anyhow!(ui::t(
                    "The Spring Boot launch changed. Check the service and try again."
                )),
                cx,
            );
        }
        let result = match command {
            Command::Reset if !app.state.active() => {
                self.forms.remove(&app.key);
                self.form_scroll = ScrollHandle::new();
                self.focus.focus(window, cx);
                Ok(())
            }
            Command::Restart if app.state == BootState::Running => self.restart(&app, window, cx),
            Command::Run | Command::Debug if !app.state.active() => {
                self.launch(&app, matches!(command, Command::Debug), window, cx)
            }
            Command::Stop if app.state.active() && app.state != BootState::Stopping => {
                self.dashboard
                    .update(cx, |dashboard, cx| dashboard.stop(&app.key, cx));
                Ok(())
            }
            Command::Save if !app.state.active() => self.save(&app, cx),
            Command::Remove if !app.state.active() && self.dashboard.read(cx).saved(&app.key) => {
                self.confirm_remove(&app, window, cx);
                Ok(())
            }
            Command::Health(port) if health_port(&app, port) => {
                self.confirm_health(&app, port, window, cx);
                Ok(())
            }
            _ => Err(anyhow::anyhow!(ui::t(
                "The application state changed. Try again."
            ))),
        };
        if let Err(error) = result {
            self.report(app.key, error, cx);
        }
        cx.notify();
    }

    fn launch(
        &mut self,
        app: &BootApp,
        debug: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let config = if let Some(form) = self.forms.get(&app.key) {
            form.config(cx)?
        } else {
            app.config.clone()
        };
        let session = self.dashboard.update(cx, |dashboard, cx| {
            dashboard.start(&app.key, config, debug, cx)
        })?;
        self.launched(&app.key, session, window, cx);
        Ok(())
    }

    fn restart(
        &mut self,
        app: &BootApp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let key = app.key.clone();
        let target = self
            .targets
            .get(&key)
            .context(ui::t("The application state changed. Try again."))?;
        let pending = self.dashboard.update(cx, |dashboard, cx| {
            dashboard.restart(target, app.generation, cx)
        });
        let operation = self.begin_request(&key);
        cx.spawn_in(window, async move |this, cx| {
            let result = pending.await;
            this.update_in(cx, |this, window, cx| {
                if !this.finish_request(&key, &operation) {
                    return;
                }
                match result {
                    Ok(session) => this.launched(&key, session, window, cx),
                    Err(error) => this.report(key, error, cx),
                }
                cx.notify();
            })
            .log_err();
        })
        .detach();
        Ok(())
    }

    fn launched(
        &mut self,
        key: &BootKey,
        session: Option<Entity<project::debugger::session::Session>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.selected.as_ref() == Some(key) {
            self.switch(Page::Logs, window, cx);
        }
        if let Some(session) = session {
            let key = key.clone();
            let generation = self
                .dashboard
                .read(cx)
                .apps(cx)
                .into_iter()
                .find(|app| app.key == key)
                .map(|app| app.generation);
            let workspace = self.workspace.clone();
            let dashboard = self.dashboard.clone();
            // The panel can activate another pane or close this item during registration.
            // Only stop the generation created here, even if the user has already relaunched.
            cx.spawn_in(window, async move |this, cx| {
                let panel =
                    workspace.read_with(cx, |workspace, cx| workspace.panel::<DebugPanel>(cx));
                let result = match panel {
                    Ok(Some(panel)) => {
                        DebugPanel::register_session(panel.downgrade(), session, true, cx)
                            .await
                            .map(|_| ())
                    }
                    _ => Err(anyhow::anyhow!(ui::t("Java debugger is unavailable"))),
                };
                if let Err(error) = result {
                    let current = dashboard.update(cx, |dashboard, cx| {
                        let current = dashboard
                            .apps(cx)
                            .iter()
                            .any(|app| app.key == key && Some(app.generation) == generation);
                        if current {
                            dashboard.stop(&key, cx);
                        }
                        current
                    });
                    if current {
                        this.update(cx, |this, cx| this.report(key, error, cx))
                            .log_err();
                    }
                }
            })
            .detach();
        }
    }

    fn save(&mut self, app: &BootApp, cx: &mut Context<Self>) -> Result<()> {
        let key = app.key.clone();
        let form = self
            .forms
            .get(&key)
            .context(ui::t("Open the launch configuration first."))?;
        let name = form.name.read(cx).text(cx).trim().to_owned();
        ensure!(!name.is_empty(), ui::t("Enter a configuration name."));
        ensure!(
            key.origin == BootOrigin::Local || key.name != name,
            ui::t("Change the name to save a copy")
        );
        let target = key.local_copy(name.clone());
        ensure!(
            target == key
                || !self
                    .dashboard
                    .read(cx)
                    .apps(cx)
                    .iter()
                    .any(|app| app.key == target),
            ui::t("A configuration with this name already exists.")
        );
        let config = form.config(cx)?;
        let request = self
            .dashboard
            .update(cx, |dashboard, cx| dashboard.save(&key, name, config, cx));
        let operation = self.begin_request(&key);
        cx.spawn(async move |this, cx| {
            let result = request.await;
            this.update(cx, |this, cx| {
                if !this.finish_request(&key, &operation) {
                    return;
                }
                match result {
                    Ok(saved) => {
                        this.forms.remove(&key);
                        if this.selected.as_ref() == Some(&key) {
                            let apps = this.dashboard.read(cx).apps(cx);
                            this.sync(cx);
                            this.select(&saved, &apps);
                            this.pin(cx);
                        }
                        this.messages.insert(
                            saved,
                            (ui::t("Configuration saved").to_owned(), Color::Success),
                        );
                    }
                    Err(error) => this.report(key, error, cx),
                }
                cx.notify();
            })
            .log_err();
        })
        .detach();
        Ok(())
    }

    fn confirm_remove(&mut self, app: &BootApp, window: &mut Window, cx: &mut Context<Self>) {
        let Some(target) = self.targets.get(&app.key).cloned() else {
            return;
        };
        let key = app.key.clone();
        let generation = app.generation;
        let default = key.is_default();
        let (title, button) = if default {
            (
                ui::t("Discard this configuration and restore the application defaults?"),
                ui::t("Reset"),
            )
        } else {
            (ui::t("Delete this launch configuration?"), ui::t("Delete"))
        };
        self.prompting = true;
        let answer = window.prompt(
            PromptLevel::Warning,
            title,
            Some(&format!("{} · {} · {}", key.module, key.main, key.name)),
            &[
                PromptButton::new(button),
                PromptButton::cancel(ui::t("Cancel")),
            ],
            cx,
        );
        cx.spawn(async move |this, cx| {
            let confirmed = answer.await == Ok(0);
            let request = this.update(cx, |this, cx| {
                this.prompting = false;
                cx.notify();
                if !confirmed
                    || this.targets.get(&key) != Some(&target)
                    || !this.dashboard.read(cx).is_current(&target, cx)
                    || !this.active(cx).is_some_and(|app| {
                        app.key == key && app.generation == generation && !app.state.active()
                    })
                {
                    return None;
                }
                let operation = this.begin_request(&key);
                let task = this
                    .dashboard
                    .update(cx, |dashboard, cx| dashboard.remove(&key, cx));
                Some((operation, task))
            });
            let Some((operation, request)) = request.log_err().flatten() else {
                return;
            };
            let result = request.await;
            this.update(cx, |this, cx| {
                if !this.finish_request(&key, &operation) {
                    return;
                }
                match result {
                    Ok(()) => {
                        this.forms.remove(&key);
                        this.messages.remove(&key);
                        this.sync(cx);
                    }
                    Err(error) => this.report(key, error, cx),
                }
                cx.notify();
            })
            .log_err();
        })
        .detach();
    }

    fn confirm_health(
        &mut self,
        app: &BootApp,
        port: u16,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = HealthTarget::new(app, port);
        self.prompting = true;
        let answer = window.prompt(
            PromptLevel::Info,
            ui::t("Check this local Actuator endpoint once?"),
            Some(&format!(
                "{}\nGET http://127.0.0.1:{port}{}",
                target.key.name, target.path
            )),
            &[
                PromptButton::new(ui::t("Check once")),
                PromptButton::cancel(ui::t("Cancel")),
            ],
            cx,
        );
        cx.spawn(async move |this, cx| {
            let confirmed = answer.await == Ok(0);
            this.update(cx, |this, cx| {
                this.prompting = false;
                cx.notify();
                if !confirmed {
                    return;
                }
                if !this
                    .active(cx)
                    .is_some_and(|app| target.still_current(&app))
                {
                    this.report(
                        target.key,
                        anyhow::anyhow!(ui::t("The application state changed. Try again.")),
                        cx,
                    );
                    return;
                }
                if let Err(error) = this.dashboard.update(cx, |dashboard, cx| {
                    dashboard.check_health(&target.key, port, cx)
                }) {
                    this.report(target.key, error, cx);
                }
            })
            .log_err();
        })
        .detach();
    }

    fn leave_field(&self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.focus.is_focused(window) && self.focus.contains_focused(window, cx) {
            self.focus.focus(window, cx);
            cx.stop_propagation();
            cx.notify();
        } else {
            cx.propagate();
        }
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let modifiers = event.keystroke.modifiers;
        if event.keystroke.key == "tab"
            && !modifiers.alt
            && !modifiers.control
            && !modifiers.platform
        {
            if modifiers.shift {
                window.focus_prev(cx)
            } else {
                window.focus_next(cx)
            }
            window.prevent_default();
            cx.stop_propagation();
            return;
        }
        if modifiers.modified() {
            return;
        }
        let key = event.keystroke.key.as_str();
        if !self.focus.is_focused(window) {
            if key == "escape" {
                self.leave_field(window, cx);
            }
            return;
        }
        let apps = self.dashboard.read(cx).apps(cx);
        let Some(index) = apps
            .iter()
            .position(|app| self.selected.as_ref() == Some(&app.key))
        else {
            return;
        };
        let last = apps.len().saturating_sub(1);
        let next = match key {
            "up" => Some(index.saturating_sub(1)),
            "down" => Some((index + 1).min(last)),
            "home" => Some(0),
            "end" => Some(last),
            "left" => {
                self.switch(Page::Configuration, window, cx);
                None
            }
            "right" => {
                self.switch(Page::Logs, window, cx);
                None
            }
            "enter" => {
                if let Some(app) = apps.get(index) {
                    if app.state.active() {
                        self.switch(Page::Logs, window, cx);
                    } else if !self.busy(app, cx) {
                        self.switch(Page::Configuration, window, cx);
                        let form = self
                            .forms
                            .entry(app.key.clone())
                            .or_insert_with(|| Form::new(&app.key.name, &app.config, window, cx));
                        form.name.focus_handle(cx).focus(window, cx);
                        form.name.read(cx).editor().clone().select_all(window, cx);
                    }
                }
                None
            }
            _ => return,
        };
        if let Some(app) = next.and_then(|index| apps.get(index)) {
            self.select(&app.key, &apps);
            self.pin(cx);
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn services(
        &self,
        apps: &[BootApp],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let project = self.project.read(cx);
        let count = apps.iter().filter(|app| app.state.active()).count();
        let rows = apps
            .iter()
            .map(|app| {
                let root = project
                    .worktree_for_id(app.key.tree, cx)
                    .map(|tree| tree.read(cx).root_name().to_string())
                    .unwrap_or_default();
                let mut detail =
                    if app.key.module.is_empty() || app.key.module == "." || app.key.module == root
                    {
                        root
                    } else {
                        format!("{root} · {}", app.key.module)
                    };
                if app.key.origin == BootOrigin::Project {
                    detail = format!("{} · {detail}", ui::t("Project"));
                }
                if let Some(port) = app.ports.first() {
                    detail = format!(":{port}  {detail}");
                }
                (app.key.clone(), app.state.clone(), detail)
            })
            .collect::<Vec<_>>();
        let list = uniform_list(
            "boot-services",
            rows.len(),
            cx.processor(move |this, range: std::ops::Range<usize>, window, cx| {
                range
                    .filter_map(|index| {
                        let (key, state, detail) = rows.get(index)?;
                        let selected = this.selected.as_ref() == Some(key);
                        let (state, color, icon) = status(state);
                        let description =
                            format!("{} · {} · {} · {}", key.name, state, detail, key.main);
                        let target = this.targets.get(key)?.clone();
                        Some(
                            ListItem::new(("boot-service", index))
                                .height(rems(3.6))
                                .inset(true)
                                .rounded()
                                .toggle_state(selected)
                                .aria_role(gpui::Role::Button)
                                .aria_label(description.clone())
                                .tooltip(Tooltip::text(description))
                                .when(selected && this.focus.is_focused(window), |row| {
                                    row.aria_active_descendant()
                                })
                                .start_slot(Icon::new(icon).size(IconSize::Small).color(color))
                                .child(
                                    v_flex()
                                        .min_w_0()
                                        .flex_1()
                                        .child(
                                            Label::new(key.name.clone())
                                                .weight(FontWeight::MEDIUM)
                                                .truncate(),
                                        )
                                        .child(
                                            h_flex()
                                                .min_w_0()
                                                .w_full()
                                                .gap_2()
                                                .child(
                                                    Label::new(state)
                                                        .color(color)
                                                        .size(LabelSize::Small)
                                                        .flex_shrink_0(),
                                                )
                                                .child(
                                                    Label::new(detail.clone())
                                                        .color(Color::Muted)
                                                        .size(LabelSize::Small)
                                                        .truncate(),
                                                ),
                                        ),
                                )
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.choose_target(&target, window, cx);
                                })),
                        )
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .track_scroll(&self.service_scroll)
        .size_full();

        v_flex()
            .flex_shrink_0()
            .min_h_0()
            .when(self.compact, |list| {
                list.w_full().h(rems(9.75)).border_b_1()
            })
            .when(!self.compact, |list| {
                list.h_full().w(rems(18.)).border_r_1()
            })
            .border_color(cx.theme().colors().border)
            .bg(cx.theme().colors().panel_background)
            .child(
                h_flex()
                    .w_full()
                    .px_3()
                    .py_2()
                    .gap_2()
                    .flex_shrink_0()
                    .child(
                        Icon::new(IconName::Server)
                            .color(Color::Muted)
                            .size(IconSize::Small),
                    )
                    .child(
                        Label::new(ui::t("Applications"))
                            .weight(FontWeight::MEDIUM)
                            .truncate(),
                    )
                    .child(
                        Label::new(format!("{count} / {}", apps.len()))
                            .color(Color::Muted)
                            .size(LabelSize::Small),
                    )
                    .child(div().flex_1())
                    .child(
                        IconButton::new("boot-refresh", IconName::RotateCw)
                            .aria_label(ui::t("Refresh"))
                            .tooltip(Tooltip::text(ui::t("Refresh")))
                            .tab_index(0_isize)
                            .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .min_h_0()
                    .flex_1()
                    .px_1()
                    .child(list)
                    .vertical_scrollbar_for(&self.service_scroll, window, cx),
            )
    }

    fn header(&self, app: &BootApp, cx: &Context<Self>) -> impl IntoElement {
        let (state, color, icon) = status(&app.state);
        let run = (app.key.clone(), app.generation);
        let restart = run.clone();
        let debug = run.clone();
        let stop = run.clone();
        let waiting = self.busy(app, cx) || self.prompting;
        let source_key = app.key.clone();
        let source = format!("{}:{}", app.source.display(), app.line);
        v_flex()
            .w_full()
            .min_w_0()
            .flex_shrink_0()
            .px_4()
            .pt_3()
            .pb_2()
            .gap_1()
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .flex_wrap()
                    .gap_2()
                    .child(
                        h_flex()
                            .min_w_0()
                            .flex_1()
                            .gap_2()
                            .child(
                                Label::new(app.key.name.clone())
                                    .weight(FontWeight::SEMIBOLD)
                                    .size(LabelSize::Large)
                                    .truncate(),
                            )
                            .child(Icon::new(icon).size(IconSize::Small).color(color))
                            .child(
                                Label::new(state)
                                    .color(color)
                                    .size(LabelSize::Small)
                                    .flex_shrink_0(),
                            ),
                    )
                    .when(app.state.active(), |row| {
                        row.when(app.debug, |row| {
                            row.child(
                                Icon::new(IconName::Debug)
                                    .color(Color::Accent)
                                    .size(IconSize::Small),
                            )
                            .child(
                                Label::new(ui::t("Debug"))
                                    .color(Color::Accent)
                                    .size(LabelSize::Small),
                            )
                        })
                        .child(
                            IconButton::toolbar(
                                "boot-restart",
                                IconName::RotateCcw,
                                ui::t("Restart"),
                            )
                            .icon_color(Color::Success)
                            .tooltip(Tooltip::for_action_title_in(
                                ui::t("Restart"),
                                &RerunService,
                                &self.focus,
                            ))
                            .tab_index(0_isize)
                            .disabled(waiting || app.state != BootState::Running)
                            .on_click(cx.listener(
                                move |this, _, window, cx| {
                                    this.perform_for(&restart, Command::Restart, window, cx)
                                },
                            )),
                        )
                        .child(
                            Button::new("boot-stop", ui::t("Stop"))
                                .style(ButtonStyle::Outlined)
                                .start_icon(
                                    Icon::new(IconName::Stop)
                                        .size(IconSize::Small)
                                        .color(Color::Error),
                                )
                                .size(ButtonSize::Medium)
                                .tab_index(0_isize)
                                .disabled(app.state == BootState::Stopping)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.perform_for(&stop, Command::Stop, window, cx)
                                })),
                        )
                    })
                    .when(!app.state.active(), |row| {
                        row.child(
                            Button::new("boot-run", ui::t("Run"))
                                .style(ButtonStyle::Filled)
                                .start_icon(
                                    Icon::new(IconName::PlayFilled)
                                        .size(IconSize::Small)
                                        .color(Color::Success),
                                )
                                .size(ButtonSize::Medium)
                                .tab_index(0_isize)
                                .disabled(waiting)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.perform_for(&run, Command::Run, window, cx)
                                })),
                        )
                        .child(
                            Button::new("boot-debug", ui::t("Debug"))
                                .style(ButtonStyle::Outlined)
                                .start_icon(
                                    Icon::new(IconName::Debug)
                                        .size(IconSize::Small)
                                        .color(Color::Accent),
                                )
                                .size(ButtonSize::Medium)
                                .tab_index(0_isize)
                                .disabled(waiting)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.perform_for(&debug, Command::Debug, window, cx)
                                })),
                        )
                    }),
            )
            .child(
                h_flex()
                    .id("boot-source")
                    .w_full()
                    .min_w_0()
                    .gap_2()
                    .child(
                        Button::new("boot-go-to-source", app.key.main.clone())
                            .aria_label(ui::t("Go to source"))
                            .aria_value(app.key.main.clone())
                            .tab_index(0_isize)
                            .truncate(true)
                            .color(Color::Accent)
                            .label_size(LabelSize::Small)
                            .start_icon(
                                Icon::new(IconName::FileCode)
                                    .size(IconSize::Small)
                                    .color(Color::Muted),
                            )
                            .tooltip(Tooltip::for_action_title_in(
                                format!("{} · {source}", ui::t("Go to source")),
                                &OpenServiceSource,
                                &self.focus,
                            ))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.open_source(&source_key, window, cx)
                            })),
                    )
                    .when_some(app.pid, |row, pid| {
                        row.child(
                            Label::new(format!("PID {pid}"))
                                .size(LabelSize::Small)
                                .flex_shrink_0(),
                        )
                    })
                    .when(!app.ports.is_empty(), |row| {
                        let ports = app
                            .ports
                            .iter()
                            .map(|port| format!(":{port}"))
                            .collect::<Vec<_>>()
                            .join(" ");
                        row.child(
                            Label::new(ports)
                                .size(LabelSize::Small)
                                .color(Color::Success)
                                .truncate(),
                        )
                    }),
            )
            .when(app.state == BootState::Running, |body| {
                body.child(self.health_controls(app, cx))
            })
    }

    fn health_controls(&self, app: &BootApp, cx: &Context<Self>) -> impl IntoElement {
        let (message, color) = health_status(&app.health);
        let ports = app
            .ports
            .iter()
            .copied()
            .filter(|port| health_port(app, *port))
            .collect::<Vec<_>>();
        h_flex()
            .w_full()
            .min_w_0()
            .flex_wrap()
            .gap_2()
            .pt_1()
            .child(
                Label::new("Actuator")
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .child(
                Label::new(message)
                    .size(LabelSize::Small)
                    .color(color)
                    .truncate(),
            )
            .when(ports.is_empty() && app.health == Health::Unchecked, |row| {
                let message = if let Some(port) = app.config.management_port {
                    format!("{} · :{port}", ui::t("Management port not detected"))
                } else {
                    ui::t("Waiting for a listening port…").to_owned()
                };
                row.child(
                    Label::new(message)
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
            })
            .children(ports.into_iter().map(|port| {
                Button::new(
                    ("boot-check", usize::from(port)),
                    format!("{} · :{port}", ui::t("Check health")),
                )
                .tab_index(0_isize)
                .style(ButtonStyle::OutlinedGhost)
                .label_size(LabelSize::Small)
                .disabled(self.prompting)
                .tooltip(Tooltip::text(format!(
                    "GET http://127.0.0.1:{port}{}",
                    app.config.health_path
                )))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.perform(Command::Health(port), window, cx)
                }))
            }))
    }

    fn toolbar(&self, app: &BootApp, cx: &Context<Self>) -> impl IntoElement {
        let waiting = self.busy(app, cx) || self.prompting;
        let copy = self
            .forms
            .get(&app.key)
            .is_some_and(|form| form.name.read(cx).text(cx).trim() != app.key.name);
        let default = app.key.is_default();
        let dirty = copy
            || self
                .forms
                .get(&app.key)
                .is_some_and(|form| !form.config(cx).is_ok_and(|edited| edited == app.config));
        let imported = app.key.origin == BootOrigin::Project;
        let remove = if default {
            ui::t("Reset configuration")
        } else {
            ui::t("Delete configuration")
        };
        h_flex()
            .w_full()
            .min_w_0()
            .flex_shrink_0()
            .flex_wrap()
            .px_3()
            .py_1()
            .gap_1()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .children(
                [
                    (
                        "boot-configuration",
                        Page::Configuration,
                        IconName::Settings,
                        ui::t("Configuration"),
                    ),
                    ("boot-logs", Page::Logs, IconName::Terminal, ui::t("Logs")),
                ]
                .into_iter()
                .map(|(id, page, icon, title)| {
                    Button::new(id, title)
                        .start_icon(Icon::new(icon).size(IconSize::Small))
                        .toggle_state(self.page == page)
                        .selected_style(ButtonStyle::Filled)
                        .tab_index(0_isize)
                        .on_click(
                            cx.listener(move |this, _, window, cx| this.switch(page, window, cx)),
                        )
                }),
            )
            .child(div().flex_1())
            .when(
                dirty && !app.state.active() && self.page == Page::Configuration,
                |row| {
                    row.child(
                        Button::new("boot-revert", ui::t("Reset"))
                            .tab_index(0_isize)
                            .disabled(waiting)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.perform(Command::Reset, window, cx)
                            })),
                    )
                },
            )
            .when(
                self.page == Page::Configuration && !app.state.active(),
                |row| {
                    row.when(self.dashboard.read(cx).saved(&app.key), |row| {
                        row.child(
                            IconButton::new(
                                "boot-remove",
                                if default {
                                    IconName::RotateCcw
                                } else {
                                    IconName::Trash
                                },
                            )
                            .tab_index(0_isize)
                            .aria_label(remove)
                            .tooltip(Tooltip::text(remove))
                            .disabled(waiting)
                            .on_click(cx.listener(
                                |this, _, window, cx| this.perform(Command::Remove, window, cx),
                            )),
                        )
                    })
                    .child(
                        Button::new(
                            "boot-save",
                            if copy || imported {
                                ui::t("Save as")
                            } else {
                                ui::t("Save")
                            },
                        )
                        .style(ButtonStyle::Filled)
                        .tab_index(0_isize)
                        .tooltip(Tooltip::text(ui::t("Change the name to save a copy")))
                        .disabled(waiting || (imported && !copy))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.perform(Command::Save, window, cx)
                        })),
                    )
                },
            )
            .when(self.page == Page::Logs, |row| {
                row.child(
                    IconButton::new("boot-tail", IconName::ArrowDown)
                        .tab_index(0_isize)
                        .aria_label(ui::t("Scroll to bottom"))
                        .tooltip(Tooltip::text(ui::t("Scroll to bottom")))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.log_scroll.scroll_to_bottom();
                            cx.notify();
                        })),
                )
            })
    }

    fn jdk_selector(&self, app: &BootApp, form: &Form, cx: &Context<Self>) -> impl IntoElement {
        let inherited = self
            .dashboard
            .read(cx)
            .inherited_jdk(app, cx)
            .map(|jdk| {
                format!(
                    "{} · JDK {} · {}",
                    ui::t("Use project settings"),
                    jdk.version,
                    jdk.vendor
                )
            })
            .unwrap_or_else(|| ui::t("Inherit project JDK").to_owned());
        let mut choices = vec![(None, inherited)];
        for jdk in self.dashboard.read(cx).jdks() {
            choices.push((
                Some(jdk.home.clone()),
                format!(
                    "JDK {} · {} · {}",
                    jdk.version,
                    jdk.vendor,
                    jdk.home.display()
                ),
            ));
        }
        let label = choices
            .iter()
            .find(|(path, _)| path == &form.jdk)
            .map(|(_, label)| label.clone())
            .or_else(|| form.jdk.as_ref().map(|path| path.display().to_string()))
            .unwrap_or_default();
        let key = app.key.clone();
        let selected = form.jdk.clone();
        let owner = cx.weak_entity();
        PopoverMenu::new("boot-jdks")
            .trigger_with_tooltip(
                Button::new("boot-jdk", label.clone())
                    .truncate(true)
                    .style(ButtonStyle::Outlined)
                    .size(ButtonSize::Large)
                    .label_size(LabelSize::Small)
                    .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall))
                    .tab_index(0_isize),
                Tooltip::text(label),
            )
            .menu(move |window, cx| {
                Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                    for (path, name) in &choices {
                        let owner = owner.clone();
                        let key = key.clone();
                        let path = path.clone();
                        menu = menu.toggleable_entry(
                            name.clone(),
                            selected == path,
                            IconPosition::End,
                            None,
                            move |_, cx| {
                                owner
                                    .update(cx, |this, cx| {
                                        if this.selected.as_ref() == Some(&key)
                                            && let Some(form) = this.forms.get_mut(&key)
                                        {
                                            form.jdk.clone_from(&path);
                                            cx.notify();
                                        }
                                    })
                                    .log_err();
                            },
                        );
                    }
                    menu
                }))
            })
    }

    fn configuration(
        &self,
        app: &BootApp,
        form: &Form,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let modes = h_flex().min_h_8().gap_1().flex_wrap().children(
            app.modes.iter().copied().enumerate().map(|(index, mode)| {
                let key = app.key.clone();
                Button::new(("boot-runtime", index), mode_label(mode))
                    .size(ButtonSize::Medium)
                    .tab_index(0_isize)
                    .toggle_state(mode == form.mode)
                    .selected_style(ButtonStyle::Filled)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(form) = this.forms.get_mut(&key) {
                            form.mode = mode;
                            cx.notify();
                        }
                    }))
            }),
        );
        let runtime = v_flex()
            .gap_1()
            .child(Label::new(ui::t("Runtime")).size(LabelSize::Small))
            .child(modes);
        let jdk = v_flex()
            .min_w_0()
            .gap_1()
            .child(Label::new("JDK").size(LabelSize::Small))
            .child(
                div()
                    .min_w_0()
                    .w_full()
                    .overflow_hidden()
                    .child(self.jdk_selector(app, form, cx)),
            );

        let key = app.key.clone();
        let stop_on_entry = ui::Switch::new(
            "boot-stop-on-entry",
            if form.stop_on_entry {
                ui::ToggleState::Selected
            } else {
                ui::ToggleState::Unselected
            },
        )
        .label(ui::t("Stop on entry when debugging"))
        .label_position(ui::SwitchLabelPosition::End)
        .tab_index(0_isize)
        .on_click(cx.listener(move |this, selected: &ui::ToggleState, _, cx| {
            if let Some(form) = this.forms.get_mut(&key) {
                form.stop_on_entry = selected.selected();
                cx.notify();
            }
        }));
        let border = cx.theme().colors().border;
        let mut field = |label: &'static str, element: AnyElement| {
            crate::java::visible_field(label, element, &self.form_scroll, None, window, cx)
        };
        v_flex().w_full().max_w(rems(70.)).gap_3()
            .when(app.key.origin == BootOrigin::Project, |form| {
                form.child(Label::new(ui::t("Change the name to save a copy")).size(LabelSize::Small).color(Color::Muted))
            })
            .child(field_pair(field("boot-name",form.name.clone().into_any_element()), field("boot-profiles",form.profiles.clone().into_any_element())))
            .child(field_pair(field("runtime",runtime.into_any_element()),field("jdk",jdk.into_any_element())))
            .child(field_pair(field("boot-cwd",form.cwd.clone().into_any_element()), field("boot-port",form.port.clone().into_any_element())))
            .child(field_pair(field("boot-vm_args",form.vm_args.clone().into_any_element()), field("boot-args",form.args.clone().into_any_element())))
            .child(field("debug-entry",stop_on_entry.into_any_element()))
            .child(v_flex().w_full().gap_1()
                .child(field("boot-environment",form.environment.clone().into_any_element()))
                .child(Label::new(ui::t("One variable per line. KEY inherits its value. KEY=value lasts for this session only."))
                    .size(LabelSize::Small).color(Color::Muted))
                .child(Label::new(ui::t("Use ${NAME} for sensitive arguments and list NAME above."))
                    .size(LabelSize::Small).color(Color::Muted)))
            .child(div().h_px().w_full().bg(border))
            .child(v_flex().gap_2()
                .child(h_flex().gap_2().flex_wrap()
                    .child(Label::new("Actuator").weight(FontWeight::MEDIUM))
                    .child(Label::new(ui::t("Local health checks require confirmation.")).size(LabelSize::Small).color(Color::Muted)))
                .child(field_pair(field("boot-management_port",form.management_port.clone().into_any_element()), field("boot-health_path",form.health_path.clone().into_any_element()))))
    }

    fn running_configuration(&self, app: &BootApp) -> Div {
        let config = &app.config;
        let inherited = ui::t("Inherit project JDK");
        let jdk = config
            .jdk
            .as_ref()
            .map(|jdk| jdk.display().to_string())
            .unwrap_or_else(|| inherited.to_owned());
        let cwd = config
            .cwd
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| ui::t("Module directory").to_owned());
        let profiles = if config.profiles.is_empty() {
            ui::t("Default").to_owned()
        } else {
            config.profiles.join(", ")
        };
        let port = config
            .management_port
            .map(|number| number.to_string())
            .unwrap_or_else(|| ui::t("Automatic").to_owned());
        v_flex()
            .w_full()
            .gap_2()
            .child(Label::new(ui::t("Current launch")).weight(FontWeight::MEDIUM))
            .children(
                [
                    (ui::t("Runtime"), mode_label(config.mode).to_owned()),
                    ("JDK", jdk),
                    (ui::t("Active profiles"), profiles),
                    (ui::t("Working directory"), cwd),
                    (
                        ui::t("Environment variables"),
                        config.env.keys().cloned().collect::<Vec<_>>().join(", "),
                    ),
                    (ui::t("Management port"), port),
                    (ui::t("Health endpoint"), config.health_path.clone()),
                ]
                .into_iter()
                .filter(|(_, value)| !value.is_empty())
                .enumerate()
                .map(|(index, (label, value))| {
                    h_flex()
                        .id(("boot-setting", index))
                        .w_full()
                        .min_w_0()
                        .gap_2()
                        .tooltip(Tooltip::text(value.clone()))
                        .child(
                            div().w(rems(10.)).flex_shrink_0().child(
                                Label::new(label).size(LabelSize::Small).color(Color::Muted),
                            ),
                        )
                        .child(Label::new(value).size(LabelSize::Small).truncate())
                }),
            )
            .child(
                Label::new(ui::t("Stop the application to edit this configuration."))
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
    }

    fn logs(&self, app: &BootApp, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let lines = self.dashboard.read(cx).logs(&app.key);
        if lines.is_empty() {
            return empty_state(IconName::Terminal, ui::t("No output yet")).into_any_element();
        }
        // UniformList measures just one row. A short first line would clip most stack traces.
        let widest = lines
            .iter()
            .enumerate()
            .max_by_key(|(_, line)| line.len())
            .map(|(index, _)| index);
        let key = app.key.clone();
        let list = uniform_list(
            "boot-logs-list",
            lines.len(),
            cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
                let lines = this.dashboard.read(cx).logs(&key);
                range
                    .filter_map(|index| {
                        let line = lines.get(index)?;
                        let color = if line.contains(" ERROR ")
                            || line.starts_with("Exception in thread ")
                        {
                            Color::Error
                        } else if line.contains(" WARN ") {
                            Color::Warning
                        } else {
                            Color::Default
                        };
                        Some(
                            h_flex()
                                .h(rems(1.45))
                                .px_3()
                                .gap_3()
                                .child(
                                    Label::new((index + 1).to_string())
                                        .buffer_font(cx)
                                        .flex_shrink_0()
                                        .size(LabelSize::XSmall)
                                        .color(Color::Muted),
                                )
                                .child(
                                    Label::new(line.clone())
                                        .buffer_font(cx)
                                        .single_line()
                                        .flex_shrink_0()
                                        .size(LabelSize::Small)
                                        .color(color),
                                ),
                        )
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
        .with_width_from_item(widest)
        .track_scroll(&self.log_scroll)
        .size_full();
        div()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .w_full()
            .py_2()
            .child(list)
            .custom_scrollbars(
                Scrollbars::new(ScrollAxes::Both).tracked_scroll_handle(&self.log_scroll),
                window,
                cx,
            )
            .into_any_element()
    }

    fn details(&mut self, app: &BootApp, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let body = match self.page {
            Page::Configuration if self.dashboard.read(cx).loading() && !app.state.active() => {
                empty_state(IconName::Clock, ui::t("Loading…")).into_any_element()
            }
            Page::Configuration if self.pending.contains_key(&app.key) => {
                empty_state(IconName::Clock, ui::t("Saving…")).into_any_element()
            }
            Page::Configuration => {
                let form = if app.state.active() {
                    self.running_configuration(app)
                } else {
                    self.forms
                        .entry(app.key.clone())
                        .or_insert_with(|| Form::new(&app.key.name, &app.config, window, cx));
                    let Some(form) = self.forms.get(&app.key) else {
                        return div();
                    };
                    self.configuration(app, form, window, cx)
                };
                div()
                    .id("boot-form")
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .w_full()
                    .p_4()
                    .overflow_y_scroll()
                    .track_scroll(&self.form_scroll)
                    .child(form)
                    .vertical_scrollbar_for(&self.form_scroll, window, cx)
                    .into_any_element()
            }
            Page::Logs => self.logs(app, window, cx),
        };
        let mut details = v_flex()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .overflow_hidden()
            .when(self.compact, |body| body.w_full())
            .when(!self.compact, |body| body.h_full())
            .child(self.header(app, cx))
            .child(self.toolbar(app, cx));
        if let Some((message, color)) = self.messages.get(&app.key) {
            details = details.child(notice("boot-message", message, *color));
        }
        if let Some(message) = &app.message {
            let color = if matches!(app.state, BootState::Failed | BootState::Exited(_)) {
                Color::Error
            } else {
                Color::Warning
            };
            details = details.child(notice("boot-status", &dashboard_message(message), color));
        }
        details.child(body)
    }
}

fn field_pair(left: impl IntoElement, right: impl IntoElement) -> Div {
    let column = || div().flex_1().min_w(px(204.));
    h_flex()
        .w_full()
        .min_w_0()
        .gap_3()
        .flex_wrap()
        .items_start()
        .child(column().child(left))
        .child(column().child(right))
}

fn notice(id: &'static str, message: &str, color: Color) -> impl IntoElement {
    h_flex()
        .id(id)
        .w_full()
        .min_w_0()
        .flex_shrink_0()
        .gap_2()
        .px_4()
        .py_1()
        .tooltip(Tooltip::text(message.to_owned()))
        .child(
            Icon::new(if color == Color::Success {
                IconName::Check
            } else {
                IconName::CircleHelp
            })
            .color(color)
            .size(IconSize::Small),
        )
        .child(
            Label::new(message.to_owned())
                .size(LabelSize::Small)
                .color(color)
                .truncate(),
        )
}

fn empty_state(icon: IconName, text: &'static str) -> Div {
    v_flex()
        .flex_1()
        .min_w_0()
        .w_full()
        .items_center()
        .justify_center()
        .gap_2()
        .px_3()
        .child(
            Icon::new(icon)
                .color(Color::Muted)
                .size(IconSize::Custom(rems(1.5))),
        )
        .child(Label::new(text).size(LabelSize::Small).color(Color::Muted))
}

impl Render for BootWorkspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let apps = self.dashboard.read(cx).apps(cx);
        let notes = self.dashboard.read(cx).notes(cx);
        let selected = apps
            .iter()
            .find(|app| self.selected.as_ref() == Some(&app.key));
        let owner = cx.entity();
        let compact = self.compact;
        let mut root = v_flex()
            .size_full()
            .min_w_0()
            .overflow_hidden()
            .bg(cx.theme().colors().editor_background)
            .track_focus(&self.focus)
            .tab_group()
            .id("spring-boot-services")
            .debug_selector(|| "spring-boot-services".into())
            .key_context(if self.focus.is_focused(window) {
                "SpringBootDashboard ServiceList"
            } else {
                "SpringBootDashboard"
            })
            .capture_key_down(cx.listener(Self::key_down))
            .on_action(cx.listener(|this, _: &OpenServiceSource, window, cx| {
                if let Some(key) = this.selected.clone() {
                    this.open_source(&key, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &RerunService, window, cx| {
                let Some(app) = this.active(cx) else {
                    return;
                };
                if app.generation == 0 {
                    return;
                }
                let command = if app.state.active() {
                    Command::Restart
                } else if app.debug {
                    Command::Debug
                } else {
                    Command::Run
                };
                this.perform(command, window, cx);
            }))
            .on_action(
                cx.listener(|this, _: &crate::RunSelectedConfiguration, window, cx| {
                    this.perform(Command::Run, window, cx)
                }),
            )
            .on_action(
                cx.listener(|this, _: &crate::DebugSelectedConfiguration, window, cx| {
                    this.perform(Command::Debug, window, cx)
                }),
            )
            .on_action(
                cx.listener(|this, _: &crate::StopActiveExecution, window, cx| {
                    // An idle selection is still the user's target. Falling
                    // through here can stop a different run in another dock.
                    if this.active(cx).is_some_and(|app| app.state.active()) {
                        this.perform(Command::Stop, window, cx);
                    }
                }),
            )
            .on_action(cx.listener(|this, _: &crate::RerunSession, window, cx| {
                if this
                    .active(cx)
                    .is_some_and(|app| app.debug && app.state == BootState::Running)
                {
                    this.perform(Command::Restart, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &workspace::SaveAll, window, cx| {
                if this.page == Page::Configuration
                    && this
                        .active(cx)
                        .is_some_and(|app| !app.state.active() && this.forms.contains_key(&app.key))
                {
                    this.perform(Command::Save, window, cx)
                } else {
                    cx.propagate();
                }
            }))
            .on_action(
                cx.listener(|this, _: &menu::Cancel, window, cx| this.leave_field(window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &editor::actions::Cancel, window, cx| {
                    this.leave_field(window, cx)
                }),
            )
            .child(
                canvas(
                    move |bounds, window, cx| {
                        let narrow = bounds.size.width < rems(49.).to_pixels(window.rem_size());
                        if compact != narrow {
                            owner.update(cx, |this, cx| {
                                this.compact = narrow;
                                cx.notify();
                            });
                        }
                    },
                    |_, _, _, _| (),
                )
                .absolute()
                .size_full(),
            );
        if !notes.is_empty() && selected.is_some() {
            let message = notes
                .iter()
                .map(|note| ui::t(note))
                .collect::<Vec<_>>()
                .join(" · ");
            root = root.child(notice("boot-notes", &message, Color::Muted));
        }
        if let Some(app) = selected {
            let services = if self.compact {
                self.compact_services(&apps, app, window, cx)
                    .into_any_element()
            } else {
                self.services(&apps, window, cx).into_any_element()
            };
            let details = self.details(app, window, cx);
            root.child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .w_full()
                    .when(self.compact, |body| body.flex_col())
                    .child(services)
                    .child(details),
            )
        } else if let Some(key) = &self.selected
            && let Some(form) = self.forms.get(key)
            && self
                .targets
                .get(key)
                .is_some_and(|target| self.dashboard.read(cx).refreshing(target, cx))
        {
            root.child(self.reindexing(key, form, window, cx))
        } else {
            root.child(self.unavailable(window, cx))
        }
    }
}

impl Focusable for BootWorkspace {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

#[cfg(feature = "test-support")]
pub enum Drive {
    Select,
    Configure(BootConfig),
    SaveAs(String),
    Run,
    Debug,
    Restart,
    Reset,
    Stop,
    Logs,
    Health(u16),
    Refresh,
}

#[cfg(feature = "test-support")]
fn item(workspace: &Workspace, cx: &App) -> Result<Entity<BootWorkspace>> {
    workspace
        .panel::<BootWorkspace>(cx)
        .context("Services is not open")
}

#[cfg(feature = "test-support")]
pub fn apps(workspace: &Workspace, cx: &App) -> Result<Vec<BootApp>> {
    let item = item(workspace, cx)?;
    let dashboard = item.read(cx).dashboard.read(cx);
    if dashboard.loading() {
        return Ok(Vec::new());
    }
    Ok(dashboard.apps(cx))
}

#[cfg(feature = "test-support")]
pub fn selected(workspace: &Workspace, cx: &App) -> Result<Option<BootApp>> {
    let item = item(workspace, cx)?;
    let item = item.read(cx);
    if let Some(key) = &item.selected
        && let Some((message, Color::Error)) = item.messages.get(key)
    {
        anyhow::bail!("{message}");
    }
    Ok(item.active(cx))
}

#[cfg(feature = "test-support")]
pub struct ServicePreview {
    pub visible: bool,
    pub fields: usize,
    pub draft_name: Option<String>,
    pub drafts_suspended: bool,
    pub selected: Option<BootKey>,
    pub logs: bool,
}

#[cfg(feature = "test-support")]
impl ServicePreview {
    pub fn read(workspace: &Workspace, cx: &App) -> Option<Self> {
        let panel = workspace.panel::<BootWorkspace>(cx)?;
        let state = panel.read(cx);
        Some(Self {
            visible: workspace.is_panel_visible(panel.entity_id(), cx),
            fields: state.forms.len(),
            draft_name: state
                .selected
                .as_ref()
                .and_then(|key| state.forms.get(key))
                .map(|form| form.name.read(cx).text(cx)),
            drafts_suspended: state.selected.as_ref().is_some_and(|key| {
                state
                    .targets
                    .get(key)
                    .is_some_and(|target| state.dashboard.read(cx).refreshing(target, cx))
            }),
            selected: state.selected.clone(),
            logs: state.page == Page::Logs,
        })
    }
}

#[cfg(feature = "test-support")]
pub fn drive(
    workspace: &Workspace,
    key: &BootKey,
    command: Drive,
    window: &mut Window,
    cx: &mut App,
) -> Result<()> {
    item(workspace, cx)?.update(cx, |this, cx| {
        if matches!(command, Drive::Refresh) {
            this.refresh(cx);
            return Ok(());
        }
        let apps = this.dashboard.read(cx).apps(cx);
        let app = apps
            .iter()
            .find(|app| &app.key == key)
            .context("Spring Boot configuration is not visible")?;
        this.select(key, &apps);
        this.focus.focus(window, cx);
        cx.notify();
        let command = match command {
            Drive::Select | Drive::Refresh => return Ok(()),
            Drive::Configure(config) => {
                ensure!(
                    !app.state.active() && !this.busy(app, cx),
                    "Cannot edit an active application"
                );
                ensure!(
                    app.modes.contains(&config.mode),
                    "Runtime is unavailable in this module"
                );
                this.forms
                    .insert(key.clone(), Form::new(&key.name, &config, window, cx));
                this.messages.remove(key);
                this.switch(Page::Configuration, window, cx);
                return Ok(());
            }
            Drive::Logs => {
                this.switch(Page::Logs, window, cx);
                return Ok(());
            }
            Drive::SaveAs(name) => {
                ensure!(
                    !app.state.active() && !this.busy(app, cx),
                    "Cannot edit an active application"
                );
                let form = this
                    .forms
                    .entry(key.clone())
                    .or_insert_with(|| Form::new(&key.name, &app.config, window, cx));
                form.name
                    .read(cx)
                    .editor()
                    .clone()
                    .set_text(&name, window, cx);
                Command::Save
            }
            Drive::Run => Command::Run,
            Drive::Debug => Command::Debug,
            Drive::Restart => Command::Restart,
            Drive::Reset => Command::Reset,
            Drive::Stop => Command::Stop,
            Drive::Health(port) => Command::Health(port),
        };
        this.perform(command, window, cx);
        if let Some((message, Color::Error)) = this.messages.get(key) {
            anyhow::bail!("{message}");
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use project::WorktreeId;

    fn application() -> BootApp {
        BootApp {
            key: BootKey {
                origin: BootOrigin::Local,
                tree: WorktreeId::from_usize(1),
                module: "catalog".to_string(),
                main: "sample.CatalogApplication".to_string(),
                name: "CatalogApplication".to_string(),
            },
            source: PathBuf::from("CatalogApplication.java"),
            line: 1,
            config: BootConfig::default(),
            generation: 1,
            state: BootState::Running,
            debug: false,
            pid: Some(42),
            ports: vec![8080, 8081],
            health: Health::Unchecked,
            message: None,
            modes: vec![BootMode::Java, BootMode::Maven],
        }
    }

    #[test]
    fn environment_inheritance_keeps_literal_values_and_rejects_duplicate_keys() {
        let values = environment("FIRST\nSECOND= p=a \n\nTHIRD=\r\n").expect("valid variables");
        assert_eq!(values.get("FIRST").map(String::as_str), Some(""));
        assert_eq!(values.get("SECOND").map(String::as_str), Some(" p=a "));
        assert_eq!(values.get("THIRD").map(String::as_str), Some(""));
        for invalid in ["NAME=value\nNAME", "1NAME", "A B", "=value"] {
            assert!(environment(invalid).is_err());
        }
    }

    #[test]
    fn spring_application_arguments_match_java_without_json_arrays() -> Result<()> {
        assert_eq!(
            arguments(r#"--name="two words" "" --debug"#, "args")?,
            ["--name=two words", "", "--debug"]
        );
        Ok(())
    }

    #[gpui::test]
    async fn spring_application_services_does_not_replace_the_active_editor(
        cx: &mut gpui::TestAppContext,
    ) {
        crate::tests::init_test(cx);
        let fs = project::FakeFs::new(cx.executor());
        let root = Path::new(util::path!("/services"));
        fs.insert_tree(root, serde_json::json!({"readme.txt":"demo"}))
            .await;
        let project = Project::test(fs, [root], cx).await;
        let window = crate::tests::init_test_workspace(&project, cx).await;
        let workspace = window
            .read_with(cx, |multi, _| multi.workspace().clone())
            .expect("workspace");
        let task = window
            .update(cx, |_, window, cx| {
                workspace.update(cx, |workspace, cx| {
                    let file = workspace
                        .project()
                        .read(cx)
                        .find_project_path(root.join("readme.txt"), cx)
                        .expect("project file");
                    workspace.open_path(file, None, true, window, cx)
                })
            })
            .expect("window");
        let file = task.await.expect("open").item_id();
        cx.dispatch_action(window.into(), ShowBootDashboard);
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            assert_eq!(
                workspace.active_item(cx).map(|item| item.item_id()),
                Some(file)
            )
        });
    }

    #[test]
    fn launch_options_round_trip_without_shell_splitting_or_echoing_bad_input() {
        let args = vec![
            r#"-Dtitle=One "two" three"#.to_string(),
            "--filter=*.java".to_string(),
        ];
        assert_eq!(
            arguments(&parameters::display(&args), "args").expect("command line arguments"),
            args
        );
        assert!(arguments("", "args").expect("empty input").is_empty());
        for invalid in ["--extra=\"unfinished", "private\nvalue", "extra\0"] {
            let message = arguments(invalid, "args")
                .expect_err("invalid arguments")
                .to_string();
            assert!(!message.contains("private") && !message.contains("extra"));
        }
        assert_eq!(port("", false).expect("inherited"), None);
        assert_eq!(port("0", false).expect("random"), Some(0));
        assert_eq!(port("65535", true).expect("management"), Some(65535));
        assert!(port("0", true).is_err());
        for invalid in ["+80", "65536", "127.0.0.1:8080", "-1"] {
            assert!(port(invalid, false).is_err());
        }
    }

    #[test]
    fn actuator_only_offers_observed_ports_of_a_running_application() {
        let mut app = application();
        assert!(health_port(&app, 8080));
        assert!(!health_port(&app, 8082));
        app.config.management_port = Some(8081);
        assert!(!health_port(&app, 8080));
        assert!(health_port(&app, 8081));
        app.health = Health::Checking;
        assert!(!health_port(&app, 8081));
        app.health = Health::Denied(403);
        assert!(health_port(&app, 8081));
        assert_eq!(health_status(&app.health).1, Color::Warning);
        for state in [
            BootState::Starting,
            BootState::Stopping,
            BootState::Failed,
            BootState::Exited(1),
        ] {
            app.state = state;
            assert!(!health_port(&app, 8081));
        }
        assert_eq!(status(&BootState::Exited(1)).1, Color::Error);
        assert_ne!(status(&BootState::Exited(0)).1, Color::Error);
    }

    #[test]
    fn health_confirmation_is_bound_to_the_selected_jvm_and_endpoint() {
        let app = application();
        let target = HealthTarget::new(&app, 8080);
        assert!(target.still_current(&app));
        let mut changed = app.clone();
        changed.generation += 1;
        assert!(!target.still_current(&changed));
        let mut changed = app.clone();
        changed.pid = Some(43);
        assert!(!target.still_current(&changed));
        let mut changed = app.clone();
        changed.key.name = "Other".into();
        assert!(!target.still_current(&changed));
        let mut changed = app;
        changed.config.health_path = "/ops/health".into();
        assert!(!target.still_current(&changed));
    }

    #[gpui::test]
    async fn cancelling_health_confirmation_never_dispatches_a_request(
        cx: &mut gpui::TestAppContext,
    ) {
        crate::tests::init_test(cx);
        let fs = project::FakeFs::new(cx.executor());
        let root = Path::new(util::path!("/project"));
        fs.insert_tree(root, serde_json::json!({})).await;
        let project = Project::test(fs, [root], cx).await;
        let workspace = crate::tests::init_test_workspace(&project, cx).await;
        cx.dispatch_action(workspace.into(), ShowBootDashboard);
        for _ in 0..2 {
            let item = workspace
                .update(cx, |multi, window, cx| {
                    let item = multi
                        .workspace()
                        .read(cx)
                        .panel::<BootWorkspace>(cx)
                        .expect("dashboard");
                    item.update(cx, |this, cx| {
                        this.confirm_health(&application(), 8080, window, cx);
                        assert!(this.prompting);
                    });
                    item
                })
                .expect("workspace update");
            assert!(cx.has_pending_prompt());
            cx.simulate_prompt_answer(ui::t("Cancel"));
            cx.run_until_parked();
            item.read_with(cx, |this, _| {
                assert!(!this.prompting);
                assert!(this.messages.is_empty());
            });
        }
    }

    #[gpui::test]
    async fn dashboard_reuses_one_panel_and_preserves_independent_service_fields(
        cx: &mut gpui::TestAppContext,
    ) {
        crate::tests::init_test(cx);
        let fs = project::FakeFs::new(cx.executor());
        let root = Path::new(util::path!("/project"));
        fs.insert_tree(root, serde_json::json!({"Example.java":"class Example {}"}))
            .await;
        let project = Project::test(fs, [root], cx).await;
        let workspace = crate::tests::init_test_workspace(&project, cx).await;
        cx.dispatch_action(workspace.into(), ShowBootDashboard);
        cx.dispatch_action(workspace.into(), ShowBootDashboard);
        workspace
            .update(cx, |multi, window, cx| {
                let workspace = multi.workspace().read(cx);
                let item = workspace.panel::<BootWorkspace>(cx).expect("dashboard");
                item.update(cx, |this, cx| {
                    assert!(this.selected.is_none());
                    let mut first = application();
                    first.state = BootState::Stopped;
                    first.config = BootConfig {
                        mode: BootMode::Maven,
                        profiles: vec!["local".into(), "dev".into()],
                        env: BTreeMap::from([
                            ("FIRST".into(), String::new()),
                            ("SECOND".into(), "value".into()),
                        ]),
                        vm_args: vec!["-Xmx512m".into()],
                        args: vec!["--debug".into()],
                        cwd: Some("catalog".into()),
                        port: Some(0),
                        management_port: Some(8081),
                        health_path: "/ops/health".into(),
                        ..BootConfig::default()
                    };
                    let mut second = application();
                    second.key.name = "QA".into();
                    let apps = [first.clone(), second.clone()];
                    this.forms.insert(
                        first.key.clone(),
                        Form::new(&first.key.name, &first.config, window, cx),
                    );
                    this.select(&second.key, &apps);
                    assert!(this.page == Page::Logs);
                    this.select(&first.key, &apps);
                    assert!(this.page == Page::Configuration);
                    let form = this.forms.get(&first.key).expect("draft");
                    assert!(form.config(cx).expect("configuration") == first.config);
                    let old = this.begin_request(&first.key);
                    this.sync(cx);
                    let replacement = this.begin_request(&first.key);
                    assert!(!this.finish_request(&first.key, &old));
                    assert!(this.busy(&first, cx));
                    assert!(this.finish_request(&first.key, &replacement));
                    assert!(!this.finish_request(&first.key, &replacement));
                    this.sync(cx);
                    assert!(this.forms.is_empty());
                    assert!(this.selected.is_none());
                });
            })
            .expect("workspace update");
    }
}
