mod claude;
mod opencode;

use super::{
    Connection, NativeProvider,
    domain::Event,
    permissions::{NativePermissionMode, Policy, SessionPermissions},
    runtime::Command,
    wire::Wire,
};
use acp_thread::{AcpThread, AgentSessionConfigOptions};
use agent_client_protocol::v2::schema as acp;
use anyhow::{Context as _, Result, bail, ensure};
use claude::ClaudeInfo;
pub use claude::{ClaudeAccounting, ClaudeUsage};
use gpui::{App, Entity, SharedString, Task, WeakEntity};
use opencode::{Delivery, OpenCodeSelection};
pub use opencode::{OpenCodeInfo, OpenCodeUsage};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    cell::{Cell, Ref, RefCell},
    collections::BTreeMap,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

#[derive(Clone, Debug)]
struct ServiceTier {
    id: String,
    name: String,
    description: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Model {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub efforts: Vec<String>,
    pub default_effort: Option<String>,
    #[serde(default)]
    pub fast: bool,
    #[serde(default)]
    auto_mode: bool,
    #[serde(default)]
    pub image: Option<bool>,
    #[serde(flatten)]
    open_code: Option<Arc<opencode::OpenCodeModel>>,
    #[serde(skip)]
    default: bool,
    #[serde(skip)]
    description: Option<String>,
    #[serde(skip)]
    effort_descriptions: BTreeMap<String, String>,
    #[serde(skip)]
    tiers: Option<Vec<ServiceTier>>,
    #[serde(skip)]
    legacy_fast_alias: bool,
    #[serde(skip)]
    default_tier: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct NativeCommand {
    pub name: String,
    pub description: String,
    #[serde(skip)]
    pub codex_skill_path: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct SessionInfo {
    pub session_id: String,
    pub version: String,
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub commands: Vec<NativeCommand>,
    #[serde(default)]
    pub models: Vec<Model>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub(super) claude: Option<Arc<ClaudeInfo>>,
    pub(super) open_code: Option<Arc<OpenCodeInfo>>,
    #[serde(skip)]
    pub service_tier: Option<Option<String>>,
    pub plan: Option<String>,
    #[serde(skip)]
    pub permissions: Policy,
    #[serde(default)]
    pub history: Vec<Event>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum Speed {
    #[default]
    Inherit,
    Reset,
    Session(String),
    Turn(String),
}

impl Speed {
    fn id(&self) -> String {
        match self {
            Self::Inherit => "inherit".into(),
            Self::Reset => "reset".into(),
            Self::Session(id) if id == "default" => "standard".into(),
            Self::Session(id) => format!("tier:{id}"),
            Self::Turn(id) => format!("turn:{id}"),
        }
    }
}

#[derive(Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Selection {
    model: Option<String>,
    #[serde(skip)]
    effort: Option<String>,
    #[serde(flatten)]
    open_code: Option<OpenCodeSelection>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fast: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    claude_mode: Option<String>,
    #[serde(skip)]
    speed: Speed,
}

#[derive(Clone, Default)]
pub(super) struct Settings {
    model: Option<String>,
    open_code: Option<OpenCodeSelection>,
    effort: Option<Option<String>>,
    tier: Option<Option<String>>,
    fast: Option<bool>,
    claude_mode: Option<String>,
}

pub(super) enum ConfigurationEvent {
    Accepted,
    Rejected,
    Settings(Settings),
    Rerouted(String),
}

impl ConfigurationEvent {
    pub(super) fn settings(value: &Value) -> Self {
        let nullable = |key| match value.get(key) {
            Some(Value::Null) => Some(None),
            Some(value) => identifier(value).map(Some),
            None => None,
        };
        Self::Settings(Settings {
            model: identifier(&value["model"]),
            effort: nullable("effort"),
            tier: nullable("serviceTier"),
            ..Default::default()
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ApplyState {
    #[default]
    Confirmed,
    NextTurn,
    Requested,
    Unconfirmed,
    Rejected,
    Adjusted,
}

#[derive(Default)]
struct Configuration {
    selected: Selection,
    requested: Option<Selection>,
    applied: Settings,
    state: ApplyState,
    reroute: Option<String>,
    invalidated_choices: bool,
}

pub(super) struct Config {
    provider: NativeProvider,
    info: RefCell<SessionInfo>,
    pub(super) plan: RefCell<Option<String>>,
    pub(super) prediction_submission: Cell<Option<acp_thread::SubmissionId>>,
    pub(super) permissions: SessionPermissions,
    commands: RefCell<Vec<NativeCommand>>,
    configuration: RefCell<Configuration>,
    closed: Cell<bool>,
    quota: RefCell<Option<Rc<QuotaSnapshot>>>,
    accounting: RefCell<Rc<ClaudeAccounting>>,
    open_code_usage: RefCell<Rc<OpenCodeUsage>>,
    delivery: Cell<Option<Delivery>>,
    revision: Cell<u64>,
    capabilities: RefCell<watch::Sender<acp::PromptCapabilities>>,
    changes: RefCell<watch::Sender<()>>,
}

impl Config {
    pub fn replace_commands(&self, mut commands: Vec<NativeCommand>) {
        // A bare slash name must resolve to exactly one provider command.
        let mut counts = collections::HashMap::default();
        for command in &commands {
            *counts.entry(command.name.clone()).or_insert(0) += 1;
        }
        commands.retain(|command| {
            counts.get(&command.name) == Some(&1)
                && !command.name.is_empty()
                && command.name.len() <= 128
                && !matches!(command.name.as_str(), "login" | "logout")
                && command
                    .name
                    .chars()
                    .all(|ch| ch.is_alphanumeric() || matches!(ch, '-' | '_' | ':' | '.'))
        });
        self.commands.replace(commands);
    }

    pub fn new(provider: NativeProvider, mut info: SessionInfo) -> Self {
        let commands = std::mem::take(&mut info.commands);
        if provider == NativeProvider::OpenCode {
            info.prepare_open_code();
        } else {
            info.open_code = None;
        }
        info.prepare_catalog(provider);
        if info.model.is_none() && provider == NativeProvider::Codex {
            info.model = info
                .models
                .iter()
                .find(|model| model.default)
                .map(|model| model.id.clone());
        }
        let claude = info.claude.as_deref();
        let claude_mode = claude.and_then(|claude| claude.mode.clone());
        let fast = claude.and_then(|claude| claude.fast);
        let open_code = info.open_code.as_deref().map(OpenCodeSelection::from);
        let selected = Selection {
            model: info.model.clone(),
            open_code: open_code.clone(),
            effort: info.effort.clone(),
            fast: (provider == NativeProvider::Claude).then_some(fast.unwrap_or_default()),
            claude_mode: claude_mode.clone(),
            speed: Speed::Inherit,
        };
        let mut configuration = Configuration {
            state: if provider == NativeProvider::Codex && info.service_tier.is_none()
                || provider == NativeProvider::Claude
                    && (info.model.is_none() || claude_mode.is_none())
            {
                ApplyState::Unconfirmed
            } else {
                ApplyState::Confirmed
            },
            applied: Settings {
                model: info.model.clone(),
                open_code,
                effort: Some(info.effort.clone()),
                tier: info.service_tier.take(),
                fast,
                claude_mode,
            },
            selected,
            ..Default::default()
        };
        if provider == NativeProvider::OpenCode {
            configuration.invalidated_choices =
                info.reconcile_open_code(&mut configuration.selected);
            if configuration.invalidated_choices
                || info.model.is_none()
                || !info
                    .open_code
                    .as_ref()
                    .is_some_and(|snapshot| snapshot.confirmed)
            {
                configuration.state = ApplyState::Unconfirmed;
            }
        }
        let config = Self {
            provider,
            plan: RefCell::new(info.plan.take()),
            prediction_submission: Cell::new(None),
            permissions: SessionPermissions::new(info.permissions),
            info: RefCell::new(info),
            commands: RefCell::default(),
            configuration: RefCell::new(configuration),
            quota: RefCell::default(),
            accounting: RefCell::default(),
            open_code_usage: RefCell::default(),
            delivery: Cell::default(),
            revision: Cell::default(),
            closed: Cell::default(),
            capabilities: RefCell::new(watch::channel(acp::PromptCapabilities::new()).0),
            changes: RefCell::new(watch::channel(()).0),
        };
        config.replace_commands(commands);
        config.refresh();
        config
    }

    pub fn commands(&self) -> Vec<acp::AvailableCommand> {
        self.commands
            .borrow()
            .iter()
            .map(|command| {
                let item = acp::Command::new(command.name.clone(), command.description.clone())
                    .input(acp::AvailableCommandInput::Text(
                        acp::TextCommandInput::new(""),
                    ));
                acp::AvailableCommand::Command(if command.codex_skill_path.is_some() {
                    item.meta(acp::Meta::from_iter([(
                        "luma.dev/commandSource".to_owned(),
                        json!("skill"),
                    )]))
                } else {
                    item
                })
            })
            .collect()
    }

    pub fn supports(&self, key: &str) -> bool {
        !self.closed.get()
            && self
                .info
                .borrow()
                .capabilities
                .iter()
                .any(|item| item == key)
    }

    pub fn can_steer(&self) -> bool {
        self.supports("steer")
    }

    fn current(&self) -> Option<Ref<'_, Model>> {
        let selected = &self.configuration.borrow().selected;
        self.lookup(selected.model.as_deref())
    }

    fn lookup(&self, id: Option<&str>) -> Option<Ref<'_, Model>> {
        if self.closed.get() {
            return None;
        }
        Ref::filter_map(self.info.borrow(), |info| {
            info.models.iter().find(|item| Some(item.id.as_str()) == id)
        })
        .ok()
    }

    fn image(&self) -> bool {
        self.current()
            .and_then(|model| model.image)
            .unwrap_or_else(|| self.provider == NativeProvider::Codex && self.supports("image"))
    }

    fn refresh(&self) {
        self.revision.set(self.revision.get().wrapping_add(1));
        let mut caps = acp::PromptCapabilities::new()
            .embedded_context(acp::PromptEmbeddedContextCapabilities::new());
        if self.image() {
            caps = caps.image(acp::PromptImageCapabilities::new());
        }
        // The initial value is set before AcpThread creates its receiver.
        if self.capabilities.borrow_mut().send(caps).is_err() {
            log::trace!("Native prompt capability snapshot has no observer");
        }
        if self.changes.borrow_mut().send(()).is_err() {
            log::trace!("Native configuration has no observer");
        }
    }

    pub fn prompt_capabilities(&self) -> watch::Receiver<acp::PromptCapabilities> {
        self.capabilities.borrow().receiver()
    }

    pub fn summary(&self) -> SharedString {
        let model = self.current();
        let features = [
            (self.supports("model"), ui::t("Model")),
            (
                model
                    .as_ref()
                    .is_some_and(|model| !model.efforts.is_empty()),
                ui::t("Reasoning"),
            ),
            (
                model.as_ref().is_some_and(|model| {
                    model.fast
                        || model.tiers.is_some()
                        || self.provider == NativeProvider::OpenCode
                            && !self.info.borrow().open_code_speeds(model).is_empty()
                }),
                ui::t("Response speed"),
            ),
            (self.supports("approval"), ui::t("Approvals")),
            (self.supports("questions"), ui::t("Interactive questions")),
            (self.supports("sandbox"), ui::t("Sandbox")),
            (self.can_steer(), ui::t("Steering")),
            (self.supports("interrupt"), ui::t("Interrupt")),
            (self.supports("resume"), ui::t("Resume")),
            (self.supports("fork"), ui::t("Fork")),
            (self.supports("subagents"), ui::t("Subagents")),
            (self.supports("mcp"), "MCP"),
            (self.supports("skills"), ui::t("Skills")),
            (self.image(), ui::t("Images")),
            (self.supports("terminal"), ui::t("Terminal")),
            (self.supports("files"), ui::t("File changes")),
            (self.supports("compaction"), ui::t("Context compaction")),
            (self.supports("usage"), ui::t("Token usage")),
            (self.supports("extensions"), ui::t("Native extensions")),
        ];
        let info = self.info.borrow();
        let runtime = if self.provider == NativeProvider::Claude {
            format!(
                "{} {} · CLI {}",
                self.provider.label(),
                super::launch::CLAUDE_SDK_VERSION,
                info.version
            )
        } else {
            format!("{} · {}", self.provider.label(), info.version)
        };
        let mut lines = vec![runtime];
        if let Some(plan) = self.plan.borrow().as_deref() {
            lines.push(format!("ChatGPT · {plan}"));
        }
        if !self.closed.get() {
            lines.push(self.configuration_status());
        }
        for (available, heading) in [(true, ui::t("Supported")), (false, ui::t("Unavailable"))] {
            let names = features
                .iter()
                .filter_map(|(enabled, name)| (*enabled == available).then_some(*name))
                .collect::<Vec<_>>();
            if !names.is_empty() {
                lines.push(format!("{heading} · {}", names.join(", ")));
            }
        }
        lines.join("\n").into()
    }

    fn turn_speed_supported(&self) -> bool {
        super::codex::at_least(&self.info.borrow().version, 179)
    }

    fn configuration_status(&self) -> String {
        let state = self.configuration.borrow();
        let label = match state.state {
            ApplyState::Confirmed => ui::t("Confirmed"),
            ApplyState::NextTurn => ui::t("Applies next turn"),
            ApplyState::Requested => ui::t("Requested"),
            ApplyState::Unconfirmed => ui::t("Not yet confirmed"),
            ApplyState::Rejected => ui::t("Declined"),
            ApplyState::Adjusted => ui::t("Adjusted by the runtime"),
        };
        let mut lines = vec![label.to_owned()];
        let request = match state.state {
            ApplyState::Unconfirmed if self.provider == NativeProvider::OpenCode => {
                Some(&state.selected)
            }
            ApplyState::Requested | ApplyState::Unconfirmed => state.requested.as_ref(),
            ApplyState::NextTurn if self.provider != NativeProvider::Codex => Some(&state.selected),
            _ => None,
        };
        if let Some(request) = request {
            let mut requested = vec![request.model.as_deref().unwrap_or_else(|| ui::t("Default"))];
            if let Some(effort) = &request.effort {
                requested.push(effort);
            }
            if let Some(open_code) = &request.open_code {
                open_code.describe(&mut requested);
            }
            if self.provider == NativeProvider::Claude {
                if let Some(mode) = &request.claude_mode {
                    requested.push(NativeCatalog::claude_mode_label(mode));
                }
                if let Some(fast) = request.fast {
                    requested.push(if fast {
                        ui::t("Fast mode")
                    } else {
                        ui::t("Standard")
                    });
                }
            }
            match &request.speed {
                Speed::Inherit => {}
                Speed::Reset => requested.push(ui::t("Reset")),
                Speed::Turn(id) | Speed::Session(id) => requested.push(id),
            }
            if request.open_code.is_some() {
                lines.push(format!("{} · {}", ui::t("Selected"), requested.join(" · ")));
            } else {
                lines.push(requested.join(" · "));
            }
        }
        let mut effective = Vec::new();
        if let Some(model) = &state.applied.model {
            effective.push(model.as_str());
        }
        if let Some(open_code) = &state.applied.open_code {
            open_code.describe(&mut effective);
        }
        if let Some(Some(effort)) = &state.applied.effort {
            effective.push(effort);
        }
        if let Some(tier) = &state.applied.tier {
            effective.push(tier.as_deref().unwrap_or_else(|| ui::t("Default")));
        }
        if let Some(mode) = &state.applied.claude_mode {
            effective.push(NativeCatalog::claude_mode_label(mode));
        }
        if let Some(fast) = state.applied.fast {
            effective.push(if fast {
                ui::t("Fast mode")
            } else {
                ui::t("Standard")
            });
        }
        if !effective.is_empty()
            && self
                .info
                .borrow()
                .open_code
                .as_ref()
                .is_none_or(|info| info.confirmed)
        {
            lines.push(format!(
                "{} · {}",
                ui::t("Last reported"),
                effective.join(" · ")
            ));
        }
        if let Some(model) = &state.reroute {
            lines.push(format!("{} · {model}", ui::t("Rerouted to")));
        }
        if state.invalidated_choices {
            lines.push(ui::t("Some choices were reset for this model.").to_owned());
        }
        if let Some(reason) = self
            .info
            .borrow()
            .claude
            .as_ref()
            .and_then(|info| info.fast_disabled.as_deref())
        {
            lines.push(format!(
                "{} · {}",
                ui::t("Fast mode"),
                claude::disabled_reason(reason)
            ));
        }
        lines.join("\n")
    }

    pub(super) fn requested(&self) {
        if self.closed.get() {
            return;
        }
        self.delivery.take();
        let request = self.for_request();
        let mut state = self.configuration.borrow_mut();
        state.requested = Some(request);
        state.state = ApplyState::Requested;
        state.reroute = None;
        drop(state);
        self.refresh();
    }

    pub(super) fn observe(&self, event: ConfigurationEvent) {
        if self.provider == NativeProvider::OpenCode {
            if matches!(event, ConfigurationEvent::Rejected) && !self.closed.get() {
                self.reject_open_code();
            }
            return;
        }
        if self.provider == NativeProvider::Claude {
            if matches!(event, ConfigurationEvent::Rejected) && !self.closed.get() {
                self.reject_claude();
            }
            return;
        }
        if self.provider != NativeProvider::Codex || self.closed.get() {
            return;
        }
        let mut state = self.configuration.borrow_mut();
        let unchanged = state.state == ApplyState::Requested && state.requested.is_some();
        match event {
            ConfigurationEvent::Rerouted(model) => {
                // Reroutes describe the active turn. They don't change the next turn's model.
                state.reroute = Some(model);
            }
            ConfigurationEvent::Rejected => {
                if unchanged {
                    state.selected = self.confirmed_selection(&state.applied);
                    state.state = ApplyState::Rejected;
                    state.requested = None;
                }
            }
            ConfigurationEvent::Accepted => {
                // turn/start only acknowledges the turn ID. Never claim it confirmed a tier.
                if unchanged {
                    if matches!(state.selected.speed, Speed::Turn(_) | Speed::Reset) {
                        state.selected.speed = Speed::Inherit;
                    }
                    state.state = ApplyState::Unconfirmed;
                }
            }
            ConfigurationEvent::Settings(settings) => {
                let observed = settings.model.is_some()
                    && settings.effort.is_some()
                    && settings.tier.is_some();
                if let Some(model) = settings.model {
                    if state.applied.model.as_ref() != Some(&model) {
                        state.applied.effort = None;
                        state.applied.tier = None;
                    }
                    state.applied.model = Some(model);
                }
                if settings.effort.is_some() {
                    state.applied.effort = settings.effort;
                }
                if settings.tier.is_some() {
                    state.applied.tier = settings.tier;
                }
                // A reply can race a fresh edit for the next turn.
                if state.state != ApplyState::NextTurn {
                    let requested = state.requested.take();
                    let adjusted = requested.as_ref().is_some_and(|request| {
                        request.model != state.applied.model
                            || request.effort.as_ref().is_some_and(|effort| {
                                state
                                    .applied
                                    .effort
                                    .as_ref()
                                    .is_some_and(|actual| actual.as_ref() != Some(effort))
                            })
                            || match &request.speed {
                                Speed::Session(tier) => {
                                    state.applied.tier.as_ref().is_some_and(|actual| {
                                        actual.as_deref().map(|id| {
                                            self.lookup(state.applied.model.as_deref())
                                                .map_or(id, |model| model.tier_id(id))
                                        }) != Some(tier.as_str())
                                    })
                                }
                                Speed::Reset => {
                                    state.applied.tier.as_ref().is_some_and(Option::is_some)
                                }
                                _ => false,
                            }
                    });
                    state.selected = self.confirmed_selection(&state.applied);
                    state.state = if adjusted {
                        ApplyState::Adjusted
                    } else if !observed
                        || requested.is_some_and(|request| matches!(request.speed, Speed::Turn(_)))
                    {
                        ApplyState::Unconfirmed
                    } else {
                        ApplyState::Confirmed
                    };
                }
            }
        }
        drop(state);
        self.refresh();
    }

    fn confirmed_selection(&self, settings: &Settings) -> Selection {
        let model = self.lookup(settings.model.as_deref());
        Selection {
            model: settings.model.clone(),
            open_code: settings.open_code.clone(),
            effort: settings
                .effort
                .clone()
                .flatten()
                .filter(|effort| model.is_some_and(|model| model.efforts.contains(effort))),
            // The effective value already belongs to the thread. Do not re-send a paid override.
            speed: Speed::Inherit,
            fast: None,
            claude_mode: None,
        }
    }

    fn for_request(&self) -> Selection {
        let mut selection = self.configuration.borrow().selected.clone();
        // App Server treats null as "keep the previous turn's effort override".
        if self.provider == NativeProvider::Codex && selection.effort.is_none() {
            selection.effort = self
                .current()
                .and_then(|model| model.default_effort.clone());
        }
        selection
    }

    pub(super) fn update_quota(&self, quota: QuotaSnapshot) -> language_model::AccountQuota {
        let reported = quota.reported();
        if !self.closed.get() {
            self.quota.replace(Some(Rc::new(quota)));
        }
        reported
    }

    pub(super) fn clear_quota(&self) {
        self.quota.take();
    }

    pub(super) fn invalidate(&self) {
        self.closed.set(true);
        self.clear_quota();
        self.plan.take();
        self.commands.take();
        self.accounting.take();
        self.open_code_usage.take();
        self.delivery.take();
        self.info.borrow_mut().open_code.take();
        self.info.borrow_mut().claude.take();
        self.configuration.take();
        self.refresh();
    }

    pub(super) fn set(&self, id: &str, value: acp::SessionConfigOptionValue) -> Result<()> {
        ensure!(!self.closed.get(), "Native session is closed");
        if self.provider == NativeProvider::OpenCode {
            return self.set_open_code(id, value);
        }
        let current = self.current();
        let mut state = self.configuration.borrow_mut();
        let mut selected = state.selected.clone();
        match (id, value) {
            ("model", acp::SessionConfigOptionValue::Id { value }) if self.supports("model") => {
                if value.0.as_ref() == "provider-default" && current.is_none() {
                    return Ok(());
                }
                let model = self
                    .lookup(Some(value.0.as_ref()))
                    .context("Unknown native model")?;
                if selected.model.as_ref() == Some(&model.id) {
                    return Ok(());
                }
                selected.model = Some(model.id.clone());
                if self.provider == NativeProvider::Codex {
                    let unsupported_effort = selected
                        .effort
                        .as_ref()
                        .is_some_and(|effort| !model.efforts.contains(effort));
                    if unsupported_effort {
                        selected.effort = None;
                    }
                    let tier = match &selected.speed {
                        Speed::Session(tier) | Speed::Turn(tier) => Some(tier),
                        Speed::Inherit => state.applied.tier.as_ref().and_then(Option::as_ref),
                        Speed::Reset => None,
                    };
                    let unsupported_tier = tier.is_some_and(|id| !model.supports_tier(id));
                    if unsupported_tier {
                        selected.speed = Speed::Reset;
                    }
                    state.invalidated_choices = unsupported_effort || unsupported_tier;
                } else {
                    state.invalidated_choices =
                        selected.effort.is_some() || selected.fast == Some(true);
                    selected.effort = None;
                    selected.fast = Some(false);
                    if self.provider == NativeProvider::Claude {
                        state.invalidated_choices |= self.info.borrow().reconcile(&mut selected);
                    }
                }
            }
            ("effort", acp::SessionConfigOptionValue::Id { value }) => {
                let model = current
                    .filter(|model| !model.efforts.is_empty())
                    .context("Unsupported reasoning effort")?;
                let effort = value.0.to_string();
                ensure!(
                    effort == "provider-default" || model.efforts.contains(&effort),
                    "Unsupported reasoning effort"
                );
                selected.effort = (effort != "provider-default").then_some(effort);
            }
            ("speed", acp::SessionConfigOptionValue::Id { value })
                if self.provider == NativeProvider::Codex =>
            {
                let model = current.context("Unknown Codex model")?;
                selected.speed = model
                    .speed_choices(self.turn_speed_supported(), &state.applied)
                    .into_iter()
                    .find(|(speed, _)| speed.id() == value.0.as_ref())
                    .map(|(speed, _)| speed)
                    .context("Unsupported response speed")?;
            }
            ("fast", acp::SessionConfigOptionValue::Boolean { value })
                if self.provider != NativeProvider::Codex
                    && current.as_deref().is_some_and(|model| model.fast) =>
            {
                selected.fast = Some(value)
            }
            ("claudeMode", acp::SessionConfigOptionValue::Id { value })
                if self.provider == NativeProvider::Claude =>
            {
                let mode = value.0.to_string();
                ensure!(
                    self.info.borrow().supports_mode(&mode, current.as_deref()),
                    "Unsupported Claude permission mode"
                );
                selected.claude_mode = Some(mode);
            }
            _ => bail!("Unsupported native configuration option"),
        }
        if selected != state.selected {
            state.selected = selected;
            state.state = ApplyState::NextTurn;
        }
        drop(state);
        self.refresh();
        Ok(())
    }
}

impl Model {
    fn tier_id<'a>(&self, id: &'a str) -> &'a str {
        // Older catalogs offered "fast" while some thread receipts called it "priority".
        // Modern catalogs may intentionally advertise both as distinct choices.
        if self.legacy_fast_alias && id == "priority" {
            "fast"
        } else {
            id
        }
    }

    fn supports_tier(&self, id: &str) -> bool {
        let id = self.tier_id(id);
        self.tiers
            .as_ref()
            .is_some_and(|tiers| id == "default" || tiers.iter().any(|tier| tier.id == id))
    }

    fn speed_choices(
        &self,
        for_turn: bool,
        applied: &Settings,
    ) -> Vec<(Speed, acp::SessionConfigSelectOption)> {
        use acp::SessionConfigSelectOption as Choice;
        let Some(tiers) = &self.tiers else {
            return Vec::new();
        };
        let current = applied.tier.as_ref().and_then(Option::as_deref);
        let inherited = current.or(self.default_tier.as_deref());
        let label = |id: &str| {
            let id = self.tier_id(id);
            tiers
                .iter()
                .find(|tier| tier.id == id)
                .map(|tier| tier.name.clone())
                .unwrap_or_else(|| {
                    if id == "default" {
                        ui::t("Standard").to_owned()
                    } else {
                        id.to_owned()
                    }
                })
        };
        let inherited = match inherited {
            Some(id) => format!("{} · {}", ui::t("Inherit"), label(id)),
            None => ui::t("Inherit").to_owned(),
        };
        let mut choices = Vec::new();
        if applied.model.as_ref() == Some(&self.id)
            || current.is_none_or(|id| self.supports_tier(id))
        {
            choices.push((Speed::Inherit, Choice::new("inherit", inherited)));
        }
        let standard = tiers.iter().find(|tier| tier.id == "default");
        for turn in [false, true] {
            if turn && !for_turn {
                continue;
            }
            let mut add = |id: &str, name: String, description: Option<String>| {
                let (speed, name) = if turn {
                    (
                        Speed::Turn(id.to_owned()),
                        format!("{} · {name}", ui::t("Next turn only")),
                    )
                } else {
                    (Speed::Session(id.to_owned()), name)
                };
                let choice = Choice::new(speed.id(), name).description(description);
                choices.push((speed, choice));
            };
            add(
                "default",
                label("default"),
                standard.and_then(|tier| tier.description.clone()),
            );
            for tier in tiers.iter().filter(|tier| tier.id != "default") {
                add(&tier.id, tier.name.clone(), tier.description.clone());
            }
            if !turn {
                let reset = self
                    .default_tier
                    .as_deref()
                    .map(label)
                    .unwrap_or_else(|| ui::t("Default").to_owned());
                choices.push((
                    Speed::Reset,
                    Choice::new("reset", format!("{} · {reset}", ui::t("Reset"))),
                ));
            }
        }
        choices
    }
}

impl AgentSessionConfigOptions for Config {
    fn config_options(&self) -> Vec<acp::SessionConfigOption> {
        use acp::{
            SessionConfigOption as OptionSpec, SessionConfigOptionCategory as Category,
            SessionConfigSelectOption as Choice,
        };
        if self.provider == NativeProvider::OpenCode {
            return self.open_code_options();
        }
        let state = self.configuration.borrow();
        let selected = &state.selected;
        let mut options = Vec::new();
        let info = self.info.borrow();
        if self.supports("model") && !info.models.is_empty() {
            let mut choices = info
                .models
                .iter()
                .map(|model| {
                    Choice::new(model.id.clone(), model.name.clone())
                        .description(model.description.clone())
                })
                .collect::<Vec<_>>();
            if self.current().is_none() {
                let fallback = selected
                    .model
                    .clone()
                    .unwrap_or_else(|| ui::t("Default").to_owned());
                choices.insert(0, Choice::new("provider-default", fallback));
            }
            options.push(
                OptionSpec::select(
                    "model",
                    ui::t("Model"),
                    self.current()
                        .map_or_else(|| "provider-default".to_owned(), |model| model.id.clone()),
                    choices,
                )
                .category(Category::Model)
                .description(self.configuration_status()),
            );
        }
        if let Some(model) = self.current() {
            if !model.efforts.is_empty() {
                let mut choices = model
                    .efforts
                    .iter()
                    .map(|effort| {
                        Choice::new(effort.clone(), effort.clone())
                            .description(model.effort_descriptions.get(effort).cloned())
                    })
                    .collect::<Vec<_>>();
                let default = match &model.default_effort {
                    Some(effort) => format!("{} · {effort}", ui::t("Default")),
                    None => ui::t("Default").to_owned(),
                };
                choices.insert(0, Choice::new("provider-default", default));
                options.push(
                    OptionSpec::select(
                        "effort",
                        ui::t("Reasoning"),
                        selected
                            .effort
                            .clone()
                            .unwrap_or_else(|| "provider-default".into()),
                        choices,
                    )
                    .category(Category::ThoughtLevel),
                );
            }
            if self.provider == NativeProvider::Codex && model.tiers.is_some() {
                let choices = model
                    .speed_choices(self.turn_speed_supported(), &state.applied)
                    .into_iter()
                    .map(|(_, option)| option)
                    .collect::<Vec<_>>();
                options.push(
                    OptionSpec::select(
                        "speed",
                        ui::t("Response speed"),
                        selected.speed.id(),
                        choices,
                    )
                    .category(Category::Speed)
                    .description(self.configuration_status()),
                );
            } else if model.fast && self.provider != NativeProvider::Codex {
                options.push(
                    OptionSpec::boolean(
                        "fast",
                        ui::t("Fast mode"),
                        selected.fast.unwrap_or_default(),
                    )
                    .category(Category::Speed),
                );
            }
        }
        options
    }

    fn is_read_only(&self) -> bool {
        self.closed.get()
            || self.provider == NativeProvider::OpenCode
                && self.configuration.borrow().requested.is_some()
    }

    fn watch(&self, _: &mut App) -> Option<watch::Receiver<()>> {
        Some(self.changes.borrow().receiver())
    }

    fn set_config_option(
        &self,
        id: acp::SessionConfigId,
        value: acp::SessionConfigOptionValue,
        _: &mut App,
    ) -> Task<Result<Vec<acp::SessionConfigOption>>> {
        // The runtime permissions menu checks the live session and the composer queue first.
        if id.0.as_ref() == "claudeMode" {
            return Task::ready(Err(anyhow::anyhow!(ui::t(
                "This session changed. Open the permissions menu again."
            ))));
        }
        Task::ready(
            self.set(id.0.as_ref(), value)
                .map(|()| self.config_options()),
        )
    }
}

#[derive(Serialize)]
pub(super) struct Input {
    pub content: Vec<Value>,
    #[serde(skip)]
    pub plain_prompt: bool,
    #[serde(rename = "promptSuggestions", skip_serializing_if = "Option::is_none")]
    pub prompt_suggestions: Option<bool>,
    #[serde(rename = "permissionMode", skip_serializing_if = "Option::is_none")]
    permission_mode: Option<NativePermissionMode>,
    #[serde(flatten)]
    selection: Selection,
    #[serde(skip_serializing_if = "Option::is_none")]
    effort: Option<Option<String>>,
    #[serde(rename = "serviceTier", skip_serializing_if = "Option::is_none")]
    service_tier: Option<Option<String>>,
    #[serde(rename = "serviceTierForTurn", skip_serializing_if = "Option::is_none")]
    service_tier_for_turn: Option<String>,
}

impl Input {
    pub fn validate(content: &[acp::ContentBlock], config: &Config) -> Result<()> {
        ensure!(!config.closed.get(), "Native session is closed");
        ensure!(!content.is_empty(), "Empty native prompt");
        if config.provider == NativeProvider::OpenCode {
            config.validate_open_code()?;
        }
        if config.provider == NativeProvider::Codex
            && let Some(acp::ContentBlock::Text(first)) = content.first()
            && first.text.split_whitespace().next() == Some("/compact")
        {
            ensure!(
                content.len() == 1 && first.text.trim() == "/compact",
                "Codex compaction requires /compact without arguments or attachments"
            );
        }
        for block in content {
            match block {
                acp::ContentBlock::Text(_) | acp::ContentBlock::ResourceLink(_) => {}
                acp::ContentBlock::Resource(resource)
                    if matches!(
                        resource.resource,
                        acp::EmbeddedResourceResource::TextResourceContents(_)
                    ) => {}
                acp::ContentBlock::Image(image)
                    if config.image()
                        && matches!(
                            image.mime_type.0.as_ref(),
                            "image/png" | "image/jpeg" | "image/gif" | "image/webp"
                        ) => {}
                _ => bail!("The selected native model cannot receive this content"),
            }
        }
        Ok(())
    }

    pub fn from_blocks(blocks: &[acp::ContentBlock], config: &Config) -> Result<Self> {
        Self::validate(blocks, config)?;
        let mut content = Vec::with_capacity(blocks.len());
        for block in blocks {
            let text = match block {
                acp::ContentBlock::Text(text) => text.text.clone(),
                acp::ContentBlock::ResourceLink(link) => format!("{} ({})", link.name, link.uri),
                acp::ContentBlock::Resource(resource) => {
                    let acp::EmbeddedResourceResource::TextResourceContents(text) =
                        &resource.resource
                    else {
                        bail!("Unsupported binary resource")
                    };
                    format!("{}\n{}", text.uri, text.text)
                }
                acp::ContentBlock::Image(image) => {
                    content
                        .push(json!({"type":"image","mimeType":image.mime_type,"data":image.data}));
                    continue;
                }
                _ => bail!("Unsupported native content"),
            };
            content.push(json!({"type":"text","text":text}));
        }
        if config.provider == NativeProvider::Codex {
            super::codex::attach_skill(&mut content, &config.commands.borrow());
        }
        let selection = config.for_request();
        let (service_tier, service_tier_for_turn) = match &selection.speed {
            Speed::Inherit => (None, None),
            Speed::Reset => (Some(None), None),
            Speed::Session(id) => (Some(Some(id.clone())), None),
            Speed::Turn(id) => (None, Some(id.clone())),
        };
        Ok(Self {
            content,
            plain_prompt: matches!(blocks, [acp::ContentBlock::Text(block)]
                if !block.text.trim().is_empty() && !block.text.trim_start().starts_with('/')),
            prompt_suggestions: None,
            effort: (config.provider != NativeProvider::OpenCode).then(|| selection.effort.clone()),
            selection,
            service_tier,
            service_tier_for_turn,
            permission_mode: (config.provider == NativeProvider::Codex)
                .then(|| config.permissions.mode()),
        })
    }
}

fn identifier(value: &Value) -> Option<String> {
    let value = value.as_str()?;
    (!value.trim().is_empty() && value.len() <= 256 && !value.contains(char::is_control))
        .then(|| value.to_owned())
}

pub(super) fn apply_speed(input: &Value, params: &mut Value) -> Result<()> {
    ensure!(
        input.get("serviceTier").is_none() || input.get("serviceTierForTurn").is_none(),
        "Ambiguous Codex service tier"
    );
    for field in ["serviceTier", "serviceTierForTurn"] {
        if let Some(value) = input.get(field) {
            ensure!(
                value.is_null() || identifier(value).is_some(),
                "Invalid Codex service tier"
            );
            params[field] = value.clone();
        }
    }
    Ok(())
}

pub(super) fn model(item: Value) -> Option<Model> {
    if item["hidden"] == true
        || item["modelProvider"]
            .as_str()
            .is_some_and(|provider| provider != "openai")
    {
        return None;
    }
    let id = identifier(&item["model"]).or_else(|| identifier(&item["id"]))?;
    let description = |item: &Value| {
        item["description"]
            .as_str()
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    let mut effort_descriptions = BTreeMap::new();
    let mut efforts = Vec::new();
    for option in item["supportedReasoningEfforts"]
        .as_array()
        .into_iter()
        .flatten()
    {
        if let Some(effort) = identifier(&option["reasoningEffort"])
            && !efforts.contains(&effort)
        {
            if let Some(text) = description(option) {
                effort_descriptions.insert(effort.clone(), text);
            }
            efforts.push(effort);
        }
    }
    let default_effort =
        identifier(&item["defaultReasoningEffort"]).filter(|effort| efforts.contains(effort));
    // The legacy list is deprecated. An explicit empty modern list must not resurrect its entries.
    let modern = item["serviceTiers"].as_array();
    let tiers = modern
        .or_else(|| item["additionalSpeedTiers"].as_array())
        .map(|items| {
            let mut seen = collections::HashSet::default();
            items
                .iter()
                .filter_map(|tier| {
                    let id = identifier(if modern.is_some() { &tier["id"] } else { tier })?;
                    if !seen.insert(id.clone()) {
                        return None;
                    }
                    let name = identifier(&tier["name"]).unwrap_or_else(|| match id.as_str() {
                        "fast" | "priority" => ui::t("Fast mode").to_owned(),
                        "default" => ui::t("Standard").to_owned(),
                        _ => id.clone(),
                    });
                    Some(ServiceTier {
                        id,
                        name,
                        description: description(tier),
                    })
                })
                .collect()
        });
    Some(Model {
        name: identifier(&item["displayName"]).unwrap_or_else(|| id.clone()),
        description: description(&item),
        default: item["isDefault"] == true,
        default_effort,
        effort_descriptions,
        efforts,
        tiers,
        legacy_fast_alias: modern.is_none()
            && item["additionalSpeedTiers"]
                .as_array()
                .is_some_and(|items| {
                    items.iter().any(|id| id == "fast") && !items.iter().any(|id| id == "priority")
                }),
        default_tier: identifier(&item["defaultServiceTier"]),
        image: Some(
            item["inputModalities"]
                .as_array()
                .is_some_and(|values| values.iter().any(|value| value == "image")),
        ),
        id,
        ..Default::default()
    })
}

#[derive(Clone, Debug, Default, PartialEq)]
struct WindowPatch {
    percent: Option<f64>,
    // Omitted window fields retain their prior value. Explicit null removes the estimate.
    duration: Option<Option<u64>>,
    reset: Option<Option<i64>>,
}

impl WindowPatch {
    fn parse(value: &Value) -> Self {
        if value.get("usedPercent").is_some()
            && !value["usedPercent"]
                .as_f64()
                .is_some_and(|number| (0.0..=100.0).contains(&number))
        {
            return Self::default();
        }
        Self {
            percent: value["usedPercent"].as_f64(),
            duration: value.get("windowDurationMins").map(|minutes| {
                minutes
                    .as_u64()
                    .filter(|value| *value > 0)
                    .and_then(|value| value.checked_mul(60))
            }),
            reset: value
                .get("resetsAt")
                .map(|reset| reset.as_i64().filter(|value| *value > 0)),
        }
    }

    fn merge(&mut self, patch: &Self) {
        self.percent = patch.percent.or(self.percent);
        self.duration = patch.duration.or(self.duration);
        self.reset = patch.reset.or(self.reset);
    }

    fn window(&self) -> Option<language_model::QuotaWindow> {
        Some(language_model::QuotaWindow {
            name: None,
            used_percent: self.percent?,
            duration_seconds: self.duration.flatten(),
            resets_at: self.reset.flatten(),
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct QuotaBucket {
    pub name: Option<String>,
    pub model: Option<String>,
    pub plan: Option<String>,
    pub reason: Option<String>,
    pub spend_control_reached: Option<bool>,
    pub has_credits: Option<bool>,
    pub unlimited: Option<bool>,
    pub balance: Option<Option<String>>,
    pub spend: Option<String>,
    primary: WindowPatch,
    secondary: WindowPatch,
}

impl QuotaBucket {
    fn parse(value: &Value) -> Self {
        let credits = &value["credits"];
        let spend = &value["individualLimit"];
        let spending = identifier(&spend["used"])
            .zip(identifier(&spend["limit"]))
            .map(|(used, limit)| {
                let unit =
                    identifier(&spend["unit"]).unwrap_or_else(|| ui::t("Credits").to_owned());
                format!("{used} / {limit} {unit}")
            });
        Self {
            name: identifier(&value["limitName"]),
            model: identifier(&value["normalModelSlug"]),
            plan: identifier(&value["planType"]),
            reason: identifier(&value["rateLimitReachedType"]),
            spend_control_reached: value["spendControlReached"].as_bool(),
            has_credits: credits["hasCredits"].as_bool(),
            unlimited: credits["unlimited"].as_bool(),
            balance: credits.get("balance").map(identifier),
            spend: spending,
            primary: WindowPatch::parse(&value["primary"]),
            secondary: WindowPatch::parse(&value["secondary"]),
        }
    }

    fn merge(&mut self, patch: &Self) {
        // Rolling notifications may carry null account metadata for unrelated windows.
        // Only a full read replaces that metadata, including explicit clears.
        self.primary.merge(&patch.primary);
        self.secondary.merge(&patch.secondary);
        for (target, source) in [
            (&mut self.name, &patch.name),
            (&mut self.model, &patch.model),
            (&mut self.plan, &patch.plan),
            (&mut self.reason, &patch.reason),
            (&mut self.spend, &patch.spend),
        ] {
            if source.is_some() {
                target.clone_from(source);
            }
        }
        self.spend_control_reached = patch.spend_control_reached.or(self.spend_control_reached);
        self.has_credits = patch.has_credits.or(self.has_credits);
        self.unlimited = patch.unlimited.or(self.unlimited);
        if patch.balance.is_some() {
            self.balance.clone_from(&patch.balance);
        }
    }

    pub fn windows(&self) -> impl Iterator<Item = language_model::QuotaWindow> {
        [self.primary.window(), self.secondary.window()]
            .into_iter()
            .flatten()
    }

    pub fn reached(&self) -> bool {
        self.spend_control_reached == Some(true) || self.reason.is_some()
    }
}

#[derive(Clone, Debug, Default)]
pub struct QuotaSnapshot {
    pub plan: Option<String>,
    pub buckets: BTreeMap<String, QuotaBucket>,
    pub windows: Vec<language_model::QuotaWindow>,
    pub ordinary_usage_allowed: Option<bool>,
    pub reset_credits: Option<u64>,
    pub loading: bool,
    pub read_at: Option<i64>,
    pub error: Option<&'static str>,
    pub exhausted: bool,
    pub(super) clear_previous: bool,
    current: Option<String>,
}

impl QuotaSnapshot {
    pub fn is_empty(&self) -> bool {
        self.buckets.is_empty()
            && self.ordinary_usage_allowed.is_none()
            && self.reset_credits.is_none()
    }

    fn reported(&self) -> language_model::AccountQuota {
        let current = self.current.as_ref().and_then(|id| self.buckets.get(id));
        language_model::AccountQuota {
            plan: self.plan.clone(),
            windows: self.windows.clone(),
            exhausted: self.exhausted,
            credits: current
                .and_then(|bucket| bucket.balance.as_ref()?.as_ref()?.parse::<f64>().ok())
                .filter(|value| value.is_finite()),
            unlimited_credits: current.and_then(|bucket| bucket.unlimited) == Some(true),
        }
    }
}

struct QuotaRead {
    id: u64,
    deadline: Instant,
    // Retain only the fields changed since this request. The initial read can still
    // supply other buckets and unreported values without undoing a newer event.
    changes: BTreeMap<String, QuotaBucket>,
}

#[derive(Default)]
pub(super) struct RateLimits {
    buckets: BTreeMap<String, QuotaBucket>,
    ordinary_usage_allowed: Option<bool>,
    reset_credits: Option<u64>,
    pending: Option<QuotaRead>,
    read_at: Option<i64>,
    error: Option<&'static str>,
    model: Option<String>,
    account: Option<String>,
    scope_changed: bool,
    clear_previous: bool,
}

impl RateLimits {
    pub(super) fn set_model(&mut self, model: Option<&str>) {
        self.model = model.map(str::to_owned);
    }

    fn current(&self) -> Option<&str> {
        if let Some(model) = self.model.as_deref()
            && self.buckets.contains_key(model)
        {
            return Some(model);
        }
        self.buckets
            .get("codex")
            .filter(|bucket| bucket.model.is_none() || bucket.model == self.model)
            .map(|_| "codex")
    }

    pub(super) fn exhausted(&self) -> bool {
        let bucket = self.current().and_then(|id| self.buckets.get(id));
        if bucket.is_some_and(QuotaBucket::reached) {
            return true;
        }
        if let Some(allowed) = self.ordinary_usage_allowed {
            return !allowed;
        }
        // Missing authorization never becomes a successful refresh just because a clock advanced.
        bucket.is_some_and(|bucket| bucket.windows().any(|window| window.used_percent >= 100.0))
    }

    pub(super) fn snapshot(&self, plan: Option<String>) -> QuotaSnapshot {
        let current = self.current();
        let windows = self
            .buckets
            .iter()
            .flat_map(|(id, bucket)| {
                bucket.windows().map(move |mut window| {
                    window.name = Some(bucket.name.clone().unwrap_or_else(|| id.clone()));
                    window
                })
            })
            .collect();
        QuotaSnapshot {
            plan: plan.or_else(|| self.buckets.get(current?)?.plan.clone()),
            current: current.map(str::to_owned),
            buckets: self.buckets.clone(),
            windows,
            ordinary_usage_allowed: self.ordinary_usage_allowed,
            reset_credits: self.reset_credits,
            loading: self.pending.is_some(),
            read_at: self.read_at,
            error: self.error,
            exhausted: self.exhausted(),
            clear_previous: self.clear_previous,
        }
    }

    pub(super) async fn start_read(&mut self, wire: &mut Wire, session: &str) -> Result<()> {
        if self.pending.is_some() {
            return Ok(());
        }
        if !wire.can_probe() {
            self.error = Some(ui::t("Failed to load quota"));
            return Ok(());
        }
        let id = wire
            .control(
                "account/rateLimits/read",
                json!({
                    "threadId": session, "excludeResetCreditDetails": true
                }),
            )
            .await?;
        self.begin(id);
        Ok(())
    }

    fn begin(&mut self, id: u64) {
        self.pending = Some(QuotaRead {
            id,
            deadline: Instant::now() + Duration::from_secs(12),
            changes: BTreeMap::new(),
        });
        self.error = None;
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.pending.as_ref().map(|read| read.deadline)
    }

    pub(super) fn expire(&mut self) -> bool {
        if self
            .deadline()
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            self.pending = None;
            self.error = Some(ui::t("Quota request timed out"));
            return true;
        }
        false
    }

    pub(super) fn consume(&mut self, frame: &Value, account_id: Option<&str>) -> bool {
        if frame["method"] == "account/rateLimits/updated" && frame.get("id").is_none() {
            if self.scope_changed || !self.same_scope(&frame["params"]["accountId"], account_id) {
                return false;
            }
            return self.update(&frame["params"]["rateLimits"]);
        }
        if frame.get("method").is_some()
            || !self
                .pending
                .as_ref()
                .is_some_and(|read| frame["id"] == read.id)
        {
            return false;
        }
        let Some(read) = self.pending.take() else {
            return false;
        };
        self.error = Some(ui::t("Failed to load quota"));
        if read.deadline <= Instant::now() {
            self.error = Some(ui::t("Quota request timed out"));
            return true;
        }
        let result = &frame["result"];
        if frame.get("error").is_some() || !result.is_object() {
            self.error = Some(match frame["error"]["code"].as_i64() {
                Some(401 | 403) => ui::t("This account cannot read usage limits."),
                Some(-32601) => ui::t("This provider does not report account limits."),
                _ => ui::t("Failed to load quota"),
            });
            return true;
        }
        if !self.same_scope(&result["accountId"], account_id) {
            self.scope_changed = true;
            self.clear_previous = true;
            self.buckets.clear();
            self.read_at = None;
            self.ordinary_usage_allowed = None;
            self.reset_credits = None;
            return true;
        }
        if let Some(id) = identifier(&result["accountId"]) {
            self.account = Some(id);
            self.scope_changed = false;
        }
        let mut buckets = BTreeMap::new();
        if let Some(entries) = result["rateLimitsByLimitId"].as_object() {
            for (id, entry) in entries {
                if id.is_empty()
                    || id.len() > 256
                    || id.contains(char::is_control)
                    || !entry.is_object()
                    || !(entry["limitId"].is_null() || entry["limitId"] == *id)
                {
                    continue;
                }
                buckets.insert(id.clone(), QuotaBucket::parse(entry));
            }
        } else if result["rateLimitsByLimitId"].is_null()
            && let Some(value) = result.get("rateLimits").filter(|value| value.is_object())
            && let Some(id) = Self::bucket_id(value)
        {
            buckets.insert(id, QuotaBucket::parse(value));
        } else {
            return true;
        }
        for (id, changes) in read.changes {
            buckets.entry(id).or_default().merge(&changes);
        }
        self.clear_previous = buckets.is_empty()
            && (!self.buckets.is_empty()
                || self.ordinary_usage_allowed.is_some()
                || self.reset_credits.is_some());
        self.buckets = buckets;
        // Partial notifications do not renew the age of untouched buckets.
        self.read_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .and_then(|elapsed| i64::try_from(elapsed.as_secs()).ok());
        self.ordinary_usage_allowed = result["ordinaryUsageAllowed"].as_bool();
        self.reset_credits = result["rateLimitResetCredits"]["availableCount"].as_u64();
        self.error = None;
        true
    }

    fn same_scope(&self, id: &Value, expected: Option<&str>) -> bool {
        if self
            .account
            .as_deref()
            .zip(expected)
            .is_some_and(|(previous, current)| previous != current)
        {
            return false;
        }
        if id.is_null() {
            return !self.scope_changed;
        }
        identifier(id).is_some_and(|id| {
            expected.is_none_or(|current| current == id)
                && self.account.as_ref().is_none_or(|previous| previous == &id)
        })
    }

    fn bucket_id(value: &Value) -> Option<String> {
        match value.get("limitId") {
            None | Some(Value::Null) => Some("codex".to_owned()),
            Some(id) => identifier(id),
        }
    }

    fn update(&mut self, value: &Value) -> bool {
        let Some(id) = Self::bucket_id(value) else {
            return false;
        };
        let patch = QuotaBucket::parse(value);
        if patch == QuotaBucket::default() {
            return false;
        }
        if let Some(read) = &mut self.pending {
            read.changes.entry(id.clone()).or_default().merge(&patch);
        }
        self.clear_previous = false;
        let bucket = self.buckets.entry(id).or_default();
        let previous = bucket.clone();
        bucket.merge(&patch);
        *bucket != previous
    }
}

#[derive(Clone)]
pub struct NativeCatalog {
    thread: WeakEntity<AcpThread>,
    submission: Option<acp_thread::SubmissionId>,
    revision: u64,
    auto_mode: bool,
    pub claude: Option<Arc<ClaudeInfo>>,
    pub claude_mode: Option<String>,
    pub accounting: Option<Rc<ClaudeAccounting>>,
    pub open_code: Option<Arc<OpenCodeInfo>>,
    pub open_code_model: Option<Arc<opencode::OpenCodeModel>>,
    pub open_code_usage: Option<Rc<OpenCodeUsage>>,
    pub delivery: Option<&'static str>,
    pub quota: Option<Rc<QuotaSnapshot>>,
    pub can_refresh: bool,
    pub configuration: String,
}

impl NativeCatalog {
    pub fn for_thread(thread: &Entity<AcpThread>, cx: &App) -> Option<Self> {
        let state = thread.read(cx);
        let connection = state.connection().clone().downcast::<Connection>()?;
        let sessions = connection.sessions.borrow();
        let session = sessions.get(state.session_id())?;
        if connection.closed.get()
            || connection.project != state.project().downgrade()
            || session.thread.entity_id() != thread.entity_id()
            || session.commands.is_closed()
            || session.config.closed.get()
            || session.trust.revoked.is_closed()
        {
            return None;
        }
        Some(Self {
            thread: thread.downgrade(),
            submission: state.latest_submission_id(),
            revision: session.config.revision.get(),
            auto_mode: session
                .config
                .current()
                .is_some_and(|model| model.auto_mode),
            claude: session.config.info.borrow().claude.clone(),
            claude_mode: session
                .config
                .configuration
                .borrow()
                .selected
                .claude_mode
                .clone(),
            accounting: (connection.provider == NativeProvider::Claude)
                .then(|| session.config.accounting.borrow().clone()),
            open_code: session.config.open_code_info(),
            open_code_model: (connection.provider == NativeProvider::OpenCode)
                .then(|| session.config.current()?.open_code.clone())
                .flatten(),
            open_code_usage: (connection.provider == NativeProvider::OpenCode)
                .then(|| session.config.open_code_usage.borrow().clone()),
            delivery: session.config.delivery.get().map(Delivery::label),
            quota: session.config.quota.borrow().clone(),
            can_refresh: connection.provider == NativeProvider::Codex
                && session.config.supports("rate-limits"),
            configuration: session.config.configuration_status(),
        })
    }

    pub fn refresh(&self, cx: &mut App) -> Result<()> {
        let message = ui::t("Failed to load quota");
        let thread = self.thread.upgrade().context(message)?;
        let state = thread.read(cx);
        let connection = state
            .connection()
            .clone()
            .downcast::<Connection>()
            .context(message)?;
        let sessions = connection.sessions.borrow();
        let session = sessions.get(state.session_id()).context(message)?;
        ensure!(
            session.thread.entity_id() == thread.entity_id()
                && connection.provider == NativeProvider::Codex
                && session.config.supports("rate-limits")
                && !connection.closed.get(),
            message
        );
        session.check(cx)?;
        session
            .commands
            .try_send(Command::RefreshQuota)
            .map_err(|_| anyhow::anyhow!(message))
    }
}

#[cfg(any(test, feature = "test-support"))]
fn sample_config(version: &str) -> Config {
    let models = [
        json!({"id":"hidden", "hidden":true, "isDefault":true}),
        json!({"id":"foreign", "modelProvider":"other"}),
        json!({
            "model":"fixture", "displayName":"Fixture", "isDefault":true,
            "inputModalities":["text","image"],
            "supportedReasoningEfforts":[{"reasoningEffort":"high","description":"Detailed"}],
            "defaultReasoningEffort":"high",
            "additionalSpeedTiers":["fast"],
            "serviceTiers":[
                {"id":"priority","name":"Prompt","description":"Low latency"},
                {"id":"group-7","name":"Batch","description":"Lower cost"}
            ],
            "defaultServiceTier":"group-7"
        }),
        json!({"model":"standard-only", "inputModalities":["text"], "serviceTiers":[], "additionalSpeedTiers":["fast"]}),
        json!({"model":"legacy", "additionalSpeedTiers":["fast"]}),
    ].into_iter().filter_map(model).collect();
    Config::new(
        NativeProvider::Codex,
        SessionInfo {
            version: version.into(),
            capabilities: vec!["model".into(), "rate-limits".into()],
            models,
            plan: Some("sample".into()),
            ..Default::default()
        },
    )
}

#[cfg(any(test, feature = "test-support"))]
fn sample_quota() -> Value {
    json!({
        "id": 9,
        "result": {
            "ordinaryUsageAllowed": true, "accountId":"sample-account",
            "rateLimits": {"limitId":"codex", "primary":{"usedPercent":99}},
            "rateLimitsByLimitId":{
                "codex": {
                    "limitName":"Main", "planType":"sample",
                    "primary":{"usedPercent":45, "windowDurationMins":370, "resetsAt":123},
                    "secondary":{"usedPercent":25, "windowDurationMins":10080},
                    "credits":{"balance":"7.25", "hasCredits":true, "unlimited":false}
                },
                "other": {
                    "limitName":"Other workload", "primary":{"usedPercent":100, "windowDurationMins":30},
                    "spendControlReached":true, "rateLimitReachedType":"rate_limit_reached"
                }
            },
            "rateLimitResetCredits":{"availableCount":2}
        }
    })
}

#[cfg(feature = "test-support")]
impl NativeCatalog {
    pub fn test_options() -> std::rc::Rc<dyn AgentSessionConfigOptions> {
        std::rc::Rc::new(sample_config("0.179.0"))
    }

    pub fn test_limits() -> QuotaSnapshot {
        let mut limits = RateLimits::default();
        limits.begin(9);
        limits.consume(&sample_quota(), Some("sample-account"));
        limits.snapshot(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn select(config: &Config, id: &'static str, value: &'static str) -> Result<()> {
        config.set(id, acp::SessionConfigOptionValue::id(value))
    }

    fn prompt(config: &Config) -> Result<Value> {
        let input = Input::from_blocks(
            &[acp::ContentBlock::Text(acp::TextContent::new("question"))],
            config,
        )?;
        Ok(serde_json::to_value(input)?)
    }

    fn claude_config() -> Result<Config> {
        let info = serde_json::from_value(json!({
            "sessionId":"fixture", "version":"2.1", "capabilities":["model","image","fast"],
            "models":[
                {"id":"default", "name":"Default", "efforts":["low","high"], "fast":true},
                {"id":"other", "name":"Other", "image":true}
            ],
            "model":"default", "effort":"low",
            "claude":{
                "modes":["default","plan","dontAsk","acceptEdits","bypassPermissions","unknown"],
                "mode":"default", "fast":false, "agents":["reviewer"], "skills":["verify"],
                "mcp":[{"name":"luma","status":"connected"}], "plugins":["example"]
            }
        }))?;
        Ok(Config::new(NativeProvider::Claude, info))
    }

    #[test]
    fn claude_mode_is_session_local_and_restored_on_rejection() -> Result<()> {
        let config = claude_config()?;
        assert!(
            config
                .summary()
                .contains(super::super::launch::CLAUDE_SDK_VERSION)
        );
        assert!(config.summary().contains("CLI 2.1"));
        assert_eq!(prompt(&config)?["claudeMode"], "default");
        for mode in ["unknown", "bypassPermissions"] {
            assert!(select(&config, "claudeMode", mode).is_err());
        }
        select(&config, "claudeMode", "plan")?;
        select(&config, "effort", "high")?;
        config.set("fast", acp::SessionConfigOptionValue::boolean(true))?;
        assert_eq!(config.configuration.borrow().state, ApplyState::NextTurn);
        assert_eq!(prompt(&config)?["claudeMode"], "plan");
        config.requested();
        assert_eq!(config.configuration.borrow().state, ApplyState::Requested);
        config.observe(ConfigurationEvent::Rejected);
        assert_eq!(config.configuration.borrow().state, ApplyState::Rejected);
        let input = prompt(&config)?;
        assert_eq!(input["claudeMode"], "default");
        assert_eq!(input["effort"], "low");
        assert_eq!(input["fast"], false);
        assert!(input.get("permissionMode").is_none());
        assert_eq!(prompt(&claude_config()?)?, input);
        assert!(
            prompt(&sample_config("0.179.0"))?
                .get("claudeMode")
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn claude_requires_model_specific_image_and_resets_incompatible_options() -> Result<()> {
        let config = claude_config()?;
        assert!(!config.image());
        config.set("fast", acp::SessionConfigOptionValue::boolean(true))?;
        select(&config, "model", "other")?;
        assert!(config.image());
        assert!(config.configuration.borrow().invalidated_choices);
        assert!(prompt(&config)?["effort"].is_null());
        assert_eq!(prompt(&config)?["fast"], false);
        assert!(select(&config, "effort", "high").is_err());
        assert!(
            config
                .set("fast", acp::SessionConfigOptionValue::boolean(true))
                .is_err()
        );
        Ok(())
    }

    fn speeds(config: &Config) -> Result<Vec<acp::SessionConfigSelectOption>> {
        config
            .config_options()
            .into_iter()
            .find_map(|option| {
                if option.category != Some(acp::SessionConfigOptionCategory::Speed) {
                    return None;
                }
                if let acp::SessionConfigKind::Select(select) = option.kind
                    && let acp::SessionConfigSelectOptions::Ungrouped(options) = select.options
                {
                    return Some(options);
                }
                None
            })
            .context("No speed picker")
    }

    fn open_code_fixture() -> Value {
        json!({
            "sessionId":"fixture", "version":"2.6.7", "capabilities":["model","agent","usage"],
            "models":[
                {"id":"opencode/base","name":"Example","providerID":"opencode","modelID":"api-base",
                 "variants":["default","opaque-7"],"defaultVariant":"opaque-7","image":true,
                 "contextWindow":64000,"input":["text","image"],"output":["text"]},
                {"id":"opencode/quick","name":"Example","providerID":"opencode","modelID":"api-quick",
                 "speed":{"base":"base","id":"quick","faster":true},"variants":["default"]},
                {"id":"opencode/eco","name":"Example","providerID":"opencode","modelID":"eco",
                 "speed":{"base":"base","id":"eco","faster":false}},
                {"id":"third/base","name":"Example","providerID":"third","modelID":"api-base"},
                {"id":"third/quick","name":"Example","providerID":"third","modelID":"api-quick",
                 "speed":{"base":"base","id":"quick","faster":true}}
            ],
            "model":"opencode/base","openCode":{
                "agents":[{"id":"build","name":"Build"},{"id":"plan","name":"Plan"}],
                "agent":"build","variant":null,"confirmed":true,"limitScope":"workspace","limits":null
            }
        })
    }

    #[test]
    fn open_code_selection_preserves_native_ids_and_distinguishes_literal_default() -> Result<()> {
        let config = Config::new(
            NativeProvider::OpenCode,
            serde_json::from_value(open_code_fixture())?,
        );
        let options = config.config_options();
        assert!(
            options
                .iter()
                .any(|option| option.config_id.0.as_ref() == "agent")
        );
        assert!(
            !options
                .iter()
                .any(|option| option.category
                    == Some(acp::SessionConfigOptionCategory::ThoughtLevel))
        );
        assert_eq!(speeds(&config)?.len(), 3);
        assert!(select(&config, "speed", "third/quick").is_err());
        select(&config, "agent", "plan")?;
        select(&config, "variant", "variant:default")?;
        select(&config, "speed", "opencode/quick")?;
        let input = prompt(&config)?;
        assert_eq!(input["model"], "opencode/quick");
        assert_eq!(input["agent"], "plan");
        assert_eq!(input["variant"], "default");
        assert!(input.get("fast").is_none());
        assert!(input.get("effort").is_none());
        assert!(!config.image());
        select(&config, "variant", "provider-default")?;
        assert_eq!(prompt(&config)?.get("variant"), Some(&Value::Null));
        select(&config, "variant", "variant:default")?;
        select(&config, "speed", "opencode/eco")?;
        assert!(config.configuration.borrow().invalidated_choices);
        assert_eq!(prompt(&config)?["variant"], Value::Null);
        assert!(select(&config, "variant", "variant:opaque-7").is_err());
        Ok(())
    }

    #[test]
    fn open_code_receipts_lock_only_one_session_and_require_complete_readback() -> Result<()> {
        let mut initial = open_code_fixture();
        initial["openCode"]["confirmed"] = json!(false);
        let config = Config::new(
            NativeProvider::OpenCode,
            serde_json::from_value(initial.clone())?,
        );
        let other = Config::new(NativeProvider::OpenCode, serde_json::from_value(initial)?);
        assert_eq!(config.configuration.borrow().state, ApplyState::Unconfirmed);
        assert!(
            !config
                .configuration_status()
                .contains(ui::t("Last reported"))
        );
        select(&config, "agent", "plan")?;
        select(&config, "variant", "variant:opaque-7")?;
        assert_eq!(config.configuration.borrow().state, ApplyState::NextTurn);
        config.requested();
        assert_eq!(config.configuration.borrow().state, ApplyState::Requested);
        assert!(config.is_read_only() && !other.is_read_only());
        assert!(select(&config, "model", "third/base").is_err());
        assert_eq!(prompt(&other)?["agent"], "build");
        config.observe_open_code(json!({"type":"configuration","state":"confirmed",
            "model":"opencode/base","agent":"plan"}));
        assert_eq!(config.configuration.borrow().state, ApplyState::Unconfirmed);
        config.observe_open_code(json!({"type":"configuration","state":"confirmed",
            "model":"opencode/base","agent":"plan","variant":"opaque-7"}));
        assert_eq!(config.configuration.borrow().state, ApplyState::Confirmed);
        assert!(config.is_read_only());
        config.finish_open_code_turn();
        assert!(!config.is_read_only());
        let confirmed = prompt(&config)?;
        let mut reopened = open_code_fixture();
        reopened["openCode"]["agent"] = json!("plan");
        reopened["openCode"]["variant"] = json!("opaque-7");
        let reopened = Config::new(NativeProvider::OpenCode, serde_json::from_value(reopened)?);
        assert_eq!(prompt(&reopened)?, confirmed);
        select(&config, "agent", "build")?;
        select(&config, "model", "third/base")?;
        config.requested();
        config.observe(ConfigurationEvent::Rejected);
        config.finish_open_code_turn();
        assert_eq!(config.configuration.borrow().state, ApplyState::Rejected);
        assert_eq!(prompt(&config)?, confirmed);
        config.observe_open_code(json!({"type":"configuration","state":"confirmed",
            "model":"third/base","agent":"build","variant":null}));
        assert_eq!(prompt(&config)?, confirmed);
        config.requested();
        config.observe_open_code(json!({"type":"configuration","state":"rejected",
            "model":"opencode/base","agent":"build","variant":"opaque-7"}));
        config.finish_open_code_turn();
        assert_eq!(prompt(&config)?["agent"], "build");
        assert_eq!(prompt(&config)?["variant"], "opaque-7");
        config.requested();
        config.observe_open_code(json!({"type":"configuration","state":"redirected",
            "model":"opencode/quick","agent":"plan","variant":null}));
        config.finish_open_code_turn();
        assert_eq!(config.configuration.borrow().state, ApplyState::Adjusted);
        assert_eq!(prompt(&config)?["model"], "opencode/quick");
        assert!(config.configuration_status().contains("opencode/quick"));
        Ok(())
    }

    #[test]
    fn open_code_catalog_revocation_and_speed_family_do_not_silently_select_another_model()
    -> Result<()> {
        let mut fixture = open_code_fixture();
        fixture["models"][1]["speed"]["base"] = json!("missing");
        fixture["models"][2]["speed"]["base"] = json!("quick");
        fixture["models"][0]["fast"] = json!(true);
        fixture["models"][0]["efforts"] = json!(["fake"]);
        let config = Config::new(
            NativeProvider::OpenCode,
            serde_json::from_value(fixture.clone())?,
        );
        assert!(speeds(&config).is_err());
        assert!(select(&config, "effort", "fake").is_err());
        assert!(
            config
                .set("fast", acp::SessionConfigOptionValue::boolean(true))
                .is_err()
        );
        assert!(select(&config, "speed", "opencode/quick").is_err());
        select(&config, "variant", "variant:opaque-7")?;
        fixture["type"] = json!("catalog");
        fixture["models"][0]["variants"] = json!([]);
        fixture["openCode"]["agents"] = json!([{"id":"plan","name":"Plan"}]);
        config.observe_open_code(fixture.clone());
        assert!(prompt(&config).is_err());
        select(&config, "agent", "plan")?;
        assert!(prompt(&config)?["variant"].is_null());
        fixture["models"] = json!([]);
        config.observe_open_code(fixture.clone());
        assert!(!config.image());
        assert!(prompt(&config).is_err());
        config.invalidate();
        config.observe_open_code(fixture);
        assert!(config.config_options().is_empty());
        assert!(config.open_code_info().is_none());
        Ok(())
    }

    #[test]
    fn open_code_accounting_is_scoped_and_delivery_is_not_execution_success() -> Result<()> {
        let mut fixture = open_code_fixture();
        let meter = json!({"percent":33,"limited":false,"resetsAt":1924992000000_i64});
        let limits = json!({
            "go":{"rolling":meter,"weekly":meter,"monthly":meter},
            "budgets":[{"limit":12.5,"spent":3.25,"scope":"each","per":"model",
                "coverage":"models","shared":false,"resetsAt":1924992000000_i64}]
        });
        fixture["openCode"]["limits"] = limits.clone();
        let config = Config::new(NativeProvider::OpenCode, serde_json::from_value(fixture)?);
        let snapshot = config.open_code_info().context("OpenCode catalog")?;
        assert_eq!(
            snapshot
                .limits
                .as_ref()
                .context("reported limits")?
                .budgets
                .len(),
            1
        );
        select(&config, "model", "third/base")?;
        let preview = config.open_code_info().context("third-party preview")?;
        assert_eq!(preview.limit_scope.as_deref(), Some("thirdParty"));
        assert!(preview.limits.is_none());
        select(&config, "model", "opencode/base")?;
        config.requested();
        for (state, expected) in [
            ("submitted", ui::t("Submitted")),
            ("queued", ui::t("Queued")),
            ("reconciling", ui::t("Checking delivery")),
            ("delivered", ui::t("Delivered")),
        ] {
            config.observe_open_code(json!({"type":"delivery","state":state}));
            assert_eq!(config.delivery.get().map(Delivery::label), Some(expected));
            assert_eq!(config.configuration.borrow().state, ApplyState::Requested);
        }
        let step = json!({"type":"accounting","input":21,"output":9,"reasoning":3,
            "cacheRead":2,"cacheWrite":7,"costUsd":0.000006});
        config.observe_open_code(step.clone());
        config.observe_open_code(step);
        config
            .observe_open_code(json!({"type":"accounting","limitScope":"workspace","limits":null}));
        assert_eq!(config.open_code_usage.borrow().input, Some(21));
        assert_eq!(config.open_code_usage.borrow().cost_usd, Some(0.000006));
        assert!(
            config
                .open_code_info()
                .context("empty limits")?
                .limits
                .is_none()
        );
        config.observe_open_code(
            json!({"type":"accounting","limitScope":"unauthorized","limits":limits}),
        );
        assert!(
            config
                .open_code_info()
                .context("revoked limits")?
                .limits
                .is_none()
        );
        config.finish_open_code_turn();
        assert_eq!(config.configuration.borrow().state, ApplyState::Unconfirmed);
        config.invalidate();
        config.observe_open_code(json!({"type":"accounting","input":88}));
        assert!(config.delivery.get().is_none());
        assert!(config.open_code_usage.borrow().input.is_none());
        Ok(())
    }

    #[test]
    fn claude_receipts_do_not_override_later_edits_or_replay_stale_settings() -> Result<()> {
        let config = claude_config()?;
        select(&config, "claudeMode", "plan")?;
        config.requested();
        config
            .observe_claude(json!({"type":"configuration","state":"confirmed","model":"default"}));
        assert_eq!(config.configuration.borrow().state, ApplyState::Unconfirmed);
        config.observe_claude(
            json!({"type":"configuration","state":"confirmed","mode":"plan","model":"default"}),
        );
        assert_eq!(config.configuration.borrow().state, ApplyState::Confirmed);
        config.observe_claude(
            json!({"type":"configuration","state":"adjusted","mode":"default","model":"routed"}),
        );
        assert_eq!(config.configuration.borrow().state, ApplyState::Adjusted);
        assert!(config.configuration_status().contains("routed"));
        assert_eq!(prompt(&config)?["model"], "default");
        assert_eq!(prompt(&config)?["claudeMode"], "default");
        config.requested();
        select(&config, "model", "other")?;
        config
            .observe_claude(json!({"type":"configuration","state":"confirmed","model":"default"}));
        assert_eq!(config.configuration.borrow().state, ApplyState::NextTurn);
        assert_eq!(prompt(&config)?["model"], "other");
        config.requested();
        config.observe_claude(json!({"type":"configuration","state":"rejected"}));
        assert_eq!(prompt(&config)?["model"], "default");
        config.observe_claude(json!({"type":"configuration","state":"confirmed","model":"other"}));
        assert_eq!(config.configuration.borrow().state, ApplyState::Rejected);
        Ok(())
    }

    #[test]
    fn claude_auto_mode_is_bound_to_the_model_and_never_inherited_on_downgrade() -> Result<()> {
        let config = claude_config()?;
        let update = json!({
            "type":"catalog","capabilities":["model"],"model":"default",
            "models":[
                {"id":"default","name":"Supported","autoMode":true},
                {"id":"other","name":"Unsupported"}
            ],
            "claude":{"mode":"default","modes":["default","plan","auto"]}
        });
        config.observe_claude(update);
        select(&config, "claudeMode", "auto")?;
        assert_eq!(prompt(&config)?["claudeMode"], "auto");
        select(&config, "model", "other")?;
        assert_eq!(prompt(&config)?["claudeMode"], "default");
        assert!(select(&config, "claudeMode", "auto").is_err());
        select(&config, "model", "default")?;
        assert_eq!(prompt(&config)?["claudeMode"], "default");
        Ok(())
    }

    #[test]
    fn claude_catalog_refresh_revokes_choices_and_clears_unsupported_inputs() -> Result<()> {
        let config = claude_config()?;
        config.set("fast", acp::SessionConfigOptionValue::boolean(true))?;
        select(&config, "claudeMode", "acceptEdits")?;
        let update = json!({
            "type":"catalog","capabilities":["model","usage"],"model":"default",
            "models":[{"id":"default","name":"Supported","fast":true,"image":true}],
            "claude":{"mode":"default","modes":["default","plan"],"fastDisabled":"sdk_opt_in_required"}
        });
        config.observe_claude(update.clone());
        assert!(config.image());
        assert!(config.supports("usage"));
        assert_eq!(prompt(&config)?["claudeMode"], "default");
        assert_eq!(prompt(&config)?["fast"], false);
        assert!(prompt(&config)?["effort"].is_null());
        assert!(
            config
                .configuration_status()
                .contains(ui::t("SDK opt-in required"))
        );
        assert!(select(&config, "model", "other").is_err());
        assert!(select(&config, "claudeMode", "acceptEdits").is_err());
        assert!(
            config
                .set("fast", acp::SessionConfigOptionValue::boolean(true))
                .is_err()
        );
        assert_eq!(config.config_options().len(), 1);
        config.invalidate();
        config.observe_claude(update);
        assert!(config.config_options().is_empty());
        assert!(config.info.borrow().claude.is_none());
        assert!(prompt(&config).is_err());
        Ok(())
    }

    #[test]
    fn claude_accounting_snapshots_do_not_sum_results_or_guess_quota() -> Result<()> {
        let config = claude_config()?;
        let result = json!({
            "type":"accounting", "turn":{"input":23,"cacheRead":7,"cacheWrite":3},
            "cumulative":{"input":58,"costUsd":0.025},
            "models":{"alpha":{"costUsd":0.015},"beta":{"costUsd":0.01}}
        });
        config.observe_claude(result.clone());
        config.observe_claude(result.clone());
        config.observe_claude(
            json!({"type":"accounting","limit":{"status":"allowed_warning","utilization":0.8}}),
        );
        let usage = config.accounting.borrow().clone();
        let turn = usage.turn.as_ref().context("turn usage")?;
        assert_eq!(turn.input, Some(23));
        assert_eq!(turn.output, None);
        assert_eq!(turn.cache_read, Some(7));
        assert_eq!(turn.cache_write, Some(3));
        assert_eq!(
            usage.cumulative.as_ref().and_then(|total| total.cost_usd),
            Some(0.025)
        );
        assert_eq!(usage.models.len(), 2);
        assert_eq!(
            usage.limit.as_ref().and_then(|limit| limit.utilization),
            Some(0.8)
        );
        assert!(config.quota.borrow().is_none());
        config.observe_claude(
            json!({"type":"accounting","turn":{"output":0},"cumulative":{"input":94}}),
        );
        let update = config.accounting.borrow().clone();
        assert_eq!(update.turn.as_ref().and_then(|turn| turn.output), Some(0));
        assert!(update.models.is_empty());
        assert!(update.limit.is_some());
        config.invalidate();
        config.observe_claude(result);
        assert!(config.accounting.borrow().turn.is_none());
        assert!(config.accounting.borrow().limit.is_none());
        Ok(())
    }

    #[test]
    fn codex_fast_mode_recognizes_the_priority_tier() -> Result<()> {
        let config = sample_config("0.179.0");
        assert_eq!(config.info.borrow().models.len(), 3);
        assert!(config.image());
        let choices = speeds(&config)?;
        let ids = choices
            .iter()
            .map(|choice| choice.value.0.as_ref())
            .collect::<Vec<_>>();
        assert_eq!(
            ids,
            [
                "inherit",
                "standard",
                "tier:priority",
                "tier:group-7",
                "reset",
                "turn:default",
                "turn:priority",
                "turn:group-7"
            ]
        );
        let priority = choices.get(2).context("priority")?;
        assert_eq!(priority.name, "Prompt");
        assert_eq!(priority.description.as_deref(), Some("Low latency"));
        assert!(choices.first().context("inherit")?.name.contains("Batch"));
        assert!(select(&config, "speed", "tier:fast").is_err());
        select(&config, "speed", "tier:priority")?;
        let params = super::super::codex::turn_params("thread", prompt(&config)?, None)?;
        assert_eq!(params["serviceTier"], "priority");
        config.requested();
        config.observe(ConfigurationEvent::Accepted);
        assert_eq!(config.configuration.borrow().state, ApplyState::Unconfirmed);
        config.observe(ConfigurationEvent::settings(&json!({
            "model":"fixture", "effort":"high", "serviceTier":"priority"
        })));
        assert_eq!(config.configuration.borrow().state, ApplyState::Confirmed);
        assert!(
            speeds(&config)?
                .first()
                .context("inherit")?
                .name
                .contains("Prompt")
        );
        assert!(prompt(&config)?.get("serviceTier").is_none());
        select(&config, "model", "standard-only")?;
        assert!(!config.image());
        assert!(config.configuration.borrow().invalidated_choices);
        assert!(select(&config, "speed", "tier:priority").is_err());
        assert!(select(&config, "effort", "high").is_err());
        assert_eq!(prompt(&config)?.get("serviceTier"), Some(&Value::Null));
        let legacy = sample_config("0.177.3");
        select(&legacy, "model", "legacy")?;
        assert!(select(&legacy, "speed", "turn:fast").is_err());
        select(&legacy, "speed", "tier:fast")?;
        assert_eq!(prompt(&legacy)?["serviceTier"], "fast");
        legacy.requested();
        legacy.observe(ConfigurationEvent::settings(&json!({
            "model":"legacy", "effort":null, "serviceTier":"priority"
        })));
        assert_eq!(legacy.configuration.borrow().state, ApplyState::Confirmed);
        assert!(legacy.configuration_status().contains("priority"));
        assert!(
            speeds(&legacy)?
                .first()
                .context("inherit")?
                .name
                .contains(ui::t("Fast mode"))
        );
        assert!(prompt(&legacy)?.get("serviceTier").is_none());
        Ok(())
    }

    #[test]
    fn codex_speed_single_turn_never_modifies_steering_or_resubmits_a_paid_choice() -> Result<()> {
        let config = sample_config("0.179.0");
        for (choice, tier) in [("turn:default", "default"), ("turn:group-7", "group-7")] {
            select(&config, "speed", choice)?;
            let input = prompt(&config)?;
            let steer = super::super::codex::turn_params("a", input.clone(), Some("turn"))?;
            assert!(
                steer.get("serviceTierForTurn").is_none() && steer.get("serviceTier").is_none()
            );
            let params = super::super::codex::turn_params("a", input, None)?;
            assert!(params.get("serviceTier").is_none());
            assert_eq!(params["serviceTierForTurn"], tier);
            config.requested();
            config.observe(ConfigurationEvent::Accepted);
            assert!(prompt(&config)?.get("serviceTierForTurn").is_none());
        }
        let mut params = json!({});
        apply_speed(&json!({"serviceTierForTurn":null}), &mut params)?;
        assert_eq!(params.get("serviceTierForTurn"), Some(&Value::Null));
        assert!(
            apply_speed(
                &json!({"serviceTierForTurn":"default","serviceTier":"fast"}),
                &mut params
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn codex_rejection_reroute_downgrade_and_late_acknowledgment_stay_local() -> Result<()> {
        let config = sample_config("0.179.0");
        select(&config, "model", "standard-only")?;
        assert_eq!(config.configuration.borrow().state, ApplyState::NextTurn);
        config.requested();
        assert_eq!(config.configuration.borrow().state, ApplyState::Requested);
        config.observe(ConfigurationEvent::Rejected);
        assert_eq!(config.configuration.borrow().state, ApplyState::Rejected);
        assert_eq!(prompt(&config)?["model"], "fixture");
        select(&config, "speed", "tier:priority")?;
        config.requested();
        config.observe(ConfigurationEvent::Rerouted("alternate".into()));
        assert!(config.configuration_status().contains("alternate"));
        assert_eq!(prompt(&config)?["model"], "fixture");
        config.observe(ConfigurationEvent::settings(&json!({
            "model":"fixture", "effort":"high", "serviceTier":"default"
        })));
        assert_eq!(config.configuration.borrow().state, ApplyState::Adjusted);
        assert!(prompt(&config)?.get("serviceTier").is_none());
        config.requested();
        select(&config, "speed", "tier:group-7")?;
        config.observe(ConfigurationEvent::settings(&json!({
            "model":"fixture", "effort":"high", "serviceTier":null
        })));
        assert_eq!(prompt(&config)?["serviceTier"], "group-7");
        config.invalidate();
        assert!(prompt(&config).is_err());
        assert!(config.is_read_only());
        assert!(config.config_options().is_empty());
        let clean = sample_config("0.179.0");
        assert!(prompt(&clean)?.get("serviceTier").is_none());
        Ok(())
    }

    #[test]
    fn codex_quota_reads_on_open_and_refreshes_without_starting_a_turn() -> Result<()> {
        use super::super::{
            runtime::Update,
            tests::{executor, open},
        };
        smol::block_on(smol::future::or(
            async {
                let (driver, info) = open("catalog", false, false).await?;
                let config = Config::new(NativeProvider::Codex, info);
                assert!(config.supports("rate-limits"));
                let (commands, receiver) = async_channel::bounded(4);
                let (updates, incoming) = async_channel::bounded(4);
                let worker = smol::spawn(driver.run(receiver, updates, std::future::pending()));
                let next = async || -> Result<QuotaSnapshot> {
                    let Update::Quota(snapshot) = incoming.recv().await? else {
                        bail!("Unexpected turn event while reading account usage");
                    };
                    Ok(*snapshot)
                };
                for expected in [31., 32.] {
                    if expected == 32. {
                        commands.send(Command::RefreshQuota).await?;
                        let refreshing = next().await?;
                        assert!(refreshing.loading);
                        assert_eq!(
                            refreshing
                                .windows
                                .first()
                                .context("last known window")?
                                .used_percent,
                            31.
                        );
                    }
                    let snapshot = next().await?;
                    assert!(!snapshot.loading && snapshot.error.is_none());
                    assert_eq!(snapshot.buckets.len(), 2);
                    assert!(snapshot.buckets.contains_key("more"));
                    let window = snapshot
                        .buckets
                        .get("codex")
                        .context("main bucket")?
                        .windows()
                        .next()
                        .context("reported quota window")?;
                    assert_eq!(window.duration_seconds, Some(18_000));
                    assert_eq!(window.used_percent, expected);
                    assert_eq!(config.update_quota(snapshot).windows.len(), 2);
                }
                drop(commands);
                worker.await
            },
            async {
                executor().timer(Duration::from_secs(6)).await;
                bail!("No reply to the account usage request")
            },
        ))
    }

    #[test]
    fn codex_quota_keeps_distinct_windows_and_ignores_other_buckets() -> Result<()> {
        let mut limits = RateLimits::default();
        assert!(limits.update(&json!({"limitId":"codex","primary":{"windowDurationMins":300,"usedPercent":26,"resetsAt":123}})));
        assert!(limits.update(&json!({"limitId":"another","primary":{"usedPercent":100}})));
        assert!(limits.update(&json!({"secondary":{"windowDurationMins":10080,"usedPercent":42}})));
        let snapshot = limits.snapshot(None);
        assert_eq!(snapshot.buckets.len(), 2);
        assert_eq!(snapshot.windows.len(), 3);
        assert!(
            !limits.exhausted(),
            "unrelated products cannot block the primary model"
        );
        let values = snapshot
            .buckets
            .get("codex")
            .context("codex")?
            .windows()
            .map(|window| {
                (
                    window.duration_seconds,
                    window.used_percent,
                    window.resets_at,
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            values,
            [(Some(18000), 26., Some(123)), (Some(604800), 42., None)]
        );
        for invalid in [
            json!({"primary":{"usedPercent":110}}),
            json!({"primary":{"usedPercent":-5}}),
            json!({"secondary":null}),
        ] {
            assert!(!limits.update(&invalid));
        }
        limits.set_model(Some("another"));
        assert!(limits.exhausted());
        limits.set_model(Some("fixture"));
        assert!(!limits.exhausted());
        Ok(())
    }

    #[test]
    fn codex_quota_merges_inflight_notifications_and_respects_null_semantics() -> Result<()> {
        let mut limits = RateLimits::default();
        limits.begin(9);
        assert!(limits.snapshot(None).loading);
        let notification = json!({"method":"account/rateLimits/updated","params":{"rateLimits":{
            "limitId":"codex","primary":{"usedPercent":62},"credits":null,"planType":null
        }}});
        assert!(limits.consume(&notification, Some("sample-account")));
        assert!(limits.consume(&sample_quota(), Some("sample-account")));
        let snapshot = limits.snapshot(None);
        assert_eq!(snapshot.windows.len(), 3);
        assert_eq!(snapshot.plan.as_deref(), Some("sample"));
        assert_eq!(snapshot.reported().credits, Some(7.25));
        assert!(!snapshot.loading && !snapshot.exhausted);
        let window = snapshot.windows.first().context("current window")?;
        assert_eq!(window.used_percent, 62.);
        assert_eq!(window.duration_seconds, Some(370 * 60));
        assert_eq!(window.resets_at, Some(123));
        assert_eq!(snapshot.reset_credits, Some(2));
        assert!(!limits.consume(&notification, Some("sample-account")));
        assert!(limits.update(&json!({"primary":{"resetsAt":null}, "credits":null})));
        assert_eq!(
            limits
                .snapshot(None)
                .windows
                .first()
                .context("window")?
                .resets_at,
            None
        );
        assert_eq!(limits.snapshot(None).reported().credits, Some(7.25));
        limits.begin(10);
        assert!(limits.consume(&json!({"id":10,"result":{"ordinaryUsageAllowed":false,
            "rateLimitsByLimitId":null, "rateLimits":{"primary":null, "credits":null, "planType":null}
        }}), Some("sample-account")));
        let snapshot = limits.snapshot(None);
        assert!(snapshot.exhausted);
        assert!(snapshot.windows.is_empty() && snapshot.plan.is_none());
        assert!(snapshot.reported().credits.is_none() && snapshot.reset_credits.is_none());
        assert!(limits.update(&json!({"primary":{"usedPercent":1,"resetsAt":1}})));
        assert!(
            limits.exhausted(),
            "a past reset must not infer restored permission"
        );
        Ok(())
    }

    #[test]
    fn codex_quota_rejects_expired_duplicate_and_cross_account_reads() -> Result<()> {
        let mut limits = RateLimits::default();
        limits.begin(9);
        limits.pending.as_mut().context("read")?.deadline = Instant::now();
        assert!(limits.expire());
        assert!(!limits.consume(&sample_quota(), Some("sample-account")));
        assert!(limits.snapshot(None).error.is_some());
        limits.begin(10);
        assert!(!limits.consume(&sample_quota(), Some("sample-account")));
        assert!(limits.consume(&json!({"id":10, "error":{"code":-32601}}), None));
        assert!(limits.snapshot(None).is_empty());
        let mut fresh = RateLimits::default();
        assert!(fresh.update(&json!({"primary":{"usedPercent":39}})));
        fresh.begin(9);
        assert!(fresh.consume(&sample_quota(), Some("new-account")));
        assert!(fresh.snapshot(None).is_empty());
        assert!(fresh.snapshot(None).clear_previous);
        assert!(!fresh.consume(
            &json!({"method":"account/rateLimits/updated", "params":{"rateLimits":{
                "primary":{"usedPercent":88}
            }}}),
            Some("new-account")
        ));
        assert!(!fresh.consume(&sample_quota(), Some("new-account")));
        fresh.begin(10);
        assert!(fresh.consume(
            &json!({"id":10, "result":{
                "accountId":"new-account", "rateLimitsByLimitId":{}
            }}),
            Some("new-account")
        ));
        assert!(fresh.update(&json!({"primary":{"usedPercent":100,"resetsAt":1}})));
        assert!(fresh.exhausted(), "old timestamps must not grant usage");
        fresh.begin(11);
        assert!(fresh.consume(
            &json!({"id":11, "result":{
                "accountId":"new-account", "rateLimitsByLimitId":{}
            }}),
            Some("new-account")
        ));
        assert!(fresh.snapshot(None).clear_previous);
        assert!(fresh.snapshot(None).is_empty());
        Ok(())
    }

    #[test]
    fn quota_refresh_preserves_read_time_on_partial_updates_but_never_across_accounts() {
        let mut limits = RateLimits::default();
        limits.begin(1);
        assert!(limits.consume(&json!({"id":1, "result":{"accountId":"one","rateLimitsByLimitId":{"primary":{"primary":{"usedPercent":0}}}}}),Some("one")));
        let snapshot = limits.snapshot(None);
        assert!(snapshot.read_at.is_some());
        assert_eq!(
            snapshot.windows.first().map(|window| window.used_percent),
            Some(0.)
        );
        assert!(limits.update(&json!({"limitId":"secondary","primary":{"usedPercent":20}})));
        limits.begin(2);
        assert!(limits.consume(&json!({"id":2,"error":{"code":403}}), Some("one")));
        assert_eq!(limits.snapshot(None).read_at, snapshot.read_at);
        assert_eq!(
            limits.snapshot(None).error,
            Some(ui::t("This account cannot read usage limits."))
        );
        limits.begin(3);
        assert!(limits.consume(&json!({"id":3,"result":{"accountId":"two"}}), Some("one")));
        assert!(limits.snapshot(None).read_at.is_none());
        assert!(limits.snapshot(None).is_empty());
    }

    #[test]
    fn codex_speed_preserves_catalog_ids_and_distinguishes_inheritance() -> Result<()> {
        let config = Config::new(
            NativeProvider::Codex,
            SessionInfo {
                version: "0.179.0".into(),
                capabilities: vec!["model".into()],
                model: Some("fixture".into()),
                models: model(json!({
                    "model":"fixture",
                    "serviceTiers":[
                        {"id":"priority","name":"Prompt","description":"Low latency"},
                        {"id":"batch","name":"Batch","description":"Lower cost"}
                    ],
                    "defaultServiceTier":"batch"
                }))
                .into_iter()
                .collect(),
                ..Default::default()
            },
        );
        let params = || -> Result<Value> {
            let input = Input::from_blocks(
                &[acp::ContentBlock::Text(acp::TextContent::new("question"))],
                &config,
            )?;
            super::super::codex::turn_params("fixture", serde_json::to_value(input)?, None)
        };
        assert!(
            params()?.get("serviceTier").is_none(),
            "inherit must omit the service tier"
        );
        config.set("speed", acp::SessionConfigOptionValue::id("tier:priority"))?;
        assert_eq!(params()?["serviceTier"], "priority");
        config.set("speed", acp::SessionConfigOptionValue::id("tier:batch"))?;
        assert_eq!(params()?["serviceTier"], "batch");
        config.set("speed", acp::SessionConfigOptionValue::id("standard"))?;
        assert_eq!(params()?["serviceTier"], "default");
        config.set("speed", acp::SessionConfigOptionValue::id("reset"))?;
        assert_eq!(params()?.get("serviceTier"), Some(&Value::Null));
        Ok(())
    }
}
