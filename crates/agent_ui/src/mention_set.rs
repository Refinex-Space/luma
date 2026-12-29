use crate::diagnostics::{DiagnosticsOptions, codeblock_fence_for_path, collect_diagnostics};
use acp_thread::{MentionUri, selection_name};
use agent_client_protocol::v2::schema as acp;
use anyhow::{Context as _, Result, anyhow, ensure};
use collections::{HashMap, HashSet};
use editor::{
    Anchor, Editor, EditorSnapshot, FoldPlaceholder, ToOffset,
    display_map::{Crease, CreaseId, CreaseMetadata, FoldId},
    scroll::Autoscroll,
};
use fs::Fs;
use futures::{AsyncReadExt as _, FutureExt as _, future::Shared};
use gpui::{
    AppContext, Context, Empty, Entity, EntityId, Image, ImageFormat, Img, SharedString,
    StyledImage, Task, WeakEntity,
};
use http_client::{AsyncBody, HttpClientWithUrl};
use ide_ai::{ThreadStore, outline};
use language::Buffer;
use language_model::{LanguageModelImage, LanguageModelImageExt};
use multi_buffer::MultiBufferRow;
use postage::stream::Stream as _;
use project::{Project, ProjectItem, ProjectPath, Worktree};
use rope::Point;
use std::{
    cell::RefCell,
    ffi::OsStr,
    fmt::Write,
    ops::{Range, RangeInclusive},
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
};
use text::OffsetRangeExt;
use ui::{Disclosure, Toggleable, Tooltip, prelude::*, utils::replace_control_characters};
use util::{ResultExt, debug_panic, rel_path::RelPath};
use workspace::{Workspace, notifications::NotifyResultExt as _};

use crate::{
    completion_provider::SymbolMatch,
    message_editor::{
        MessageEditor,
        context::{
            check_excerpt, check_git_diff, check_mention, check_symbol_origin, check_text,
            checked_path, permitted_entry, reselect_symbol, symbol_origin, trusted_folder,
            unavailable,
        },
    },
    ui::MentionCrease,
};

pub type MentionTask = Shared<Task<Result<Mention, String>>>;

#[derive(Debug, Clone, Eq, PartialEq)]
pub enum Mention {
    Text {
        content: String,
        tracked_buffers: Vec<Entity<Buffer>>,
        symbol_origin: Option<String>,
    },
    Image(MentionImage),
    Link,
}

impl Mention {
    pub(super) fn check_symbol_source(
        &self,
        project: &Entity<Project>,
        uri: &MentionUri,
        cx: &App,
    ) -> Result<()> {
        match self {
            Self::Text {
                content,
                symbol_origin,
                ..
            } => check_symbol_origin(project, uri, content, symbol_origin.as_deref(), cx),
            _ if matches!(uri, MentionUri::Symbol { .. }) => Err(anyhow!(reselect_symbol())),
            _ => Ok(()),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MentionImage {
    pub data: SharedString,
    pub mime_type: acp::MediaType,
}

pub(super) fn unsupported_image_message() -> String {
    ui::t("This model does not support images. Choose a model that supports images.").to_string()
}

pub(super) fn unreadable_image_message() -> String {
    ui::t("Could not attach this image. Choose a readable image in a supported format.").to_string()
}

fn pasted_rows(lines: &RangeInclusive<u32>, end: Point) -> Range<Point> {
    Point::new(*lines.start(), 0).min(end)..Point::new(lines.end().saturating_add(1), 0).min(end)
}

pub struct MentionSet {
    project: WeakEntity<Project>,
    thread_store: Option<Entity<ThreadStore>>,
    mentions: HashMap<CreaseId, (MentionUri, MentionTask)>,
    versions: HashMap<CreaseId, SharedString>,
    crease_entities: HashMap<CreaseId, Entity<LoadingContext>>,
}

impl MentionSet {
    pub fn new(project: WeakEntity<Project>, thread_store: Option<Entity<ThreadStore>>) -> Self {
        Self {
            project,
            thread_store,
            mentions: HashMap::default(),
            versions: HashMap::default(),
            crease_entities: HashMap::default(),
        }
    }

    pub fn contents(
        &self,
        full_mention_content: bool,
        cx: &mut App,
    ) -> Task<Result<HashMap<CreaseId, (MentionUri, Mention)>>> {
        let Some(project) = self.project.upgrade() else {
            return Task::ready(Err(anyhow!("Project not found")));
        };
        let mentions = self.mentions.clone();
        cx.spawn(async move |cx| {
            let mut contents = HashMap::default();
            for (crease_id, (mention_uri, task)) in mentions {
                cx.update(|cx| check_mention(&project, &mention_uri, cx))?;
                let content = if full_mention_content
                    && let MentionUri::Directory { abs_path } = &mention_uri
                {
                    cx.update(|cx| full_mention_for_directory(&project, abs_path, cx))
                        .await?
                } else {
                    task.await.map_err(|e| anyhow!("{e}"))?
                };
                cx.update(|cx| {
                    check_mention(&project, &mention_uri, cx)?;
                    content.check_symbol_source(&project, &mention_uri, cx)
                })?;
                if let MentionUri::GitDiff { .. } = &mention_uri {
                    let Mention::Text { content, .. } = &content else {
                        return Err(anyhow!(unavailable()));
                    };
                    cx.update(|cx| check_git_diff(&project, content, cx))?;
                }
                if let Mention::Text { content, .. } = &content {
                    check_text(content)?;
                }

                if matches!(mention_uri, MentionUri::PastedImage { .. })
                    && !matches!(content, Mention::Image(_))
                {
                    return Err(anyhow!(unreadable_image_message()));
                }
                contents.insert(crease_id, (mention_uri, content));
            }
            Ok(contents)
        })
    }

    pub fn remove_invalid(&mut self, snapshot: &EditorSnapshot) {
        for (crease_id, crease) in snapshot.crease_snapshot.creases() {
            if !crease.range().start.is_valid(snapshot.buffer_snapshot()) {
                self.mentions.remove(&crease_id);
                self.versions.remove(&crease_id);
                self.crease_entities.remove(&crease_id);
            }
        }
    }

    pub(super) fn attachment(&self, id: CreaseId, cx: &App) -> Option<&Entity<LoadingContext>> {
        self.crease_entities
            .get(&id)
            .filter(|entity| entity.read(cx).is_attachment())
    }

    pub fn insert_mention(
        &mut self,
        crease_id: CreaseId,
        uri: MentionUri,
        task: MentionTask,
        crease_entity: Option<Entity<LoadingContext>>,
        cx: &mut Context<Self>,
    ) {
        self.mentions.insert(crease_id, (uri, task.clone()));
        if let Some(Ok(mention)) = task.clone().now_or_never() {
            self.remember_version(crease_id, &mention, cx);
        } else {
            cx.spawn(async move |this, cx| {
                let result = task.await;
                this.update(cx, |this, cx| {
                    if this.mentions.contains_key(&crease_id) {
                        if let Ok(mention) = result {
                            this.remember_version(crease_id, &mention, cx);
                        }
                        cx.notify();
                    }
                })
                .ok();
            })
            .detach();
        }
        if let Some(entity) = crease_entity {
            self.crease_entities.insert(crease_id, entity);
        }
        self.recompute_disambiguation(cx);
        cx.notify();
    }

    fn remember_version(&mut self, id: CreaseId, mention: &Mention, cx: &App) {
        let Mention::Text {
            content,
            tracked_buffers,
            ..
        } = mention
        else {
            return;
        };
        let [buffer] = tracked_buffers.as_slice() else {
            return;
        };
        let buffer = buffer.read(cx);
        let version: u64 = buffer
            .version()
            .iter()
            .map(|stamp| u64::from(stamp.value))
            .sum();
        let state = if buffer.is_dirty() {
            ui::t("Unsaved")
        } else {
            ui::t("Saved")
        };
        let mut detail = format!("{state} v{version}");
        if matches!(self.mentions.get(&id), Some((MentionUri::File { .. }, _)))
            && content.len() < buffer.len()
        {
            detail.push_str(" · ");
            detail.push_str(ui::t("Truncated"));
        }
        self.versions.insert(id, detail.into());
    }

    pub(super) fn preview(
        &self,
        id: CreaseId,
    ) -> Option<(
        &MentionUri,
        Option<&Result<Mention, String>>,
        Option<&SharedString>,
    )> {
        self.mentions
            .get(&id)
            .map(|(uri, task)| (uri, task.peek(), self.versions.get(&id)))
    }

    /// Creates the appropriate confirmation task for a mention based on its URI type.
    /// This is used when pasting mention links to properly load their content.
    pub fn confirm_mention_for_uri(
        &mut self,
        mention_uri: MentionUri,
        supports_images: bool,
        http_client: Arc<HttpClientWithUrl>,
        cx: &mut Context<Self>,
    ) -> Task<Result<Mention>> {
        let Some(project) = self.project.upgrade() else {
            return Task::ready(Err(anyhow!(unavailable())));
        };
        if let Err(error) = check_mention(&project, &mention_uri, cx) {
            return Task::ready(Err(error));
        }
        match mention_uri {
            MentionUri::Fetch { url } => self.confirm_mention_for_fetch(url, http_client, cx),
            MentionUri::Directory { .. } => Task::ready(Ok(Mention::Link)),
            MentionUri::Thread { id, .. } => self.confirm_mention_for_thread(id, cx),
            MentionUri::File { abs_path } => {
                self.confirm_mention_for_file(abs_path, supports_images, cx)
            }
            MentionUri::Symbol { .. } => self.confirm_symbol(project, None, mention_uri, cx),
            MentionUri::Skill {
                source,
                skill_file_path,
                ..
            } => self.confirm_mention_for_skill(source, skill_file_path, cx),
            MentionUri::Diagnostics {
                include_errors,
                include_warnings,
            } => self.confirm_mention_for_diagnostics(include_errors, include_warnings, cx),
            MentionUri::GitDiff { base_ref } => {
                self.confirm_mention_for_git_diff(base_ref.into(), cx)
            }
            MentionUri::Selection {
                abs_path: Some(abs_path),
                line_range,
                ..
            } => self.confirm_pasted_selection(abs_path, line_range, cx),
            MentionUri::Selection { abs_path: None, .. } => Task::ready(Err(anyhow!(
                "Untitled buffer selection mentions are not supported for paste"
            ))),
            MentionUri::PastedImage { .. }
            | MentionUri::TerminalSelection { .. }
            | MentionUri::MergeConflict { .. }
            | MentionUri::Rule { .. } => {
                Task::ready(Err(anyhow!("Unsupported mention URI type for paste")))
            }
        }
    }

    pub fn remove_mention(&mut self, crease_id: &CreaseId, cx: &mut App) {
        self.mentions.remove(crease_id);
        self.versions.remove(crease_id);
        self.crease_entities.remove(crease_id);
        self.recompute_disambiguation(cx);
    }

    pub(super) fn has_thread_store(&self) -> bool {
        self.thread_store.is_some()
    }

    pub fn is_empty(&self) -> bool {
        self.mentions.is_empty()
    }

    pub(super) fn crease_ids(&self) -> Vec<CreaseId> {
        let mut ids = self.mentions.keys().copied().collect::<Vec<_>>();
        ids.sort_unstable();
        ids
    }

    pub fn mentions(&self) -> HashSet<MentionUri> {
        self.mentions.values().map(|(uri, _)| uri.clone()).collect()
    }

    pub fn mention_uri_for_crease(&self, crease_id: &CreaseId) -> Option<MentionUri> {
        self.mentions.get(crease_id).map(|(uri, _)| uri.clone())
    }

    /// Returns the resolved mention for a crease, if any.
    pub fn resolved_mention_for_crease(
        &self,
        crease_id: &CreaseId,
    ) -> Option<(MentionUri, Option<Mention>)> {
        let (uri, task) = self.mentions.get(crease_id)?;
        let mention = task.clone().now_or_never().and_then(|result| result.ok());
        Some((uri.clone(), mention))
    }

    pub fn clear(&mut self) -> Vec<CreaseId> {
        self.crease_entities.clear();
        self.versions.clear();
        self.mentions.drain().map(|(id, _)| id).collect()
    }

    fn recompute_disambiguation(&self, cx: &mut App) {
        let labels =
            compute_disambiguated_labels(self.mentions.iter().map(|(id, (uri, _))| (*id, uri)));

        for (crease_id, new_label) in labels {
            if let Some(entity) = self.crease_entities.get(&crease_id) {
                entity.update(cx, |loading_ctx, cx| {
                    if loading_ctx.label != new_label {
                        loading_ctx.label = new_label;
                        cx.notify();
                    }
                });
            }
        }
    }

    pub fn confirm_mention_completion(
        &mut self,
        crease_text: SharedString,
        start: text::Anchor,
        content_len: usize,
        mention_uri: MentionUri,
        selected_symbol: Option<(SymbolMatch, String)>,
        supports_images: bool,
        editor: Entity<Editor>,
        workspace: &Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        let Some(project) = self.project.upgrade() else {
            return Task::ready(());
        };

        let snapshot = editor.update(cx, |editor, cx| editor.snapshot(window, cx));
        let Some(start_anchor) = snapshot.buffer_snapshot().anchor_in_excerpt(start) else {
            return Task::ready(());
        };
        let draft = snapshot.buffer_snapshot();
        let offset = start_anchor.to_offset(draft);
        let end = offset + content_len + 1usize;
        if end > draft.len()
            || !start_anchor.is_valid(draft)
            || draft.clip_offset(end, text::Bias::Left) != end
        {
            return Task::ready(());
        }
        let draft_version = draft.edit_count();
        let end_anchor = draft.anchor_before(end);
        let generated = draft.text_for_range(offset..end).collect::<String>();
        let (selection, original) = match selected_symbol {
            Some((selection, original)) => {
                if generated != format!("{} ", mention_uri.as_link()) {
                    return Task::ready(());
                }
                (Some(selection), original)
            }
            None => (None, String::new()),
        };

        let validation = if selection.as_ref().is_some_and(|selection| {
            !selection.is_current(project.read(cx), cx)
                || !selection.matches_uri(&mention_uri, project.read(cx), cx)
        }) {
            Err(anyhow!(reselect_symbol()))
        } else {
            check_mention(&project, &mention_uri, cx)
        };
        let crease = if validation.is_ok()
            && supports_images
            && let MentionUri::File { abs_path } = &mention_uri
            && is_raster_image_path(abs_path)
        {
            let Some(project_path) = project
                .read(cx)
                .project_path_for_absolute_path(&abs_path, cx)
            else {
                log::error!("project path not found for image mention {abs_path:?}");
                return Task::ready(());
            };
            let image_task = project.update(cx, |project, cx| project.open_image(project_path, cx));
            let image = cx
                .spawn(async move |_, cx| {
                    let image = image_task.await.map_err(|e| e.to_string())?;
                    let image = image.update(cx, |image, _| image.image.clone());
                    Ok(image)
                })
                .shared();
            insert_crease_for_mention(
                start,
                content_len,
                mention_uri.name().into(),
                IconName::Image.path().into(),
                mention_uri.tooltip_text(),
                Some(mention_uri.clone()),
                Some(workspace.downgrade()),
                Some(image),
                editor.clone(),
                window,
                cx,
            )
        } else {
            insert_crease_for_mention(
                start,
                content_len,
                crease_text,
                mention_uri.icon_path(cx),
                mention_uri.tooltip_text(),
                Some(mention_uri.clone()),
                Some(workspace.downgrade()),
                None,
                editor.clone(),
                window,
                cx,
            )
        };
        let Some((crease_id, tx, crease_entity)) = crease else {
            return Task::ready(());
        };

        let task = match mention_uri.clone() {
            _ if validation.is_err() => Task::ready(validation.map(|()| Mention::Link)),
            MentionUri::Fetch { url } => {
                self.confirm_mention_for_fetch(url, workspace.read(cx).client().http_client(), cx)
            }
            MentionUri::Directory { .. } => Task::ready(Ok(Mention::Link)),
            MentionUri::Thread { id, .. } => self.confirm_mention_for_thread(id, cx),
            MentionUri::File { abs_path } => {
                self.confirm_mention_for_file(abs_path, supports_images, cx)
            }
            MentionUri::Symbol { .. } => match selection {
                Some(selection) => {
                    self.confirm_symbol(project, Some(selection), mention_uri.clone(), cx)
                }
                None => Task::ready(Err(anyhow!(reselect_symbol()))),
            },
            MentionUri::Skill {
                source,
                skill_file_path,
                ..
            } => self.confirm_mention_for_skill(source, skill_file_path, cx),
            MentionUri::Diagnostics {
                include_errors,
                include_warnings,
            } => self.confirm_mention_for_diagnostics(include_errors, include_warnings, cx),
            MentionUri::PastedImage { .. } => {
                debug_panic!("pasted image URI should not be included in completions");
                Task::ready(Err(anyhow!(
                    "pasted imaged URI should not be included in completions"
                )))
            }
            MentionUri::Selection { .. } => {
                debug_panic!("unexpected selection URI");
                Task::ready(Err(anyhow!("unexpected selection URI")))
            }
            MentionUri::TerminalSelection { .. } => {
                debug_panic!("unexpected terminal URI");
                Task::ready(Err(anyhow!("unexpected terminal URI")))
            }
            MentionUri::GitDiff { base_ref } => {
                self.confirm_mention_for_git_diff(base_ref.into(), cx)
            }
            MentionUri::MergeConflict { .. } => {
                debug_panic!("unexpected merge conflict URI");
                Task::ready(Err(anyhow!("unexpected merge conflict URI")))
            }
            MentionUri::Rule { .. } => {
                debug_panic!("unexpected rule URI");
                Task::ready(Err(anyhow!("unexpected rule URI")))
            }
        };
        let task = cx
            .spawn(async move |_, _| task.await.map_err(|e| e.to_string()))
            .shared();
        self.insert_mention(crease_id, mention_uri, task.clone(), crease_entity, cx);

        // Notify the user if we failed to load the mentioned context
        let workspace = workspace.downgrade();
        cx.spawn(async move |this, mut cx| {
            let result = task.await.notify_workspace_async_err(workspace, &mut cx);
            drop(tx);
            if result.is_none() {
                this.update(cx, |this, cx| {
                    if !this.mentions.contains_key(&crease_id) {
                        return;
                    }
                    // Anchors alone can outlive undo or replacement of the whole
                    // draft. Never roll a failed completion back over later input.
                    let draft = editor.read(cx).buffer().read(cx).snapshot(cx);
                    if draft.edit_count() != draft_version
                        || !start_anchor.is_valid(&draft)
                        || !end_anchor.is_valid(&draft)
                        || start_anchor.to_offset(&draft) != offset
                        || end_anchor.to_offset(&draft) != end
                        || draft.text_for_range(offset..end).collect::<String>() != generated
                        || editor.read(cx).read_only(cx)
                    {
                        return;
                    }
                    this.remove_mention(&crease_id, cx);
                    editor.update(cx, |editor, cx| {
                        editor.remove_creases([crease_id], cx);
                        editor.edit([(start_anchor..end_anchor, original.as_str())], cx);
                    });
                    cx.notify();
                })
                .ok();
            }
        })
    }

    pub fn confirm_mention_for_file(
        &self,
        abs_path: PathBuf,
        supports_images: bool,
        cx: &mut Context<Self>,
    ) -> Task<Result<Mention>> {
        let Some(project) = self.project.upgrade() else {
            return Task::ready(Err(anyhow!("project not found")));
        };

        let project_path = match checked_path(&project, &abs_path, cx) {
            Ok(path) => path,
            Err(error) => return Task::ready(Err(error)),
        };

        if is_raster_image_path(&abs_path) {
            if !supports_images {
                return Task::ready(Err(anyhow!(unsupported_image_message())));
            }
            let task = project.update(cx, |project, cx| project.open_image(project_path, cx));
            return cx.spawn(async move |_, cx| {
                let image = task.await?;
                let image = image.update(cx, |image, _| image.image.clone());
                let image = cx
                    .update(|cx| LanguageModelImage::from_image(image, cx))
                    .await;
                if let Some(image) = image {
                    Ok(Mention::Image(MentionImage {
                        data: image.source,
                        mime_type: LanguageModelImage::FORMAT.mime_type().into(),
                    }))
                } else {
                    Err(anyhow!(unreadable_image_message()))
                }
            });
        }

        let buffer = project.update(cx, |project, cx| project.open_buffer(project_path, cx));
        cx.spawn(async move |_, cx| {
            let buffer = buffer.await.map_err(|_| anyhow!(unavailable()))?;
            let buffer_content = outline::get_buffer_content_or_outline(
                buffer.clone(),
                Some(&abs_path.to_string_lossy()),
                &cx,
            )
            .await?;
            check_text(&buffer_content.text)?;

            Ok(Mention::Text {
                content: buffer_content.text,
                tracked_buffers: vec![buffer],
                symbol_origin: None,
            })
        })
    }

    fn confirm_mention_for_fetch(
        &self,
        url: url::Url,
        http_client: Arc<HttpClientWithUrl>,
        cx: &mut Context<Self>,
    ) -> Task<Result<Mention>> {
        cx.background_executor().spawn(async move {
            let content = fetch_url_content(http_client, url.to_string()).await?;
            Ok(Mention::Text {
                content,
                tracked_buffers: Vec::new(),
                symbol_origin: None,
            })
        })
    }

    fn confirm_symbol(
        &self,
        project: Entity<Project>,
        selection: Option<SymbolMatch>,
        uri: MentionUri,
        cx: &mut Context<Self>,
    ) -> Task<Result<Mention>> {
        let MentionUri::Symbol {
            abs_path,
            line_range,
            ..
        } = &uri
        else {
            return Task::ready(Err(anyhow!(reselect_symbol())));
        };
        let Some(path) = project
            .read(cx)
            .project_path_for_absolute_path(abs_path, cx)
        else {
            return Task::ready(Err(anyhow!(reselect_symbol())));
        };
        let line_range = line_range.clone();
        let identity = match symbol_origin(&project, &uri, "", cx) {
            Ok(identity) => identity,
            Err(error) => return Task::ready(Err(error)),
        };
        let buffer = project.update(cx, |project, cx| project.open_buffer(path.clone(), cx));
        cx.spawn(async move |_, cx| {
            let buffer = buffer.await.map_err(|_| anyhow!(reselect_symbol()))?;
            let check_source = |cx: &App| -> Result<()> {
                let owner = project.read(cx);
                ensure!(
                    selection.as_ref().is_none_or(|selection| {
                        selection.path() == &path
                            && selection.is_current(owner, cx)
                            && selection.matches_uri(&uri, owner, cx)
                    }) && owner.get_open_buffer(&path, cx).as_ref() == Some(&buffer)
                        && buffer.read(cx).file().is_some_and(|file| {
                            !file.is_private()
                                && !file.disk_state().is_deleted()
                                && ProjectPath::from_file(file.as_ref(), cx) == path
                        }),
                    reselect_symbol()
                );
                check_symbol_origin(&project, &uri, "", Some(&identity), cx)
            };
            let snapshot = cx.update(|cx| {
                check_source(cx)?;
                anyhow::Ok(buffer.read(cx).snapshot())
            })?;
            let version = snapshot.version().clone();
            let content = cx
                .background_spawn({
                    let selection = selection.clone();
                    async move {
                        let content = if let Some(selection) = selection {
                            let range = selection
                                .excerpt_range(&snapshot)
                                .map_err(|_| anyhow!(reselect_symbol()))?;
                            check_excerpt(&snapshot, range)?
                        } else {
                            // A pasted URI specifies whole lines even when its
                            // label is not an indexed declaration.
                            let rows = pasted_rows(&line_range, snapshot.max_point());
                            snapshot.text_for_range(rows).collect::<String>()
                        };
                        check_text(&content)?;
                        anyhow::Ok(content)
                    }
                })
                .await?;
            let origin = cx.update(|cx| {
                check_source(cx)?;
                ensure!(buffer.read(cx).version() == version, reselect_symbol());
                symbol_origin(&project, &uri, &content, cx)
            })?;
            Ok(Mention::Text {
                content,
                tracked_buffers: vec![buffer],
                symbol_origin: Some(origin),
            })
        })
    }

    fn confirm_pasted_selection(
        &self,
        abs_path: PathBuf,
        line_range: RangeInclusive<u32>,
        cx: &mut Context<Self>,
    ) -> Task<Result<Mention>> {
        let Some(project) = self.project.upgrade() else {
            return Task::ready(Err(anyhow!("project not found")));
        };
        let project_path = match checked_path(&project, &abs_path, cx) {
            Ok(path) => path,
            Err(error) => return Task::ready(Err(error)),
        };
        let buffer = project.update(cx, |project, cx| project.open_buffer(project_path, cx));
        cx.spawn(async move |_, cx| {
            let buffer = buffer.await?;
            let mention = buffer.update(cx, |buffer, cx| {
                let content = buffer
                    .text_for_range(pasted_rows(&line_range, buffer.max_point()))
                    .collect();
                Mention::Text {
                    content,
                    tracked_buffers: vec![cx.entity()],
                    symbol_origin: None,
                }
            });
            Ok(mention)
        })
    }

    fn confirm_mention_for_skill(
        &self,
        source: String,
        skill_file_path: PathBuf,
        cx: &mut Context<Self>,
    ) -> Task<Result<Mention>> {
        // Built-in skills have synthetic paths that don't exist on disk;
        // serve their content directly from the compiled-in data.
        if let Some(content) = agent_skills::builtin_skill_content(&skill_file_path) {
            return Task::ready(Ok(Mention::Text {
                content: content.to_string(),
                tracked_buffers: Vec::new(),
                symbol_origin: None,
            }));
        }
        // Project skills may be on a remote machine, so read them through the project.
        // So are global skills in remote projects. Otherwise global skills are local,
        // even if a worktree contains their path.
        if let Some(project) = self.project.upgrade()
            && let Some(buffer) = project.update(cx, |project, cx| {
                if source == agent_skills::SkillSource::Global.display_label()
                    && ide_ai::global_skills_are_remote(project)
                {
                    return Some(project.open_local_buffer(&skill_file_path, cx));
                }
                let project_path = project_path_for_skill(project, &source, &skill_file_path, cx)?;
                Some(project.open_buffer(project_path, cx))
            })
        {
            return cx.spawn(async move |_, cx| {
                let buffer = buffer.await?;
                let content = buffer.update(cx, |buffer, _cx| buffer.text());
                Ok(Mention::Text {
                    content,
                    tracked_buffers: Vec::new(),
                    symbol_origin: None,
                })
            });
        }
        let fs = <dyn Fs>::global(cx);
        cx.background_spawn(async move {
            let content = fs.load(&skill_file_path).await.map_err(|e| {
                anyhow!(
                    "Failed to read skill file {}: {}",
                    skill_file_path.display(),
                    e
                )
            })?;
            Ok(Mention::Text {
                content,
                tracked_buffers: Vec::new(),
                symbol_origin: None,
            })
        })
    }

    pub fn confirm_mention_for_selection(
        &mut self,
        source_range: Range<text::Anchor>,
        selections: Vec<(Entity<Buffer>, Range<text::Anchor>, Range<usize>)>,
        editor: Entity<Editor>,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(project) = self.project.upgrade() else {
            return;
        };

        let snapshot = editor.read(cx).buffer().read(cx).snapshot(cx);
        let Some(start) = snapshot.anchor_in_excerpt(source_range.start) else {
            return;
        };

        let offset = start.to_offset(&snapshot);

        for (buffer, selection_range, range_to_fold) in selections {
            let range = snapshot.anchor_after(offset + range_to_fold.start)
                ..snapshot.anchor_after(offset + range_to_fold.end);

            let abs_path = buffer
                .read(cx)
                .project_path(cx)
                .and_then(|project_path| project.read(cx).absolute_path(&project_path, cx));
            let snapshot = buffer.read(cx).snapshot();

            let point_range = selection_range.to_point(&snapshot);
            let line_range = point_range.start.row..=point_range.end.row;

            let uri = MentionUri::Selection {
                abs_path: abs_path.clone(),
                line_range: line_range.clone(),
                column: None,
            };
            let result = check_mention(&project, &uri, cx).and_then(|()| {
                anyhow::ensure!(
                    buffer
                        .read(cx)
                        .file()
                        .is_none_or(|file| abs_path.is_some() && !file.is_private()),
                    unavailable()
                );
                let content = crate::message_editor::context::check_excerpt(
                    &snapshot,
                    selection_range.to_offset(&snapshot),
                )?;
                Ok(Mention::Text {
                    content,
                    tracked_buffers: vec![buffer],
                    symbol_origin: None,
                })
            });
            let crease = crease_for_mention(
                selection_name(abs_path.as_deref(), &line_range).into(),
                uri.icon_path(cx),
                uri.tooltip_text(),
                Some(uri.clone()),
                Some(workspace.clone()),
                range,
                editor.downgrade(),
            );

            let Some(crease_id) = editor.update(cx, |editor, cx| {
                let crease_ids = editor.insert_creases(vec![crease.clone()], cx);
                editor.fold_creases(vec![crease], false, window, cx);
                crease_ids.first().copied()
            }) else {
                continue;
            };

            self.insert_mention(
                crease_id,
                uri,
                Task::ready(result.map_err(|error| error.to_string())).shared(),
                None,
                cx,
            );
        }

        // Take this explanation with a grain of salt but, with creases being
        // inserted, GPUI's recomputes the editor layout in the next frames, so
        // directly calling `editor.request_autoscroll` wouldn't work as
        // expected. We're leveraging `cx.on_next_frame` to wait 2 frames and
        // ensure that the layout has been recalculated so that the autoscroll
        // request actually shows the cursor's new position.
        cx.on_next_frame(window, move |_, window, cx| {
            cx.on_next_frame(window, move |_, _, cx| {
                editor.update(cx, |editor, cx| {
                    editor.request_autoscroll(Autoscroll::fit(), cx)
                });
            });
        });
    }

    fn confirm_mention_for_thread(
        &mut self,
        id: acp::SessionId,
        cx: &mut Context<Self>,
    ) -> Task<Result<Mention>> {
        let Some(thread_store) = self.thread_store.clone() else {
            return Task::ready(Err(anyhow!(ui::t(
                "Read-only history is unavailable in this project."
            ))));
        };
        let Some(project) = self.project.upgrade() else {
            return Task::ready(Err(anyhow!("project not found")));
        };

        cx.spawn(async move |_, cx| {
            thread_store
                .read_with(cx, |store, _| store.reload_task())
                .await;
            let task = cx.update(|cx| {
                crate::message_editor::context::check_history_origin(&project, &id, cx)?;
                let id = id.clone();
                anyhow::Ok(thread_store.update(cx, |store, cx| store.load_thread(id, cx)))
            })?;
            let thread = task.await?.context(unavailable())?;
            cx.update(|cx| {
                crate::message_editor::context::check_history_origin(&project, &id, cx)
            })?;
            // Legacy exports include tool payloads, attachments and reasoning. Only
            // explicitly selected, visible conversation text may cross into a prompt.
            let mut content = thread.handoff_text();
            check_text(&content)?;
            content.truncate(content.floor_char_boundary(content.len().min(16 * 1024)));
            anyhow::ensure!(!content.trim().is_empty(), unavailable());
            check_text(&content)?;
            Ok(Mention::Text {
                content,
                tracked_buffers: Vec::new(),
                symbol_origin: None,
            })
        })
    }

    fn confirm_mention_for_diagnostics(
        &self,
        include_errors: bool,
        include_warnings: bool,
        cx: &mut Context<Self>,
    ) -> Task<Result<Mention>> {
        let Some(project) = self.project.upgrade() else {
            return Task::ready(Err(anyhow!("project not found")));
        };

        if let Err(error) = trusted_folder(&project, cx) {
            return Task::ready(Err(error));
        }
        let paths = project
            .read(cx)
            .diagnostic_summaries(false, cx)
            .filter_map(|(path, _, _)| project.read(cx).absolute_path(&path, cx))
            .collect::<Vec<_>>();
        for path in paths {
            if let Err(error) = checked_path(&project, &path, cx) {
                return Task::ready(Err(error));
            }
        }
        let diagnostics_task = collect_diagnostics(
            project,
            DiagnosticsOptions {
                include_errors,
                include_warnings,
                path_matcher: None,
            },
            cx,
        );
        cx.spawn(async move |_, _| {
            let content = diagnostics_task.await?.context(ui::t(
                "No diagnostic details are available yet. Refresh after analysis finishes.",
            ))?;
            Ok(Mention::Text {
                content,
                tracked_buffers: Vec::new(),
                symbol_origin: None,
            })
        })
    }

    pub fn confirm_mention_for_git_diff(
        &self,
        base_ref: SharedString,
        cx: &mut Context<Self>,
    ) -> Task<Result<Mention>> {
        let Some(project) = self.project.upgrade() else {
            return Task::ready(Err(anyhow!("project not found")));
        };

        let tree = match trusted_folder(&project, cx) {
            Ok(tree) => tree,
            Err(error) => return Task::ready(Err(error)),
        };
        let Some(repo) = project.read(cx).active_repository(cx) else {
            return Task::ready(Err(anyhow!("no active repository")));
        };
        let root = tree.read(cx).abs_path();
        if repo.read(cx).work_directory_abs_path != root {
            return Task::ready(Err(anyhow!(unavailable())));
        }

        let diff_receiver = repo.update(cx, |repo, cx| {
            repo.diff(git::repository::DiffType::MergeBase { base_ref }, cx)
        });

        cx.spawn(async move |this, cx| {
            let diff_text = diff_receiver.await??;
            this.update(cx, |this, cx| {
                anyhow::ensure!(
                    this.project.upgrade().as_ref() == Some(&project)
                        && trusted_folder(&project, cx)? == tree
                        && tree.read(cx).abs_path() == root
                        && project.read(cx).active_repository(cx).as_ref() == Some(&repo),
                    unavailable()
                );
                check_git_diff(&project, &diff_text, cx)
            })??;
            Ok(Mention::Text {
                content: diff_text,
                tracked_buffers: Vec::new(),
                symbol_origin: None,
            })
        })
    }
}

/// A project skill's source is its worktree's root name.
fn project_path_for_skill(
    project: &Project,
    source: &str,
    skill_file_path: &Path,
    cx: &App,
) -> Option<ProjectPath> {
    project.worktrees(cx).find_map(|worktree| {
        let worktree = worktree.read(cx);
        if worktree.root_name_str() != source {
            return None;
        }
        let path_style = worktree.path_style();
        let relative_path = path_style
            .strip_prefix(skill_file_path, worktree.abs_path())
            .ok()?;
        let relative_path = RelPath::new(relative_path, path_style).ok()?;
        Some(ProjectPath {
            worktree_id: worktree.id(),
            path: relative_path.into_arc(),
        })
    })
}

/// Computes disambiguated labels for a set of mentions, so that mentions sharing
/// a base name get extra context (parent path components, skill source) to tell
/// them apart. Same approach as buffer tab titles and the sidebar.
fn compute_disambiguated_labels<'a>(
    mentions: impl Iterator<Item = (CreaseId, &'a MentionUri)>,
) -> HashMap<CreaseId, SharedString> {
    let (ids, uris): (Vec<CreaseId>, Vec<&MentionUri>) = mentions.unzip();
    ids.into_iter()
        .zip(disambiguated_labels_for_uris(&uris))
        .collect()
}

/// Labels for each URI, in input order. Duplicate URIs are collapsed first, so a
/// mention added twice keeps its base name instead of being escalated to its
/// full path by the collision-resolution loop.
fn disambiguated_labels_for_uris(uris: &[&MentionUri]) -> Vec<SharedString> {
    let mut seen: HashSet<&MentionUri> = HashSet::default();
    let unique_uris: Vec<&MentionUri> = uris
        .iter()
        .copied()
        .filter(|&uri| seen.insert(uri))
        .collect();

    let details =
        util::disambiguate::compute_disambiguation_details(&unique_uris, |uri, detail| {
            uri.disambiguated_name(detail)
        });

    let uri_to_detail: HashMap<&MentionUri, usize> = unique_uris.into_iter().zip(details).collect();

    uris.iter()
        .map(|uri| {
            let detail = uri_to_detail.get(uri).copied().unwrap_or(0);
            uri.disambiguated_name(detail).into()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    use fs::FakeFs;
    use gpui::TestAppContext;
    use project::Project;
    use semver::Version;
    use serde_json::json;
    use settings::SettingsStore;
    use std::path::Path;
    use util::path;

    fn init_test(cx: &mut TestAppContext) {
        let settings_store = cx.update(SettingsStore::test);
        cx.set_global(settings_store);
        cx.update(|cx| {
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            release_channel::init(Version::new(0, 0, 0), cx);
        });
    }

    #[gpui::test]
    async fn test_thread_mentions_disabled(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/project", json!({"file": ""})).await;
        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;
        let thread_store = None;
        let mention_set = cx.new(|_cx| MentionSet::new(project.downgrade(), thread_store));

        let task = mention_set.update(cx, |mention_set, cx| {
            mention_set.confirm_mention_for_thread(acp::SessionId::new("thread-1"), cx)
        });

        let error = task.await.unwrap_err();
        assert!(
            error
                .to_string()
                .contains(ui::t("Read-only history is unavailable in this project.")),
            "Unexpected error: {error:#}"
        );
    }

    #[gpui::test]
    async fn test_selection_mentions_supported_for_paste(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/project",
            json!({"file.rs": "line 1\nline 2\nline 3\nline 4\n"}),
        )
        .await;
        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;
        crate::message_editor::context::trust_for_test(&project, cx);
        let mention_set = cx.new(|_cx| MentionSet::new(project.downgrade(), None));

        let mention_task = mention_set.update(cx, |mention_set, cx| {
            let http_client = project.read(cx).client().http_client();
            mention_set.confirm_mention_for_uri(
                MentionUri::Selection {
                    abs_path: Some(path!("/project/file.rs").into()),
                    line_range: 1..=2,
                    column: None,
                },
                false,
                http_client,
                cx,
            )
        });

        let mention = mention_task.await.unwrap();
        match mention {
            Mention::Text {
                content,
                tracked_buffers,
                symbol_origin,
            } => {
                assert_eq!(content, "line 2\nline 3\n");
                assert_eq!(tracked_buffers.len(), 1);
                assert!(symbol_origin.is_none());
            }
            other => panic!("Expected selection mention to resolve as text, got {other:?}"),
        }
    }

    #[gpui::test]
    async fn test_global_skill_mention_inside_worktree_reads_from_host_fs(cx: &mut TestAppContext) {
        let content = read_skill_mention_with_project_and_host_copies(
            "global",
            path!("/home/user"),
            path!("/home/user/.agents/skills/my-skill/SKILL.md"),
            cx,
        )
        .await;
        assert_eq!(content, "host copy");
    }

    async fn read_skill_mention_with_project_and_host_copies(
        source: &str,
        worktree_root: &str,
        skill_file_path: &str,
        cx: &mut TestAppContext,
    ) -> String {
        init_test(cx);
        let skill_directory = Path::new(skill_file_path).parent().unwrap();

        let host_fs = FakeFs::new(cx.executor());
        host_fs
            .insert_tree(skill_directory, json!({ "SKILL.md": "host copy" }))
            .await;
        cx.update(|cx| <dyn Fs>::set_global(host_fs, cx));

        let project_fs = FakeFs::new(cx.executor());
        project_fs
            .insert_tree(skill_directory, json!({ "SKILL.md": "project copy" }))
            .await;
        let project = Project::test(project_fs, [Path::new(worktree_root)], cx).await;
        crate::message_editor::context::trust_for_test(&project, cx);
        let mention_set = cx.new(|_cx| MentionSet::new(project.downgrade(), None));

        let mention_task = mention_set.update(cx, |mention_set, cx| {
            let http_client = project.read(cx).client().http_client();
            mention_set.confirm_mention_for_uri(
                MentionUri::Skill {
                    name: "my-skill".to_string(),
                    source: source.to_string(),
                    skill_file_path: skill_file_path.into(),
                },
                false,
                http_client,
                cx,
            )
        });
        match mention_task.await.unwrap() {
            Mention::Text { content, .. } => content,
            other => panic!("Expected skill mention to resolve as text, got {other:?}"),
        }
    }

    #[gpui::test]
    async fn test_project_skill_mention_reads_through_project_fs(cx: &mut TestAppContext) {
        let content = read_skill_mention_with_project_and_host_copies(
            "project",
            path!("/project"),
            path!("/project/.agents/skills/my-skill/SKILL.md"),
            cx,
        )
        .await;
        assert_eq!(content, "project copy");
    }

    #[test]
    fn test_is_raster_image_path_is_case_insensitive() {
        // Regression test for #54308: drag-and-dropping a file whose extension
        // is uppercase (e.g. `.PNG`) used to be treated as a non-image file.
        assert!(is_raster_image_path(Path::new("/tmp/image.png")));
        assert!(is_raster_image_path(Path::new("/tmp/image.PNG")));
        assert!(is_raster_image_path(Path::new("/tmp/image.Png")));
        assert!(is_raster_image_path(Path::new("/tmp/photo.JPEG")));
        assert!(is_raster_image_path(Path::new("/tmp/animation.GIF")));

        // SVG is handled via a different code path and must not be reported here.
        assert!(!is_raster_image_path(Path::new("/tmp/icon.svg")));
        assert!(!is_raster_image_path(Path::new("/tmp/icon.SVG")));

        // Non-image extensions and paths with no extension.
        assert!(!is_raster_image_path(Path::new("/tmp/notes.txt")));
        assert!(!is_raster_image_path(Path::new("/tmp/README")));
    }

    #[test]
    fn image_attachment_unsupported_format_does_not_panic() {
        assert_eq!(
            image_format_from_external_content(image::ImageFormat::Avif),
            None
        );
    }

    #[test]
    fn test_disambiguated_labels_dedupe_identical_uris() {
        // Mentioning the same file twice must not escalate the duplicates to
        // their full path. Distinct files sharing a base name still disambiguate.
        let foo_a = MentionUri::File {
            abs_path: path!("/project/a/foo.rs").into(),
        };

        let foo_b = MentionUri::File {
            abs_path: path!("/project/b/foo.rs").into(),
        };

        let uris = vec![&foo_a, &foo_a, &foo_b];
        let labels = disambiguated_labels_for_uris(&uris);

        assert_eq!(labels[0].as_ref(), "a/foo.rs");
        assert_eq!(labels[2].as_ref(), "b/foo.rs");
        // The duplicate keeps the same label rather than escalating to full path.
        assert_eq!(labels[1].as_ref(), "a/foo.rs");
    }
}

/// Inserts a list of images into the editor as context mentions.
/// This is the shared implementation used by both paste and file picker operations.
pub(crate) async fn insert_images_as_context(
    images: Vec<(gpui::Image, SharedString)>,
    editor: Entity<Editor>,
    mention_set: Entity<MentionSet>,
    workspace: WeakEntity<Workspace>,
    message: WeakEntity<MessageEditor>,
    cx: &mut gpui::AsyncWindowContext,
) -> Result<(), String> {
    for (image, name) in images {
        let before = message
            .read_with(cx, |message, cx| message.draft_revision(cx))
            .map_err(|err| err.to_string())?;
        let mention_uri = MentionUri::PastedImage {
            name: name.to_string(),
        };
        let replacement_text = mention_uri.as_link().to_string();
        let Some((text_anchor, multibuffer_anchor)) = editor
            .update_in(cx, |editor, window, cx| {
                let snapshot = editor.snapshot(window, cx);
                let (cursor_anchor, buffer_snapshot) = snapshot
                    .buffer_snapshot()
                    .anchor_to_buffer_anchor(editor.selections.newest_anchor().start)
                    .unwrap();
                let text_anchor = cursor_anchor.bias_left(buffer_snapshot);
                let multibuffer_anchor = snapshot.buffer_snapshot().anchor_in_excerpt(text_anchor);
                editor.insert(&format!("{replacement_text} "), window, cx);
                (text_anchor, multibuffer_anchor)
            })
            .ok()
        else {
            break;
        };

        let content_len = replacement_text.len();
        let Some(start_anchor) = multibuffer_anchor else {
            continue;
        };
        let end_anchor = editor.update(cx, |editor, cx| {
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            snapshot.anchor_before(start_anchor.to_offset(&snapshot) + content_len)
        });
        let image = Arc::new(image);
        let Ok(Some((crease_id, tx, crease_entity))) = cx.update(|window, cx| {
            insert_crease_for_mention(
                text_anchor,
                content_len,
                name.clone(),
                IconName::Image.path().into(),
                None,
                None,
                Some(workspace.clone()),
                Some(Task::ready(Ok(image.clone())).shared()),
                editor.clone(),
                window,
                cx,
            )
        }) else {
            continue;
        };
        let task = cx
            .spawn(async move |cx| {
                let image = cx
                    .update(|_, cx| LanguageModelImage::from_image(image, cx))
                    .map_err(|e| e.to_string())?
                    .await;
                drop(tx);
                if let Some(image) = image {
                    Ok(Mention::Image(MentionImage {
                        data: image.source,
                        mime_type: LanguageModelImage::FORMAT.mime_type().into(),
                    }))
                } else {
                    Err(unreadable_image_message())
                }
            })
            .shared();

        mention_set.update(cx, |mention_set, cx| {
            mention_set.insert_mention(
                crease_id,
                MentionUri::PastedImage {
                    name: name.to_string(),
                },
                task.clone(),
                crease_entity,
                cx,
            )
        });
        message
            .update(cx, |message, cx| message.record_paste(before, cx))
            .map_err(|err| err.to_string())?;

        if let Err(error) = task.await {
            if !mention_set.read_with(cx, |store, _| store.mentions.contains_key(&crease_id)) {
                continue;
            }
            editor.update(cx, |editor, cx| {
                editor.edit([(start_anchor..end_anchor, "")], cx);
            });
            mention_set.update(cx, |mention_set, cx| {
                mention_set.remove_mention(&crease_id, cx)
            });
            return Err(error);
        }
    }
    Ok(())
}

fn image_format_from_external_content(format: image::ImageFormat) -> Option<ImageFormat> {
    match format {
        image::ImageFormat::Png => Some(ImageFormat::Png),
        image::ImageFormat::Jpeg => Some(ImageFormat::Jpeg),
        image::ImageFormat::WebP => Some(ImageFormat::Webp),
        image::ImageFormat::Gif => Some(ImageFormat::Gif),
        image::ImageFormat::Bmp => Some(ImageFormat::Bmp),
        image::ImageFormat::Tiff => Some(ImageFormat::Tiff),
        image::ImageFormat::Ico => Some(ImageFormat::Ico),
        image::ImageFormat::Pnm => Some(ImageFormat::Pnm),
        _ => None,
    }
}

// Case-insensitive so that e.g. `foo.PNG` is recognized the same as `foo.png`.
// SVG is excluded because it is handled separately.
pub(super) fn is_raster_image_path(path: &Path) -> bool {
    let Some(extension) = path.extension().and_then(OsStr::to_str) else {
        return false;
    };
    if extension.eq_ignore_ascii_case("svg") {
        return false;
    }
    Img::extensions()
        .iter()
        .chain(["heic", "heif", "jfif", "apng"].iter())
        .any(|known| known.eq_ignore_ascii_case(extension))
}

pub(crate) fn load_external_image_from_path(
    path: &Path,
    default_name: &SharedString,
) -> Result<Option<(Image, SharedString)>> {
    use std::io::Read as _;

    if !path.is_file() {
        return Ok(None);
    }
    let metadata = path.symlink_metadata()?;
    let filename = path.file_name().context(unavailable())?;
    let filename = RelPath::new(Path::new(filename), util::paths::PathStyle::local())?;
    anyhow::ensure!(
        metadata.is_file()
            && metadata.len() <= 32 * 1024 * 1024
            && crate::message_editor::context::shareable_path(&filename),
        unavailable()
    );
    // Some pasted images have no extension. Probe the signature without reading
    // every non-image attachment into memory before the project opens it.
    let mut file = std::fs::File::open(path)?;
    let mut content = Vec::new();
    file.by_ref().take(32).read_to_end(&mut content)?;
    let Ok(format) = image::guess_format(&content) else {
        if is_raster_image_path(path) {
            anyhow::bail!("Unrecognized image data");
        }
        return Ok(None);
    };
    let format = image_format_from_external_content(format).context("Unsupported image format")?;
    file.read_to_end(&mut content)?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .map(|name| SharedString::from(name.to_owned()))
        .unwrap_or_else(|| default_name.clone());

    Ok(Some((Image::from_bytes(format, content), name)))
}

pub(crate) fn insert_crease_for_mention(
    anchor: text::Anchor,
    content_len: usize,
    crease_label: SharedString,
    crease_icon: SharedString,
    crease_tooltip: Option<SharedString>,
    mention_uri: Option<MentionUri>,
    workspace: Option<WeakEntity<Workspace>>,
    image: Option<Shared<Task<Result<Arc<Image>, String>>>>,
    editor: Entity<Editor>,
    window: &mut Window,
    cx: &mut App,
) -> Option<(
    CreaseId,
    postage::barrier::Sender,
    Option<Entity<LoadingContext>>,
)> {
    let (tx, rx) = postage::barrier::channel();

    let crease_id = editor.update(cx, |editor, cx| {
        let snapshot = editor.buffer().read(cx).snapshot(cx);

        let start = snapshot.anchor_in_excerpt(anchor)?;

        let start = start.bias_right(&snapshot);
        let end = snapshot.anchor_before(start.to_offset(&snapshot) + content_len);

        let (render, crease_entity) = render_mention_fold_button(
            crease_label.clone(),
            crease_icon.clone(),
            crease_tooltip,
            mention_uri.clone(),
            workspace.clone(),
            start..end,
            rx,
            image,
            cx.weak_entity(),
            cx,
        );
        let attachment = crease_entity.read(cx).is_attachment();
        // Keep the source range for serialization, selection and prompt enhancement.
        // Only the display fold absorbs the separator inserted after an attachment.
        let placeholder = if attachment {
            FoldPlaceholder {
                render: Arc::new(|_, _, _| div().size_0().into_any_element()),
                constrain_width: false,
                merge_adjacent: false,
                ..Default::default()
            }
        } else {
            FoldPlaceholder {
                render,
                merge_adjacent: false,
                ..Default::default()
            }
        };

        let crease = Crease::Inline {
            range: start..end,
            placeholder,
            render_toggle: None,
            render_trailer: None,
            metadata: Some(CreaseMetadata {
                label: crease_label,
                icon_path: crease_icon,
            }),
        };

        let ids = editor.insert_creases(vec![crease.clone()], cx);
        let mut display = crease;
        if attachment
            && snapshot.chars_at(end).next() == Some(' ')
            && let Crease::Inline { range, .. } = &mut display
        {
            range.end = snapshot.anchor_before(end.to_offset(&snapshot) + 1usize);
        }
        editor.fold_creases(vec![display], false, window, cx);

        Some((*ids.first()?, crease_entity))
    })?;

    let (crease_id, crease_entity) = crease_id;
    Some((crease_id, tx, Some(crease_entity)))
}

pub(crate) fn crease_for_mention(
    label: SharedString,
    icon_path: SharedString,
    tooltip: Option<SharedString>,
    mention_uri: Option<MentionUri>,
    workspace: Option<WeakEntity<Workspace>>,
    range: Range<Anchor>,
    editor_entity: WeakEntity<Editor>,
) -> Crease<Anchor> {
    let placeholder = FoldPlaceholder {
        render: render_fold_icon_button(
            icon_path.clone(),
            label.clone(),
            tooltip,
            mention_uri,
            workspace,
            editor_entity,
        ),
        merge_adjacent: false,
        ..Default::default()
    };

    let render_trailer = move |_row, _unfold, _window: &mut Window, _cx: &mut App| Empty.into_any();

    Crease::inline(range, placeholder, fold_toggle("mention"), render_trailer)
        .with_metadata(CreaseMetadata { icon_path, label })
}

fn render_fold_icon_button(
    icon_path: SharedString,
    label: SharedString,
    tooltip: Option<SharedString>,
    mention_uri: Option<MentionUri>,
    workspace: Option<WeakEntity<Workspace>>,
    editor: WeakEntity<Editor>,
) -> Arc<dyn Send + Sync + Fn(FoldId, Range<Anchor>, &mut App) -> AnyElement> {
    Arc::new({
        move |fold_id, fold_range, cx| {
            let is_in_text_selection = editor
                .update(cx, |editor, cx| editor.is_range_selected(&fold_range, cx))
                .unwrap_or_default();

            MentionCrease::new(fold_id, icon_path.clone(), label.clone())
                .mention_uri(mention_uri.clone())
                .workspace(workspace.clone())
                .is_toggled(is_in_text_selection)
                .when_some(tooltip.clone(), |this, tooltip_text| {
                    this.tooltip(tooltip_text)
                })
                .into_any_element()
        }
    })
}

fn fold_toggle(
    name: &'static str,
) -> impl Fn(
    MultiBufferRow,
    bool,
    Arc<dyn Fn(bool, &mut Window, &mut App) + Send + Sync>,
    &mut Window,
    &mut App,
) -> AnyElement {
    move |row, is_folded, fold, _window, _cx| {
        Disclosure::new((name, row.0 as u64), !is_folded)
            .toggle_state(is_folded)
            .on_click(move |_e, window, cx| fold(!is_folded, window, cx))
            .into_any_element()
    }
}

fn full_mention_for_directory(
    project: &Entity<Project>,
    abs_path: &Path,
    cx: &mut App,
) -> Task<Result<Mention>> {
    fn collect_files_in_path(worktree: &Worktree, path: &RelPath) -> Vec<(Arc<RelPath>, String)> {
        let mut files = Vec::new();

        for entry in worktree.child_entries(path) {
            if !permitted_entry(worktree, &entry.path) {
                continue;
            }
            if entry.is_dir() {
                files.extend(collect_files_in_path(worktree, &entry.path));
            } else if entry.is_file() {
                files.push((
                    entry.path.clone(),
                    worktree
                        .full_path(&entry.path)
                        .to_string_lossy()
                        .to_string(),
                ));
            }
        }

        files
    }

    let Some(project_path) = project
        .read(cx)
        .project_path_for_absolute_path(&abs_path, cx)
    else {
        return Task::ready(Err(anyhow!(
            "project path not found for directory mention {abs_path:?}"
        )));
    };
    let Some(entry) = project.read(cx).entry_for_path(&project_path, cx) else {
        return Task::ready(Err(anyhow!("project entry not found")));
    };
    let directory_path = entry.path.clone();
    if directory_path.is_empty() {
        return Task::ready(Err(anyhow!(unavailable())));
    }
    let worktree_id = project_path.worktree_id;
    let Some(worktree) = project.read(cx).worktree_for_id(worktree_id, cx) else {
        return Task::ready(Err(anyhow!("worktree not found")));
    };
    let project = project.clone();
    cx.spawn(async move |cx| {
        let file_paths = worktree.read_with(cx, |worktree, _cx| {
            collect_files_in_path(worktree, &directory_path)
        });
        cx.update(|cx| {
            for (path, _) in &file_paths {
                let absolute = worktree.read(cx).absolutize(path);
                checked_path(&project, &absolute, cx)?;
            }
            anyhow::Ok(())
        })?;
        let descendants_future = cx.update(|cx| {
            futures::future::join_all(file_paths.into_iter().map(
                |(worktree_path, full_path): (Arc<RelPath>, String)| {
                    let rel_path = worktree_path
                        .strip_prefix(&directory_path)
                        .map_or_else(|_| worktree_path.clone(), |rel_path| rel_path.into());

                    let open_task = project.update(cx, |project, cx| {
                        project.buffer_store().update(cx, |buffer_store, cx| {
                            let project_path = ProjectPath {
                                worktree_id,
                                path: worktree_path,
                            };
                            buffer_store.open_buffer(project_path, cx)
                        })
                    });

                    cx.spawn(async move |cx| {
                        let buffer = open_task.await.log_err()?;
                        let buffer_content = outline::get_buffer_content_or_outline(
                            buffer.clone(),
                            Some(&full_path),
                            &cx,
                        )
                        .await
                        .ok()?;

                        Some((rel_path, full_path, buffer_content.text, buffer))
                    })
                },
            ))
        });

        let contents = cx
            .background_spawn(async move {
                let (contents, tracked_buffers): (Vec<_>, Vec<_>) = descendants_future
                    .await
                    .into_iter()
                    .flatten()
                    .map(|(rel_path, full_path, rope, buffer)| {
                        ((rel_path, full_path, rope), buffer)
                    })
                    .unzip();
                Mention::Text {
                    content: render_directory_contents(contents),
                    tracked_buffers,
                    symbol_origin: None,
                }
            })
            .await;
        anyhow::Ok(contents)
    })
}

fn render_directory_contents(entries: Vec<(Arc<RelPath>, String, String)>) -> String {
    let mut output = String::new();
    for (_relative_path, full_path, content) in entries {
        let fence = codeblock_fence_for_path(Some(&full_path), None);
        write!(output, "\n{fence}\n{content}\n```").unwrap();
    }
    output
}

fn render_mention_fold_button(
    label: SharedString,
    icon: SharedString,
    tooltip: Option<SharedString>,
    mention_uri: Option<MentionUri>,
    workspace: Option<WeakEntity<Workspace>>,
    range: Range<Anchor>,
    mut loading_finished: postage::barrier::Receiver,
    image_task: Option<Shared<Task<Result<Arc<Image>, String>>>>,
    editor: WeakEntity<Editor>,
    cx: &mut App,
) -> (
    Arc<dyn Send + Sync + Fn(FoldId, Range<Anchor>, &mut App) -> AnyElement>,
    Entity<LoadingContext>,
) {
    let loading = cx.new(|cx| {
        let is_image =
            image_task.is_some() || matches!(mention_uri, Some(MentionUri::PastedImage { .. }));
        let loading = cx.spawn(async move |this, cx| {
            if let Some(preview) = image_task {
                match preview.await {
                    Ok(image) => {
                        this.update(cx, |this: &mut LoadingContext, cx| {
                            image.claim_asset(cx);
                            this.image = Some(image);
                            cx.notify();
                        })
                        .log_err();
                    }
                    Err(error) => log::warn!("Attachment preview unavailable: {error}"),
                }
            }
            loading_finished.recv().await;
            this.update(cx, |this: &mut LoadingContext, cx| {
                this.loading = None;
                cx.notify();
            })
            .ok();
        });
        cx.on_release(|this: &mut LoadingContext, cx| {
            if let Some(image) = this.image.take() {
                image.release_asset(cx);
            }
        })
        .detach();
        LoadingContext {
            id: cx.entity_id(),
            label,
            icon,
            tooltip,
            mention_uri: mention_uri.clone(),
            workspace: workspace.clone(),
            range,
            editor,
            loading: Some(loading),
            is_image,
            image: None,
        }
    });
    let loading_clone = loading.clone();
    let render: Arc<dyn Send + Sync + Fn(FoldId, Range<Anchor>, &mut App) -> AnyElement> =
        Arc::new(move |_fold_id, _fold_range, _cx| loading_clone.clone().into_any_element());
    (render, loading)
}

pub struct LoadingContext {
    id: EntityId,
    label: SharedString,
    icon: SharedString,
    tooltip: Option<SharedString>,
    mention_uri: Option<MentionUri>,
    workspace: Option<WeakEntity<Workspace>>,
    range: Range<Anchor>,
    editor: WeakEntity<Editor>,
    loading: Option<Task<()>>,
    pub(super) is_image: bool,
    image: Option<Arc<Image>>,
}

impl LoadingContext {
    fn is_attachment(&self) -> bool {
        self.is_image || matches!(self.mention_uri, Some(MentionUri::File { .. }))
    }

    fn attachment_card(&self, cx: &App) -> AnyElement {
        use gpui::ObjectFit;
        let colors = cx.theme().colors();
        let card = h_flex()
            .id(("preview", self.id))
            .size_full()
            .overflow_hidden()
            .rounded_lg()
            .border_1()
            .border_color(colors.border_variant)
            .bg(colors.panel_background)
            .when_some(
                self.mention_uri.clone().zip(self.workspace.clone()),
                |card, (uri, workspace)| {
                    card.when(
                        !self.is_image && matches!(uri, MentionUri::File { .. }),
                        |card| {
                            card.cursor_pointer().on_click(move |_, window, cx| {
                                crate::ui::open_mention_uri(uri.clone(), &workspace, window, cx);
                            })
                        },
                    )
                },
            );
        if self.is_image {
            let fallback = || {
                Icon::new(IconName::Image)
                    .color(Color::Muted)
                    .into_any_element()
            };
            let image = self
                .image
                .clone()
                .filter(|image| image.format() != ImageFormat::Svg);
            return card
                .justify_center()
                .map(|card| {
                    if let Some(image) = image {
                        card.child(
                            gpui::img(image.clone())
                                .size_full()
                                .rounded_lg()
                                .object_fit(ObjectFit::Cover)
                                .with_fallback(fallback),
                        )
                        .when_some(self.workspace.clone(), |card, workspace| {
                            crate::conversation_view::expandable_image(
                                card,
                                workspace,
                                image.clone().into(),
                            )
                        })
                        .tooltip(move |_, cx| cx.new(|_| ImageHover(image.clone())).into())
                        .tooltip_show_delay(std::time::Duration::from_millis(850))
                    } else {
                        card.child(fallback())
                            .tooltip(Tooltip::text(self.label.clone()))
                    }
                })
                .into_any_element();
        }
        let file_type = Path::new(self.label.as_ref())
            .extension()
            .and_then(OsStr::to_str)
            .filter(|ext| {
                !ext.is_empty() && ext.len() <= 12 && ext.chars().all(char::is_alphanumeric)
            })
            .map(str::to_uppercase)
            .unwrap_or_else(|| ui::t("File").into());
        let name = replace_control_characters(&self.label).into_owned();
        card.px_2()
            .gap_2()
            .hover(|card| card.border_color(colors.border))
            .tooltip(Tooltip::text(
                self.tooltip.clone().unwrap_or_else(|| self.label.clone()),
            ))
            .child(
                h_flex()
                    .size_9()
                    .flex_none()
                    .justify_center()
                    .rounded_md()
                    .bg(colors.element_background)
                    .child(Icon::from_path(self.icon.clone()).size(IconSize::Medium)),
            )
            .child(
                v_flex()
                    .min_w_0()
                    .flex_1()
                    .overflow_hidden()
                    .pr_1()
                    .child(
                        Label::new(name)
                            .truncate_middle()
                            .weight(gpui::FontWeight::MEDIUM),
                    )
                    .child(
                        Label::new(if self.loading.is_some() {
                            ui::t("Loading…").to_owned()
                        } else {
                            file_type
                        })
                        .color(Color::Muted)
                        .size(LabelSize::Small)
                        .truncate(),
                    ),
            )
            .into_any_element()
    }
}

impl Render for LoadingContext {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.is_attachment() {
            return self.attachment_card(cx);
        }
        let is_in_text_selection = self
            .editor
            .update(cx, |editor, cx| editor.is_range_selected(&self.range, cx))
            .unwrap_or_default();

        let id = ElementId::from(("loading_context", self.id));

        MentionCrease::new(id, self.icon.clone(), self.label.clone())
            .mention_uri(self.mention_uri.clone())
            .workspace(self.workspace.clone())
            .is_toggled(is_in_text_selection)
            .is_loading(self.loading.is_some())
            .when_some(self.tooltip.clone(), |this, tooltip_text| {
                this.tooltip(tooltip_text)
            })
            .into_any_element()
    }
}

struct ImageHover(Arc<Image>);

impl Render for ImageHover {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div().p_1().elevation_2(cx).child(
            gpui::img(self.0.clone())
                .w(px(216.))
                .h(px(144.))
                .object_fit(gpui::ObjectFit::ScaleDown)
                .rounded_md(),
        )
    }
}

async fn fetch_url_content(http_client: Arc<HttpClientWithUrl>, url: String) -> Result<String> {
    #[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Clone, Copy)]
    enum ContentType {
        Html,
        Plaintext,
        Json,
    }
    use html_to_markdown::{TagHandler, convert_html_to_markdown, markdown};

    let url = if !url.starts_with("https://") && !url.starts_with("http://") {
        format!("https://{url}")
    } else {
        url
    };

    let mut response = http_client.get(&url, AsyncBody::default(), true).await?;
    let mut body = Vec::new();
    response
        .body_mut()
        .read_to_end(&mut body)
        .await
        .context("error reading response body")?;

    if response.status().is_client_error() {
        let text = String::from_utf8_lossy(body.as_slice());
        anyhow::bail!(
            "status error {}, response: {text:?}",
            response.status().as_u16()
        );
    }

    let Some(content_type) = response.headers().get("content-type") else {
        anyhow::bail!("missing Content-Type header");
    };
    let content_type = content_type
        .to_str()
        .context("invalid Content-Type header")?;
    let content_type = match content_type {
        "text/html" => ContentType::Html,
        "text/plain" => ContentType::Plaintext,
        "application/json" => ContentType::Json,
        _ => ContentType::Html,
    };

    match content_type {
        ContentType::Html => {
            let mut handlers: Vec<TagHandler> = vec![
                Rc::new(RefCell::new(markdown::WebpageChromeRemover)),
                Rc::new(RefCell::new(markdown::ParagraphHandler)),
                Rc::new(RefCell::new(markdown::HeadingHandler)),
                Rc::new(RefCell::new(markdown::ListHandler)),
                Rc::new(RefCell::new(markdown::TableHandler::new())),
                Rc::new(RefCell::new(markdown::StyledTextHandler)),
            ];
            if url.contains("wikipedia.org") {
                use html_to_markdown::structure::wikipedia;

                handlers.push(Rc::new(RefCell::new(wikipedia::WikipediaChromeRemover)));
                handlers.push(Rc::new(RefCell::new(wikipedia::WikipediaInfoboxHandler)));
                handlers.push(Rc::new(
                    RefCell::new(wikipedia::WikipediaCodeHandler::new()),
                ));
            } else {
                handlers.push(Rc::new(RefCell::new(markdown::CodeHandler)));
            }
            convert_html_to_markdown(&body[..], &mut handlers)
        }
        ContentType::Plaintext => Ok(std::str::from_utf8(&body)?.to_owned()),
        ContentType::Json => {
            let json: serde_json::Value = serde_json::from_slice(&body)?;

            Ok(format!(
                "```json\n{}\n```",
                serde_json::to_string_pretty(&json)?
            ))
        }
    }
}
