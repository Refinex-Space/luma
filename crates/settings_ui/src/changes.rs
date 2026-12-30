#[cfg(test)]
mod tests;
#[cfg(feature = "test-support")]
mod visual;

use super::*;
use anyhow::{anyhow, ensure};
use futures::channel::oneshot;
use project::trusted_worktrees::{TrustedWorktrees, WorktreeTrustVersion};
use settings::{SettingsDraft, SettingsDraftError, SettingsFile};

#[derive(Clone)]
pub(super) struct ProjectSettingsTarget {
    pub(super) project: WeakEntity<Project>,
    pub(super) worktree: WeakEntity<Worktree>,
    pub(super) path: ProjectPath,
    pub(super) access: Option<WorktreeTrustVersion>,
}

impl ProjectSettingsTarget {
    fn capture(
        original: Option<&WindowHandle<MultiWorkspace>>,
        id: WorktreeId,
        directory: &RelPath,
        cx: &App,
    ) -> Option<Self> {
        let mut owners = all_projects(original, cx).filter_map(|project| {
            let tree = project.read(cx).worktree_for_id(id, cx)?;
            Some((project, tree))
        });
        let (project, tree) = owners.next()?;
        if owners.next().is_some() {
            return None;
        }
        Some(Self {
            project: project.downgrade(),
            worktree: tree.downgrade(),
            path: ProjectPath {
                worktree_id: id,
                path: directory
                    .join(paths::local_settings_file_relative_path())
                    .into(),
            },
            access: Self::grant(project.read(cx), id, cx),
        })
    }

    pub(super) fn grant(
        project: &Project,
        id: WorktreeId,
        cx: &App,
    ) -> Option<WorktreeTrustVersion> {
        TrustedWorktrees::try_get_global(cx)?
            .read(cx)
            .worktree_trust_version(&project.worktree_store(), id, cx)
    }

    fn validate(&self, cx: &App) -> Result<Entity<Project>> {
        let owner = self.project.upgrade().context("Project closed")?;
        let project = owner.read(cx);
        let tree = self.worktree.upgrade().context("Project root closed")?;
        let id = self.path.worktree_id;
        ensure!(
            project.worktree_for_id(id, cx).as_ref() == Some(&tree)
                && tree.read(cx).is_visible()
                && !tree.read(cx).is_single_file()
                && !project.is_read_only(cx)
                && !project.is_shared(),
            "Project settings target changed"
        );
        if project.is_local() {
            ensure!(
                self.access.is_some() && Self::grant(project, id, cx) == self.access,
                "Project settings access changed"
            );
        }
        Ok(owner)
    }
}

type UpdateText = Box<dyn FnOnce(&str, &App) -> Result<String>>;
type Completion = oneshot::Sender<Result<()>>;

pub(super) struct ProjectSettingsUpdateEntry {
    pub(super) target: ProjectSettingsTarget,
    pub(super) update: UpdateText,
}

pub(super) struct ProjectSettingsUpdateQueue {
    tx: mpsc::UnboundedSender<(ProjectSettingsUpdateEntry, Completion)>,
    _task: Task<()>,
}

impl Global for ProjectSettingsUpdateQueue {}

impl ProjectSettingsUpdateQueue {
    pub(super) fn new(cx: &mut App) -> Self {
        let (tx, mut rx) = mpsc::unbounded::<(ProjectSettingsUpdateEntry, Completion)>();
        let task = cx.spawn(async move |mut cx| {
            while let Some((entry, done)) = rx.next().await {
                if done.is_canceled() {
                    continue;
                }
                let result = Self::process_entry(entry, &done, &mut cx).await;
                if done.send(result).is_err() {
                    log::debug!("The settings window closed before receiving the write result");
                }
            }
        });
        Self { tx, _task: task }
    }

    pub(super) fn enqueue(
        cx: &App,
        entry: ProjectSettingsUpdateEntry,
    ) -> oneshot::Receiver<Result<()>> {
        let (done, receipt) = oneshot::channel();
        if let Err(error) = cx.global::<Self>().tx.unbounded_send((entry, done)) {
            let (_, done) = error.into_inner();
            if done
                .send(Err(anyhow!("Project settings queue closed")))
                .is_err()
            {
                log::debug!("Settings update cancelled");
            }
        }
        receipt
    }

    async fn process_entry(
        entry: ProjectSettingsUpdateEntry,
        done: &Completion,
        cx: &mut AsyncApp,
    ) -> Result<()> {
        let ProjectSettingsUpdateEntry { target, update } = entry;
        let store = cx.update(|cx| {
            let project = target.validate(cx)?;
            anyhow::Ok(project.read(cx).buffer_store().clone())
        })?;
        // Opening a missing file creates only a buffer. Do not create an empty
        // settings file before validating the draft and confirming ownership.
        let buffer = store
            .update(cx, |store, cx| store.open_buffer(target.path.clone(), cx))
            .await?;
        let disk = cx.update(|cx| {
            let owner = target.validate(cx)?;
            let project = owner.read(cx);
            if !project.is_local() {
                return Ok(None);
            }
            let path = project
                .absolute_path(&target.path, cx)
                .context("Missing project settings path")?;
            anyhow::Ok(Some((project.fs().clone(), path)))
        })?;
        let snapshot = if let Some((fs, path)) = disk {
            Some((
                path.clone(),
                fs::FileSnapshot::read(fs.as_ref(), &path).await?,
            ))
        } else {
            None
        };

        let transaction = buffer.update(cx, |buffer, cx| {
            let owner = target.validate(cx)?;
            if let Some((path, disk)) = &snapshot {
                ensure!(
                    owner.read(cx).absolute_path(&target.path, cx).as_ref() == Some(path)
                        && project::buffer_store::matches_disk_snapshot(buffer, disk),
                    SettingsDraftError::Conflict
                );
            }
            ensure!(!done.is_canceled(), "Settings update cancelled");
            let file = buffer.file().context("Settings file unavailable")?;
            ensure!(
                ProjectPath::from_file(file.as_ref(), cx) == target.path
                    && !buffer.read_only()
                    && !buffer.has_conflict()
                    && !buffer.has_unsaved_edits()
                    && !matches!(
                        file.disk_state(),
                        language::DiskState::Deleted | language::DiskState::Historic { .. }
                    ),
                SettingsDraftError::Conflict
            );
            let previous = buffer.text();
            let next = update(&previous, cx)?;
            if next == previous {
                return Ok(None);
            }
            buffer.finalize_last_transaction();
            buffer.start_transaction();
            buffer.edit([(0..buffer.len(), next)], None, cx);
            let transaction = buffer
                .end_transaction(cx)
                .context("Settings edit was rejected")?;
            buffer.finalize_last_transaction();
            anyhow::Ok(Some((transaction, buffer.version())))
        })?;
        let Some((transaction, version)) = transaction else {
            return Ok(());
        };
        let result = store
            .update(cx, |store, cx| match snapshot {
                Some((_, disk)) => store.save_buffer_if_unchanged(buffer.clone(), disk, cx),
                None => store.save_buffer(buffer.clone(), cx),
            })
            .await;
        if let Err(error) = result {
            buffer.update(cx, |buffer, cx| {
                // A concurrent edit belongs to its author. Never reload the
                // buffer or undo an unrelated transaction to recover our write.
                if buffer.version() == version && buffer.undo_transaction(transaction, cx) {
                    buffer.forget_transaction(transaction);
                }
            });
            return Err(error);
        }
        Ok(())
    }
}

#[derive(Clone)]
struct Pending {
    file: SettingsUiFile,
    target: Option<ProjectSettingsTarget>,
    draft: SettingsDraft,
}

#[derive(Clone, PartialEq)]
pub(super) struct ValidatedField {
    file: SettingsUiFile,
    language: Option<SharedString>,
    path: &'static str,
    title: &'static str,
}

struct InvalidInput {
    target: ValidatedField,
    text: String,
    message: &'static str,
}

impl ValidatedField {
    pub(super) fn new(file: SettingsUiFile, path: &'static str, title: &'static str) -> Self {
        Self {
            file,
            language: capture_language(),
            path,
            title,
        }
    }

    pub(super) fn text<'a>(&self, changes: &'a SettingsChanges) -> Option<&'a str> {
        changes
            .invalid
            .iter()
            .find(|input| input.target == *self)
            .map(|input| input.text.as_str())
    }

    pub(super) fn validate(
        &self,
        text: Option<String>,
        reason: Option<&'static str>,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        if let Some(settings) = window.root::<SettingsWindow>().flatten() {
            let target = self.clone();
            window.defer(cx, move |_, cx| {
                settings.update(cx, |view, cx| {
                    view.changes.invalid.retain(|input| input.target != target);
                    if let (Some(text), Some(message)) = (text, reason) {
                        view.changes.invalid.push(InvalidInput {
                            target,
                            text,
                            message,
                        });
                    }
                    cx.notify();
                })
            });
        }
        reason.is_none()
    }
}

#[derive(Default)]
pub(super) struct SettingsChanges {
    pending: Vec<Pending>,
    invalid: Vec<InvalidInput>,
    pub(super) saving: bool,
    failed: Option<(SettingsUiFile, &'static str)>,
    confirming_close: bool,
}

impl SettingsChanges {
    pub(super) fn dirty(&self) -> bool {
        !self.pending.is_empty() || !self.invalid.is_empty()
    }

    pub(super) fn modified(&self, file: &SettingsUiFile) -> bool {
        self.pending.iter().any(|entry| entry.file == *file)
            || self.invalid.iter().any(|input| input.target.file == *file)
    }

    fn save(&self, entry: &Pending, cx: &App) -> Option<oneshot::Receiver<Result<()>>> {
        match &entry.file {
            SettingsUiFile::User | SettingsUiFile::Layer(_) => {
                let drafts = self
                    .pending
                    .iter()
                    .filter(|pending| pending.file.to_settings() == SettingsFile::User)
                    .map(|pending| pending.draft.clone())
                    .collect();
                Some(SettingsStore::global(cx).apply_user_drafts(<dyn fs::Fs>::global(cx), drafts))
            }
            SettingsUiFile::Project(_) => {
                let target = entry
                    .target
                    .as_ref()
                    .filter(|target| target.validate(cx).is_ok())?;
                let draft = entry.draft.clone();
                Some(ProjectSettingsUpdateQueue::enqueue(
                    cx,
                    ProjectSettingsUpdateEntry {
                        target: target.clone(),
                        update: Box::new(move |text, _| draft.merge_text(text)),
                    },
                ))
            }
            SettingsUiFile::Server(_) => None,
        }
    }

    fn draft(&self, file: &SettingsUiFile) -> Option<&SettingsDraft> {
        self.pending
            .iter()
            .find(|entry| entry.file == *file)
            .map(|entry| &entry.draft)
    }

    pub(super) fn content<'a>(
        &'a self,
        file: &SettingsUiFile,
        cx: &'a App,
    ) -> Option<&'a SettingsContent> {
        self.draft(file)
            .map(SettingsDraft::content)
            .or_else(|| file.persisted(cx))
    }

    pub(super) fn value<'a, T: 'a>(
        &'a self,
        file: &SettingsUiFile,
        pick: fn(&'a SettingsContent) -> Option<T>,
        cx: &'a App,
    ) -> (SettingsFile, Option<T>) {
        let store = SettingsStore::global(cx);
        if let SettingsUiFile::Layer(layer) = file {
            if let Some(value) = self.content(file, cx).and_then(pick) {
                return (SettingsFile::User, Some(value));
            }
            if matches!(
                layer,
                UserSettingsLayer::Profile {
                    base: settings::ProfileBase::Default,
                    ..
                }
            ) {
                return (SettingsFile::Default, pick(store.raw_default_settings()));
            }
        }
        if !self.dirty() {
            return store.get_value_from_file(file.to_settings(), pick);
        }
        store.get_value_with_drafts(
            file.to_settings(),
            pick,
            self.pending
                .iter()
                .filter(|entry| !matches!(entry.file, SettingsUiFile::Layer(_)))
                .map(|entry| (entry.file.to_settings(), entry.draft.content())),
        )
    }
}

async fn save_failure(
    mut file: SettingsUiFile,
    receipt: Option<oneshot::Receiver<Result<()>>>,
) -> Option<(SettingsUiFile, &'static str)> {
    let Some(receipt) = receipt else {
        return Some((file, ui::t("The project is no longer available.")));
    };
    let reason = match receipt.await {
        Ok(Ok(())) => return None,
        Err(_) => ui::t("The settings update was interrupted. Try again."),
        Ok(Err(error)) => {
            if file.to_settings() == SettingsFile::User {
                file = error
                    .downcast_ref::<UserSettingsLayer>()
                    .cloned()
                    .map(SettingsUiFile::Layer)
                    .unwrap_or(SettingsUiFile::User);
            }
            if error.is::<fs::FileChanged>()
                || error.downcast_ref() == Some(&SettingsDraftError::Conflict)
            {
                ui::t("The file changed. Review the conflicting settings before retrying.")
            } else if error.is::<SettingsDraftError>() {
                ui::t("Fix the invalid settings file and try again.")
            } else {
                ui::t("Could not save settings. Check write access and try again.")
            }
        }
    };
    Some((file, reason))
}

impl SettingsWindow {
    pub(super) fn stage_field(
        &mut self,
        file: SettingsUiFile,
        field: Option<&str>,
        update: impl FnOnce(&mut SettingsContent, &App),
        cx: &mut Context<Self>,
    ) {
        // The light, dark, and mode rows are fields of one enum value.
        // Modifying just one of them needs the selected scope's effective
        // siblings, including any pending edit to the parent scope.
        let theme = matches!(
            field,
            Some("theme$" | "theme.mode" | "theme.light" | "theme.dark")
        )
        .then(|| {
            self.changes
                .value(&file, |content| content.theme.theme.as_ref(), cx)
                .1
                .cloned()
        })
        .flatten();
        let icons = matches!(
            field,
            Some("icon_theme$" | "icon_theme" | "icon_theme.light" | "icon_theme.dark")
        )
        .then(|| {
            self.changes
                .value(&file, |content| content.theme.icon_theme.as_ref(), cx)
                .1
                .cloned()
        })
        .flatten();
        // A child of a tagged value can be visible through inheritance before
        // the target layer owns a shell. Seed just the required program, never
        // the parent's arguments, title or environment.
        let inherited_shell = match field {
            Some(
                "terminal.shell"
                | "terminal.shell.program"
                | "terminal.shell.args"
                | "terminal.shell.title_override",
            ) if self
                .changes
                .content(&file, cx)
                .and_then(page_data::terminal_project)
                .is_none_or(|terminal| terminal.shell.is_none()) =>
            {
                match self
                    .changes
                    .value(
                        &file,
                        |content| page_data::terminal_project(content)?.shell.as_ref(),
                        cx,
                    )
                    .1
                {
                    Some(settings::Shell::Program(program)) => {
                        Some(settings::Shell::Program(program.clone()))
                    }
                    Some(settings::Shell::WithArguments { program, .. }) => {
                        Some(settings::Shell::WithArguments {
                            program: program.clone(),
                            args: Vec::new(),
                            title_override: None,
                        })
                    }
                    _ => None,
                }
            }
            _ => None,
        };
        self.stage(
            file,
            move |content, cx| {
                if let Some(theme) = theme {
                    content.theme.theme = Some(theme);
                }
                if let Some(icons) = icons {
                    content.theme.icon_theme = Some(icons);
                }
                if let Some(shell) = inherited_shell {
                    page_data::terminal_project_mut(content).shell = Some(shell);
                }
                update(content, cx);
            },
            cx,
        );
    }

    pub(super) fn stage(
        &mut self,
        file: SettingsUiFile,
        update: impl FnOnce(&mut SettingsContent, &App),
        cx: &mut Context<Self>,
    ) {
        if self.changes.saving {
            return;
        }
        let pending = &mut self.changes.pending;
        if let Some(entry) = pending.iter_mut().find(|entry| entry.file == file) {
            entry.draft.edit(|settings| update(settings, cx));
            if !entry.draft.is_modified() {
                pending.retain(|entry| entry.file != file);
            }
        } else {
            let target = match &file {
                SettingsUiFile::Project((id, directory)) => ProjectSettingsTarget::capture(
                    self.original_window.as_ref(),
                    *id,
                    directory,
                    cx,
                ),
                SettingsUiFile::User | SettingsUiFile::Layer(_) => None,
                SettingsUiFile::Server(_) => return,
            };
            let mut draft = if let SettingsUiFile::Layer(layer) = &file {
                SettingsDraft::for_layer(
                    layer.clone(),
                    SettingsStore::global(cx).raw_user_settings(),
                )
            } else {
                file.persisted(cx)
                    .map(SettingsDraft::new)
                    .unwrap_or_else(|| SettingsDraft::new(&SettingsContent::default()))
            };
            draft.edit(|settings| update(settings, cx));
            if draft.is_modified() {
                pending.push(Pending {
                    file: file.clone(),
                    target,
                    draft,
                });
            }
        }
        if self
            .changes
            .failed
            .as_ref()
            .is_some_and(|(failed, _)| failed == &file)
        {
            self.changes.failed = None;
        }
        cx.notify();
    }

    pub(super) fn apply_changes(
        &mut self,
        close: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.changes.saving || !self.changes.invalid.is_empty() {
            return;
        }
        if !self.changes.dirty() {
            if close {
                window.remove_window();
            }
            return;
        }
        self.changes.failed = None;
        self.changes.saving = true;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            loop {
                let next = this.update_in(cx, |this, window, cx| {
                    let Some(entry) = this.changes.pending.first() else {
                        this.changes.saving = false;
                        this.changes.failed = None;
                        cx.notify();
                        if close {
                            window.remove_window();
                        }
                        return None;
                    };
                    Some((entry.file.clone(), this.changes.save(entry, cx)))
                })?;
                let Some((file, receipt)) = next else { break };
                let saved_file = file.to_settings();
                let failure = save_failure(file, receipt).await;
                this.update_in(cx, |this, window, cx| {
                    if let Some((file, message)) = &failure {
                        this.changes.saving = false;
                        this.changes.failed = Some((file.clone(), message));
                        if let Some(index) =
                            this.files.iter().position(|(target, _)| target == file)
                        {
                            this.change_file(index, window, cx);
                        }
                    } else {
                        this.changes
                            .pending
                            .retain(|entry| entry.file.to_settings() != saved_file);
                    }
                    cx.notify();
                })?;
                if failure.is_some() {
                    break;
                }
            }
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }
}

pub(super) fn update_settings_file(
    file: SettingsUiFile,
    field: Option<&'static str>,
    window: &mut Window,
    cx: &mut App,
    update: impl 'static + Send + FnOnce(&mut SettingsContent, &App),
) -> Result<()> {
    telemetry::event!("Settings Change", setting = field, type = file.setting_type());
    if let Some(settings) = window.root::<SettingsWindow>().flatten() {
        ensure!(!file.is_server(), "Unsupported settings scope");
        // Picker callbacks can run inside the window owner’s own update.
        window.defer(cx, move |_, cx| {
            settings.update(cx, |settings, cx| {
                settings.stage_field(file, field, update, cx)
            });
        });
        Ok(())
    } else {
        // Standalone device testers share these controls, but have no Apply button.
        ensure!(
            file == SettingsUiFile::User,
            "Missing project settings owner"
        );
        let receipt = SettingsStore::global(cx)
            .update_settings_file_with_completion(<dyn fs::Fs>::global(cx), update);
        window
            .spawn(cx, async move |cx| {
                if !matches!(receipt.await, Ok(Ok(()))) {
                    cx.update(|window, cx| {
                        drop(window.prompt(
                            gpui::PromptLevel::Warning,
                            ui::t("Could not save settings"),
                            None,
                            &[ui::t("OK")],
                            cx,
                        ));
                    })?;
                }
                anyhow::Ok(())
            })
            .detach_and_log_err(cx);
        Ok(())
    }
}

impl SettingsWindow {
    pub(super) fn confirm_close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.changes.saving || self.changes.confirming_close {
            return false;
        }
        if !self.changes.dirty() {
            return true;
        }
        self.changes.confirming_close = true;
        let answer = window.prompt(
            gpui::PromptLevel::Warning,
            ui::t("Apply settings before closing?"),
            Some(ui::t(
                "Discarding removes all unapplied changes in this window.",
            )),
            &[
                gpui::PromptButton::new(ui::t("Apply")),
                gpui::PromptButton::cancel(ui::t("Cancel")),
                gpui::PromptButton::new(ui::t("Discard Changes")),
            ],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            let response = answer.await;
            this.update_in(cx, |this, window, cx| {
                this.changes.confirming_close = false;
                match response {
                    Ok(0) => this.apply_changes(true, window, cx),
                    Ok(2) => window.remove_window(),
                    _ => cx.notify(),
                }
            })
        })
        .detach_and_log_err(cx);
        false
    }

    pub(super) fn submit(&mut self, close: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.changes.saving || self.changes.confirming_close {
            return;
        }
        // Drain pending field and focus callbacks before deciding whether OK
        // can close the window.
        self.focus_handle.focus(window, cx);
        let settings = cx.weak_entity();
        window.defer(cx, move |window, cx| {
            window.defer(cx, move |window, cx| {
                settings
                    .update(cx, |settings, cx| settings.apply_changes(close, window, cx))
                    .log_err();
            });
        });
    }

    pub(super) fn revert_scope(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.changes.saving {
            return;
        }
        self.focus_handle.focus(window, cx);
        let file = self.current_file.clone();
        let settings = cx.weak_entity();
        window.defer(cx, move |window, cx| {
            window.defer(cx, move |window, cx| {
                settings
                    .update(cx, |this, cx| {
                        // Reset belongs to the selected layer. Only a successful
                        // write can clear all other drafts sharing its file.
                        this.changes.pending.retain(|entry| entry.file != file);
                        this.changes
                            .invalid
                            .retain(|input| input.target.file != file);
                        if this
                            .changes
                            .failed
                            .as_ref()
                            .is_some_and(|(failed, _)| *failed == file)
                        {
                            this.changes.failed = None;
                        }
                        this.fetch_files(window, cx);
                        this.reset_list_state();
                        cx.notify();
                    })
                    .log_err();
            });
        });
    }

    pub(super) fn render_changes(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let saving = self.changes.saving;
        let dirty = self.changes.dirty();
        let invalid = self.changes.invalid.last();
        let retry = self.changes.failed.is_some() && invalid.is_none();
        let failure = if let Some(input) = invalid {
            let scope = self
                .display_name(&input.target.file)
                .unwrap_or_else(|| ui::t("Project").to_owned());
            let language = input
                .target
                .language
                .as_deref()
                .map(|name| format!(" · {name}"))
                .unwrap_or_default();
            Some(format!(
                "{scope}{language} · {} · {}",
                input.target.title, input.message
            ))
        } else {
            self.changes.failed.as_ref().map(|(file, reason)| {
                let scope = self
                    .display_name(file)
                    .unwrap_or_else(|| ui::t("Project").to_owned());
                format!("{scope} · {reason}")
            })
        };
        let colors = cx.theme().colors();
        let border = colors.border_variant;
        let background = colors.panel_background;
        let focused = self.focus_handle.clone();
        let cancel = Button::new("settings-cancel", ui::t("Cancel"))
            .style(ButtonStyle::Outlined)
            .width(px(78.))
            .tab_index(0_isize)
            .disabled(saving)
            .on_click(cx.listener(|this, _, window, _| {
                if !this.changes.saving {
                    window.remove_window();
                }
            }));
        let apply = Button::new(
            "settings-apply",
            if retry {
                ui::t("Retry")
            } else {
                ui::t("Apply")
            },
        )
        .style(ButtonStyle::Outlined)
        .width(px(78.))
        .tab_index(0_isize)
        .disabled(saving || !dirty || invalid.is_some())
        .tooltip(Tooltip::for_action_title_in(
            ui::t("Apply changes"),
            &ApplySettings,
            &focused,
        ))
        .on_click(cx.listener(|this, _, window, cx| this.submit(false, window, cx)));
        let ok = Button::new("settings-ok", ui::t("OK"))
            .style(ButtonStyle::Tinted(ui::TintColor::Accent))
            .width(px(78.))
            .disabled(saving || invalid.is_some())
            .tab_index(0_isize)
            .tooltip(Tooltip::for_action_title_in(
                ui::t("Apply changes and close"),
                &AcceptSettings,
                &focused,
            ))
            .on_click(cx.listener(|this, _, window, cx| this.submit(true, window, cx)));
        v_flex()
            .id("settings-controls")
            .flex_none()
            .w_full()
            .border_t_1()
            .border_color(border)
            .bg(background)
            .when_some(failure, |controls, message| {
                controls.child(
                    h_flex()
                        .id("settings-save-error")
                        .role(Role::Alert)
                        .aria_label(message.clone())
                        .px_4()
                        .pt_2()
                        .gap_2()
                        .w_full()
                        .child(
                            Icon::new(IconName::Warning)
                                .size(IconSize::Small)
                                .color(Color::Error),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_ui_sm(cx)
                                .text_color(cx.theme().colors().text)
                                .child(message),
                        )
                        .when_some(invalid, |row, issue| {
                            let target = issue.target.clone();
                            row.child(
                                div()
                                    .debug_selector(|| "locate-invalid-setting".to_owned())
                                    .flex_none()
                                    .child(
                                        Button::new("locate-invalid-setting", ui::t("Locate"))
                                            .tab_index(0_isize)
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                if let Some(index) = this
                                                    .files
                                                    .iter()
                                                    .position(|(file, _)| *file == target.file)
                                                {
                                                    this.change_file(index, window, cx);
                                                    let path = setting_path(
                                                        target.path,
                                                        target.language.as_deref(),
                                                    );
                                                    open_settings_path(&path, this, window, cx);
                                                }
                                            })),
                                    ),
                            )
                        }),
                )
            })
            .child(
                h_flex()
                    .w_full()
                    .py_2()
                    .px_4()
                    .gap_2()
                    .tab_group()
                    .tab_index(CONTENT_GROUP_TAB_INDEX + 1)
                    .child(
                        h_flex()
                            .min_w_0()
                            .flex_1()
                            .gap_2()
                            .when(
                                self.changes.modified(&self.current_file) && !saving,
                                |controls| {
                                    controls.child(
                                        Button::new("settings-revert-scope", ui::t("Reset"))
                                            .start_icon(
                                                Icon::new(IconName::Undo).size(IconSize::Small),
                                            )
                                            .tooltip(Tooltip::text(ui::t(
                                                "Discard unapplied changes in this scope",
                                            )))
                                            .tab_index(0_isize)
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.revert_scope(window, cx)
                                            })),
                                    )
                                },
                            )
                            .when(dirty || saving, |controls| {
                                controls.child(
                                    div().min_w_0().truncate().child(
                                        Label::new(if saving {
                                            ui::t("Saving…")
                                        } else {
                                            ui::t("Unsaved changes")
                                        })
                                        .color(Color::Muted)
                                        .size(LabelSize::Small)
                                        .truncate(),
                                    ),
                                )
                            }),
                    )
                    .children(if cfg!(target_os = "macos") {
                        [cancel, apply, ok]
                    } else {
                        [ok, cancel, apply]
                    }),
            )
    }
}
