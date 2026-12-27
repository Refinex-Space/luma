use super::thread_view;
use crate::project_path_for_file_link;
use agent_settings::AgentSettings;
use collections::HashSet;
use futures::AsyncReadExt as _;
use gpui::{
    App, AppContext as _, Context, Entity, ImageSource, MouseButton, ObjectFit, RenderImage,
    StyledImage as _, Task, WeakEntity, Window, img,
};
use http_client::{AsyncBody, HttpClient, HttpRequestExt as _, RedirectPolicy, Request};
use lru::LruCache;
use markdown::MarkdownImage;
use project::trusted_worktrees::TrustedWorktrees;
use settings::Settings as _;
use std::{
    cell::RefCell,
    io::{Cursor, Read as _},
    net::ToSocketAddrs as _,
    num::NonZeroUsize,
    path::{Component, Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::Duration,
};
use ui::{Tooltip, prelude::*};
use url::{Host, Url};
use util::ResultExt as _;
use workspace::{ImageInspector, Workspace};

const MAX_IMAGE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_IMAGE_PIXELS: u64 = 16 * 1024 * 1024;

pub(super) fn preview_error(
    image: &gpui::Image,
    dimensions: Option<gpui::Size<u32>>,
) -> Option<&'static str> {
    if image.bytes().len() as u64 > MAX_IMAGE_BYTES
        || dimensions
            .is_some_and(|size| u64::from(size.width) * u64::from(size.height) > MAX_IMAGE_PIXELS)
    {
        return Some(ui::t("Image exceeds the preview size limit"));
    }
    if image.format() == gpui::ImageFormat::Svg
        || dimensions.is_none_or(|size| size.width == 0 || size.height == 0)
    {
        return Some(ui::t("Invalid or unsupported image"));
    }
    None
}

fn encode_preview(image: &RenderImage) -> anyhow::Result<gpui::Image> {
    use anyhow::{Context as _, ensure};
    use image::ImageEncoder as _;
    let size = image.size(0);
    let width = u32::try_from(size.width.0)?;
    let height = u32::try_from(size.height.0)?;
    ensure!(
        width > 0 && height > 0 && u64::from(width) * u64::from(height) <= MAX_IMAGE_PIXELS,
        "image size exceeds clipboard limit"
    );
    let mut bytes = image.as_bytes(0).context("missing image frame")?.to_vec();
    ensure!(
        bytes.len() == width as usize * height as usize * 4,
        "invalid frame size"
    );
    for pixel in bytes.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    let mut png = Vec::new();
    image::codecs::png::PngEncoder::new(&mut png).write_image(
        &bytes,
        width,
        height,
        image::ExtendedColorType::Rgba8,
    )?;
    Ok(gpui::Image::from_bytes(gpui::ImageFormat::Png, png))
}

pub(super) fn inspect_loaded(
    workspace: &WeakEntity<Workspace>,
    source: ImageSource,
    title: SharedString,
    thread: Option<&WeakEntity<acp_thread::AcpThread>>,
    window: &mut Window,
    cx: &mut App,
) {
    let selected = match source {
        ImageSource::Render(image) => image,
        ImageSource::Image(image) => {
            let Some(image) = image.get_render_image(window, cx) else {
                return;
            };
            image
        }
        _ => return,
    };
    let mut gallery = Vec::new();
    let mut pixels = 0u64;
    if let Some(thread) = thread.and_then(WeakEntity::upgrade) {
        // Never enumerate arbitrary links or client resources as a side effect of
        // opening an image. Only the current thread's decoded raster data qualifies.
        let mut candidates = Vec::new();
        for entry in thread.read(cx).entries() {
            match entry {
                acp_thread::AgentThreadEntry::UserMessage(user) => {
                    candidates.extend(user.content.blocks().filter_map(|block| {
                        block.image().and_then(|(image, dimensions)| {
                            preview_error(image, dimensions)
                                .is_none()
                                .then(|| image.clone())
                        })
                    }))
                }
                acp_thread::AgentThreadEntry::AssistantMessage(response)
                    if !response.is_subagent_output =>
                {
                    for chunk in &response.chunks {
                        if let acp_thread::AssistantMessageChunk::Message { block, .. } = chunk {
                            candidates.extend(block.blocks().filter_map(|block| {
                                block.image().and_then(|(image, dimensions)| {
                                    preview_error(image, dimensions)
                                        .is_none()
                                        .then(|| image.clone())
                                })
                            }));
                        }
                    }
                }
                acp_thread::AgentThreadEntry::ToolCall(tool) => {
                    candidates.extend(tool.content().iter().filter_map(|block| {
                        block.image().and_then(|(image, dimensions)| {
                            preview_error(image, dimensions)
                                .is_none()
                                .then(|| image.clone())
                        })
                    }))
                }
                _ => {}
            }
            if candidates.len() >= 32 {
                break;
            }
        }
        for image in candidates.into_iter().take(32) {
            let Some(image) = image.get_render_image(window, cx) else {
                continue;
            };
            let size = image.size(0);
            let count = (size.width.0 as u64).saturating_mul(size.height.0 as u64);
            if count == 0 || count > MAX_IMAGE_PIXELS || pixels + count > 2 * MAX_IMAGE_PIXELS {
                continue;
            }
            pixels += count;
            if !gallery
                .iter()
                .any(|item: &Arc<RenderImage>| item.id == image.id)
            {
                gallery.push(image);
            }
        }
    }
    ImageInspector::open_gallery(
        workspace,
        selected,
        gallery,
        title,
        encode_preview,
        window,
        cx,
    );
}

pub(crate) fn expandable_image(
    card: gpui::Stateful<gpui::Div>,
    workspace: WeakEntity<Workspace>,
    source: ImageSource,
) -> gpui::Stateful<gpui::Div> {
    expandable_thread_image(card, workspace, source, None)
}

pub(super) fn expandable_thread_image(
    card: gpui::Stateful<gpui::Div>,
    workspace: WeakEntity<Workspace>,
    source: ImageSource,
    thread: Option<WeakEntity<acp_thread::AcpThread>>,
) -> gpui::Stateful<gpui::Div> {
    card.cursor_pointer()
        .tab_index(0isize)
        .role(gpui::Role::Button)
        .aria_label(ui::t("Expand image"))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |_, window, cx| {
            cx.stop_propagation();
            inspect_loaded(
                &workspace,
                source.clone(),
                ui::t("Image").into(),
                thread.as_ref(),
                window,
                cx,
            );
        })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ImageError {
    Blocked,
    File,
    Network,
    Http(u16),
    NotImage,
    TooLarge,
    Invalid,
}

impl ImageError {
    fn message(self) -> String {
        match self {
            Self::Blocked => ui::t("Image source blocked").to_owned(),
            Self::File => ui::t("Project image unavailable").to_owned(),
            Self::Network => ui::t("Could not download image").to_owned(),
            Self::Http(404) => ui::t("Image not found (HTTP 404)").to_owned(),
            Self::Http(status) => format!("{} (HTTP {status})", ui::t("Could not download image")),
            Self::NotImage => ui::t("The site did not return an image").to_owned(),
            Self::TooLarge => ui::t("Image exceeds the preview size limit").to_owned(),
            Self::Invalid => ui::t("Invalid or unsupported image").to_owned(),
        }
    }
}

fn web_image_url(destination: &str) -> Option<Url> {
    let url = Url::parse(destination).ok()?;
    if !matches!(url.scheme(), "https" | "http")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
    {
        return None;
    }
    let allowed = match url.host()? {
        Host::Domain(name) => {
            let host = name.trim_end_matches('.');
            host.contains('.')
                && !host.ends_with(".local")
                && !host.ends_with(".internal")
                && !host.contains('*')
                && http_proxy::HostPattern::parse(host).is_ok()
        }
        Host::Ipv4(ip) => !http_proxy::is_forbidden_ip(ip.into()),
        Host::Ipv6(ip) => !http_proxy::is_forbidden_ip(ip.into()),
    };
    allowed.then_some(url)
}

fn project_image_path(
    workspace: &WeakEntity<Workspace>,
    destination: &str,
    cx: &App,
) -> Option<(PathBuf, PathBuf)> {
    let workspace = workspace.upgrade()?;
    let project = workspace.read(cx).project().read(cx);
    if !project.is_local()
        || project.is_shared()
        || TrustedWorktrees::has_restricted_worktrees(&project.worktree_store(), cx)
    {
        return None;
    }
    let decoded = acp_thread::decode_path_escapes(destination);
    let path = Path::new(decoded.as_ref());
    if decoded.contains("://")
        || !crate::mention_set::is_raster_image_path(path)
        || path.components().any(|part| part == Component::ParentDir)
    {
        return None;
    }
    let location = project_path_for_file_link(project, path, cx)?;
    let tree = project.worktree_for_id(location.worktree_id, cx)?;
    let tree = tree.read(cx);
    if !tree.is_local()
        || !tree.is_visible()
        || !location.path.ancestors().all(|part| {
            tree.entry_for_path(part).is_some_and(|entry| {
                !entry.is_external
                    && !entry.is_fifo
                    && !entry.is_private
                    && !entry.is_hidden
                    && entry.canonical_path.is_none()
            })
        })
    {
        return None;
    }
    Some((
        tree.abs_path().to_path_buf(),
        tree.absolutize(&location.path),
    ))
}

fn read_project_image(root: &Path, path: &Path) -> Result<Vec<u8>, ImageError> {
    // The worktree snapshot can lag behind an on-disk symlink replacement.
    let expected = path.strip_prefix(root).map_err(|_| ImageError::Blocked)?;
    let root = root.canonicalize().map_err(|_| ImageError::File)?;
    let path = path.canonicalize().map_err(|_| ImageError::File)?;
    if path != root.join(expected) || !path.starts_with(&root) || !path.is_file() {
        return Err(ImageError::Blocked);
    }
    let file = std::fs::File::open(path).map_err(|_| ImageError::File)?;
    let mut bytes = Vec::new();
    file.take(MAX_IMAGE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| ImageError::File)?;
    Ok(bytes)
}

fn direct_connection(cx: &App) -> bool {
    cx.http_client().proxy().is_none()
        && cx
            .try_global::<client::LocalProxy>()
            .is_some_and(|proxy| proxy.https.is_none() && proxy.http.is_none())
}

fn confirmed_image_proxy(url: &Url, cx: &App) -> bool {
    let Some(settings) = cx.try_global::<client::LocalProxy>() else {
        return false;
    };
    let Some(proxy) = settings.https.as_ref() else {
        return false;
    };
    // Use the application's existing HTTPS route. Unknown or excluded
    // destinations must not silently become unpinned direct downloads.
    cx.http_client().proxy() == Some(proxy)
        && proxy_covers_image(proxy, url, http_client::read_no_proxy_from_env().as_deref())
}

fn proxy_covers_image(proxy: &Url, url: &Url, exclusions: Option<&str>) -> bool {
    let Some(exclusions) = exclusions.filter(|list| !list.trim().is_empty()) else {
        return true;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    // If the proxy protocol cannot be matched against its bypass list,
    // leave the existing manual action available.
    http_proxy::UpstreamProxy::parse(Some(proxy.as_str()), Some(exclusions))
        .is_ok_and(|route| route.is_some_and(|route| !route.bypasses(host, 443)))
}

fn automatic_image_url(url: &Url) -> bool {
    url.scheme() == "https"
        && url.query().is_none()
        && url.fragment().is_none()
        && url.as_str().len() <= 2048
        && Path::new(url.path())
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| {
                ["png", "jpg", "jpeg", "webp", "gif", "apng", "jfif"]
                    .iter()
                    .any(|supported| extension.eq_ignore_ascii_case(supported))
            })
}

async fn download_image(
    client: Arc<dyn HttpClient>,
    mut url: Url,
    direct: bool,
) -> Result<Vec<u8>, ImageError> {
    let pinned = if let Some(Host::Domain(host)) = url.host() {
        let port = url.port_or_known_default().ok_or(ImageError::Blocked)?;
        let addresses = (host, port)
            .to_socket_addrs()
            .map_err(|_| ImageError::Network)?
            .collect::<Vec<_>>();
        if addresses.is_empty()
            || addresses
                .iter()
                .any(|address| http_proxy::is_forbidden_ip(address.ip()))
        {
            return Err(ImageError::Blocked);
        }
        direct.then(|| reqwest_client::PinnedDns {
            host: host.to_owned(),
            addresses,
        })
    } else {
        None
    };
    for _ in 0..=4 {
        url.set_fragment(None);
        let mut request = Request::get(url.as_str())
            .follow_redirects(RedirectPolicy::NoFollow)
            .timeout(Duration::from_secs(15))
            .header("Accept", "image/png,image/jpeg,image/webp,image/gif")
            .header("User-Agent", "Luma")
            .body(AsyncBody::default())
            .map_err(|_| ImageError::Blocked)?;
        if let Some(pinned) = &pinned {
            request.extensions_mut().insert(pinned.clone());
        }
        let mut response = client
            .send(request)
            .await
            .map_err(|_| ImageError::Network)?;
        if response.status().is_redirection() {
            let target = response
                .headers()
                .get("location")
                .and_then(|value| value.to_str().ok())
                .and_then(|location| url.join(location).ok())
                .and_then(|target| web_image_url(target.as_str()))
                .filter(|target| target.origin() == url.origin())
                .ok_or(ImageError::Blocked)?;
            url = target;
            continue;
        }
        if !response.status().is_success() {
            return Err(ImageError::Http(response.status().as_u16()));
        }
        if response
            .headers()
            .get("content-length")
            .and_then(|value| value.to_str().ok())
            .and_then(|length| length.parse::<u64>().ok())
            .is_some_and(|length| length > MAX_IMAGE_BYTES)
        {
            return Err(ImageError::TooLarge);
        }
        let claims_image = response
            .headers()
            .get("content-type")
            .and_then(|header| header.to_str().ok())
            .is_some_and(|mime| mime.to_ascii_lowercase().starts_with("image/"));
        let mut bytes = Vec::new();
        response
            .body_mut()
            .take(MAX_IMAGE_BYTES + 1)
            .read_to_end(&mut bytes)
            .await
            .map_err(|_| ImageError::Network)?;
        if bytes.len() as u64 > MAX_IMAGE_BYTES {
            return Err(ImageError::TooLarge);
        }
        // Some sites return an error document with status 200 and a .jpg path.
        // Keep accepting real images served as application/octet-stream.
        if bytes.is_empty() || (!claims_image && image::guess_format(&bytes).is_err()) {
            return Err(ImageError::NotImage);
        }
        return Ok(bytes);
    }
    Err(ImageError::Blocked)
}

fn decode_image(bytes: &[u8]) -> Result<Arc<RenderImage>, ImageError> {
    if bytes.len() as u64 > MAX_IMAGE_BYTES {
        return Err(ImageError::TooLarge);
    }
    // Only decode raster content. A generic SVG fallback may dereference local hrefs.
    let format = image::guess_format(bytes).map_err(|_| ImageError::Invalid)?;
    let reader = || image::ImageReader::with_format(Cursor::new(bytes), format);
    let (width, height) = reader()
        .into_dimensions()
        .map_err(|_| ImageError::Invalid)?;
    if width.max(height) > 16_384 || u64::from(width) * u64::from(height) > MAX_IMAGE_PIXELS {
        return Err(ImageError::TooLarge);
    }
    // Keep one frame even for animations, so a small downloaded file cannot retain
    // an unbounded sequence of full-size decoded frames in the conversation.
    use image::ImageDecoder as _;
    let mut decoder = reader().into_decoder().map_err(|_| ImageError::Invalid)?;
    let orientation = decoder.orientation().map_err(|_| ImageError::Invalid)?;
    let mut image = image::DynamicImage::from_decoder(decoder).map_err(|_| ImageError::Invalid)?;
    image.apply_orientation(orientation);
    let mut pixels = image.into_rgba8();
    for pixel in pixels.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    Ok(Arc::new(RenderImage::new(vec![image::Frame::new(pixels)])))
}

#[derive(Default)]
struct Preview {
    result: Option<Result<Arc<RenderImage>, ImageError>>,
    task: Option<Task<()>>,
}

impl Preview {
    fn new(cx: &mut Context<Self>) -> Self {
        cx.on_release(|this, cx| {
            if let Some(Ok(image)) = this.result.take() {
                cx.drop_image(image, None);
            }
        })
        .detach();
        Self::default()
    }

    fn local(
        id: impl Into<gpui::ElementId>,
        load: impl FnOnce() -> Result<Arc<RenderImage>, ImageError> + Send + 'static,
        window: &mut Window,
        cx: &mut App,
    ) -> Entity<Self> {
        window.use_keyed_state(id, cx, |window, cx| {
            let mut preview = Self::new(cx);
            let task = cx.background_spawn(async move { load() });
            preview.start(task, None, window, cx);
            preview
        })
    }

    fn start(
        &mut self,
        task: Task<Result<Arc<RenderImage>, ImageError>>,
        open: Option<(WeakEntity<Workspace>, WeakEntity<()>)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let focus = window.focused(cx);
        self.result = None;
        self.task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| {
                if let Some((workspace, visible)) = open
                    && visible.upgrade().is_some()
                    && window.focused(cx) == focus
                    && let Ok(image) = &result
                {
                    inspect_loaded(
                        &workspace,
                        image.clone().into(),
                        ui::t("Image").into(),
                        None,
                        window,
                        cx,
                    );
                }
                this.result = Some(result);
                this.task = None;
                cx.notify();
                window.refresh();
            })
            .log_err();
        }));
        cx.notify();
    }
}

#[derive(Clone)]
pub(super) struct ImageCache {
    previews: Rc<RefCell<LruCache<Url, Entity<Preview>>>>,
    requested: Rc<RefCell<HashSet<u64>>>,
    history_len: usize,
    pub(super) thread: Option<WeakEntity<acp_thread::AcpThread>>,
}

impl Default for ImageCache {
    fn default() -> Self {
        Self::new(0)
    }
}

impl ImageCache {
    pub(super) fn new(history_len: usize) -> Self {
        Self {
            previews: Rc::new(RefCell::new(LruCache::new(
                NonZeroUsize::new(8).unwrap_or(NonZeroUsize::MIN),
            ))),
            requested: Default::default(),
            history_len,
            thread: None,
        }
    }

    fn load(
        &self,
        url: Url,
        open: Option<(WeakEntity<Workspace>, WeakEntity<()>)>,
        window: &mut Window,
        cx: &mut App,
    ) -> Entity<Preview> {
        let client = cx.http_client();
        let direct = direct_connection(cx);
        let preview = cx.new(Preview::new);
        let task = cx.background_spawn({
            let url = url.clone();
            async move { decode_image(&download_image(client, url, direct).await?) }
        });
        self.previews.borrow_mut().put(url, preview.clone());
        preview.update(cx, |preview, cx| preview.start(task, open, window, cx));
        preview
    }

    pub(super) fn renderer(
        &self,
        workspace: &WeakEntity<Workspace>,
        reply_index: Option<usize>,
    ) -> impl Fn(MarkdownImage) -> AnyElement + use<> {
        let cache = self.clone();
        let workspace = workspace.clone();
        move |image| {
            AgentImage {
                new_reply: reply_index.is_some_and(|index| index >= cache.history_len),
                image,
                cache: cache.clone(),
                workspace: workspace.clone(),
            }
            .into_any_element()
        }
    }
}

#[derive(IntoElement)]
struct AgentImage {
    new_reply: bool,
    image: MarkdownImage,
    cache: ImageCache,
    workspace: WeakEntity<Workspace>,
}

impl RenderOnce for AgentImage {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let mut link = self.image.link.as_deref().and_then(web_image_url);
        let content = if let Some(image) = self.image.embedded.clone() {
            let preview = Preview::local(
                ("embedded-image", image.id()),
                move || decode_image(image.bytes()),
                window,
                cx,
            );
            self.show_preview(&preview, cx)
        } else if self.image.destination.starts_with("data:") {
            error_label(ImageError::Invalid)
        } else if let Some(url) = web_image_url(&self.image.destination) {
            link.get_or_insert_with(|| url.clone());
            self.remote(url, window, cx)
        } else if self.image.destination.contains("://") {
            error_label(ImageError::Blocked)
        } else if let Some((root, path)) =
            project_image_path(&self.workspace, &self.image.destination, cx)
        {
            let preview = Preview::local(
                ("project-image", gpui::hash(&path)),
                move || decode_image(&read_project_image(&root, &path)?),
                window,
                cx,
            );
            self.show_preview(&preview, cx)
        } else {
            error_label(ImageError::File)
        };
        h_flex()
            .max_w_full()
            .min_w_0()
            .gap_1()
            .mb_1()
            .child(content)
            .when_some(link.filter(|_| self.image.interactive), |row, link| {
                let label = format!(
                    "{} · {}",
                    ui::t("Open link"),
                    link.origin().ascii_serialization()
                );
                row.child(
                    IconButton::new("image-source", IconName::ArrowUpRight)
                        .aria_label(label.clone())
                        .tooltip(Tooltip::text(label))
                        .on_click(move |_, window, cx| {
                            cx.stop_propagation();
                            thread_view::open_link(
                                link.as_str().to_string().into(),
                                &self.workspace,
                                window,
                                cx,
                            );
                        }),
                )
            })
    }
}

impl AgentImage {
    fn may_auto_load(&self, url: &Url, cx: &App) -> bool {
        self.new_reply
            && self.image.interactive
            && AgentSettings::get_global(cx).auto_load_images
            && automatic_image_url(url)
            && (direct_connection(cx) || confirmed_image_proxy(url, cx))
            && TrustedWorktrees::try_get_global(cx).is_some()
            && self.workspace.upgrade().is_some_and(|workspace| {
                let project = workspace.read(cx).project().read(cx);
                project.is_local()
                    && !project.is_shared()
                    && !TrustedWorktrees::has_restricted_worktrees(&project.worktree_store(), cx)
            })
    }

    fn remote(&self, url: Url, window: &mut Window, cx: &mut App) -> AnyElement {
        let visible = window
            .use_keyed_state(("image-visible", gpui::hash(&url)), cx, |_, _| ())
            .downgrade();
        let preview = self.cache.previews.borrow_mut().get(&url).cloned();
        if preview.is_none() && self.may_auto_load(&url, cx) {
            // A virtualized list may re-render an evicted entry many times. Bound
            // unsolicited requests and never refetch an evicted URL on scroll.
            let mut requested = self.cache.requested.borrow_mut();
            if requested.len() < 64 && requested.insert(gpui::hash(&url)) {
                drop(requested);
                let preview = self.cache.load(url, None, window, cx);
                return self.show_preview(&preview, cx);
            }
        }
        let failure = if let Some(preview) = preview {
            match &preview.read(cx).result {
                Some(Err(error)) => Some(*error),
                _ => return self.show_preview(&preview, cx),
            }
        } else {
            None
        };
        let origin = url.origin().ascii_serialization();
        let caption = self.image.alt_text.as_ref().filter(|text| {
            !text.is_empty()
                && text.len() <= 96
                && text
                    .chars()
                    .all(|c| c.is_alphanumeric() || " -_()（）".contains(c))
        });
        let workspace = self.workspace.clone();
        let cache = self.cache.clone();
        let (selector, button) = if failure.is_some() {
            ("agent-retry-image", ui::t("Retry"))
        } else {
            ("agent-load-image", ui::t("Load image"))
        };
        h_flex()
            .flex_wrap()
            .min_w_0()
            .gap_1()
            .children(failure.map(error_label))
            .child(
                div().debug_selector(move || selector.to_string()).child(
                    Button::new(selector, button)
                        .start_icon(Icon::new(IconName::Image).size(IconSize::Small))
                        .disabled(!self.image.interactive)
                        .on_click(move |_, window, cx| {
                            cx.stop_propagation();
                            cache.load(
                                url.clone(),
                                Some((workspace.clone(), visible.clone())),
                                window,
                                cx,
                            );
                            window.refresh();
                        }),
                ),
            )
            .child(
                Label::new(
                    caption.map_or_else(|| origin.clone(), |text| format!("{origin} · {text}")),
                )
                .color(Color::Muted)
                .size(LabelSize::Small)
                .truncate(),
            )
            .into_any_element()
    }

    fn show_preview(&self, preview: &Entity<Preview>, cx: &App) -> AnyElement {
        match &preview.read(cx).result {
            Some(Ok(image)) => self.thumbnail(ImageSource::Render(image.clone())),
            Some(Err(error)) => error_label(*error),
            None => Label::new(ui::t("Loading…"))
                .color(Color::Muted)
                .size(LabelSize::Small)
                .into_any_element(),
        }
    }

    fn thumbnail(&self, source: ImageSource) -> AnyElement {
        div()
            .id("agent-inline-image")
            .debug_selector(|| "agent-inline-image".into())
            .max_w_full()
            .min_w_0()
            .rounded_md()
            .overflow_hidden()
            .when(self.image.interactive, |view| {
                expandable_thread_image(
                    view,
                    self.workspace.clone(),
                    source.clone(),
                    self.cache.thread.clone(),
                )
            })
            .child(
                img(source)
                    .id("agent-image")
                    .max_w_full()
                    .max_h(rems(24.))
                    .when_some(self.image.width, |image, width| image.w(width))
                    .when_some(self.image.height, |image, height| image.h(height))
                    .object_fit(ObjectFit::ScaleDown)
                    .with_fallback(|| error_label(ImageError::Invalid)),
            )
            .into_any_element()
    }
}

fn error_label(error: ImageError) -> AnyElement {
    div()
        .id("image-error")
        .debug_selector(|| "agent-image-error".into())
        .min_w_0()
        .on_click(|_, _, cx| cx.stop_propagation())
        .child(
            Label::new(error.message())
                .color(Color::Warning)
                .size(LabelSize::Small),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_gallery_rejects_unknown_and_excessive_dimensions_before_decoding() {
        let image = gpui::Image::from_bytes(gpui::ImageFormat::Png, b"abc".to_vec());
        assert_eq!(
            preview_error(&image, None),
            Some(ui::t("Invalid or unsupported image"))
        );
        assert_eq!(
            preview_error(&image, Some(gpui::size(u32::MAX, u32::MAX))),
            Some(ui::t("Image exceeds the preview size limit"))
        );
    }

    #[test]
    fn copying_a_preview_preserves_channels_and_alpha_without_reopening_source() {
        let mut raw = image::RgbaImage::new(2, 1);
        raw.put_pixel(0, 0, image::Rgba([31, 22, 191, 157]));
        raw.put_pixel(1, 0, image::Rgba([43, 76, 99, 255]));
        let preview = RenderImage::new(vec![image::Frame::new(raw)]);
        let png = encode_preview(&preview).expect("encode preview");
        let decoded = image::load_from_memory(png.bytes())
            .expect("read PNG")
            .into_rgba8();
        assert_eq!(decoded.get_pixel(0, 0).0, [191, 22, 31, 157]);
        assert_eq!(decoded.get_pixel(1, 0).0, [99, 76, 43, 255]);
        assert!(encode_preview(&RenderImage::new(Vec::<image::Frame>::new())).is_err());
    }

    #[test]
    fn agent_image_proxy_honors_exclusions_without_direct_fallback() {
        let proxy = Url::parse("http://127.0.0.1:8080").expect("proxy");
        let image = Url::parse("https://cdn.example.com/photo.png").expect("photo");
        assert!(proxy_covers_image(&proxy, &image, None));
        assert!(proxy_covers_image(
            &proxy,
            &image,
            Some("localhost,127.0.0.0/8")
        ));
        for excluded in ["*", "example.com", ".example.com", "cdn.example.com"] {
            assert!(!proxy_covers_image(&proxy, &image, Some(excluded)));
        }
    }

    #[test]
    fn agent_image_automatic_requests_exclude_sensitive_or_unsupported_links() {
        for url in [
            "http://example.com/picture.jpg",
            "https://example.com/picture.png?key=private",
            "https://example.com/picture.svg",
            "https://example.com/article",
            "https://example.com/picture.jpeg#fragment",
            "https://[::ffff:127.0.0.1]/picture.jpg",
            "https://localhost/picture.jpg",
            "https://example.com:8080/picture.jpeg",
        ] {
            assert!(!web_image_url(url).as_ref().is_some_and(automatic_image_url));
        }
        assert!(
            web_image_url("https://example.com/photo.JPG")
                .as_ref()
                .is_some_and(automatic_image_url)
        );
    }

    #[gpui::test]
    async fn agent_image_distinguishes_non_image_responses_from_http_errors() {
        let client = http_client::FakeHttpClient::create(|request| async move {
            let response = http_client::Response::builder();
            Ok(match request.uri().path() {
                "/redirect.jpg" => response
                    .status(302)
                    .header("location", "/text.jpg")
                    .body(AsyncBody::default())?,
                "/text.jpg" => response
                    .status(200)
                    .header("content-type", "application/octet-stream")
                    .body("plain text".into())?,
                "/empty.jpg" => response
                    .status(200)
                    .header("content-type", "image/jpeg")
                    .body(AsyncBody::default())?,
                "/missing.jpg" => response.status(404).body("not found".into())?,
                _ => panic!("unexpected request"),
            })
        });
        for (path, expected) in [
            ("redirect", ImageError::NotImage),
            ("text", ImageError::NotImage),
            ("empty", ImageError::NotImage),
            ("missing", ImageError::Http(404)),
        ] {
            let url = web_image_url(&format!("https://192.0.2.1/{path}.jpg")).expect("image URL");
            assert_eq!(
                download_image(client.clone(), url, true).await,
                Err(expected)
            );
        }
    }

    #[test]
    fn agent_image_resolution_stays_in_the_worktree() {
        let directory = tempfile::tempdir().expect("test directory");
        let root = directory.path().join("worktree");
        std::fs::create_dir(&root).expect("test worktree");
        let outside = directory.path().join("private.png");
        std::fs::write(&outside, b"outside").expect("outside file");
        std::fs::write(root.join("local.png"), b"inside").expect("inside file");
        let resolve = |url: &str| read_project_image(&root, &root.join(url)).ok();
        assert!(resolve("local.png").is_some());
        assert!(web_image_url("https://example.com/picture.png").is_some());
        assert!(resolve("../private.png").is_none());
        assert!(resolve(outside.to_str().expect("absolute path")).is_none());
        assert!(web_image_url("file:///private.png").is_none());
        assert!(web_image_url("http://127.0.0.1/private.png").is_none());
        assert!(web_image_url("https://name@example.com/private.png").is_none());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside, root.join("link.png")).expect("symlink");
            assert!(resolve("link.png").is_none());
        }
    }

    #[gpui::test]
    async fn agent_image_accepts_indexed_project_paths(cx: &mut gpui::TestAppContext) {
        use util::path;
        super::super::tests::init_test(cx);
        let fs = fs::FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            serde_json::json!({
                "image name.png": "",
                "not-an-image.txt": "",
            }),
        )
        .await;
        let project = project::Project::test(fs, [Path::new(path!("/project"))], cx).await;
        let (multi, cx) = cx
            .add_window_view(|window, cx| workspace::MultiWorkspace::test_new(project, window, cx));
        let workspace = multi.read_with(cx, |multi, _| multi.workspace().downgrade());
        cx.update(|_, cx| {
            let path = |input| project_image_path(&workspace, input, cx);
            assert!(path("image%20name.png").is_some());
            assert!(path(path!("/project/image name.png")).is_some());
            assert!(path("not-an-image.txt").is_none());
            assert!(path("missing.png").is_none());
            assert!(path("file:///project/image%20name.png").is_none());
            assert!(path("%2e%2e/image%20name.png").is_none());
        });
    }

    #[gpui::test]
    async fn agent_image_rejects_cross_origin_redirects_and_oversized_responses() {
        let client = http_client::FakeHttpClient::create(|request| async move {
            let response = http_client::Response::builder();
            let response = match request.uri().path() {
                "/redirect" => response
                    .status(302)
                    .header("location", "https://example.com/image"),
                "/private" => response
                    .status(302)
                    .header("location", "http://127.0.0.1/image"),
                "/oversized" => response
                    .status(200)
                    .header("content-length", MAX_IMAGE_BYTES + 1),
                _ => panic!("unexpected follow-up"),
            };
            Ok(response.body(AsyncBody::default())?)
        });
        for (path, error) in [
            ("redirect", ImageError::Blocked),
            ("private", ImageError::Blocked),
            ("oversized", ImageError::TooLarge),
        ] {
            let url = web_image_url(&format!("https://192.0.2.1/{path}")).expect("image URL");
            assert_eq!(download_image(client.clone(), url, true).await, Err(error));
        }
        assert!(matches!(
            decode_image(b"<html>sign in</html>"),
            Err(ImageError::Invalid)
        ));
        assert!(matches!(decode_image(b"<svg/>"), Err(ImageError::Invalid)));
    }
}
