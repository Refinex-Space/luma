use super::*;
use acp::{
    SessionConfigOption as OptionSpec, SessionConfigOptionCategory as Category,
    SessionConfigSelectGroup as Group, SessionConfigSelectOption as Choice,
};

#[derive(Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct OpenCodeInfo {
    pub confirmed: bool,
    pub agent: Option<String>,
    pub agents: Vec<Agent>,
    pub variant: Option<String>,
    pub plugins: Vec<String>,
    pub skills: Vec<String>,
    pub mcp: Vec<claude::McpStatus>,
    pub limit_scope: Option<String>,
    pub limits: Option<Limits>,
}

#[derive(Clone, Deserialize)]
pub struct Agent {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenCodeModel {
    #[serde(rename = "providerID")]
    pub provider_id: String,
    #[serde(rename = "modelID")]
    pub model_id: Option<String>,
    #[serde(default)]
    pub input: Vec<String>,
    #[serde(default)]
    pub output: Vec<String>,
    pub context_window: Option<u64>,
    #[serde(default)]
    variants: Vec<String>,
    default_variant: Option<String>,
    speed: Option<ModelSpeed>,
}

#[derive(Clone, Debug, Deserialize)]
struct ModelSpeed {
    base: String,
    id: String,
    faster: bool,
}

#[derive(Clone, Default, Deserialize, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct OpenCodeUsage {
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub reasoning: Option<u64>,
    pub cache_read: Option<u64>,
    pub cache_write: Option<u64>,
    pub cost_usd: Option<f64>,
}

#[derive(Clone, Deserialize)]
pub struct Limits {
    pub go: Option<Go>,
    #[serde(default)]
    pub budgets: Vec<Budget>,
}

#[derive(Clone, Deserialize)]
pub struct Go {
    pub rolling: Meter,
    pub weekly: Meter,
    pub monthly: Meter,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Meter {
    pub percent: f64,
    pub limited: bool,
    pub resets_at: i64,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Budget {
    pub limit: f64,
    pub spent: f64,
    pub scope: String,
    pub per: String,
    pub coverage: String,
    pub shared: bool,
    pub resets_at: i64,
}

#[derive(Clone, Default, PartialEq, Eq, Serialize)]
pub(super) struct OpenCodeSelection {
    agent: Option<String>,
    variant: Option<String>,
}

impl From<&OpenCodeInfo> for OpenCodeSelection {
    fn from(info: &OpenCodeInfo) -> Self {
        Self {
            agent: info.agent.clone(),
            variant: info.variant.clone(),
        }
    }
}

impl OpenCodeSelection {
    pub(super) fn describe<'a>(&'a self, values: &mut Vec<&'a str>) {
        if let Some(agent) = &self.agent {
            values.push(agent);
        }
        values.push(
            self.variant
                .as_deref()
                .unwrap_or_else(|| ui::t("Model default")),
        );
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum Delivery {
    Submitted,
    Queued,
    Delivered,
    Reconciling,
    Unconfirmed,
}

impl Delivery {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Submitted => ui::t("Submitted"),
            Self::Queued => ui::t("Queued"),
            Self::Delivered => ui::t("Delivered"),
            Self::Reconciling => ui::t("Checking delivery"),
            Self::Unconfirmed => ui::t("Delivery unconfirmed"),
        }
    }
}

fn valid(value: &str) -> bool {
    !value.trim().is_empty() && value.len() <= 256 && !value.contains(char::is_control)
}

fn unique(values: &mut Vec<String>) {
    let mut seen = collections::HashSet::default();
    values.retain(|value| valid(value) && seen.insert(value.clone()));
}

fn workspace_provider(provider: &str) -> bool {
    matches!(provider, "opencode" | "opencode-go")
}

impl OpenCodeInfo {
    fn check_limits(&mut self, provider: Option<&str>) {
        if !provider.is_some_and(workspace_provider) {
            self.limits = None;
            self.limit_scope = provider.map(|_| "thirdParty".to_owned());
            return;
        }
        if self.limit_scope.as_deref() != Some("workspace") {
            self.limits = None;
            return;
        }
        let Some(limits) = &mut self.limits else {
            return;
        };
        limits.go = limits.go.take().filter(|go| {
            [&go.rolling, &go.weekly, &go.monthly]
                .iter()
                .all(|meter| (0.0..=100.0).contains(&meter.percent) && meter.resets_at > 0)
        });
        limits.budgets.retain(|budget| {
            budget.limit.is_finite()
                && budget.limit >= 0.
                && budget.spent.is_finite()
                && budget.spent >= 0.
                && matches!(budget.scope.as_str(), "each" | "combined")
                && matches!(budget.per.as_str(), "set" | "model")
                && matches!(budget.coverage.as_str(), "all" | "models")
                && budget.resets_at > 0
        });
        if limits.go.is_none() && limits.budgets.is_empty() {
            self.limits = None;
        }
    }
}

impl OpenCodeModel {
    fn description(&self, id: &str) -> String {
        let mut lines = vec![id.to_owned()];
        if let Some(model) = &self.model_id {
            lines.push(format!("{} · {model}", ui::t("Model ID")));
        }
        if let Some(context) = self.context_window {
            lines.push(format!("{} · {context}", ui::t("Context window")));
        }
        for (name, values) in [
            (ui::t("Input types"), &self.input),
            (ui::t("Output types"), &self.output),
        ] {
            if !values.is_empty() {
                lines.push(format!("{name} · {}", values.join(", ")));
            }
        }
        if let Some(variant) = &self.default_variant {
            lines.push(format!("{} · {variant}", ui::t("Model default")));
        }
        lines.join("\n")
    }
}

impl SessionInfo {
    pub(super) fn prepare_open_code(&mut self) {
        self.effort = None;
        // Drop every ambiguous key. Keeping the first could select another provider's model.
        let mut counts = BTreeMap::new();
        for model in &self.models {
            *counts.entry(model.id.clone()).or_insert(0) += 1;
        }
        self.models.retain_mut(|model| {
            let Some(details) = model.open_code.as_mut().map(Arc::make_mut) else {
                return false;
            };
            if counts.get(&model.id) != Some(&1)
                || !valid(&model.id)
                || !valid(&model.name)
                || !model.id.split_once('/').is_some_and(|(provider, id)| {
                    valid(provider) && valid(id) && provider == details.provider_id
                })
            {
                return false;
            }
            model.efforts.clear();
            model.default_effort = None;
            model.fast = false;
            model.auto_mode = false;
            unique(&mut details.input);
            unique(&mut details.output);
            unique(&mut details.variants);
            details.context_window = details.context_window.filter(|size| *size > 0);
            details.model_id = details.model_id.take().filter(|id| valid(id));
            details.default_variant = details
                .default_variant
                .take()
                .filter(|variant| details.variants.contains(variant));
            model.description = Some(details.description(&model.id));
            true
        });
        let provider = self
            .model
            .as_deref()
            .and_then(|id| id.split_once('/'))
            .map(|(provider, _)| provider);
        if let Some(info) = self.open_code.as_mut().map(Arc::make_mut) {
            info.agent = info.agent.take().filter(|id| valid(id));
            info.variant = info.variant.take().filter(|id| valid(id));
            let mut counts = BTreeMap::new();
            for agent in &info.agents {
                *counts.entry(agent.id.clone()).or_insert(0) += 1;
            }
            info.agents.retain(|agent| {
                valid(&agent.id) && valid(&agent.name) && counts.get(&agent.id) == Some(&1)
            });
            unique(&mut info.plugins);
            unique(&mut info.skills);
            info.mcp
                .retain(|item| valid(&item.name) && valid(&item.status));
            info.check_limits(provider);
        }
    }

    fn open_code_model(&self, id: Option<&str>) -> Option<&OpenCodeModel> {
        self.models
            .iter()
            .find(|model| Some(model.id.as_str()) == id)?
            .open_code
            .as_deref()
    }

    pub(super) fn reconcile_open_code(&self, selected: &mut Selection) -> bool {
        let Some(selection) = selected.open_code.as_mut() else {
            return false;
        };
        let model = self.open_code_model(selected.model.as_deref());
        let invalid = selection.variant.as_ref().is_some_and(|variant| {
            !model.is_some_and(|details| details.variants.contains(variant))
        });
        if invalid {
            selection.variant = None;
        }
        invalid
            || selected.model.is_some() && model.is_none()
            || selection.agent.as_ref().is_some_and(|id| {
                !self
                    .open_code
                    .as_ref()
                    .is_some_and(|info| info.agents.iter().any(|agent| agent.id == *id))
            })
    }

    pub(super) fn open_code_speeds(&self, current: &Model) -> Vec<Choice> {
        let Some(details) = current.open_code.as_ref() else {
            return Vec::new();
        };
        let base_key = match &details.speed {
            Some(speed) if valid(&speed.base) && valid(&speed.id) => {
                format!("{}/{}", details.provider_id, speed.base)
            }
            Some(_) => return Vec::new(),
            None => current.id.clone(),
        };
        let Some(base) = self
            .open_code_model(Some(&base_key))
            .filter(|base| base.speed.is_none() && base.provider_id == details.provider_id)
        else {
            return Vec::new();
        };
        let mut choices =
            vec![Choice::new(base_key.clone(), ui::t("Standard")).description(base_key.clone())];
        for model in &self.models {
            let Some(details) = model
                .open_code
                .as_ref()
                .filter(|details| details.provider_id == base.provider_id)
            else {
                continue;
            };
            let Some(speed) = &details.speed else {
                continue;
            };
            if !valid(&speed.id)
                || !valid(&speed.base)
                || format!("{}/{}", base.provider_id, speed.base) != base_key
            {
                continue;
            }
            let relative = if speed.faster {
                ui::t("Faster")
            } else {
                ui::t("Slower")
            };
            choices.push(
                Choice::new(model.id.clone(), speed.id.clone())
                    .description(format!("{relative} · {}", model.id)),
            );
        }
        if choices.len() == 1 {
            choices.clear();
        }
        choices
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CatalogUpdate {
    capabilities: Vec<String>,
    commands: Option<Vec<NativeCommand>>,
    models: Vec<Model>,
    model: Option<String>,
    open_code: Arc<OpenCodeInfo>,
}

impl Config {
    pub(super) fn open_code_info(&self) -> Option<Arc<OpenCodeInfo>> {
        if self.provider != NativeProvider::OpenCode || self.closed.get() {
            return None;
        }
        let info = self.info.borrow();
        let mut result = info.open_code.clone()?;
        let state = self.configuration.borrow();
        let provider = info
            .open_code_model(state.selected.model.as_deref())
            .map(|model| model.provider_id.as_str());
        if provider
            != info
                .open_code_model(info.model.as_deref())
                .map(|model| model.provider_id.as_str())
        {
            // Changing a draft's provider must not copy an allowance to the new identity.
            let snapshot = Arc::make_mut(&mut result);
            snapshot.limits = None;
            snapshot.limit_scope = provider
                .filter(|provider| !workspace_provider(provider))
                .map(|_| "thirdParty".to_owned());
        }
        Some(result)
    }

    pub(super) fn validate_open_code(&self) -> Result<()> {
        let info = self.info.borrow();
        let state = self.configuration.borrow();
        if let Some(snapshot) = info.open_code.as_ref() {
            ensure!(
                info.open_code_model(state.selected.model.as_deref())
                    .is_some(),
                ui::t("Choose an available OpenCode model before sending.")
            );
            if let Some(agent) = state
                .selected
                .open_code
                .as_ref()
                .and_then(|choice| choice.agent.as_ref())
            {
                ensure!(
                    snapshot.agents.iter().any(|entry| &entry.id == agent),
                    ui::t("Choose an available OpenCode agent before sending.")
                );
            }
        }
        Ok(())
    }

    pub(super) fn open_code_options(&self) -> Vec<OptionSpec> {
        let info = self.info.borrow();
        let state = self.configuration.borrow();
        let mut options = Vec::new();
        let (Some(snapshot), Some(selection)) = (&info.open_code, &state.selected.open_code) else {
            return options;
        };
        let status = self.configuration_status();
        if !snapshot.agents.is_empty() {
            let mut choices = snapshot
                .agents
                .iter()
                .map(|agent| {
                    Choice::new(agent.id.clone(), agent.name.clone()).description(agent.id.clone())
                })
                .collect::<Vec<_>>();
            let current = selection.agent.clone().unwrap_or_default();
            if !snapshot.agents.iter().any(|agent| agent.id == current) {
                choices.insert(
                    0,
                    Choice::new(
                        current.clone(),
                        selection
                            .agent
                            .clone()
                            .unwrap_or_else(|| ui::t("Default").to_owned()),
                    ),
                );
            }
            options.push(
                OptionSpec::select("agent", ui::t("Agent"), current, choices)
                    .category(Category::Mode)
                    .meta(acp::Meta::from_iter([(
                        "luma.dev/modelSetting".to_owned(),
                        json!(true),
                    )]))
                    .description(status.clone()),
            );
        }
        if !self.supports("model") || info.models.is_empty() {
            return options;
        }
        let mut providers: BTreeMap<&str, Vec<Choice>> = BTreeMap::new();
        for model in &info.models {
            if let Some(details) = &model.open_code {
                providers.entry(&details.provider_id).or_default().push(
                    Choice::new(model.id.clone(), model.name.clone())
                        .description(model.description.clone()),
                );
            }
        }
        let mut groups = providers
            .into_iter()
            .map(|(provider, choices)| {
                Group::new(provider.to_owned(), provider.to_owned(), choices)
            })
            .collect::<Vec<_>>();
        let current = self.current();
        let current_id = state.selected.model.clone().unwrap_or_default();
        if current.is_none() {
            groups.insert(
                0,
                Group::new(
                    "",
                    ui::t("Unavailable"),
                    vec![Choice::new(
                        current_id.clone(),
                        state
                            .selected
                            .model
                            .clone()
                            .unwrap_or_else(|| ui::t("Not selected").to_owned()),
                    )],
                ),
            );
        }
        options.push(
            OptionSpec::select("model", ui::t("Model"), current_id.clone(), groups)
                .category(Category::Model)
                .description(status.clone()),
        );
        let Some(current) = current else {
            return options;
        };
        if let Some(details) = &current.open_code
            && !details.variants.is_empty()
        {
            let default = match &details.default_variant {
                Some(variant) => format!("{} · {variant}", ui::t("Model default")),
                None => ui::t("Model default").to_owned(),
            };
            let mut choices = vec![Choice::new("provider-default", default)];
            choices.extend(
                details
                    .variants
                    .iter()
                    .map(|variant| Choice::new(format!("variant:{variant}"), variant.clone())),
            );
            let variant = selection.variant.as_ref().map_or_else(
                || "provider-default".to_owned(),
                |variant| format!("variant:{variant}"),
            );
            options.push(
                OptionSpec::select("variant", ui::t("Variant"), variant, choices)
                    .category(Category::ModelConfig)
                    .description(status.clone()),
            );
        }
        let speeds = info.open_code_speeds(&current);
        if !speeds.is_empty() {
            options.push(
                OptionSpec::select("speed", ui::t("Response speed"), current_id, speeds)
                    .category(Category::Speed)
                    .description(status),
            );
        }
        options
    }

    pub(super) fn set_open_code(
        &self,
        id: &str,
        value: acp::SessionConfigOptionValue,
    ) -> Result<()> {
        ensure!(
            !self.is_read_only(),
            ui::t("Wait for OpenCode to finish before changing settings.")
        );
        let acp::SessionConfigOptionValue::Id { value } = value else {
            bail!("Unsupported OpenCode option");
        };
        let value = value.0.as_ref();
        let info = self.info.borrow();
        let snapshot = info
            .open_code
            .as_ref()
            .context("Missing OpenCode catalog")?;
        let current = self.current();
        let mut state = self.configuration.borrow_mut();
        let mut selected = state.selected.clone();
        let selection = selected
            .open_code
            .as_mut()
            .context("Missing OpenCode selection")?;
        match id {
            "model" | "speed" if self.supports("model") => {
                ensure!(
                    info.open_code_model(Some(value)).is_some(),
                    "Unknown OpenCode model"
                );
                if id == "speed" {
                    let current = current.context("Unknown OpenCode model")?;
                    ensure!(
                        info.open_code_speeds(&current).iter().any(|choice| choice
                            .value
                            .0
                            .as_ref()
                            == value),
                        "Unsupported OpenCode speed"
                    );
                }
                selected.model = Some(value.to_owned());
            }
            "variant" if self.supports("model") => {
                let details = current
                    .as_ref()
                    .and_then(|model| model.open_code.as_ref())
                    .filter(|details| !details.variants.is_empty())
                    .context("No variants for the selected model")?;
                selection.variant = if value == "provider-default" {
                    None
                } else {
                    Some(
                        value
                            .strip_prefix("variant:")
                            .filter(|variant| details.variants.iter().any(|id| id == variant))
                            .context("Unknown OpenCode variant")?
                            .to_owned(),
                    )
                };
            }
            "agent" => {
                if value.is_empty() && selection.agent.is_none() {
                    return Ok(());
                }
                ensure!(
                    snapshot.agents.iter().any(|entry| entry.id == value),
                    "Unknown OpenCode agent"
                );
                selection.agent = Some(value.to_owned());
            }
            _ => bail!("Unsupported OpenCode option"),
        }
        if state.selected != selected {
            state.invalidated_choices = info.reconcile_open_code(&mut selected);
            state.selected = selected;
            state.state = ApplyState::NextTurn;
            state.reroute = None;
            drop(state);
            self.refresh();
        }
        Ok(())
    }

    pub(in super::super) fn finish_open_code_turn(&self) {
        if self.provider != NativeProvider::OpenCode || self.closed.get() {
            return;
        }
        let mut state = self.configuration.borrow_mut();
        if state.requested.take().is_none() {
            return;
        }
        if state.state == ApplyState::Requested {
            state.state = ApplyState::Unconfirmed;
        }
        drop(state);
        self.refresh();
    }

    pub(super) fn reject_open_code(&self) {
        let mut state = self.configuration.borrow_mut();
        if state.requested.is_none() || state.state != ApplyState::Requested {
            return;
        }
        state.selected = self.confirmed_selection(&state.applied);
        state.invalidated_choices = self.info.borrow().reconcile_open_code(&mut state.selected);
        state.state = ApplyState::Rejected;
        drop(state);
        self.refresh();
    }

    pub(in super::super) fn observe_open_code(&self, value: Value) {
        if self.provider != NativeProvider::OpenCode || self.closed.get() {
            return;
        }
        match value["type"].as_str() {
            Some("catalog") => {
                let Ok(update) = serde_json::from_value::<CatalogUpdate>(value) else {
                    return;
                };
                let mut info = self.info.borrow_mut();
                info.capabilities = update.capabilities;
                info.model = update.model;
                info.models = update.models;
                info.open_code = Some(update.open_code);
                info.prepare_open_code();
                if let Some(commands) = update.commands {
                    self.replace_commands(commands);
                }
                let mut state = self.configuration.borrow_mut();
                if info.reconcile_open_code(&mut state.selected) {
                    state.invalidated_choices = true;
                    if !matches!(state.state, ApplyState::Requested | ApplyState::NextTurn) {
                        state.state = ApplyState::Adjusted;
                    }
                }
            }
            Some("configuration") => self.open_code_receipt(&value),
            Some("accounting") => {
                self.open_code_accounting(value);
                return;
            }
            Some("delivery") => {
                if self.configuration.borrow().requested.is_some()
                    && let Ok(next) = serde_json::from_value::<Delivery>(value["state"].clone())
                {
                    self.delivery.set(Some(next));
                }
                return;
            }
            _ => return,
        }
        self.refresh();
    }

    fn open_code_receipt(&self, value: &Value) {
        let reported = match value["state"].as_str() {
            Some("confirmed") => ApplyState::Confirmed,
            Some("adjusted" | "redirected") => ApplyState::Adjusted,
            Some("rejected") => ApplyState::Rejected,
            Some("unconfirmed") => ApplyState::Unconfirmed,
            _ => return,
        };
        let mut state = self.configuration.borrow_mut();
        let Some(request) = state.requested.clone() else {
            return;
        };
        if state.state == ApplyState::Rejected {
            return;
        }
        let nullable = |key| match value.get(key) {
            Some(Value::Null) => Some(None),
            Some(value) => identifier(value).map(Some),
            None => None,
        };
        // A successful switch is void. Only a complete session read can confirm a selection,
        // including the difference between no variant override and the literal ID "default".
        if let (Some(model), Some(agent), Some(variant)) = (
            identifier(&value["model"]),
            nullable("agent"),
            nullable("variant"),
        ) {
            let selection = OpenCodeSelection { agent, variant };
            let mut info = self.info.borrow_mut();
            let model_changed = request.model.as_ref() != Some(&model);
            let different = model_changed
                || request.open_code.as_ref().is_some_and(|request| {
                    request.agent.is_some() && request.agent != selection.agent
                        || request.variant != selection.variant
                });
            state.reroute = model_changed.then(|| model.clone());
            state.applied.model = Some(model.clone());
            state.applied.open_code = Some(selection.clone());
            let changed_provider = info
                .model
                .as_deref()
                .and_then(|id| id.split_once('/'))
                .map(|pair| pair.0)
                != model.split_once('/').map(|pair| pair.0);
            info.model = Some(model);
            if let Some(snapshot) = info.open_code.as_mut().map(Arc::make_mut) {
                snapshot.confirmed = reported != ApplyState::Unconfirmed;
                snapshot.agent = selection.agent;
                snapshot.variant = selection.variant;
                if changed_provider {
                    snapshot.limits = None;
                    snapshot.limit_scope = None;
                }
                snapshot.check_limits(
                    state
                        .applied
                        .model
                        .as_deref()
                        .and_then(|id| id.split_once('/'))
                        .map(|pair| pair.0),
                );
            }
            drop(info);
            state.state = if reported == ApplyState::Confirmed && different {
                ApplyState::Adjusted
            } else {
                reported
            };
        } else {
            state.state = if reported == ApplyState::Rejected {
                ApplyState::Rejected
            } else {
                ApplyState::Unconfirmed
            };
        }
        if state.state != ApplyState::Unconfirmed {
            state.selected = self.confirmed_selection(&state.applied);
            state.invalidated_choices = self.info.borrow().reconcile_open_code(&mut state.selected);
            if state.invalidated_choices && state.state == ApplyState::Confirmed {
                state.state = ApplyState::Adjusted;
            }
        }
    }

    fn open_code_accounting(&self, mut value: Value) {
        if value.get("limits").is_some() || value.get("limitScope").is_some() {
            let mut info = self.info.borrow_mut();
            let provider = info
                .model
                .as_deref()
                .and_then(|id| id.split_once('/'))
                .map(|pair| pair.0.to_owned());
            if let Some(snapshot) = info.open_code.as_mut().map(Arc::make_mut) {
                snapshot.limit_scope = identifier(&value["limitScope"]);
                snapshot.limits = serde_json::from_value(value["limits"].take()).ok();
                snapshot.check_limits(provider.as_deref());
            }
        }
        if let Ok(mut usage) = serde_json::from_value::<OpenCodeUsage>(value) {
            usage.cost_usd = usage
                .cost_usd
                .filter(|cost| cost.is_finite() && *cost >= 0.);
            if usage != OpenCodeUsage::default() {
                // Step accounting is a snapshot. Replay must not add it to the previous copy.
                self.open_code_usage.replace(Rc::new(usage));
            }
        }
    }
}
