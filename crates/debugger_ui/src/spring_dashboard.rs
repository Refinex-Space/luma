use crate::debugger_panel::DebugPanel;
use anyhow::{Context as _, Result, ensure};
use gpui::{
    Entity, EventEmitter, FocusHandle, Focusable, FontWeight, KeyDownEvent,
    ListHorizontalSizingBehavior, PromptButton, PromptLevel, ScrollHandle, ScrollStrategy,
    UniformListScrollHandle, WeakEntity, actions, canvas, uniform_list,
};
use project::{
    Project,
    spring::dashboard::{
        BootApp, BootConfig, BootKey, BootMode, BootState, Health, SpringDashboard,
    },
};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Component, Path, PathBuf},
};
use ui::{
    ContextMenu, ListItem, PopoverMenu, ScrollAxes, Scrollbars, Tooltip, WithScrollbar, prelude::*,
};
use ui_input::InputField;
use util::ResultExt as _;
use workspace::{Item, Workspace};

actions!(
    spring,
    [
        /// Shows the Spring Boot applications, launch configurations and logs for this workspace.
        ShowBootDashboard,
    ]
);

pub(super) fn register(workspace: &mut Workspace, _: &mut Context<Workspace>) {
    workspace.register_action(|workspace, _: &ShowBootDashboard, window, cx| {
        if let Some(item) = workspace.item_of_type::<BootWorkspace>(cx) {
            workspace.activate_item(&item, true, true, window, cx);
            return;
        }
        let owner = cx.weak_entity();
        let project = workspace.project().clone();
        let dashboard = project.update(cx, |project, cx| project.spring_dashboard(cx));
        let item = cx.new(|cx| BootWorkspace::new(owner, project, dashboard, cx));
        workspace.add_item_to_active_pane(Box::new(item), None, true, window, cx);
    });
}

fn default_name(key: &BootKey) -> &str {
    key.main.rsplit('.').next().unwrap_or(&key.main)
}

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
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    // JSON parser diagnostics can include the supplied value. Do not echo launch arguments.
    serde_json::from_str(text)
        .map_err(|_| anyhow::anyhow!("{label} · {}", ui::t("Enter a JSON array of strings.")))
}

fn port(text: &str, management: bool) -> Result<Option<u16>> {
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

fn json_arguments(values: &[String]) -> String {
    if values.is_empty() {
        return String::new();
    }
    serde_json::Value::Array(
        values
            .iter()
            .cloned()
            .map(serde_json::Value::String)
            .collect(),
    )
    .to_string()
}

struct Form {
    mode: BootMode,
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
                r#"["-Xmx512m"]"#,
                &json_arguments(&config.vm_args),
                false,
            ),
            args: field(
                ui::t("Program arguments"),
                r#"["--debug"]"#,
                &json_arguments(&config.args),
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

struct BootWorkspace {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    dashboard: Entity<SpringDashboard>,
    focus: FocusHandle,
    selected: Option<BootKey>,
    page: Page,
    compact: bool,
    forms: BTreeMap<BootKey, Form>,
    messages: BTreeMap<BootKey, (String, Color)>,
    pending: BTreeSet<BootKey>,
    prompting: bool,
    service_scroll: UniformListScrollHandle,
    log_scroll: UniformListScrollHandle,
    form_scroll: ScrollHandle,
}

#[derive(Clone, Copy)]
enum Command {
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
            cx.notify();
        })
        .detach();
        let mut this = Self {
            workspace,
            project,
            dashboard,
            focus: cx.focus_handle().tab_index(0).tab_stop(true),
            selected: None,
            page: Page::Configuration,
            compact: false,
            forms: BTreeMap::new(),
            messages: BTreeMap::new(),
            pending: BTreeSet::new(),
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
                return false;
            };
            app.state.active()
                || form.name.read(cx).text(cx) != key.name
                || !form.config(cx).is_ok_and(|draft| draft == app.config)
        });
        self.dashboard
            .update(cx, |dashboard, cx| dashboard.refresh(cx));
    }

    fn busy(&self, app: &BootApp, cx: &App) -> bool {
        self.pending.contains(&app.key) || self.dashboard.read(cx).loading()
    }

    fn sync(&mut self, cx: &App) {
        let apps = self.dashboard.read(cx).apps(cx);
        let visible = apps.iter().map(|app| &app.key).collect::<BTreeSet<_>>();
        // Field editors may still contain session-only values when a worktree loses trust.
        self.forms.retain(|key, _| visible.contains(key));
        self.messages.retain(|key, _| visible.contains(key));
        self.pending.retain(|key| visible.contains(key));
        if self
            .selected
            .as_ref()
            .is_none_or(|key| !visible.contains(key))
        {
            self.selected = None;
            if let Some(app) = apps
                .iter()
                .find(|app| app.state.active())
                .or_else(|| apps.first())
            {
                self.select(&app.key, &apps);
            }
        }
        if self.page == Page::Logs && self.log_scroll.is_scrolled_to_end().unwrap_or(true) {
            self.log_scroll.scroll_to_bottom();
        }
    }

    fn select(&mut self, key: &BootKey, apps: &[BootApp]) {
        let Some(index) = apps.iter().position(|app| app.key == *key) else {
            return;
        };
        self.service_scroll
            .scroll_to_item(index, ScrollStrategy::Nearest);
        if self.selected.as_ref() == Some(key) {
            return;
        }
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

    fn perform(&mut self, command: Command, window: &mut Window, cx: &mut Context<Self>) {
        let Some(app) = self.active(cx) else { return };
        if self.prompting
            || (self.busy(&app, cx) && !matches!(command, Command::Stop | Command::Health(_)))
        {
            return;
        }
        self.messages.remove(&app.key);
        let result = match command {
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
        self.switch(Page::Logs, window, cx);
        if let Some(session) = session {
            let key = app.key.clone();
            let generation = self.active(cx).map(|app| app.generation);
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
        Ok(())
    }

    fn save(&mut self, app: &BootApp, cx: &mut Context<Self>) -> Result<()> {
        let key = app.key.clone();
        let form = self
            .forms
            .get(&key)
            .context(ui::t("Open the launch configuration first."))?;
        let name = form.name.read(cx).text(cx).trim().to_owned();
        ensure!(!name.is_empty(), ui::t("Enter a configuration name."));
        let mut target = key.clone();
        target.name.clone_from(&name);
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
        self.pending.insert(key.clone());
        cx.spawn(async move |this, cx| {
            let result = request.await;
            this.update(cx, |this, cx| {
                if !this.pending.remove(&key) {
                    return;
                }
                match result {
                    Ok(saved) => {
                        this.forms.remove(&key);
                        if this.selected.as_ref() == Some(&key) {
                            let apps = this.dashboard.read(cx).apps(cx);
                            this.select(&saved, &apps);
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
        let key = app.key.clone();
        let generation = app.generation;
        let default = key.name == default_name(&key);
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
                    || !this.active(cx).is_some_and(|app| {
                        app.key == key && app.generation == generation && !app.state.active()
                    })
                {
                    return None;
                }
                this.pending.insert(key.clone());
                Some(
                    this.dashboard
                        .update(cx, |dashboard, cx| dashboard.remove(&key, cx)),
                )
            });
            let Some(request) = request.log_err().flatten() else {
                return;
            };
            let result = request.await;
            this.update(cx, |this, cx| {
                this.pending.remove(&key);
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
        if event.keystroke.modifiers.modified() {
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
                        let key = key.clone();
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
                                    let apps = this.dashboard.read(cx).apps(cx);
                                    this.select(&key, &apps);
                                    this.focus.focus(window, cx);
                                    cx.notify();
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
        let waiting = self.busy(app, cx) || self.prompting;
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
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.perform(Command::Stop, window, cx)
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
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.perform(Command::Run, window, cx)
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
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.perform(Command::Debug, window, cx)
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
                    .tooltip(Tooltip::text(source))
                    .child(
                        Icon::new(IconName::FileCode)
                            .color(Color::Muted)
                            .size(IconSize::Small),
                    )
                    .child(
                        Label::new(app.key.main.clone())
                            .color(Color::Muted)
                            .size(LabelSize::Small)
                            .truncate_start(),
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
        let default = app.key.name == default_name(&app.key);
        let imported = app.key.name.starts_with("IDE · ");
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
        let mut choices = vec![(None, ui::t("Inherit project JDK").to_owned())];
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

    fn configuration(&self, app: &BootApp, form: &Form, cx: &Context<Self>) -> Div {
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

        v_flex().w_full().max_w(rems(70.)).gap_3()
            .when(app.key.name.starts_with("IDE · "), |form| {
                form.child(Label::new(ui::t("Change the name to save a copy")).size(LabelSize::Small).color(Color::Muted))
            })
            .child(field_pair(form.name.clone(), form.profiles.clone()))
            .child(field_pair(runtime, jdk))
            .child(field_pair(form.cwd.clone(), form.port.clone()))
            .child(field_pair(form.vm_args.clone(), form.args.clone()))
            .child(v_flex().w_full().gap_1()
                .child(form.environment.clone())
                .child(Label::new(ui::t("One variable per line. KEY inherits its value. KEY=value lasts for this session only."))
                    .size(LabelSize::Small).color(Color::Muted))
                .child(Label::new(ui::t("Use ${NAME} for sensitive arguments and list NAME above."))
                    .size(LabelSize::Small).color(Color::Muted)))
            .child(div().h_px().w_full().bg(cx.theme().colors().border_variant))
            .child(v_flex().gap_2()
                .child(h_flex().gap_2().flex_wrap()
                    .child(Label::new("Actuator").weight(FontWeight::MEDIUM))
                    .child(Label::new(ui::t("Local health checks require confirmation.")).size(LabelSize::Small).color(Color::Muted)))
                .child(field_pair(form.management_port.clone(), form.health_path.clone())))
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
            Page::Configuration if self.pending.contains(&app.key) => {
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
                    self.configuration(app, form, cx)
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
            .key_context("SpringBootDashboard")
            .capture_key_down(cx.listener(Self::key_down))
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
        if !notes.is_empty() {
            let message = notes
                .iter()
                .map(|note| ui::t(note))
                .collect::<Vec<_>>()
                .join(" · ");
            root = root.child(notice("boot-notes", &message, Color::Muted));
        }
        if let Some(app) = selected {
            let services = self.services(&apps, window, cx).into_any_element();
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
        } else {
            root.child(
                empty_state(IconName::Server, ui::t("No Spring Boot applications found")).child(
                    Button::new("boot-discover", ui::t("Refresh"))
                        .start_icon(Icon::new(IconName::RotateCw).size(IconSize::Small))
                        .style(ButtonStyle::Outlined)
                        .tab_index(0_isize)
                        .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                ),
            )
        }
    }
}

impl Focusable for BootWorkspace {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl EventEmitter<()> for BootWorkspace {}

impl Item for BootWorkspace {
    type Event = ();

    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        ui::t("Spring Boot Dashboard").into()
    }

    fn tab_icon(&self, _: &Window, _: &App) -> Option<Icon> {
        Some(Icon::new(IconName::Server))
    }

    fn show_toolbar(&self) -> bool {
        false
    }
}

#[cfg(feature = "test-support")]
pub enum Drive {
    Select,
    Configure(BootConfig),
    SaveAs(String),
    Run,
    Debug,
    Stop,
    Logs,
    Health(u16),
    Refresh,
}

#[cfg(feature = "test-support")]
fn item(workspace: &Workspace, cx: &App) -> Result<Entity<BootWorkspace>> {
    workspace
        .item_of_type::<BootWorkspace>(cx)
        .context("Spring Boot Dashboard is not open")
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
    fn launch_options_round_trip_without_shell_splitting_or_echoing_bad_input() {
        let args = vec![
            r#"-Dtitle=One "two" three"#.to_string(),
            "--filter=*.java".to_string(),
        ];
        assert_eq!(
            arguments(&json_arguments(&args), "args").expect("JSON arguments"),
            args
        );
        assert!(arguments("", "args").expect("empty input").is_empty());
        for invalid in ["--extra", r#"[{"private":"value"}]"#, r#"["--extra",34]"#] {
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
                        .active_item_as::<BootWorkspace>(cx)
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
    async fn dashboard_reuses_one_item_and_preserves_independent_service_fields(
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
                assert_eq!(workspace.items_of_type::<BootWorkspace>(cx).count(), 1);
                let item = workspace
                    .active_item_as::<BootWorkspace>(cx)
                    .expect("dashboard");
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
                    this.sync(cx);
                    assert!(this.forms.is_empty());
                    assert!(this.selected.is_none());
                });
            })
            .expect("workspace update");
    }
}
