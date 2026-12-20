use super::*;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
enum State {
    Approval,
    Input,
    Failed,
    Unknown,
    Shared,
    Running,
    Finalizing,
    Queued,
    Review,
    Paused,
    Planning,
}

impl State {
    fn may_share_files(self) -> bool {
        matches!(
            self,
            Self::Running | Self::Finalizing | Self::Approval | Self::Input | Self::Unknown
        )
    }

    fn presentation(self) -> (IconName, &'static str, Color) {
        match self {
            Self::Approval => (IconName::Bell, ui::t("Needs approval"), Color::Warning),
            Self::Input => (IconName::AgentHand, ui::t("Needs input"), Color::Info),
            Self::Failed => (IconName::XCircle, ui::t("Failed"), Color::Error),
            Self::Unknown => (
                IconName::CircleHelp,
                ui::t("Activity unconfirmed"),
                Color::Muted,
            ),
            Self::Shared => (
                IconName::Warning,
                ui::t("Shared working directory"),
                Color::Warning,
            ),
            Self::Running => (IconName::PlayFilled, ui::t("Running"), Color::Accent),
            Self::Finalizing => (IconName::Clock, ui::t("Finalizing"), Color::Muted),
            Self::Queued => (IconName::Clock, ui::t("Queued"), Color::Muted),
            Self::Review => (
                IconName::Diff,
                ui::t("Awaiting verification"),
                Color::Accent,
            ),
            Self::Paused => (IconName::Clock, ui::t("Paused"), Color::Muted),
            Self::Planning => (IconName::ListTodo, ui::t("Plan · Read-only"), Color::Muted),
        }
    }
}

#[derive(Default)]
pub(super) struct Activity {
    items: Vec<(State, ThreadId, Entity<Workspace>)>,
}

impl Activity {
    pub(super) fn add(&mut self, workspace: &Entity<Workspace>, info: &ActiveThreadInfo) {
        use agent::WorkPhase;
        let state = match info.status {
            AgentThreadStatus::WaitingForConfirmation => Some(State::Approval),
            AgentThreadStatus::WaitingForInput => Some(State::Input),
            AgentThreadStatus::Error => Some(State::Failed),
            AgentThreadStatus::Unconfirmed => Some(State::Unknown),
            AgentThreadStatus::Running => Some(State::Running),
            AgentThreadStatus::Finalizing => Some(State::Finalizing),
            AgentThreadStatus::Completed => info.phase.map(|phase| match phase {
                WorkPhase::Planning => State::Planning,
                WorkPhase::Paused => State::Paused,
                WorkPhase::Review => State::Review,
                WorkPhase::Running => State::Unknown,
            }),
        };
        if let Some(state) = state {
            self.items.push((state, info.thread_id, workspace.clone()));
        }
        if info.queued {
            self.items
                .push((State::Queued, info.thread_id, workspace.clone()));
        }
    }

    pub(super) fn finish(&mut self, cx: &App) {
        let store = ThreadMetadataStore::global(cx).read(cx);
        let mut conflicts = Vec::new();
        for (state, id, workspace) in &self.items {
            if !state.may_share_files() {
                continue;
            }
            let Some(item) = store.entry(*id) else {
                continue;
            };
            if self.items.iter().any(|(other_state, other_id, _)| {
                other_id != id
                    && other_state.may_share_files()
                    && store.entry(*other_id).is_some_and(|other| {
                        item.matches_remote_connection(other.remote_connection.as_ref())
                            && item.folder_paths().paths().iter().any(|root| {
                                other
                                    .folder_paths()
                                    .paths()
                                    .iter()
                                    .any(|path| root.starts_with(path) || path.starts_with(root))
                            })
                    })
            }) {
                conflicts.push((State::Shared, *id, workspace.clone()));
            }
        }
        self.items.extend(conflicts);
        self.items
            .sort_by_key(|(state, id, _)| (*state, id.to_key_string()));
        self.items.dedup_by_key(|(state, id, _)| (*state, *id));
    }

    pub(super) fn caption(&self, id: ThreadId) -> Option<SharedString> {
        let mut labels = self
            .items
            .iter()
            .filter(|(_, item, _)| *item == id)
            .map(|(state, _, _)| state.presentation().1);
        let label = labels.next()?;
        Some(labels.next().map_or_else(
            || label.into(),
            |second| format!("{label} · {second}").into(),
        ))
    }
}

impl Sidebar {
    pub(super) fn render_activity(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let items = &self.contents.activity.items;
        if items.is_empty() {
            return None;
        }
        let mut bar = h_flex()
            .min_w_0()
            .flex_wrap()
            .px_1p5()
            .gap_1()
            .py_1()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant);
        for (state, group) in &items.iter().chunk_by(|(state, _, _)| *state) {
            let (icon, label, color) = state.presentation();
            let count = group.count();
            let title = if state == State::Shared {
                ui::t("Concurrent tasks share files. Use a separate worktree for edits.")
            } else {
                label
            };
            bar = bar.child(
                Button::new(
                    ("task-activity", state as usize),
                    format!("{label} {count}"),
                )
                .label_size(LabelSize::Small)
                .start_icon(Icon::new(icon).size(IconSize::Small).color(color))
                .tooltip(Tooltip::text(title))
                .on_click(cx.listener(move |this, _, window, cx| {
                    let mut entries = this
                        .contents
                        .activity
                        .items
                        .iter()
                        .filter(|(kind, _, _)| *kind == state);
                    let first = entries.clone().next();
                    let next = entries
                        .find(|(_, id, _)| {
                            this.active_entry
                                .as_ref()
                                .is_some_and(|active| active.is_active_thread(id))
                        })
                        .and_then(|_| entries.next())
                        .or(first);
                    if let Some((_, id, workspace)) = next.cloned()
                        && let Some(metadata) =
                            ThreadMetadataStore::global(cx).read(cx).entry(id).cloned()
                    {
                        this.activate_thread(metadata, &workspace, false, window, cx);
                    }
                })),
            );
        }
        Some(bar.into_any_element())
    }
}
