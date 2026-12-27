#[path = "browser/logs.rs"]
mod logs;

use super::*;
use editor::MinimapVisibility;
use gpui::{ImageSource, ObjectFit, PromptLevel, RenderImage, img};
use project::Project;
use server_core::{
    UnconfirmedDraft, policy::private_path, read_range, replace_text, write_new_text,
};
use similar::TextDiff;
use std::{collections::VecDeque, fmt::Write as _, io::Cursor, time::Duration};
use workspace::{
    Workspace,
    item::{ItemBufferKind, SaveOptions},
};

const TEXT_LIMIT: usize = 1024 * 1024;
const TAIL_LIMIT: usize = 128 * 1024;
const IMAGE_LIMIT: usize = 8 * 1024 * 1024;
const MAX_DIMENSION: u32 = 8192;
const MAX_PIXELS: u64 = 12_000_000;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Charset {
    #[default]
    Utf8,
    Utf8Bom,
    Utf16Le,
    Utf16Be,
}

impl Charset {
    fn label(self) -> &'static str {
        match self {
            Self::Utf8 => "UTF-8",
            Self::Utf8Bom => "UTF-8 BOM",
            Self::Utf16Le => "UTF-16 LE",
            Self::Utf16Be => "UTF-16 BE",
        }
    }

    fn next(self) -> Self {
        match self {
            Self::Utf8 => Self::Utf8Bom,
            Self::Utf8Bom => Self::Utf16Le,
            Self::Utf16Le => Self::Utf16Be,
            Self::Utf16Be => Self::Utf8,
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Encoding {
    charset: Charset,
    crlf: bool,
}

impl Encoding {
    fn parse(bytes: &[u8]) -> Option<(Self, String)> {
        let (charset, text) = if let [first, second, rest @ ..] = bytes
            && matches!((*first, *second), (0xff, 0xfe) | (0xfe, 0xff))
        {
            let little = *first == 0xff;
            let words = rest.chunks_exact(2);
            if !words.remainder().is_empty() {
                return None;
            }
            let utf16 = words
                .map(|bytes| {
                    let pair = <[u8; 2]>::try_from(bytes).ok()?;
                    Some(if little {
                        u16::from_le_bytes(pair)
                    } else {
                        u16::from_be_bytes(pair)
                    })
                })
                .collect::<Option<Vec<_>>>()?;
            (
                if little {
                    Charset::Utf16Le
                } else {
                    Charset::Utf16Be
                },
                String::from_utf16(&utf16).ok()?,
            )
        } else {
            let text = std::str::from_utf8(bytes).ok()?;
            if let Some(text) = text.strip_prefix('\u{feff}') {
                (Charset::Utf8Bom, text.to_owned())
            } else {
                (Charset::Utf8, text.to_owned())
            }
        };
        let crlf = text.contains("\r\n");
        let normalized = text.replace("\r\n", "\n");
        if normalized.contains(['\0', '\r']) || (crlf && normalized.replace('\n', "\r\n") != text) {
            return None;
        }
        Some((Self { charset, crlf }, normalized))
    }

    fn line_ending(self) -> &'static str {
        if self.crlf { "CRLF" } else { "LF" }
    }

    fn label(self) -> String {
        format!("{} · {}", self.charset.label(), self.line_ending())
    }

    fn bytes(self, text: &str) -> Result<Vec<u8>> {
        ensure!(
            !text.contains(['\0', '\r']),
            t("The draft contains unsupported control characters.")
        );
        let normalized;
        let text = if self.crlf {
            normalized = text.replace('\n', "\r\n");
            normalized.as_str()
        } else {
            text
        };
        let mut bytes = Vec::new();
        match self.charset {
            Charset::Utf8 | Charset::Utf8Bom => {
                if self.charset == Charset::Utf8Bom {
                    bytes.extend_from_slice(&[0xef, 0xbb, 0xbf]);
                }
                bytes.extend_from_slice(text.as_bytes());
            }
            Charset::Utf16Le => bytes.extend(
                std::iter::once(0xfeff)
                    .chain(text.encode_utf16())
                    .flat_map(u16::to_le_bytes),
            ),
            Charset::Utf16Be => bytes.extend(
                std::iter::once(0xfeff)
                    .chain(text.encode_utf16())
                    .flat_map(u16::to_be_bytes),
            ),
        }
        ensure!(bytes.len() <= TEXT_LIMIT, t("Editing is limited to 1 MiB."));
        Ok(bytes)
    }
}

fn binary_preview(bytes: &[u8]) -> Result<String> {
    let mut preview = String::new();
    for (index, row) in bytes.chunks(16).take(256).enumerate() {
        write!(preview, "{:08x}  ", index * 16)?;
        for byte in row {
            write!(preview, "{byte:02x} ")?;
        }
        preview.push('\n');
    }
    Ok(preview)
}

fn decode_image(bytes: &[u8], format: image::ImageFormat) -> Result<Arc<RenderImage>> {
    let reader = || {
        let mut reader = image::ImageReader::with_format(Cursor::new(bytes), format);
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(MAX_DIMENSION);
        limits.max_image_height = Some(MAX_DIMENSION);
        limits.max_alloc = Some(96 * 1024 * 1024);
        reader.limits(limits);
        reader
    };
    let invalid = || anyhow!(t("Cannot preview this image safely."));
    let (width, height) = reader().into_dimensions().map_err(|_| invalid())?;
    ensure!(
        width <= MAX_DIMENSION
            && height <= MAX_DIMENSION
            && u64::from(width) * u64::from(height) <= MAX_PIXELS,
        t("Image exceeds the preview size limit.")
    );
    let mut data = reader().decode().map_err(|_| invalid())?.into_rgba8();
    for pixel in data.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    Ok(Arc::new(RenderImage::new([image::Frame::new(data)])))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Text,
    Tail,
    Preview,
    Binary,
    Image,
}

struct Content {
    entry: Entry,
    bytes: Vec<u8>,
    mode: Mode,
    encoding: Encoding,
    text: String,
    image: Option<Arc<RenderImage>>,
}

fn is_log(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("log"))
}

fn tail_changed(old: &[u8], old_size: u64, new: &[u8], new_size: u64) -> bool {
    if new_size < old_size {
        return true;
    }
    let growth = new_size - old_size;
    if growth >= new.len() as u64 {
        return !old.is_empty();
    }
    let overlap = (new.len() - growth as usize).min(old.len());
    let end = new.len() - growth as usize;
    old.get(old.len() - overlap..) != new.get(end - overlap..end)
}

async fn load(endpoint: &Endpoint, path: &Path, tail: bool) -> Result<Content> {
    let entry = endpoint
        .stat(path)
        .await?
        .filter(|entry| entry.kind == Kind::File)
        .ok_or_else(|| anyhow!(t("The file is no longer available.")))?;
    let large = entry.size > TEXT_LIMIT as u64;
    let offset = if tail {
        entry.size.saturating_sub(TAIL_LIMIT as u64)
    } else {
        0
    };
    let limit = if tail || large {
        TAIL_LIMIT
    } else {
        TEXT_LIMIT + 1
    };
    let mut bytes = read_range(endpoint, path, offset, limit).await?;
    let mut encoding = Encoding::default();
    let mut image = None;
    let mut text = String::new();
    let mode = if tail && !bytes.contains(&0) {
        text = String::from_utf8_lossy(&bytes).into_owned();
        Mode::Tail
    } else if tail {
        text = binary_preview(&bytes)?;
        Mode::Binary
    } else if let Ok(format) = image::guess_format(&bytes)
        && entry.size <= IMAGE_LIMIT as u64
    {
        if large {
            bytes = read_range(endpoint, path, 0, IMAGE_LIMIT + 1).await?;
        }
        ensure!(
            bytes.len() as u64 == entry.size,
            t("The file changed. Refresh the preview.")
        );
        image = Some(tokio::task::spawn_blocking(move || decode_image(&bytes, format)).await??);
        bytes = Vec::new();
        Mode::Image
    } else if !large && let Some((format, normalized)) = Encoding::parse(&bytes) {
        ensure!(
            bytes.len() as u64 == entry.size && endpoint.stat(path).await?.as_ref() == Some(&entry),
            t("The file changed. Refresh the preview.")
        );
        text = normalized;
        encoding = format;
        Mode::Text
    } else if bytes.contains(&0) {
        text = binary_preview(&bytes)?;
        Mode::Binary
    } else {
        text = String::from_utf8_lossy(&bytes).into_owned();
        Mode::Preview
    };
    Ok(Content {
        entry,
        bytes,
        mode,
        encoding,
        text,
        image,
    })
}

fn difference(original: &str, draft: &str, stored: &str) -> String {
    let compare = |from: &str, to: &str, left: &str, right: &str| {
        TextDiff::configure()
            .timeout(Duration::from_millis(300))
            .diff_lines(from, to)
            .unified_diff()
            .context_radius(3)
            .header(left, right)
            .to_string()
    };
    let mut result = compare(original, draft, t("Opened version"), t("Draft"));
    if stored != original {
        result.push('\n');
        result.push_str(&compare(
            original,
            stored,
            t("Opened version"),
            t("Current version"),
        ));
        result.push('\n');
        result.push_str(&compare(stored, draft, t("Current version"), t("Draft")));
    }
    if result.is_empty() {
        result = t("No text changes").into();
    }
    result
}

fn document_error(error: &anyhow::Error) -> String {
    if let Some(UnconfirmedDraft(path)) = error.downcast_ref::<UnconfirmedDraft>() {
        let reason = error
            .chain()
            .nth(1)
            .map(|cause| escaped(t(&cause.to_string())))
            .unwrap_or_default();
        format!("{reason} {} {}", message(error), display(path))
    } else {
        message(error)
    }
}

fn editor(
    text: String,
    readonly: bool,
    tail: bool,
    window: &mut Window,
    cx: &mut App,
) -> Entity<Editor> {
    cx.new(|cx| {
        let mut editor = Editor::multi_line(window, cx);
        editor.set_should_serialize(false, cx);
        editor.set_show_edit_predictions(Some(false), window, cx);
        editor.set_minimap_visibility(MinimapVisibility::Disabled, window, cx);
        editor.set_show_git_diff_gutter(false, cx);
        editor.set_show_breakpoints(false, cx);
        editor.set_text(text, window, cx);
        editor.set_read_only(readonly);
        if tail {
            editor.move_to_end(&editor::actions::MoveToEnd, window, cx);
        }
        editor
    })
}

pub(super) fn open(
    panel: WeakEntity<ServerPanel>,
    browser: WeakEntity<FileBrowser>,
    endpoint: Endpoint,
    entry: Entry,
    window: &mut Window,
    cx: &mut App,
) {
    window.defer(cx, move |window, cx| {
        let Some(panel) = panel.upgrade() else { return };
        let Some(workspace) = panel.read(cx).workspace.upgrade() else {
            return;
        };
        let document = cx.new(|cx| {
            let subscription = cx.observe(&panel, |this: &mut Document, panel, cx| {
                if !this.endpoint.active() {
                    this.follow = None;
                    this.review = None;
                    if let Some(endpoint) =
                        panel.read(cx).endpoints().into_iter().find(|candidate| {
                            candidate.active() && candidate.id() == this.endpoint.id()
                        })
                    {
                        this.endpoint = endpoint;
                    }
                }
                cx.notify();
            });
            let tail = is_log(&entry.path);
            let mut document = Document {
                workspace: workspace.downgrade(),
                browser,
                panel: panel.downgrade(),
                endpoint,
                entry,
                focus: cx.focus_handle(),
                mode: Mode::Preview,
                original: Vec::new(),
                encoding: Encoding::default(),
                editor: None,
                image: None,
                editing: false,
                dirty: false,
                edit_version: 0,
                exported_version: None,
                review: None,
                follow: None,
                task: None,
                notice: None,
                new_name: None,
                find: None,
                find_history: VecDeque::new(),
                _session: subscription,
                _events: None,
            };
            document.refresh(tail, window, cx);
            document
        });
        workspace.update(cx, |workspace, cx| {
            workspace.add_item_to_active_pane(Box::new(document), None, true, window, cx)
        });
    });
}

struct Review {
    view: Entity<Editor>,
    bytes: Vec<u8>,
    conflict: bool,
    latest: Option<(Entry, Vec<u8>)>,
}

struct Document {
    workspace: WeakEntity<Workspace>,
    browser: WeakEntity<FileBrowser>,
    panel: WeakEntity<ServerPanel>,
    endpoint: Endpoint,
    entry: Entry,
    focus: FocusHandle,
    mode: Mode,
    original: Vec<u8>,
    encoding: Encoding,
    editor: Option<Entity<Editor>>,
    image: Option<Arc<RenderImage>>,
    editing: bool,
    dirty: bool,
    edit_version: u64,
    exported_version: Option<u64>,
    review: Option<Review>,
    follow: Option<Task<()>>,
    task: Option<Task<()>>,
    notice: Option<(String, Color)>,
    new_name: Option<Entity<Editor>>,
    find: Option<logs::Find>,
    find_history: VecDeque<String>,
    _session: Subscription,
    _events: Option<Subscription>,
}

impl Document {
    fn fail(&mut self, error: &anyhow::Error, cx: &mut Context<Self>) {
        self.notice = Some((document_error(error), Color::Error));
        self.follow = None;
        cx.notify();
    }

    fn target(&self) -> String {
        format!(
            "{} · {}",
            machine(&self.endpoint),
            display_path(&self.endpoint, &self.entry.path)
        )
    }

    fn draft(&self, cx: &App) -> Result<String> {
        let editor = self
            .editor
            .as_ref()
            .ok_or_else(|| anyhow!(t("No text to save.")))?
            .read(cx);
        ensure!(
            editor.buffer().read(cx).len(cx).0 <= TEXT_LIMIT,
            t("Editing is limited to 1 MiB.")
        );
        Ok(editor.text(cx))
    }

    fn set_content(&mut self, content: Content, window: &mut Window, cx: &mut Context<Self>) {
        let rotated = self.mode == Mode::Tail
            && content.mode == Mode::Tail
            && tail_changed(
                &self.original,
                self.entry.size,
                &content.bytes,
                content.entry.size,
            );
        if self.mode == Mode::Tail
            && content.mode == Mode::Tail
            && self.original == content.bytes
            && self.entry == content.entry
        {
            return;
        }
        self.find = None;
        if content.mode != Mode::Tail {
            self.follow = None;
        }
        let focused = self
            .editor
            .as_ref()
            .is_some_and(|editor| editor.focus_handle(cx).is_focused(window));
        self.original = content.bytes;
        self.entry = content.entry;
        self.encoding = content.encoding;
        self.mode = content.mode;
        self.image = content.image;
        self.dirty = false;
        self.editing = false;
        self.review = None;
        self.new_name = None;
        self.notice = rotated.then(|| {
            (
                t("File rotated or truncated. Showing the latest tail.").into(),
                Color::Warning,
            )
        });
        self._events = None;
        self.editor = None;
        if self.mode != Mode::Image {
            let editor = editor(content.text, true, self.mode == Mode::Tail, window, cx);
            self._events = Some(
                cx.subscribe(&editor, |this, editor, event: &EditorEvent, cx| {
                    match event {
                        EditorEvent::Edited { .. } if this.editing => {
                            let editor = editor.read(cx);
                            this.edit_version += 1;
                            this.dirty = editor.buffer().read(cx).len(cx).0 > TEXT_LIMIT
                                || !this
                                    .encoding
                                    .bytes(&editor.text(cx))
                                    .is_ok_and(|bytes| bytes == this.original);
                            this.review = None;
                            cx.emit(());
                        }
                        EditorEvent::SelectionsChanged { .. } => {
                            if this.follow.is_some() && this.has_selection(cx) {
                                this.follow = None;
                                this.task = None;
                            }
                        }
                        _ => return,
                    }
                    cx.notify();
                }),
            );
            if focused {
                window.focus(&editor.focus_handle(cx), cx);
            }
            self.editor = Some(editor);
        }
        cx.emit(());
    }

    fn refresh(&mut self, tail: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.task.is_some() || !self.endpoint.active() {
            return;
        }
        let prompt = self.dirty.then(|| {
            window.prompt(
                PromptLevel::Warning,
                t("Discard the draft and reload?"),
                Some(&self.target()),
                &[t("Cancel"), t("Discard and reload")],
                cx,
            )
        });
        let endpoint = self.endpoint.clone();
        let path = self.entry.path.clone();
        let start = self.edit_version;
        self.task = Some(cx.spawn_in(window, async move |this, cx| {
            if let Some(prompt) = prompt
                && prompt.await != Ok(1)
            {
                this.update(cx, |this, cx| {
                    this.task = None;
                    cx.notify();
                })
                .log_err();
                return;
            }
            let result =
                Tokio::spawn_result(cx, async move { load(&endpoint, &path, tail).await }).await;
            this.update_in(cx, |this, window, cx| {
                this.task = None;
                if this.edit_version != start {
                    this.notice = Some((
                        t("The draft changed. Review it again.").into(),
                        Color::Warning,
                    ));
                } else {
                    match result {
                        Ok(content) => this.set_content(content, window, cx),
                        Err(error) => this.fail(&error, cx),
                    }
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    fn toggle_follow(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.follow.take().is_none() {
            self.find = None;
            self.follow = Some(cx.spawn_in(window, async move |this, cx| {
                loop {
                    cx.background_executor().timer(Duration::from_secs(2)).await;
                    if this
                        .update_in(cx, |this, window, cx| {
                            if this.follow.is_some() && this.mode == Mode::Tail {
                                this.refresh(true, window, cx);
                            }
                        })
                        .is_err()
                    {
                        return;
                    }
                }
            }));
        } else if self.mode == Mode::Tail {
            // Pausing also cancels the in-flight read. Otherwise a late refresh
            // could discard a selection made immediately after pressing Pause.
            self.task = None;
        }
        cx.notify();
    }

    fn change_encoding(&mut self, charset: bool, cx: &mut Context<Self>) {
        if !self.editing || self.task.is_some() || self.review.is_some() {
            return;
        }
        if charset {
            self.encoding.charset = self.encoding.charset.next();
        } else {
            self.encoding.crlf = !self.encoding.crlf;
        }
        self.edit_version += 1;
        self.dirty = !self
            .draft(cx)
            .and_then(|text| self.encoding.bytes(&text))
            .is_ok_and(|bytes| bytes == self.original);
        cx.emit(());
        cx.notify();
    }

    fn resolve_conflict(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.task.is_some() || !self.editing || self.new_name.is_some() {
            return;
        }
        let Some(review) = self.review.take() else {
            return;
        };
        let Some((latest, original)) = review.latest else {
            return;
        };
        self.entry = latest;
        self.original = original;
        self.dirty = review.bytes != self.original;
        self.edit_version += 1;
        self.notice = Some((
            t("Draft kept. Compare it against the current version before writing.").into(),
            Color::Warning,
        ));
        if let Some(editor) = &self.editor {
            window.focus(&editor.focus_handle(cx), cx);
        }
        cx.emit(());
        cx.notify();
    }

    fn compare(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.task.is_some() {
            return;
        }
        let draft = match self.draft(cx) {
            Ok(draft) => draft,
            Err(error) => return self.fail(&error, cx),
        };
        let bytes = match self.encoding.bytes(&draft) {
            Ok(bytes) => bytes,
            Err(error) => return self.fail(&error, cx),
        };
        let expected = self.entry.clone();
        let encoding = self.encoding;
        let original = self.original.clone();
        let endpoint = self.endpoint.clone();
        let task = Tokio::spawn_result(cx, async move {
            let latest = load(&endpoint, &expected.path, false).await?;
            ensure!(
                latest.mode == Mode::Text,
                t("The file can no longer be safely edited.")
            );
            let conflict = latest.entry != expected || latest.bytes != original;
            let (initial, base) = Encoding::parse(&original)
                .ok_or_else(|| anyhow!(t("Cannot decode the opened version.")))?;
            let mut diff =
                tokio::task::spawn_blocking(move || difference(&base, &draft, &latest.text))
                    .await?;
            if initial != encoding || latest.encoding != initial {
                diff = format!(
                    "{} · {}\n{} · {}\n{} · {}\n\n{diff}",
                    t("Opened version"),
                    initial.label(),
                    t("Current version"),
                    latest.encoding.label(),
                    t("Draft"),
                    encoding.label()
                );
            }
            Ok((diff, conflict.then_some((latest.entry, latest.bytes))))
        });
        self.task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| {
                this.task = None;
                match result {
                    Ok((diff, latest))
                        if this
                            .draft(cx)
                            .and_then(|draft| this.encoding.bytes(&draft))
                            .is_ok_and(|current| current == bytes) =>
                    {
                        let conflict = latest.is_some();
                        this.review = Some(Review {
                            view: editor(diff, true, false, window, cx),
                            bytes,
                            conflict,
                            latest,
                        });
                        this.notice = conflict.then(|| {
                            (
                                t("File changed. Compare the versions, save a copy or reload.")
                                    .into(),
                                Color::Warning,
                            )
                        });
                    }
                    Ok(_) => {
                        this.notice = Some((
                            t("The draft changed. Review it again.").into(),
                            Color::Warning,
                        ))
                    }
                    Err(error) => this.fail(&error, cx),
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }
    fn save_local(&mut self, cx: &mut Context<Self>) -> Task<Result<()>> {
        let bytes = match self.draft(cx).and_then(|draft| self.encoding.bytes(&draft)) {
            Ok(bytes) => bytes,
            Err(error) => return Task::ready(Err(error)),
        };
        let picker = cx.prompt_for_new_path(Endpoint::local().home(), Some("draft.txt"));
        cx.spawn(async move |this, cx| {
            let path = picker
                .await
                .map_err(|_| anyhow!(t("Cannot open the destination picker.")))?
                .map_err(|_| anyhow!(t("Cannot open the destination picker.")))?
                .ok_or_else(|| anyhow!(t("Draft not saved.")))?;
            let saved = Tokio::spawn_result(cx, async move {
                write_new_text(&Endpoint::local(), &path, &bytes).await?;
                Ok(bytes)
            })
            .await
            .map_err(|error| anyhow!(document_error(&error)))?;
            this.update(cx, |this, cx| {
                ensure!(
                    this.encoding.bytes(&this.draft(cx)?)? == saved,
                    t("The draft changed. Review it again.")
                );
                this.exported_version = Some(this.edit_version);
                cx.emit(());
                this.notice = Some((
                    t("Local copy saved. The original is unchanged.").into(),
                    Color::Success,
                ));
                cx.notify();
                Ok(())
            })?
        })
    }

    fn save_copy(&mut self, cx: &mut Context<Self>) {
        let task = self.save_local(cx);
        cx.spawn(async move |this, cx| {
            if let Err(error) = task.await {
                this.update(cx, |this, cx| this.fail(&error, cx)).log_err();
            }
        })
        .detach();
    }

    fn write(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.task.is_some() || !self.endpoint.active() {
            return;
        }
        let expected = self.entry.clone();
        let bytes = match self.draft(cx).and_then(|draft| self.encoding.bytes(&draft)) {
            Ok(bytes) => bytes,
            Err(error) => return self.fail(&error, cx),
        };
        let alternate = if let Some(input) = &self.new_name {
            let Some(parent) = expected.path.parent() else {
                return;
            };
            match child_path(parent, &input.read(cx).text(cx)) {
                Ok(path) => Some(path),
                Err(error) => return self.fail(&error, cx),
            }
        } else {
            if self
                .review
                .as_ref()
                .is_none_or(|review| review.conflict || review.bytes != bytes)
            {
                return;
            }
            None
        };
        let path = alternate.as_ref().unwrap_or(&expected.path);
        let mut detail = format!(
            "{} · {}\n{}",
            machine(&self.endpoint),
            display_path(&self.endpoint, path),
            if alternate.is_some() {
                t("Create a new file without replacing an existing file.")
            } else {
                t("Replacement changes the original file and may affect links and metadata.")
            }
        );
        if cfg!(windows) && self.endpoint.is_local() {
            detail.push('\n');
            detail.push_str(crate::local_staging_notice());
        }
        let prompt = window.prompt(
            PromptLevel::Warning,
            t("Confirm file write"),
            Some(&detail),
            &[t("Cancel"), t("Write file")],
            cx,
        );
        let original = self.original.clone();
        let endpoint = self.endpoint.clone();
        if let Some(editor) = &self.editor {
            editor.update(cx, |editor, _| editor.set_read_only(true));
        }
        self.task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = if prompt.await == Ok(1) {
                Some(
                    Tokio::spawn_result(cx, async move {
                        if let Some(path) = alternate {
                            write_new_text(&endpoint, &path, &bytes).await?;
                            Ok(None)
                        } else {
                            let saved =
                                replace_text(&endpoint, &expected, &original, &bytes).await?;
                            Ok(Some((saved, bytes)))
                        }
                    })
                    .await,
                )
            } else {
                None
            };
            this.update_in(cx, |this, window, cx| {
                this.task = None;
                if let Some(editor) = &this.editor {
                    editor.update(cx, |editor, _| editor.set_read_only(!this.editing));
                }
                if let Some(result) = result {
                    this.review = None;
                    match result {
                        Ok(saved) => {
                            if let Some((saved, bytes)) = saved {
                                this.entry = saved;
                                this.original = bytes;
                                this.dirty = false;
                                this.editing = false;
                                if let Some(editor) = &this.editor {
                                    editor.update(cx, |editor, cx| {
                                        editor.set_read_only(true);
                                        cx.notify();
                                    });
                                }
                                this.notice =
                                    Some((t("Saved and verified.").into(), Color::Success));
                            } else {
                                this.exported_version = Some(this.edit_version);
                                this.notice = Some((
                                    t("Copy saved. The original is unchanged.").into(),
                                    Color::Success,
                                ));
                            }
                            this.new_name = None;
                            if let Some(browser) = this.browser.upgrade() {
                                browser.update(cx, |browser, cx| {
                                    browser.refresh_endpoint(this.endpoint.id(), cx)
                                });
                            }
                            window.focus(&this.focus, cx);
                            cx.emit(());
                        }
                        Err(error) => this.fail(&error, cx),
                    }
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    fn share(&self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = &self.editor else { return };
        if self.endpoint.is_local() || self.review.is_some() || private_path(&self.entry.path) {
            return;
        }
        let editor = editor.read(cx);
        if editor.selections.count() != 1 {
            return;
        }
        let range = editor.selections.newest_anchor().range();
        let text = editor
            .buffer()
            .read(cx)
            .snapshot(cx)
            .text_for_range(range)
            .collect::<String>();
        if !text.is_empty() {
            crate::share_selection(
                self.workspace.clone(),
                crate::ops::SelectionSource::File {
                    server: machine(&self.endpoint),
                    path: display_path(&self.endpoint, &self.entry.path),
                },
                text,
                window,
                cx,
            );
        }
    }

    fn has_selection(&self, cx: &App) -> bool {
        self.editor.as_ref().is_some_and(|editor| {
            let editor = editor.read(cx);
            let selection = &editor.selections;
            selection.count() == 1
                && editor
                    .buffer()
                    .read(cx)
                    .snapshot(cx)
                    .text_for_range(selection.newest_anchor().range())
                    .any(|segment| !segment.is_empty())
        })
    }
}

impl Focusable for Document {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}
impl EventEmitter<()> for Document {}
impl Item for Document {
    type Event = ();
    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        format!(
            "{} · {}",
            basename(&self.entry.path),
            machine(&self.endpoint)
        )
        .into()
    }
    fn tab_tooltip_text(&self, _: &App) -> Option<SharedString> {
        Some(self.target().into())
    }
    fn tab_icon(&self, _: &Window, _: &App) -> Option<Icon> {
        Some(Icon::new(if self.mode == Mode::Image {
            IconName::Image
        } else {
            IconName::FileTextOutlined
        }))
    }
    fn show_toolbar(&self) -> bool {
        false
    }
    fn to_item_events(_: &(), emit: &mut dyn FnMut(ItemEvent)) {
        emit(ItemEvent::UpdateTab)
    }
    fn buffer_kind(&self, _: &App) -> ItemBufferKind {
        ItemBufferKind::Singleton
    }
    fn is_dirty(&self, _: &App) -> bool {
        self.dirty && self.exported_version != Some(self.edit_version)
    }
    fn can_save(&self, _: &App) -> bool {
        self.mode == Mode::Text
    }
    fn save(
        &mut self,
        options: SaveOptions,
        _: Entity<Project>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        if options.autosave {
            return Task::ready(Ok(()));
        }
        self.save_local(cx)
    }
    fn reload(
        &mut self,
        _: Entity<Project>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Task<Result<()>> {
        Task::ready(Ok(()))
    }
}

impl Render for Document {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.task.is_some();
        let connected = self.endpoint.active();
        let reviewing = self.review.is_some();
        let tail = self.mode == Mode::Tail;
        let mode = match self.mode {
            Mode::Text if self.editing => t("Draft"),
            Mode::Text => t("Read-only"),
            Mode::Tail => t("Last 128 KiB"),
            Mode::Image => t("Image"),
            Mode::Binary => t("Hex preview · Up to 4 KiB"),
            Mode::Preview => t("Limited preview · Read-only"),
        };
        let title = self.target();
        let production = production(&self.panel, &self.endpoint, cx);
        let mode = if self.mode == Mode::Text {
            format!("{mode} · {}", self.encoding.label())
        } else {
            mode.to_owned()
        };
        v_flex()
            .size_full()
            .overflow_hidden()
            .track_focus(&self.focus)
            .bg(cx.theme().colors().editor_background)
            .child(
                h_flex()
                    .w_full()
                    .flex_none()
                    .px_2()
                    .gap_2()
                    .h_7()
                    .bg(cx.theme().colors().panel_background)
                    .child(
                        Icon::new(if self.endpoint.is_local() {
                            IconName::File
                        } else {
                            IconName::Server
                        })
                        .size(IconSize::Small)
                        .color(if production {
                            Color::Error
                        } else {
                            Color::Accent
                        }),
                    )
                    .when(production, |row| {
                        row.child(
                            Label::new(t("Production"))
                                .size(LabelSize::Small)
                                .color(Color::Error),
                        )
                    })
                    .child(
                        div()
                            .id("target")
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .tooltip(Tooltip::text(title.clone()))
                            .child(
                                Label::new(title)
                                    .single_line()
                                    .truncate()
                                    .size(LabelSize::Small),
                            ),
                    )
                    .child(Label::new(mode).size(LabelSize::Small).color(Color::Muted)),
            )
            .child(
                h_flex()
                    .w_full()
                    .flex_none()
                    .flex_wrap()
                    .px_2()
                    .py_1()
                    .gap_1()
                    .border_b_1()
                    .border_color(cx.theme().colors().border)
                    .when_else(
                        connected,
                        |row| {
                            row.child(
                                Button::new("refresh", t("Reload"))
                                    .disabled(busy)
                                    .start_icon(Icon::new(IconName::RotateCw).size(IconSize::Small))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.refresh(tail, window, cx)
                                    })),
                            )
                        },
                        |row| {
                            row.child(Label::new(t("Disconnected")).color(Color::Warning))
                                .child(Button::new("reconnect", t("Reconnect")).on_click(
                                    cx.listener(|this, _, window, cx| {
                                        this.panel
                                            .update(cx, |panel, cx| {
                                                panel.reconnect(this.endpoint.id(), window, cx)
                                            })
                                            .log_err();
                                    }),
                                ))
                        },
                    )
                    .when(self.mode == Mode::Text && !self.editing, |row| {
                        row.child(
                            Button::new("edit", t("Edit"))
                                .disabled(busy)
                                .start_icon(Icon::new(IconName::Pencil).size(IconSize::Small))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    if let Some(editor) = &this.editor {
                                        this.find = None;
                                        this.editing = true;
                                        editor.update(cx, |editor, cx| {
                                            editor.set_read_only(false);
                                            cx.notify();
                                        });
                                        window.focus(&editor.focus_handle(cx), cx);
                                        cx.notify();
                                    }
                                })),
                        )
                    })
                    .when(
                        !self.editing
                            && !matches!(self.mode, Mode::Image | Mode::Binary)
                            && self.editor.is_some(),
                        |row| {
                            row.child(
                                Button::new("find", t("Find"))
                                    .toggle_state(self.find.is_some())
                                    .disabled(busy)
                                    .start_icon(
                                        Icon::new(IconName::MagnifyingGlass).size(IconSize::Small),
                                    )
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.toggle_find(window, cx)
                                    })),
                            )
                        },
                    )
                    .when(tail, |row| {
                        row.child(Button::new("jump-to-tail", t("Jump to end")).on_click(
                            cx.listener(|this, _, window, cx| {
                                if let Some(editor) = &this.editor {
                                    editor.update(cx, |editor, cx| {
                                        editor.move_to_end(&editor::actions::MoveToEnd, window, cx)
                                    });
                                    window.focus(&editor.focus_handle(cx), cx);
                                }
                            }),
                        ))
                        .child(
                            Button::new(
                                "follow",
                                if self.follow.is_some() {
                                    t("Pause following")
                                } else {
                                    t("Follow log")
                                },
                            )
                            .disabled(!connected)
                            .toggle_state(self.follow.is_some())
                            .on_click(
                                cx.listener(|this, _, window, cx| this.toggle_follow(window, cx)),
                            ),
                        )
                        .when(
                            self.entry.size <= TEXT_LIMIT as u64,
                            |row| {
                                row.child(
                                    Button::new("full-text", t("View full text"))
                                        .disabled(busy || !connected)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.follow = None;
                                            this.refresh(false, window, cx);
                                        })),
                                )
                            },
                        )
                    })
                    .when(
                        !tail
                            && !matches!(self.mode, Mode::Image | Mode::Binary)
                            && !self.editing
                            && self.editor.is_some(),
                        |row| {
                            row.child(
                                Button::new("tail", t("View tail"))
                                    .disabled(busy || !connected)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.refresh(true, window, cx)
                                    })),
                            )
                        },
                    )
                    .when(self.editing && !reviewing, |row| {
                        row.child(
                            Button::new("charset", self.encoding.charset.label())
                                .disabled(busy)
                                .tooltip(Tooltip::text(t("Change text encoding")))
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.change_encoding(true, cx)),
                                ),
                        )
                        .child(
                            Button::new("line-ending", self.encoding.line_ending())
                                .disabled(busy)
                                .tooltip(Tooltip::text(t("Change line endings")))
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.change_encoding(false, cx)),
                                ),
                        )
                    })
                    .when(self.editing, |row| {
                        row.child(
                            Button::new("copy", t("Save local copy…"))
                                .when(cfg!(windows), |button| {
                                    button.tooltip(Tooltip::text(crate::local_staging_notice()))
                                })
                                .disabled(busy)
                                .on_click(cx.listener(|this, _, _, cx| this.save_copy(cx))),
                        )
                        .child(
                            Button::new("save-as", t("Save as new file…"))
                                .disabled(busy || !connected)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    let input = field("", t("New file name"), window, cx);
                                    window.focus(&input.focus_handle(cx), cx);
                                    this.new_name = Some(input);
                                    cx.notify();
                                })),
                        )
                        .when_else(
                            reviewing,
                            |row| {
                                row.child(
                                    Button::new("back", t("Back to draft"))
                                        .disabled(busy)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.review = None;
                                            cx.notify();
                                        })),
                                )
                                .when(
                                    self.review.as_ref().is_some_and(|review| review.conflict),
                                    |row| {
                                        row.child(
                                            Button::new(
                                                "resolve-conflict",
                                                t("Keep draft against current version"),
                                            )
                                            .disabled(busy || !connected || self.new_name.is_some())
                                            .on_click(
                                                cx.listener(|this, _, window, cx| {
                                                    this.resolve_conflict(window, cx)
                                                }),
                                            ),
                                        )
                                    },
                                )
                                .child(
                                    Button::new(
                                        "write",
                                        if self.endpoint.is_local() {
                                            t("Replace original")
                                        } else {
                                            t("Upload changes")
                                        },
                                    )
                                    .style(ButtonStyle::Filled)
                                    .color(Color::Accent)
                                    .disabled(
                                        busy || !connected
                                            || self.new_name.is_some()
                                            || self
                                                .review
                                                .as_ref()
                                                .is_none_or(|review| review.conflict),
                                    )
                                    .on_click(
                                        cx.listener(|this, _, window, cx| this.write(window, cx)),
                                    ),
                                )
                            },
                            |row| {
                                row.child(
                                    Button::new("compare", t("Compare changes"))
                                        .disabled(busy || !connected || !self.dirty)
                                        .start_icon(Icon::new(IconName::Diff).size(IconSize::Small))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.compare(window, cx)
                                        })),
                                )
                            },
                        )
                    })
                    .when(
                        !self.endpoint.is_local()
                            && !reviewing
                            && self.editor.is_some()
                            && !private_path(&self.entry.path),
                        |row| {
                            row.child(
                                Button::new("share-selection", t("Add selection to Agent"))
                                    .disabled(!self.has_selection(cx))
                                    .start_icon(Icon::new(IconName::Sparkle).size(IconSize::Small))
                                    .on_click(
                                        cx.listener(|this, _, window, cx| this.share(window, cx)),
                                    ),
                            )
                        },
                    )
                    .when(busy && self.follow.is_none(), |row| {
                        row.child(
                            Label::new(t("Working…"))
                                .color(Color::Muted)
                                .size(LabelSize::Small),
                        )
                    }),
            )
            .when_some(self.find.as_ref(), |column, search| {
                column.child(self.find_bar(search, cx))
            })
            .when_some(self.new_name.clone(), |column, input| {
                column.child(
                    h_flex()
                        .w_full()
                        .px_2()
                        .py_1()
                        .gap_1()
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .px_1()
                                .border_1()
                                .border_color(cx.theme().colors().border)
                                .child(input),
                        )
                        .child(Button::new("cancel", t("Cancel")).disabled(busy).on_click(
                            cx.listener(|this, _, _, cx| {
                                this.new_name = None;
                                cx.notify();
                            }),
                        ))
                        .child(
                            Button::new("create", t("Create"))
                                .disabled(busy || !connected)
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.write(window, cx)),
                                ),
                        ),
                )
            })
            .when_some(self.notice.clone(), |column, (notice, color)| {
                column.child(
                    div()
                        .w_full()
                        .px_2()
                        .py_1()
                        .child(Label::new(notice).color(color).size(LabelSize::Small)),
                )
            })
            .when_some(self.image.clone(), |column, image| {
                column.child(
                    div().flex_1().min_h_0().w_full().child(
                        img(ImageSource::Render(image))
                            .size_full()
                            .object_fit(ObjectFit::Contain),
                    ),
                )
            })
            .when_some(
                self.review
                    .as_ref()
                    .map(|review| review.view.clone())
                    .or_else(|| self.editor.clone()),
                |column, editor| column.child(div().flex_1().min_h_0().w_full().child(editor)),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encoding_round_trips_and_rejects_lossy_edits() -> Result<()> {
        let bytes = "\u{feff}中文\r\nsecond\r\n".as_bytes();
        let (encoding, text) = Encoding::parse(bytes).ok_or_else(|| anyhow!("expected UTF-8"))?;
        assert_eq!(text, "中文\nsecond\n");
        assert_eq!(encoding.bytes(&text)?, bytes);
        assert!(Encoding::parse(b"one\r\ntwo\n").is_none());
        assert!(Encoding::parse(b"file\x00data").is_none());
        assert!(Encoding::parse(b"\xff").is_none());
        assert!(encoding.bytes(&"a".repeat(TEXT_LIMIT + 1)).is_err());
        Ok(())
    }

    #[test]
    fn utf16_requires_bom_and_round_trips_unicode_and_line_endings() -> Result<()> {
        for charset in [
            Charset::Utf16Be,
            Charset::Utf16Le,
            Charset::Utf8,
            Charset::Utf8Bom,
        ] {
            for crlf in [false, true] {
                let encoding = Encoding { charset, crlf };
                let input = "中文\n𐐀\n";
                let bytes = encoding.bytes(input)?;
                let (detected, text) =
                    Encoding::parse(&bytes).ok_or_else(|| anyhow!("encoding"))?;
                assert!(detected == encoding);
                assert_eq!(input, text);
                assert_eq!(bytes, detected.bytes(&text)?);
            }
        }
        assert!(Encoding::parse(&[0xff, 0xfe, 0x80]).is_none());
        assert!(Encoding::parse(&[0xff, 0xfe, 0, 0xd8]).is_none());
        Ok(())
    }

    #[tokio::test]
    async fn binary_preview_is_bounded_and_read_only() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().canonicalize()?.join("fixture.bin");
        std::fs::write(&path, vec![0; 16 * 1024])?;
        let preview = load(&Endpoint::local(), &path, false).await?;
        assert!(preview.mode == Mode::Binary);
        assert_eq!(preview.text.lines().count(), 256);
        Ok(())
    }

    #[test]
    fn rotation_detects_changed_overlap_and_truncation() {
        assert!(!tail_changed(b"abc", 3, b"abcdef", 6));
        assert!(!tail_changed(b"abcd", 12, b"cdef", 14));
        assert!(tail_changed(b"abcd", 12, b"xyz", 3));
        assert!(tail_changed(b"abcd", 12, b"xyde", 13));
        assert!(tail_changed(b"abcd", 12, b"abcd", 24));
    }

    #[test]
    fn comparison_exposes_both_external_and_draft_changes() {
        let diff = difference("old\n", "draft\n", "updated\n");
        assert!(
            diff.contains("-old")
                && diff.contains("+draft")
                && diff.contains("+updated")
                && diff.contains("-updated")
        );
    }

    #[tokio::test]
    async fn copy_never_overwrites_and_edits_recheck_contents() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().canonicalize()?.join("note.txt");
        let endpoint = Endpoint::local();
        write_new_text(&endpoint, &path, b"before").await?;
        assert!(write_new_text(&endpoint, &path, b"replace").await.is_err());
        let opened = load(&endpoint, &path, false).await?;
        assert!(opened.mode == Mode::Text);
        assert_eq!(opened.text, "before");
        std::fs::write(&path, b"remote")?;
        assert!(
            replace_text(&endpoint, &opened.entry, &opened.bytes, b"new")
                .await
                .is_err()
        );
        assert_eq!(std::fs::read(&path)?, b"remote");
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn failed_save_as_identifies_a_private_draft() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let root = temporary.path().canonicalize()?;
        let mut command = tokio::process::Command::new("/usr/libexec/sftp-server");
        command.current_dir(&root).args(["-P", "rename"]);
        let endpoint = Endpoint::connect(command, "test".into(), "Test".into()).await?;
        let path = root.join("notes.txt");
        let error = write_new_text(&endpoint, &path, b"draft")
            .await
            .expect_err("rename denied");
        assert!(!path.exists());
        let draft = endpoint
            .list(&root)
            .await?
            .pop()
            .ok_or_else(|| anyhow!("missing draft"))?;
        assert_eq!(draft.mode, Some(0o600));
        assert!(server_core::policy::is_staging_path(&draft.path));
        assert!(document_error(&error).contains(&basename(&draft.path)));
        endpoint.close();
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn huge_sparse_file_reads_only_bounded_head_or_tail() -> Result<()> {
        use std::io::{Seek as _, SeekFrom, Write as _};
        let root = tempfile::tempdir()?;
        let path = root.path().canonicalize()?.join("events.log");
        let mut file = std::fs::File::create(&path)?;
        file.write_all(&vec![b'a'; TAIL_LIMIT])?;
        file.seek(SeekFrom::Start((1_u64 << 32) + 1))?;
        file.write_all(&vec![b'b'; TAIL_LIMIT])?;
        drop(file);
        let endpoint = Endpoint::local();
        let head = load(&endpoint, &path, false).await?;
        let tail = load(&endpoint, &path, true).await?;
        assert!(head.mode == Mode::Preview && tail.mode == Mode::Tail);
        assert_eq!(head.bytes, vec![b'a'; TAIL_LIMIT]);
        assert_eq!(tail.bytes, vec![b'b'; TAIL_LIMIT]);
        Ok(())
    }

    #[test]
    fn image_preview_has_a_decode_limit_and_validates_bytes() -> Result<()> {
        let mut bytes = Cursor::new(Vec::new());
        image::DynamicImage::new_rgba8(2, 2).write_to(&mut bytes, image::ImageFormat::Png)?;
        assert!(decode_image(bytes.get_ref(), image::ImageFormat::Png).is_ok());
        assert!(decode_image(b"invalid", image::ImageFormat::Png).is_err());
        let mut oversized = Cursor::new(Vec::new());
        image::DynamicImage::new_rgba8(MAX_DIMENSION + 1, 1)
            .write_to(&mut oversized, image::ImageFormat::Png)?;
        assert!(decode_image(oversized.get_ref(), image::ImageFormat::Png).is_err());
        Ok(())
    }
    #[gpui::test]
    async fn isolated_browser_navigates_without_exposing_draft_as_project_editor(
        cx: &mut gpui::TestAppContext,
    ) {
        let directory = tempfile::tempdir().expect("temporary root");
        let root = directory.path().canonicalize().expect("root path");
        let left = root.join("left");
        let right = root.join("right");
        let nested = right.join("nested");
        std::fs::create_dir(&left).expect("left folder");
        std::fs::create_dir_all(&nested).expect("nested folder");
        let path = nested.join("settings.txt");
        std::fs::write(&path, b"original").expect("test text");
        cx.executor().allow_parking();
        cx.update(|cx| {
            let settings = settings::SettingsStore::test(cx);
            cx.set_global(settings);
            cx.set_global(db::AppDatabase::test_new());
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            gpui_tokio::init(cx);
            let queue = cx.new(|cx| Queue::new_at(root.join("history"), cx));
            let registry = cx.new(|_| crate::Registry {
                bindings: Vec::new(),
                saving_bindings: false,
                generation: 0,
                queue,
                catalog: Default::default(),
                loaded: true,
                saving: false,
                error: None,
                right: false,
            });
            cx.set_global(crate::Servers(registry));
        });
        let files = fs::FakeFs::new(cx.executor());
        files
            .insert_tree(&left, serde_json::json!({"local.txt":"local"}))
            .await;
        let project = Project::test(files, [left.as_path()], cx).await;
        let (multi, cx) = cx
            .add_window_view(|window, cx| workspace::MultiWorkspace::test_new(project, window, cx));
        let workspace = multi.read_with(cx, |multi, _| multi.workspace().clone());
        workspace.update_in(cx, crate::add_to_workspace);
        let panel = workspace
            .read_with(cx, |workspace, cx| workspace.panel::<ServerPanel>(cx))
            .expect("server panel");
        cx.update(|window, cx| {
            assert_eq!(panel.read(cx).initial_local(cx), left);
            super::super::open(
                panel.downgrade(),
                Endpoint::local(),
                Some(right.clone()),
                window,
                cx,
            );
        });
        cx.run_until_parked();
        let browser = workspace
            .read_with(cx, |workspace, cx| {
                workspace.active_item_as::<FileBrowser>(cx)
            })
            .expect("browser tab");
        cx.condition(&browser, |browser, _| {
            browser.left.ready() && browser.right.ready()
        })
        .await;
        browser.update(cx, |browser, cx| {
            browser.navigate(Side::Right, right.join("missing"), cx);
            browser.navigate(Side::Right, nested.clone(), cx);
        });
        cx.condition(&browser, |browser, _| browser.right.ready())
            .await;
        browser.update_in(cx, |browser, window, cx| {
            assert_eq!(browser.left.folder, left);
            assert_eq!(browser.right.folder, nested);
            let entry = browser.right.listing.row(0).expect("file").clone();
            browser.open_entry(Side::Right, entry, window, cx);
        });
        cx.run_until_parked();
        let document = workspace
            .read_with(cx, |workspace, cx| workspace.active_item_as::<Document>(cx))
            .expect("preview tab");
        cx.condition(&document, |document, _| document.task.is_none())
            .await;
        document.update_in(cx, |document, window, cx| {
            document.editing = true;
            document
                .editor
                .as_ref()
                .expect("text preview")
                .update(cx, |editor, cx| {
                    editor.set_read_only(false);
                    editor.set_text("sentinel", window, cx);
                    editor.select_all(&editor::actions::SelectAll, window, cx);
                });
        });
        cx.condition(&document, |document, _| document.dirty).await;
        assert!(document.read_with(cx, |document, cx| document.has_selection(cx)));
        workspace.read_with(cx, |workspace, cx| {
            assert!(workspace.active_item_as::<Editor>(cx).is_none());
            assert!(
                workspace
                    .active_item(cx)
                    .expect("active draft")
                    .project_entry_ids(cx)
                    .is_empty()
            );
        });
        std::fs::write(&path, b"concurrent").expect("external change");
        document.update_in(cx, |document, window, cx| document.compare(window, cx));
        cx.condition(&document, |document, _| document.task.is_none())
            .await;
        document.read_with(cx, |document, cx| {
            assert!(
                document
                    .review
                    .as_ref()
                    .is_some_and(|review| review.conflict)
            );
            assert_eq!(document.draft(cx).expect("preserved draft"), "sentinel");
        });
        document.update_in(cx, |document, window, cx| {
            document.resolve_conflict(window, cx);
            assert_eq!(document.original, b"concurrent");
            assert!(document.review.is_none() && document.dirty);
            assert_eq!(document.draft(cx).expect("kept draft"), "sentinel");
            document.compare(window, cx);
        });
        cx.condition(&document, |document, _| document.task.is_none())
            .await;
        document.read_with(cx, |document, _| {
            assert!(
                document
                    .review
                    .as_ref()
                    .is_some_and(|review| !review.conflict)
            );
        });
        assert_eq!(
            std::fs::read(path).expect("preserved external edit"),
            b"concurrent"
        );
    }
}
