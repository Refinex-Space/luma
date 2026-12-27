use super::*;

#[derive(Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ClaudeInfo {
    pub modes: Vec<String>,
    pub mode: Option<String>,
    pub fast: Option<bool>,
    pub fast_disabled: Option<String>,
    pub agents: Vec<String>,
    pub skills: Vec<String>,
    pub plugins: Vec<String>,
    pub mcp: Vec<McpStatus>,
}

#[derive(Clone, Deserialize)]
pub struct McpStatus {
    pub name: String,
    pub status: String,
}

#[derive(Default, Clone, Deserialize, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct ClaudeUsage {
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub cache_read: Option<u64>,
    pub cache_write: Option<u64>,
    pub cost_usd: Option<f64>,
}

impl ClaudeUsage {
    fn reported(&self) -> bool {
        self != &Self::default()
            && self
                .cost_usd
                .is_none_or(|cost| cost.is_finite() && cost >= 0.)
    }
}

#[derive(Clone, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RateLimit {
    pub status: String,
    pub resets_at: Option<i64>,
    pub rate_limit_type: Option<String>,
    pub utilization: Option<f64>,
}

#[derive(Clone, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct ClaudeAccounting {
    pub turn: Option<ClaudeUsage>,
    pub cumulative: Option<ClaudeUsage>,
    pub models: BTreeMap<String, ClaudeUsage>,
    pub limit: Option<RateLimit>,
}

impl ClaudeAccounting {
    fn observe(&mut self, value: Value) {
        let usage = ["turn", "cumulative", "models"]
            .iter()
            .any(|key| value.get(key).is_some());
        let limit = value.get("limit").is_some();
        let Ok(mut update) = serde_json::from_value::<Self>(value) else {
            return;
        };
        if usage {
            // Result events are snapshots. Even two identical results must never add up twice.
            self.turn = update.turn.filter(ClaudeUsage::reported);
            self.cumulative = update.cumulative.filter(ClaudeUsage::reported);
            update
                .models
                .retain(|model, usage| valid_name(model) && usage.reported());
            self.models = update.models;
        }
        if limit {
            self.limit = update
                .limit
                .filter(|limit| valid_name(&limit.status))
                .map(|mut limit| {
                    limit.resets_at = limit.resets_at.filter(|time| *time > 0);
                    limit.rate_limit_type = limit.rate_limit_type.filter(|name| valid_name(name));
                    limit.utilization = limit
                        .utilization
                        .filter(|ratio| (0.0..=1.0).contains(ratio));
                    limit
                });
        }
    }
}

fn valid_name(name: &str) -> bool {
    !name.trim().is_empty() && name.len() <= 256 && !name.contains(char::is_control)
}

fn unique_names(names: &mut Vec<String>) {
    let mut seen = collections::HashSet::default();
    names.retain(|name| valid_name(name) && seen.insert(name.clone()));
}

impl SessionInfo {
    pub(super) fn prepare_catalog(&mut self, provider: NativeProvider) {
        let mut seen = collections::HashSet::default();
        self.models.retain(|model| seen.insert(model.id.clone()));
        if provider != NativeProvider::Claude {
            self.claude = None;
            return;
        }
        if let Some(claude) = self.claude.as_mut().map(Arc::make_mut) {
            unique_names(&mut claude.modes);
            claude.modes.retain(|mode| {
                matches!(
                    mode.as_str(),
                    "default" | "plan" | "acceptEdits" | "dontAsk" | "auto"
                )
            });
            claude.mode = claude
                .mode
                .take()
                .filter(|mode| claude.modes.contains(mode));
            unique_names(&mut claude.agents);
            unique_names(&mut claude.skills);
            unique_names(&mut claude.plugins);
            claude
                .mcp
                .retain(|item| valid_name(&item.name) && valid_name(&item.status));
        }
        let fast_disabled = self
            .claude
            .as_ref()
            .is_some_and(|info| info.fast_disabled.is_some());
        self.models.retain_mut(|model| {
            model.fast &= !fast_disabled;
            unique_names(&mut model.efforts);
            model.default_effort = model
                .default_effort
                .take()
                .filter(|level| model.efforts.contains(level));
            valid_name(&model.id) && valid_name(&model.name) && model.id != "provider-default"
        });
        let current = self
            .models
            .iter()
            .find(|model| Some(&model.id) == self.model.as_ref());
        self.effort = self
            .effort
            .take()
            .filter(|effort| current.is_some_and(|model| model.efforts.contains(effort)));
        if let Some(claude) = self.claude.as_mut().map(Arc::make_mut) {
            if current.is_none_or(|model| !model.fast) {
                claude.fast = claude.fast.filter(|fast| !fast);
            }
            if claude.mode.as_deref() == Some("auto")
                && current.is_none_or(|model| !model.auto_mode)
            {
                claude.mode = None;
            }
        }
    }

    pub(super) fn supports_mode(&self, mode: &str, model: Option<&Model>) -> bool {
        (mode != "auto" || model.is_some_and(|model| model.auto_mode))
            && self
                .claude
                .as_ref()
                .is_some_and(|info| info.modes.iter().any(|id| id == mode))
    }

    pub(super) fn reconcile(&self, selected: &mut Selection) -> bool {
        let mut changed = false;
        let mut model = self
            .models
            .iter()
            .find(|model| selected.model.as_ref() == Some(&model.id));
        if model.is_none() && selected.model.is_some() {
            model = self
                .models
                .iter()
                .find(|model| self.model.as_ref() == Some(&model.id));
            selected.model = model.map(|model| model.id.clone());
            selected.fast = Some(false);
            selected.effort = None;
            changed = true;
        }
        if selected
            .effort
            .as_ref()
            .is_some_and(|level| model.is_none_or(|model| !model.efforts.contains(level)))
        {
            selected.effort = None;
            changed = true;
        }
        if selected.fast == Some(true) && model.is_none_or(|model| !model.fast) {
            selected.fast = Some(false);
            changed = true;
        }
        if selected
            .claude_mode
            .as_ref()
            .is_some_and(|mode| !self.supports_mode(mode, model))
        {
            // Never replace a withdrawn mode with one that auto-approves actions.
            selected.claude_mode = self
                .supports_mode("default", model)
                .then(|| "default".to_owned());
            changed = true;
        }
        changed
    }
}

#[derive(Deserialize)]
struct CatalogUpdate {
    capabilities: Vec<String>,
    models: Vec<Model>,
    model: Option<String>,
    effort: Option<String>,
    claude: Arc<ClaudeInfo>,
}

impl Config {
    pub(in super::super) fn observe_claude(&self, value: Value) {
        if self.provider != NativeProvider::Claude || self.closed.get() {
            return;
        }
        match value["type"].as_str() {
            Some("catalog") => {
                let Ok(update) = serde_json::from_value::<CatalogUpdate>(value) else {
                    return;
                };
                let mut info = self.info.borrow_mut();
                info.models = update.models;
                info.capabilities = update.capabilities;
                info.model = update.model;
                info.effort = update.effort;
                info.claude = Some(update.claude);
                info.prepare_catalog(self.provider);
                let mut state = self.configuration.borrow_mut();
                if info.reconcile(&mut state.selected) {
                    state.invalidated_choices = true;
                    if state.state != ApplyState::NextTurn {
                        state.state = ApplyState::Adjusted;
                    }
                }
            }
            Some("configuration") => self.claude_receipt(&value),
            Some("accounting") => {
                Rc::make_mut(&mut self.accounting.borrow_mut()).observe(value);
                // Accounting is not a selector change. The runtime notifies the thread.
                return;
            }
            _ => return,
        }
        self.refresh();
    }

    pub(super) fn reject_claude(&self) {
        let mut state = self.configuration.borrow_mut();
        if state.requested.take().is_none() || state.state == ApplyState::NextTurn {
            return;
        }
        state.selected = Selection {
            model: state.applied.model.clone(),
            effort: state.applied.effort.clone().flatten(),
            fast: Some(state.applied.fast.unwrap_or_default()),
            claude_mode: state.applied.claude_mode.clone(),
            ..Default::default()
        };
        state.invalidated_choices = self.info.borrow().reconcile(&mut state.selected);
        state.state = ApplyState::Rejected;
        drop(state);
        self.refresh();
    }

    fn claude_receipt(&self, value: &Value) {
        let observed = match value["state"].as_str() {
            Some("confirmed") => ApplyState::Confirmed,
            Some("unconfirmed") => ApplyState::Unconfirmed,
            Some("adjusted") => ApplyState::Adjusted,
            Some("rejected") => return self.reject_claude(),
            _ => return,
        };
        let mut state = self.configuration.borrow_mut();
        let Some(request) = state.requested.clone() else {
            return;
        };
        let reported_model = identifier(&value["model"]);
        let reported_mode = identifier(&value["mode"]).filter(|mode| {
            self.info
                .borrow()
                .claude
                .as_ref()
                .is_some_and(|info| info.modes.contains(mode))
        });
        let effort = match value.get("effort") {
            Some(Value::Null) => Some(None),
            Some(level) => identifier(level).map(Some),
            None => None,
        };
        let fast = value["fast"].as_bool();
        let mut adjusted = observed == ApplyState::Adjusted;
        let mut confirmed = observed == ApplyState::Confirmed;
        if let Some(model) = reported_model {
            if state.applied.model.as_ref() != Some(&model) {
                state.applied.effort = None;
                state.applied.fast = None;
            }
            if request
                .model
                .as_ref()
                .is_some_and(|selected| selected != &model)
            {
                adjusted = true;
                state.reroute = Some(model.clone());
            } else {
                state.reroute = None;
            }
            state.applied.model = Some(model);
        } else {
            confirmed &= request.model == state.applied.model;
        }
        if let Some(mode) = reported_mode {
            adjusted |= request
                .claude_mode
                .as_ref()
                .is_some_and(|selected| selected != &mode);
            state.applied.claude_mode = Some(mode);
        } else {
            confirmed &= request.claude_mode == state.applied.claude_mode;
        }
        if let Some(effort) = effort {
            adjusted |= request.effort.is_some() && request.effort != effort;
            state.applied.effort = Some(effort);
        } else {
            confirmed &=
                request.effort.is_none() || state.applied.effort.as_ref() == Some(&request.effort);
        }
        if let Some(fast) = fast {
            adjusted |= request.fast.is_some_and(|selected| selected != fast);
            state.applied.fast = Some(fast);
        } else {
            confirmed &= request.fast == state.applied.fast
                || request.fast != Some(true) && state.applied.fast.is_none();
        }
        // A later system/status or fallback in this turn can still revise the receipt.
        if state.state == ApplyState::NextTurn {
            // A receipt can update the last observed settings, never the user's later edit.
            return;
        }
        if adjusted {
            state.state = ApplyState::Adjusted;
            if state.applied.fast == Some(false) {
                state.selected.fast = Some(false);
            }
            state.selected.claude_mode = state.applied.claude_mode.clone();
            if state.selected.model == state.applied.model {
                state.selected.effort = state.applied.effort.clone().flatten();
            }
            state.invalidated_choices |= self.info.borrow().reconcile(&mut state.selected);
        } else if confirmed {
            state.state = ApplyState::Confirmed;
            state.invalidated_choices = false;
        } else {
            state.state = ApplyState::Unconfirmed;
        }
    }
}

pub(super) fn disabled_reason(reason: &str) -> &'static str {
    match reason {
        "free" => ui::t("Unavailable on this plan"),
        "preference" => ui::t("Disabled in preferences"),
        "extra_usage_disabled" => ui::t("Extra usage is disabled"),
        "network_error" => ui::t("Network error"),
        "not_first_party" => ui::t("Requires a first-party API account"),
        "disabled_by_env" => ui::t("Disabled by the runtime environment"),
        "model_not_allowed" => ui::t("Unavailable for this model"),
        "sdk_opt_in_required" => ui::t("SDK opt-in required"),
        "pending" => ui::t("Checking availability"),
        "cooldown" => ui::t("Cooling down after a rate limit"),
        _ => ui::t("Unavailable"),
    }
}

impl NativeCatalog {
    pub fn claude_modes(&self) -> impl Iterator<Item = &str> {
        self.claude
            .iter()
            .flat_map(|info| &info.modes)
            .map(String::as_str)
            .filter(|mode| *mode != "auto" || self.auto_mode)
    }

    pub fn claude_mode_label(mode: &str) -> &'static str {
        match mode {
            "default" => ui::t("Default"),
            "plan" => ui::t("Plan"),
            "acceptEdits" => ui::t("Accept edits"),
            "dontAsk" => ui::t("Deny unapproved"),
            "auto" => ui::t("Automatic"),
            _ => ui::t("Permissions unavailable"),
        }
    }

    pub fn can_change_claude_mode(&self, cx: &App) -> bool {
        self.claude.is_some()
            && self.thread.upgrade().is_some_and(|thread| {
                let thread = thread.read(cx);
                thread.status() == acp_thread::ThreadStatus::Idle
                    && thread.latest_submission_id() == self.submission
                    && !thread.has_unsettled_submissions()
                    && !thread.is_waiting_for_confirmation()
                    && !thread.is_observation_closed()
            })
    }

    pub fn set_claude_mode(&self, mode: &str, cx: &mut App) -> Result<()> {
        let message = ui::t("This session changed. Open the permissions menu again.");
        let thread = self.thread.upgrade().context(message)?;
        let current = Self::for_thread(&thread, cx).context(message)?;
        ensure!(
            self.can_change_claude_mode(cx)
                && current.revision == self.revision
                && current.claude_modes().any(|id| id == mode),
            message
        );
        let state = thread.read(cx);
        let connection = state
            .connection()
            .clone()
            .downcast::<Connection>()
            .context(message)?;
        let sessions = connection.sessions.borrow();
        let session = sessions.get(state.session_id()).context(message)?;
        session.check(cx)?;
        session.config.set(
            "claudeMode",
            acp::SessionConfigOptionValue::id(mode.to_owned()),
        )?;
        cx.notify(thread.entity_id());
        Ok(())
    }
}
