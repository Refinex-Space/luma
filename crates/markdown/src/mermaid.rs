use collections::HashMap;
use gpui::{
    AnyElement, App, ClipboardItem, Context, Entity, ImageSource, ParsedSvg, RenderImage,
    SMOOTH_SVG_SCALE_FACTOR, ScrollDelta, ScrollEvent, ScrollHandle, Size, Stateful, Task, Window,
    img, size,
};
use std::collections::BTreeMap;
use std::ops::Range;
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use ui::{CopyButton, ScrollAxes, Scrollbars, TintColor, Tooltip, WithScrollbar, prelude::*};

use crate::parser::{CodeBlockKind, MarkdownEvent, MarkdownTag};
use settings::Settings as _;
use theme_settings::ThemeSettings;

use super::{
    CopyButtonVisibility, ImageClickCallback, Markdown, MarkdownStyle, MermaidZoomCallback,
    ParsedMarkdown,
};

type MermaidDiagramCache = HashMap<ParsedMarkdownMermaidDiagramContents, Arc<CachedMermaidDiagram>>;

/// Per scroll tick, zoom changes by 10 percentage points, regardless of how
/// large a delta the platform reports for the tick.
const MERMAID_ZOOM_STEP: f32 = 0.1;
/// How many pixels of precise (trackpad) scroll make up one zoom tick.
const PIXELS_PER_ZOOM_TICK: f32 = 20.0;

const MAX_AGENT_DIAGRAMS: usize = 8;
const MAX_DIAGRAM_BYTES: usize = 32 * 1024;
const MAX_DIAGRAM_LINES: usize = 256;
const MAX_SVG_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug)]
enum PreviewError {
    TooLarge,
    Unsupported,
}

impl std::fmt::Display for PreviewError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooLarge => f.write_str("Mermaid preview exceeds limits"),
            Self::Unsupported => f.write_str("Unsupported Mermaid content"),
        }
    }
}

impl std::error::Error for PreviewError {}

fn validate_agent_diagram(source: &str) -> Result<(), PreviewError> {
    if source.len() > MAX_DIAGRAM_BYTES
        || source.lines().count() > MAX_DIAGRAM_LINES
        || source.matches([';', '>', '&']).count() > 512
    {
        return Err(PreviewError::TooLarge);
    }
    Ok(())
}

fn fits_raster_budget(width: f32, height: f32, scale: f32) -> bool {
    let width = (width * SMOOTH_SVG_SCALE_FACTOR * scale).ceil();
    let height = (height * SMOOTH_SVG_SCALE_FACTOR * scale).ceil();
    (1.0..=4096.0).contains(&width)
        && (1.0..=4096.0).contains(&height)
        && width * height <= 8.0 * 1024.0 * 1024.0
}

fn validate_agent_svg(svg: &str, scale: f32) -> Result<(), PreviewError> {
    if svg.len() > MAX_SVG_BYTES {
        return Err(PreviewError::TooLarge);
    }
    // The renderer produces resvg-safe SVG. Reject embedded image nodes before handing
    // that output to GPUI: a default SVG resolver may also accept local file paths.
    let svg = svg.to_ascii_lowercase();
    if svg.contains("<image")
        || svg.contains(":image")
        || svg.contains("<script")
        || svg.contains("<foreignobject")
        || svg.contains("<!entity")
    {
        return Err(PreviewError::Unsupported);
    }
    let root = svg
        .split_once("<svg")
        .and_then(|(_, tag)| tag.split_once('>'))
        .map(|(root, _)| root)
        .ok_or(PreviewError::Unsupported)?;
    let attribute = |name| {
        root.split_once(name)?
            .1
            .split_once('"')
            .map(|(value, _)| value)
    };
    let mut view_box = attribute(" viewbox=\"")
        .unwrap_or_default()
        .split_ascii_whitespace()
        .skip(2);
    let mut dimension = |name| {
        let value =
            attribute(name).and_then(|value| value.trim_end_matches("px").parse::<f32>().ok());
        let extent = view_box.next().and_then(|value| value.parse::<f32>().ok());
        value.or(extent).ok_or(PreviewError::Unsupported)
    };
    if !fits_raster_budget(dimension(" width=\"")?, dimension(" height=\"")?, scale) {
        return Err(PreviewError::TooLarge);
    }
    Ok(())
}

fn agent_error_label(error: &anyhow::Error) -> SharedString {
    match error.downcast_ref::<PreviewError>() {
        Some(PreviewError::TooLarge) => ui::t("Diagram exceeds the preview limits").into(),
        Some(PreviewError::Unsupported) => ui::t("Unsupported diagram content").into(),
        None => {
            let message = ui::t("Diagram unavailable");
            let location = error.to_string();
            if location.starts_with("Mermaid L") {
                format!("{message} · {location}").into()
            } else {
                message.into()
            }
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ParsedMarkdownMermaidDiagram {
    pub(crate) content_range: Range<usize>,
    pub(crate) contents: ParsedMarkdownMermaidDiagramContents,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ParsedMarkdownMermaidDiagramContents {
    pub(crate) contents: SharedString,
    pub(crate) scale: u32,
}

#[derive(Default, Clone)]
pub(crate) struct MermaidState {
    agent_content: bool,
    cache: MermaidDiagramCache,
    order: Vec<ParsedMarkdownMermaidDiagramContents>,
}

struct CachedMermaidDiagram {
    render_image: Arc<OnceLock<anyhow::Result<Arc<RenderImage>>>>,
    parsed_svg: Arc<OnceLock<Arc<ParsedSvg>>>,
    /// The previous raster shown while `render_image` is pending, along with
    /// the scale it was rasterized at, so it can be displayed at the same
    /// logical size as the raster that will replace it.
    fallback_image: Option<(Arc<RenderImage>, f32)>,
    /// The scale, relative to the diagram's natural size, that `render_image`
    /// was (or is being) rasterized at.
    rasterized_scale: f32,
    _task: Task<()>,
}

impl MermaidState {
    pub(crate) fn new(agent_content: bool) -> Self {
        Self {
            agent_content,
            ..Default::default()
        }
    }

    pub(crate) fn clear(&mut self, cx: &mut App) {
        for cached in self.cache.values() {
            cached.drop_images(cx);
        }
        self.cache.clear();
        self.order.clear();
    }

    fn get_fallback_image(
        idx: usize,
        old_order: &[ParsedMarkdownMermaidDiagramContents],
        new_order_len: usize,
        cache: &MermaidDiagramCache,
    ) -> Option<(Arc<RenderImage>, f32)> {
        if old_order.len() != new_order_len {
            return None;
        }

        old_order.get(idx).and_then(|old_content| {
            cache.get(old_content).and_then(|old_cached| {
                old_cached
                    .render_image
                    .get()
                    .and_then(|result| result.as_ref().ok().cloned())
                    .map(|image| (image, old_cached.rasterized_scale))
                    .or_else(|| old_cached.fallback_image.clone())
            })
        })
    }

    pub(crate) fn update(
        &mut self,
        parsed: &ParsedMarkdown,
        zoom_for_offset: impl Fn(usize) -> f32,
        cx: &mut Context<Markdown>,
    ) {
        let mut new_order = Vec::new();
        let mut source_offsets = Vec::new();
        for (source_offset, mermaid_diagram) in parsed.mermaid_diagrams.iter() {
            new_order.push(mermaid_diagram.contents.clone());
            source_offsets.push(*source_offset);
        }

        for (idx, new_content) in new_order.iter().enumerate() {
            if !self.cache.contains_key(new_content) {
                let fallback = if self.agent_content {
                    None
                } else {
                    Self::get_fallback_image(idx, &self.order, new_order.len(), &self.cache)
                };
                // The cache is keyed by contents, so duplicate diagrams share
                // one entry; if duplicates have different zooms, the zoom of
                // the first occurrence wins.
                let zoom = source_offsets
                    .get(idx)
                    .copied()
                    .map_or(1.0, &zoom_for_offset);
                let entry = if self.agent_content && idx >= MAX_AGENT_DIAGRAMS {
                    CachedMermaidDiagram::too_many()
                } else {
                    CachedMermaidDiagram::new(
                        new_content.clone(),
                        zoom,
                        fallback,
                        self.agent_content,
                        cx,
                    )
                };
                self.cache.insert(new_content.clone(), Arc::new(entry));
            }
        }

        self.order = new_order;
        self.evict_unused(cx);
    }

    pub(crate) fn retain_prefix(&mut self, parsed: &ParsedMarkdown, end: usize, cx: &mut App) {
        self.order
            .truncate(parsed.mermaid_diagrams.range(..end).count());
        self.evict_unused(cx);
    }

    fn evict_unused(&mut self, cx: &mut App) {
        let new_order_set: std::collections::HashSet<_> = self.order.iter().collect();
        self.cache.retain(|content, cached| {
            let keep = new_order_set.contains(content);
            if !keep {
                cached.drop_images(cx);
            }
            keep
        });
    }

    pub(crate) fn has_pending_render(&self) -> bool {
        self.cache
            .values()
            .any(|cached| cached.render_image.get().is_none())
    }

    /// The natural (zoom 1.0) logical size of a diagram, if any raster of it
    /// is available to recover the size from.
    pub(crate) fn natural_size(
        &self,
        contents: &ParsedMarkdownMermaidDiagramContents,
    ) -> Option<Size<Pixels>> {
        let cached = self.cache.get(contents)?;
        let (image, rasterized_scale) = cached
            .render_image
            .get()
            .and_then(|result| result.as_ref().ok())
            .map(|image| (image.clone(), cached.rasterized_scale))
            .or_else(|| cached.fallback_image.clone())?;
        Some(mermaid_base_size(&image, rasterized_scale))
    }

    /// Re-rasterizes a single cached diagram at exactly the scale it is
    /// displayed at (`zoom` times its natural size), reusing the cached
    /// parsed SVG so that neither mermaid layout nor SVG parsing is re-run.
    /// No-ops if the entry is already rasterized at the target scale, or if
    /// it's still mid-render or failed to render.
    pub(crate) fn rerasterize_diagram(
        &mut self,
        contents: &ParsedMarkdownMermaidDiagramContents,
        zoom: f32,
        cx: &mut Context<Markdown>,
    ) {
        // Keep scaling the existing raster when a sharper one would exceed the budget.
        if self.agent_content
            && self.natural_size(contents).is_some_and(|size| {
                !fits_raster_budget(size.width.into(), size.height.into(), zoom)
            })
        {
            return;
        }
        let Some(cached) = self.cache.get_mut(contents) else {
            return;
        };
        let Some(parsed_svg) = cached.parsed_svg.get().cloned() else {
            return;
        };
        let target_scale = zoom;
        if (cached.rasterized_scale - target_scale).abs() < 0.001 {
            return;
        }
        // The old render image lives on as the new entry's fallback, so it
        // must not be dropped here; the old fallback is no longer painted.
        // If the old raster is still pending, keep showing the previous
        // fallback so the diagram doesn't disappear mid-zoom.
        let new_fallback = match cached
            .render_image
            .get()
            .and_then(|result| result.as_ref().ok())
        {
            Some(image) => {
                if let Some((old_fallback, _)) = cached.fallback_image.clone() {
                    cx.drop_image(old_fallback, None);
                }
                Some((image.clone(), cached.rasterized_scale))
            }
            None => cached.fallback_image.clone(),
        };
        let scale_factor = contents.scale as f32 / 100.0 * target_scale;
        *cached = Arc::new(CachedMermaidDiagram::new_from_parsed(
            parsed_svg,
            scale_factor,
            target_scale,
            new_fallback,
            cx,
        ));
    }
}

impl CachedMermaidDiagram {
    fn too_many() -> Self {
        Self {
            render_image: Arc::new(OnceLock::from(Err(PreviewError::TooLarge.into()))),
            parsed_svg: Arc::default(),
            fallback_image: None,
            rasterized_scale: 1.,
            _task: Task::ready(()),
        }
    }

    fn new(
        contents: ParsedMarkdownMermaidDiagramContents,
        zoom: f32,
        fallback_image: Option<(Arc<RenderImage>, f32)>,
        agent_content: bool,
        cx: &mut Context<Markdown>,
    ) -> Self {
        let render_image = Arc::new(OnceLock::<anyhow::Result<Arc<RenderImage>>>::new());
        let parsed_svg = Arc::new(OnceLock::<Arc<ParsedSvg>>::new());
        let svg_renderer = cx.svg_renderer();
        let mermaid_theme = build_mermaid_theme(cx);

        let task = cx.spawn({
            let render_image = render_image.clone();
            let parsed_svg = parsed_svg.clone();
            let fallback_image = fallback_image.clone();
            async move |this, cx| {
                let value = cx
                    .background_spawn(async move {
                        if agent_content {
                            validate_agent_diagram(&contents.contents)?;
                        }
                        let svg_string = mermaid_render::render_to_svg(
                            &contents.contents,
                            &mermaid_theme,
                            &svg_renderer,
                        )?;
                        let scale = contents.scale as f32 / 100.0 * zoom;
                        if agent_content {
                            validate_agent_svg(&svg_string, scale)?;
                        }
                        let tree = svg_renderer
                            .parse_svg(svg_string.as_bytes())
                            .map_err(|error| anyhow::anyhow!("{error}"))?;
                        let tree = Arc::new(tree);
                        let image = svg_renderer
                            .render_parsed(&tree, scale)
                            .map_err(|error| anyhow::anyhow!("{error}"))?;
                        anyhow::Ok((tree, image))
                    })
                    .await;
                let value = match value {
                    Ok((tree, image)) => {
                        parsed_svg.set(tree).ok();
                        Ok(image)
                    }
                    Err(error) => Err(error),
                };
                render_image.set(value).ok();
                Self::on_render_complete(this, fallback_image, cx);
            }
        });

        Self {
            render_image,
            parsed_svg,
            fallback_image,
            rasterized_scale: zoom,
            _task: task,
        }
    }

    fn new_from_parsed(
        parsed_svg: Arc<ParsedSvg>,
        scale_factor: f32,
        rasterized_scale: f32,
        fallback_image: Option<(Arc<RenderImage>, f32)>,
        cx: &mut Context<Markdown>,
    ) -> Self {
        let render_image = Arc::new(OnceLock::<anyhow::Result<Arc<RenderImage>>>::new());
        let parsed_svg_cell = Arc::new(OnceLock::new());
        parsed_svg_cell.set(parsed_svg.clone()).ok();
        let svg_renderer = cx.svg_renderer();

        let task = cx.spawn({
            let render_image = render_image.clone();
            let fallback_image = fallback_image.clone();
            async move |this, cx| {
                let value = cx
                    .background_spawn(async move {
                        svg_renderer
                            .render_parsed(&parsed_svg, scale_factor)
                            .map_err(|error| anyhow::anyhow!("{error}"))
                    })
                    .await;
                render_image.set(value).ok();
                Self::on_render_complete(this, fallback_image, cx);
            }
        });

        Self {
            render_image,
            parsed_svg: parsed_svg_cell,
            fallback_image,
            rasterized_scale,
            _task: task,
        }
    }

    fn on_render_complete(
        this: gpui::WeakEntity<Markdown>,
        fallback_image: Option<(Arc<RenderImage>, f32)>,
        cx: &mut gpui::AsyncApp,
    ) {
        this.update(cx, |_, cx| {
            // The fallback will no longer be painted now that the real render
            // is available, so its GPU texture can be released.
            if let Some((fallback_image, _)) = fallback_image {
                cx.drop_image(fallback_image, None);
            }
            cx.notify();
        })
        .ok();
    }

    fn drop_images(&self, cx: &mut App) {
        if let Some(Ok(render_image)) = self.render_image.get() {
            cx.drop_image(render_image.clone(), None);
        }
        if let Some((fallback_image, _)) = self.fallback_image.clone() {
            cx.drop_image(fallback_image, None);
        }
    }

    #[cfg(test)]
    fn new_for_test(
        render_image: Option<Arc<RenderImage>>,
        fallback_image: Option<Arc<RenderImage>>,
        parsed_svg: Option<Arc<ParsedSvg>>,
    ) -> Self {
        let result = Arc::new(OnceLock::new());
        if let Some(render_image) = render_image {
            let _ = result.set(Ok(render_image));
        }
        let parsed_svg_cell = Arc::new(OnceLock::new());
        if let Some(parsed_svg) = parsed_svg {
            let _ = parsed_svg_cell.set(parsed_svg);
        }
        Self {
            render_image: result,
            parsed_svg: parsed_svg_cell,
            fallback_image: fallback_image.map(|image| (image, 1.0)),
            rasterized_scale: 1.0,
            _task: Task::ready(()),
        }
    }
}

fn build_mermaid_theme(cx: &Context<Markdown>) -> mermaid_render::MermaidTheme {
    let colors = cx.theme().colors();
    let theme_settings = ThemeSettings::get_global(cx);
    let is_dark = !cx.theme().appearance.is_light();

    let players = cx.theme().players();
    let mut accents = players.0.iter().map(|player| player.cursor).cycle();

    mermaid_render::MermaidTheme {
        dark_mode: is_dark,
        font_family: gpui::font_name_with_fallbacks(
            theme_settings.mermaid_font_family().as_ref(),
            "system-ui",
        )
        .to_string(),
        background: colors.editor_background,
        surface: colors.surface_background,
        container: colors.panel_background,
        border: colors.border,
        text: colors.text,
        error: cx.theme().status().error,
        warning: cx.theme().status().warning,
        accents: std::array::from_fn(|_| accents.next().unwrap_or(colors.text_accent)),
    }
}

fn parse_mermaid_info(info: &str) -> Option<u32> {
    let mut parts = info.split_whitespace();
    if parts.next()? != "mermaid" {
        return None;
    }

    Some(
        parts
            .next()
            .and_then(|scale| scale.parse().ok())
            .unwrap_or(100)
            .clamp(10, 500),
    )
}

pub(crate) fn extract_mermaid_diagrams(
    source: &str,
    events: &[(Range<usize>, MarkdownEvent)],
) -> BTreeMap<usize, ParsedMarkdownMermaidDiagram> {
    let mut mermaid_diagrams = BTreeMap::default();

    for (source_range, event) in events {
        let MarkdownEvent::Start(MarkdownTag::CodeBlock { kind, metadata }) = event else {
            continue;
        };
        if !metadata.is_fenced_closed {
            continue;
        }
        let scale = match kind {
            CodeBlockKind::FencedLang(info) => match parse_mermaid_info(info.as_ref()) {
                Some(scale) => scale,
                None => continue,
            },
            CodeBlockKind::FencedSrc(path_range) => {
                let path = Path::new(path_range.path.as_ref());
                match path.extension().and_then(|ext| ext.to_str()) {
                    Some("mermaid" | "mmd") => 100,
                    _ => continue,
                }
            }
            _ => continue,
        };

        let contents = source[metadata.content_range.clone()]
            .trim_suffix('\n')
            .to_string();
        mermaid_diagrams.insert(
            source_range.start,
            ParsedMarkdownMermaidDiagram {
                content_range: metadata.content_range.clone(),
                contents: ParsedMarkdownMermaidDiagramContents {
                    contents: contents.into(),
                    scale,
                },
            },
        );
    }

    mermaid_diagrams
}

/// The natural (zoom 1.0, unfitted) logical size of a diagram, recovered from
/// one of its rasters.
///
/// Mermaid rasters always come from `SvgRenderer::render_parsed`, whose images
/// have a device scale of [`SMOOTH_SVG_SCALE_FACTOR`]; dividing by it and by
/// the scale the raster was made at recovers the natural size, regardless of
/// which raster is currently cached.
fn mermaid_base_size(image: &RenderImage, rasterized_scale: f32) -> Size<Pixels> {
    let device_size = image.size(0);
    let device_scale = SMOOTH_SVG_SCALE_FACTOR * rasterized_scale;
    size(
        px(device_size.width.0 as f32 / device_scale),
        px(device_size.height.0 as f32 / device_scale),
    )
}

fn mermaid_display_size(base_size: Size<Pixels>, display_scale: f32) -> Size<Pixels> {
    size(
        base_size.width * display_scale,
        base_size.height * display_scale,
    )
}

/// The number of zoom ticks represented by a scroll-wheel event.
///
/// A discrete wheel notch arrives as one `Lines` event whose magnitude varies
/// by platform and device (1 or 3 lines are both common), so the delta is
/// clamped to a single tick: every notch is exactly one step. Precise (pixel)
/// deltas from trackpads arrive as many small events, each contributing a
/// fractional tick, so a gesture zooms smoothly at the same overall rate.
fn mermaid_zoom_ticks(delta: ScrollDelta) -> f32 {
    match delta {
        ScrollDelta::Lines(lines) => lines.y,
        ScrollDelta::Pixels(pixels) => f32::from(pixels.y) / PIXELS_PER_ZOOM_TICK,
    }
    .clamp(-1.0, 1.0)
}

fn on_mermaid_zoom_scroll(
    markdown: Entity<Markdown>,
    source_offset: usize,
    on_zoom: Option<MermaidZoomCallback>,
) -> impl Fn(&ScrollEvent, &mut Window, &mut App) + 'static {
    move |event, window, cx| {
        if !(event.modifiers.control || event.modifiers.platform) {
            return;
        }
        let scroll_ticks = mermaid_zoom_ticks(event.delta);
        if scroll_ticks != 0.0 {
            let zoom_changed = markdown.update(cx, |markdown, cx| {
                let current_zoom = markdown.mermaid_zoom_level(source_offset);
                let new_zoom = current_zoom + scroll_ticks * MERMAID_ZOOM_STEP;
                markdown.set_mermaid_zoom_level(source_offset, new_zoom, cx);
                markdown.mermaid_zoom_level(source_offset) != current_zoom
            });
            // Only notify when the zoom actually changed. A no-op zoom (e.g.
            // clamped at the min/max) must not pause tail-following, since that
            // would disable following while still at the bottom.
            if zoom_changed && let Some(on_zoom) = &on_zoom {
                on_zoom(window, cx);
            }
        }
        cx.stop_propagation();
    }
}

pub(crate) fn render_mermaid_diagram(
    parsed: &ParsedMarkdownMermaidDiagram,
    mermaid_state: &MermaidState,
    style: &MarkdownStyle,
    markdown: Entity<Markdown>,
    source_offset: usize,
    showing_code: bool,
    zoom: f32,
    copy_button_visibility: CopyButtonVisibility,
    on_inspect: Option<ImageClickCallback>,
    on_zoom: Option<MermaidZoomCallback>,
    code_view: &mut dyn FnMut() -> AnyElement,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let cached = mermaid_state.cache.get(&parsed.contents);
    let render_result = cached.and_then(|cached| cached.render_image.get());
    let show_interactive =
        copy_button_visibility != CopyButtonVisibility::Hidden && !style.prevent_mouse_interaction;
    let agent_content = mermaid_state.agent_content;

    let code = parsed.contents.contents.clone();

    let mut container = div().group("code_block").relative().w_full().rounded_lg();
    container.style().refine(&style.code_block);

    let image = match render_result {
        Some(Ok(image)) => Some((
            image.clone(),
            cached.map_or(1., |entry| entry.rasterized_scale),
        )),
        None => cached.and_then(|entry| entry.fallback_image.clone()),
        Some(Err(_)) => None,
    };

    if show_interactive {
        let failed = agent_content && render_result.is_some_and(Result::is_err);
        let tabs = render_mermaid_tab_header(
            source_offset,
            showing_code || failed,
            markdown.clone(),
            failed,
            agent_content.then(|| cx.theme().colors().border_focused),
        );
        if agent_content {
            let diagram = render_result
                .and_then(|result| result.as_ref().ok())
                .filter(|_| !showing_code)
                .cloned();
            container = container.child(
                h_flex()
                    .w_full()
                    .flex_wrap()
                    .justify_between()
                    .mb_1()
                    .child(tabs.mb_0())
                    .child(agent_mermaid_actions(
                        &markdown,
                        source_offset,
                        code.clone(),
                        diagram,
                        on_inspect.clone(),
                        on_zoom.clone(),
                    )),
            );
        } else {
            container = container.child(tabs);
        }
    }
    let body = if let Some((image, scale)) = image.as_ref().filter(|_| !showing_code) {
        let scroll = markdown.update(cx, |markdown, _| {
            markdown.mermaid_scroll_handle(source_offset)
        });
        // The first layout establishes the available width. Re-evaluate fit
        // once the real sidebar has measured the diagram.
        if agent_content && scroll.bounds().size.width == px(0.) {
            let diagram = markdown.clone();
            window.on_next_frame(move |_, cx| {
                diagram.update(cx, |_, cx| cx.notify());
            });
        }
        let natural = mermaid_base_size(image, *scale);
        let size = mermaid_display_size(natural, zoom);
        let diagram = img(ImageSource::Render(image.clone())).with_fallback(|| {
            Label::new(ui::t("Failed to Load Mermaid Diagram")).into_any_element()
        });
        let diagram = if agent_content
            && natural.height > px(0.)
            && markdown
                .read(cx)
                .mermaid_views
                .get(&source_offset)
                .is_some_and(|view| view.zoomed_to_fit)
        {
            // Image computes an absolute intrinsic height when given auto. Let
            // the layout engine reserve the fitted rectangle on its first pass,
            // before a scroll handle has reported the measured sidebar width.
            div()
                .relative()
                .w_full()
                .max_w(natural.width)
                .aspect_ratio(natural.width / natural.height)
                .child(diagram.absolute().size_full())
                .into_any_element()
        } else {
            diagram.w(size.width).h(size.height).into_any_element()
        };
        let diagram = mermaid_scroll_container(
            markdown.clone(),
            source_offset,
            &scroll,
            on_zoom.clone(),
            agent_content,
        )
        .debug_selector(move || format!("mermaid-preview-{source_offset}"))
        .child(diagram)
        .into_any_element();
        with_mermaid_horizontal_scrollbar(source_offset, &scroll, diagram, window, cx)
    } else {
        if (!showing_code || agent_content) && show_interactive {
            match render_result {
                Some(Err(error)) if agent_content => {
                    container = container.child(
                        div()
                            .debug_selector(move || format!("mermaid-error-{source_offset}"))
                            .min_w_0()
                            .mb_1()
                            .child(
                                Label::new(agent_error_label(error))
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            ),
                    );
                }
                Some(Err(error)) => {
                    container = container.child(
                        Label::new(if ui::is_chinese() {
                            format!("图表不可用：{error}")
                        } else {
                            format!("Diagram unavailable: {error}")
                        })
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                    );
                }
                None if !showing_code => {
                    container = container.child(
                        Label::new(ui::t("Rendering diagram…"))
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    );
                }
                Some(Ok(_)) | None => {}
            }
        }
        code_view()
    };
    container
        .child(body)
        .when(show_interactive && !agent_content, |container| {
            let inspect = render_result
                .and_then(|result| result.as_ref().ok())
                .filter(|_| !showing_code)
                .cloned()
                .zip(on_inspect);
            container.child(render_mermaid_overlay_controls(
                source_offset,
                code.to_string(),
                (!showing_code && zoom != 1.).then_some(zoom),
                markdown,
                on_zoom,
                inspect,
            ))
        })
        .into_any_element()
}

/// The horizontal scroll container wrapping a mermaid raster. The element id
/// and the [`ScrollHandle`] identity are both stable per source offset so the
/// scroll position survives raster swaps and re-rasters. Diagrams keep their
/// natural (zoomed) size and scroll instead of being crushed via max_w_full
/// (#61051).
fn mermaid_scroll_container(
    markdown: Entity<Markdown>,
    source_offset: usize,
    scroll_handle: &ScrollHandle,
    on_zoom: Option<MermaidZoomCallback>,
    agent_content: bool,
) -> Stateful<Div> {
    let mut container = div()
        .id(ElementId::named_usize(
            "mermaid-diagram-body",
            source_offset,
        ))
        .w_full()
        .when_else(
            agent_content,
            |this| {
                let start = markdown.clone();
                let drag = markdown.clone();
                let finish = {
                    let diagram = markdown.clone();
                    move |_: &gpui::MouseUpEvent, _: &mut Window, cx: &mut App| {
                        diagram.update(cx, |md, _| {
                            if let Some(view) = md.mermaid_views.get_mut(&source_offset) {
                                view.drag = None;
                            }
                        });
                    }
                };
                this.cursor(gpui::CursorStyle::OpenHand)
                    .on_mouse_down(gpui::MouseButton::Left, move |event, _, cx| {
                        start.update(cx, |md, _| {
                            let view = md.mermaid_views.entry(source_offset).or_default();
                            view.drag = Some((event.position, view.scroll_handle.offset()));
                        });
                        cx.stop_propagation();
                    })
                    .on_mouse_move(move |event, _, cx| {
                        if event.pressed_button == Some(gpui::MouseButton::Left) {
                            drag.update(cx, |md, cx| {
                                if let Some(view) = md.mermaid_views.get(&source_offset)
                                    && let Some((origin, offset)) = view.drag
                                {
                                    let x = (offset.x + event.position.x - origin.x)
                                        .clamp(-view.scroll_handle.max_offset().x, px(0.));
                                    view.scroll_handle.set_offset(gpui::point(x, offset.y));
                                    cx.notify();
                                }
                            });
                        }
                    })
                    .on_mouse_up(gpui::MouseButton::Left, finish.clone())
                    .on_mouse_up_out(gpui::MouseButton::Left, finish)
            },
            |this| this.on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation()),
        )
        .overflow_x_scroll()
        .track_scroll(scroll_handle)
        .on_scroll(on_mermaid_zoom_scroll(markdown, source_offset, on_zoom));
    // Without this, gpui maps vertical wheel deltas onto the x axis for
    // x-only scroll containers (see `paint_scroll_listener` in gpui's div),
    // hijacking plain vertical scrolls. Restricting to the actual axis lets
    // vertical deltas propagate to the surrounding view, and means a
    // ctrl+vertical-scroll (zoom gesture) never moves this container either,
    // since its delta.x is zero.
    container.style().restrict_scroll_to_axis = Some(true);
    container
}

fn with_mermaid_horizontal_scrollbar(
    source_offset: usize,
    scroll_handle: &ScrollHandle,
    body: AnyElement,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    // Always show the scrollbar (rather than autohiding) so it's clear a
    // zoomed diagram can be scrolled. It only appears when the content
    // actually overflows, since the thumb isn't drawn when there's nothing to
    // scroll.
    let scrollbars = Scrollbars::always_visible(ScrollAxes::Horizontal)
        .id(("mermaid-diagram-scrollbar", source_offset))
        .tracked_scroll_handle(scroll_handle)
        .with_track_along(
            ScrollAxes::Horizontal,
            cx.theme().colors().editor_background,
        )
        .notify_content();

    div()
        .w_full()
        .custom_scrollbars(scrollbars, window, cx)
        .child(body)
        .into_any_element()
}

fn agent_mermaid_actions(
    markdown: &Entity<Markdown>,
    offset: usize,
    source: SharedString,
    image: Option<Arc<RenderImage>>,
    on_inspect: Option<ImageClickCallback>,
    on_zoom: Option<MermaidZoomCallback>,
) -> Div {
    use crate::agent_content::control;
    let zoom = |name, icon, label, step| {
        let diagram = markdown.clone();
        let on_zoom = on_zoom.clone();
        control(markdown, name, offset, icon, label, move |window, cx| {
            let changed = diagram.update(cx, |markdown, cx| {
                let current = markdown.mermaid_zoom_level(offset);
                let next = if step == 0.0 { 0.0 } else { current + step };
                markdown.set_mermaid_zoom_level(offset, next, cx);
                markdown.mermaid_zoom_level(offset) != current
            });
            if changed && let Some(on_zoom) = &on_zoom {
                on_zoom(window, cx);
            }
        })
    };
    let for_copy = markdown.clone();
    h_flex()
        .gap_0p5()
        .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .when(image.is_some(), |bar| {
            bar.child(zoom(
                "agent-mermaid-zoom-out",
                IconName::Dash,
                ui::t("Zoom out"),
                -0.25_f32,
            ))
            .child(zoom(
                "agent-mermaid-zoom-in",
                IconName::Plus,
                ui::t("Zoom in"),
                0.25_f32,
            ))
            .child(zoom(
                "agent-mermaid-fit",
                IconName::RotateCcw,
                ui::t("Fit to window"),
                0.0_f32,
            ))
        })
        .when_some(image.zip(on_inspect), |bar, (image, inspect)| {
            let diagram = markdown.clone();
            bar.child(control(
                markdown,
                "agent-mermaid-inspect",
                offset,
                IconName::Maximize,
                ui::t("Enlarge diagram"),
                move |window, cx| {
                    let current = diagram.read(cx);
                    let rendered = current
                        .parsed_markdown
                        .mermaid_diagrams
                        .get(&offset)
                        .and_then(|parsed| current.mermaid_state.cache.get(&parsed.contents))
                        .and_then(|cached| cached.render_image.get())
                        .and_then(|result| result.as_ref().ok());
                    if rendered.is_some_and(|current| Arc::ptr_eq(current, &image)) {
                        inspect(
                            ImageSource::Render(image.clone()),
                            ui::t("Mermaid diagram").into(),
                            window,
                            cx,
                        );
                    }
                },
            ))
        })
        .child(control(
            markdown,
            "agent-mermaid-copy",
            offset,
            IconName::Copy,
            ui::t("Copy Mermaid source"),
            move |_, cx| {
                let current = for_copy.read(cx);
                if let Some(parsed) = current.parsed_markdown.mermaid_diagrams.get(&offset)
                    && parsed.contents.contents == source
                    && current.source.get(parsed.content_range.clone())
                        == current
                            .parsed_markdown
                            .source
                            .get(parsed.content_range.clone())
                {
                    cx.write_to_clipboard(ClipboardItem::new_string(source.to_string()));
                }
            },
        ))
}

fn render_mermaid_tab_header(
    source_offset: usize,
    showing_code: bool,
    markdown: Entity<Markdown>,
    failed: bool,
    outline: Option<gpui::Hsla>,
) -> Div {
    let preview_id = ElementId::NamedChild(
        Arc::new(ElementId::from((
            "mermaid-tab-preview",
            markdown.entity_id(),
        ))),
        source_offset.to_string().into(),
    );
    let code_id = ElementId::NamedChild(
        Arc::new(ElementId::from(("mermaid-tab-code", markdown.entity_id()))),
        source_offset.to_string().into(),
    );
    let preview_markdown = markdown.clone();
    let code_markdown = markdown;

    h_flex()
        .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .gap_0p5()
        .mb_2p5()
        .child(
            div()
                .debug_selector(move || format!("mermaid-diagram-{source_offset}"))
                .child(
                    Button::new(preview_id, ui::t("Diagram"))
                        .disabled(failed)
                        .tab_index(0_isize)
                        .label_size(LabelSize::Small)
                        .selected_style(
                            outline
                                .map(ButtonStyle::OutlinedCustom)
                                .unwrap_or(ButtonStyle::Tinted(TintColor::Accent)),
                        )
                        .when(outline.is_some(), |button| {
                            // ButtonLike reserves border space from the base style.
                            button
                                .style(ButtonStyle::OutlinedCustom(gpui::transparent_black()))
                                .selected_label_color(Color::Default)
                        })
                        .toggle_state(!showing_code)
                        .on_click(move |_event, _window, cx| {
                            preview_markdown.update(cx, |md, cx| {
                                if md.is_mermaid_showing_code(source_offset) {
                                    md.toggle_mermaid_tab(source_offset);
                                    cx.notify();
                                }
                            });
                        }),
                ),
        )
        .child(
            div()
                .debug_selector(move || format!("mermaid-source-{source_offset}"))
                .child(
                    Button::new(code_id, ui::t("Source code"))
                        .tab_index(0_isize)
                        .label_size(LabelSize::Small)
                        .selected_style(
                            outline
                                .map(ButtonStyle::OutlinedCustom)
                                .unwrap_or(ButtonStyle::Tinted(TintColor::Accent)),
                        )
                        .when(outline.is_some(), |button| {
                            button
                                .style(ButtonStyle::OutlinedCustom(gpui::transparent_black()))
                                .selected_label_color(Color::Default)
                        })
                        .toggle_state(showing_code)
                        .on_click(move |_event, _window, cx| {
                            code_markdown.update(cx, |md, cx| {
                                if !md.is_mermaid_showing_code(source_offset) {
                                    md.toggle_mermaid_tab(source_offset);
                                    cx.notify();
                                }
                            });
                        }),
                ),
        )
}

/// The overlay controls anchored to the top-right corner of a diagram: an
/// optional "Zoom NNN%" readout with a reset button (shown only while zoomed
/// away from the natural size) followed by the hover-revealed copy button.
fn render_mermaid_overlay_controls(
    source_offset: usize,
    code: String,
    zoom: Option<f32>,
    markdown: Entity<Markdown>,
    on_zoom: Option<MermaidZoomCallback>,
    inspect: Option<(Arc<RenderImage>, ImageClickCallback)>,
) -> impl IntoElement {
    h_flex()
        .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .absolute()
        .top_1()
        .right_1()
        .gap_0p5()
        .when_some(zoom, |this, zoom| {
            this.child(render_mermaid_zoom_indicator(
                source_offset,
                zoom,
                markdown.clone(),
                on_zoom,
            ))
        })
        .when_some(inspect, |row, (image, open)| {
            row.child(
                IconButton::new(("inspect-mermaid", source_offset), IconName::Maximize)
                    .icon_size(IconSize::Small)
                    .icon_color(Color::Muted)
                    .visible_on_hover("code_block")
                    .tooltip(Tooltip::text(ui::t("Enlarge diagram")))
                    .on_click(move |_, window, cx| {
                        cx.stop_propagation();
                        open(
                            ImageSource::Render(image.clone()),
                            ui::t("Mermaid diagram").into(),
                            window,
                            cx,
                        );
                    }),
            )
        })
        .child(render_mermaid_copy_button(source_offset, code, markdown))
}

/// A "Zoom NNN%" readout paired with a reset button, styled like the adjacent
/// copy button. Shown only while the diagram is zoomed away from its natural
/// size, so it doubles as an affordance that the zoom can be reset.
fn render_mermaid_zoom_indicator(
    source_offset: usize,
    zoom: f32,
    markdown: Entity<Markdown>,
    on_zoom: Option<MermaidZoomCallback>,
) -> impl IntoElement {
    let percentage = (zoom * 100.0).round() as i32;

    h_flex()
        .gap_0p5()
        .child(
            Label::new(if ui::is_chinese() {
                format!("缩放 {percentage}%")
            } else {
                format!("Zoom {percentage}%")
            })
            .size(LabelSize::Small)
            .color(Color::Muted),
        )
        .child(
            IconButton::new(
                ElementId::named_usize("mermaid-zoom-reset", source_offset),
                IconName::RotateCcw,
            )
            .icon_size(IconSize::Small)
            .icon_color(Color::Muted)
            .tooltip(Tooltip::text(ui::t("Reset Zoom")))
            .on_click(move |_event, window, cx| {
                let zoom_changed = markdown.update(cx, |markdown, cx| {
                    let current_zoom = markdown.mermaid_zoom_level(source_offset);
                    markdown.set_mermaid_zoom_level(source_offset, 1.0, cx);
                    markdown.mermaid_zoom_level(source_offset) != current_zoom
                });
                if zoom_changed && let Some(on_zoom) = &on_zoom {
                    on_zoom(window, cx);
                }
            }),
        )
}

fn render_mermaid_copy_button(
    source_offset: usize,
    code: String,
    markdown: Entity<Markdown>,
) -> impl IntoElement {
    let id = ElementId::NamedChild(
        Arc::new(ElementId::from(("copy-mermaid-code", markdown.entity_id()))),
        source_offset.to_string().into(),
    );

    CopyButton::new(id.clone(), code.clone())
        .visible_on_hover("code_block")
        .custom_on_click({
            move |_window, cx| {
                let id = id.clone();
                markdown.update(cx, |this, cx| {
                    this.copied_code_blocks.insert(id.clone());
                    cx.write_to_clipboard(ClipboardItem::new_string(code.clone()));
                    cx.spawn(async move |this, cx| {
                        cx.background_executor().timer(Duration::from_secs(2)).await;
                        cx.update(|cx| {
                            this.update(cx, |this, cx| {
                                this.copied_code_blocks.remove(&id);
                                cx.notify();
                            })
                        })
                        .ok();
                    })
                    .detach();
                });
            }
        })
}

#[cfg(test)]
mod tests {
    use super::{
        CachedMermaidDiagram, MermaidDiagramCache, MermaidState, ParsedMarkdownMermaidDiagram,
        ParsedMarkdownMermaidDiagramContents, extract_mermaid_diagrams, parse_mermaid_info,
    };
    use crate::{
        CodeBlockRenderer, CopyButtonVisibility, MERMAID_ZOOM_DEBOUNCE, Markdown, MarkdownElement,
        MarkdownOptions, MarkdownStyle, WrapButtonVisibility,
    };
    use collections::HashMap;
    use gpui::{
        Bounds, Context, Entity, IntoElement, Render, RenderImage, TestAppContext, Window, canvas,
        point, size,
    };
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::Arc;
    use std::time::Duration;
    use ui::prelude::*;

    fn ensure_theme_initialized(cx: &mut TestAppContext) {
        cx.update(|cx| {
            if !cx.has_global::<settings::SettingsStore>() {
                settings::init(cx);
            }
            if !cx.has_global::<theme::GlobalTheme>() {
                theme_settings::init(theme::LoadThemes::JustBase, cx);
            }
        });
    }

    /// Renders a [`MarkdownElement`] beneath a throwaway view (mirroring how
    /// elements are always rendered in production) and captures the
    /// [`crate::RenderedText`] produced by its layout. Mermaid diagram bodies
    /// are scroll containers, whose paint requires a current view, so the
    /// element can't be drawn bare with `cx.draw`.
    fn draw_markdown_element(
        markdown: Entity<Markdown>,
        cx: &mut gpui::VisualTestContext,
    ) -> (crate::RenderedText, Option<Bounds<Pixels>>) {
        struct CaptureRenderedText {
            markdown: Entity<Markdown>,
            rendered_text: Rc<RefCell<Option<crate::RenderedText>>>,
            autoscroll: Rc<RefCell<Option<Bounds<Pixels>>>>,
        }

        impl Render for CaptureRenderedText {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let element = MarkdownElement::new(self.markdown.clone(), MarkdownStyle::default())
                    .code_block_renderer(CodeBlockRenderer::Default {
                        copy_button_visibility: CopyButtonVisibility::Hidden,
                        wrap_button_visibility: WrapButtonVisibility::Hidden,
                        border: false,
                    })
                    .on_render({
                        let rendered_text = self.rendered_text.clone();
                        move |text| *rendered_text.borrow_mut() = Some(text)
                    });
                let autoscroll = self.autoscroll.clone();
                div().relative().child(element).child(
                    canvas(
                        move |_, window, _| *autoscroll.borrow_mut() = window.take_autoscroll(),
                        |_, _, _, _| {},
                    )
                    .absolute()
                    .size_full(),
                )
            }
        }

        let rendered_text = Rc::new(RefCell::new(None));
        let autoscroll = Rc::new(RefCell::new(None));
        cx.draw(Default::default(), size(px(600.0), px(600.0)), {
            let rendered_text = rendered_text.clone();
            let autoscroll = autoscroll.clone();
            |_window, cx| {
                cx.new(|_| CaptureRenderedText {
                    markdown,
                    rendered_text,
                    autoscroll,
                })
                .into_any_element()
            }
        });
        let rendered_text = rendered_text.borrow_mut().take();
        let autoscroll = autoscroll.borrow_mut().take();
        (
            rendered_text.expect("markdown element should have been laid out"),
            autoscroll,
        )
    }

    fn render_markdown_with_options(
        markdown: &str,
        options: MarkdownOptions,
        cx: &mut TestAppContext,
    ) -> crate::RenderedText {
        struct TestWindow;

        impl Render for TestWindow {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
            }
        }

        ensure_theme_initialized(cx);

        let (_, cx) = cx.add_window_view(|_, _| TestWindow);
        let markdown = cx.new(|cx| {
            Markdown::new_with_options(markdown.to_string().into(), None, None, options, cx)
        });
        cx.run_until_parked();
        draw_markdown_element(markdown, cx).0
    }

    fn mock_render_image(cx: &mut TestAppContext) -> Arc<RenderImage> {
        cx.update(|cx| {
            cx.svg_renderer()
                .render_single_frame(
                    br#"<svg xmlns="http://www.w3.org/2000/svg" width="1" height="1"></svg>"#,
                    1.0,
                )
                .unwrap()
        })
    }

    fn mermaid_contents(contents: &str) -> ParsedMarkdownMermaidDiagramContents {
        ParsedMarkdownMermaidDiagramContents {
            contents: contents.to_string().into(),
            scale: 100,
        }
    }

    fn mermaid_sequence(diagrams: &[&str]) -> Vec<ParsedMarkdownMermaidDiagramContents> {
        diagrams
            .iter()
            .map(|diagram| mermaid_contents(diagram))
            .collect()
    }

    fn mermaid_fallback(
        new_diagram: &str,
        new_full_order: &[ParsedMarkdownMermaidDiagramContents],
        old_full_order: &[ParsedMarkdownMermaidDiagramContents],
        cache: &MermaidDiagramCache,
    ) -> Option<Arc<RenderImage>> {
        let new_content = mermaid_contents(new_diagram);
        let idx = new_full_order
            .iter()
            .position(|diagram| diagram == &new_content)?;
        MermaidState::get_fallback_image(idx, old_full_order, new_full_order.len(), cache)
            .map(|(image, _)| image)
    }

    #[test]
    fn agent_diagram_checks_inputs_and_raster_cost_before_rendering() {
        use super::{fits_raster_budget, validate_agent_diagram, validate_agent_svg};

        assert!(validate_agent_diagram(&"a".repeat(33 * 1024)).is_err());
        assert!(validate_agent_diagram(&"a\n".repeat(257)).is_err());
        assert!(validate_agent_diagram(&"a --> b;".repeat(600)).is_err());
        assert!(validate_agent_svg(r#"<svg width="100%" viewBox="0 0 120 80"></svg>"#, 2.).is_ok());
        assert!(validate_agent_svg(r#"<svg viewBox="0 0 8500 5000"></svg>"#, 1.).is_err());
        assert!(
            validate_agent_svg(
                r#"<svg width="100" height="100"><image href="file:///outside"/></svg>"#,
                1.
            )
            .is_err()
        );
        assert!(
            validate_agent_svg(r#"<svg width="100" height="100"><script/></svg>"#, 1.).is_err()
        );
        assert!(!fits_raster_budget(f32::INFINITY, 10., 1.));
        assert!(!fits_raster_budget(2000., 1800., 1.));
    }

    #[test]
    fn test_parse_mermaid_info() {
        assert_eq!(parse_mermaid_info("mermaid"), Some(100));
        assert_eq!(parse_mermaid_info("mermaid 150"), Some(150));
        assert_eq!(parse_mermaid_info("mermaid 5"), Some(10));
        assert_eq!(parse_mermaid_info("mermaid 999"), Some(500));
        assert_eq!(parse_mermaid_info("rust"), None);
    }

    #[test]
    fn test_extract_mermaid_diagrams_parses_scale() {
        let markdown = "```mermaid 150\ngraph TD;\n```\n\n```rust\nfn main() {}\n```";
        let events =
            crate::parser::parse_markdown_with_options(markdown, false, false, false).events;
        let diagrams = extract_mermaid_diagrams(markdown, &events);

        assert_eq!(diagrams.len(), 1);
        let diagram = diagrams.values().next().unwrap();
        assert_eq!(diagram.contents.contents, "graph TD;");
        assert_eq!(diagram.contents.scale, 150);
    }

    #[test]
    fn test_extract_mermaid_diagrams_with_tilde_fence() {
        let markdown = "~~~mermaid\ngraph TD;\n~~~";
        let events =
            crate::parser::parse_markdown_with_options(markdown, false, false, false).events;
        let diagrams = extract_mermaid_diagrams(markdown, &events);

        assert_eq!(diagrams.len(), 1);
        assert_eq!(
            diagrams
                .values()
                .next()
                .map(|diagram| diagram.contents.contents.as_ref()),
            Some("graph TD;")
        );
    }

    #[test]
    fn test_mermaid_family_detection_is_left_to_the_renderer() {
        let markdown = concat!(
            "```mermaid\n%% comment before the header\nsankey-beta\nA,B,1\n```\n\n",
            "```mermaid\nblock-beta\n```\n\n",
            "```text\nflowchart TD\n    A --> B\n```",
        );
        let events =
            crate::parser::parse_markdown_with_options(markdown, false, false, false).events;
        let diagrams = extract_mermaid_diagrams(markdown, &events);
        let sources: Vec<&str> = diagrams
            .values()
            .map(|diagram| diagram.contents.contents.as_ref())
            .collect();
        assert_eq!(
            sources,
            [
                "%% comment before the header\nsankey-beta\nA,B,1",
                "block-beta"
            ]
        );
    }

    #[gpui::test]
    fn test_mermaid_fallback_on_edit(cx: &mut TestAppContext) {
        let old_full_order = mermaid_sequence(&["graph A", "graph B", "graph C"]);
        let new_full_order = mermaid_sequence(&["graph A", "graph B modified", "graph C"]);

        let svg_b = mock_render_image(cx);

        let mut cache: MermaidDiagramCache = HashMap::default();
        cache.insert(
            mermaid_contents("graph A"),
            Arc::new(CachedMermaidDiagram::new_for_test(
                Some(mock_render_image(cx)),
                None,
                None,
            )),
        );
        cache.insert(
            mermaid_contents("graph B"),
            Arc::new(CachedMermaidDiagram::new_for_test(
                Some(svg_b.clone()),
                None,
                None,
            )),
        );
        cache.insert(
            mermaid_contents("graph C"),
            Arc::new(CachedMermaidDiagram::new_for_test(
                Some(mock_render_image(cx)),
                None,
                None,
            )),
        );

        let fallback =
            mermaid_fallback("graph B modified", &new_full_order, &old_full_order, &cache);

        assert_eq!(fallback.as_ref().map(|image| image.id), Some(svg_b.id));
    }

    #[gpui::test]
    fn test_mermaid_no_fallback_on_add_in_middle(cx: &mut TestAppContext) {
        let old_full_order = mermaid_sequence(&["graph A", "graph C"]);
        let new_full_order = mermaid_sequence(&["graph A", "graph NEW", "graph C"]);

        let mut cache: MermaidDiagramCache = HashMap::default();
        cache.insert(
            mermaid_contents("graph A"),
            Arc::new(CachedMermaidDiagram::new_for_test(
                Some(mock_render_image(cx)),
                None,
                None,
            )),
        );
        cache.insert(
            mermaid_contents("graph C"),
            Arc::new(CachedMermaidDiagram::new_for_test(
                Some(mock_render_image(cx)),
                None,
                None,
            )),
        );

        let fallback = mermaid_fallback("graph NEW", &new_full_order, &old_full_order, &cache);

        assert!(fallback.is_none());
    }

    #[gpui::test]
    fn test_mermaid_fallback_chains_on_rapid_edits(cx: &mut TestAppContext) {
        let old_full_order = mermaid_sequence(&["graph A", "graph B modified", "graph C"]);
        let new_full_order = mermaid_sequence(&["graph A", "graph B modified again", "graph C"]);

        let original_svg = mock_render_image(cx);

        let mut cache: MermaidDiagramCache = HashMap::default();
        cache.insert(
            mermaid_contents("graph A"),
            Arc::new(CachedMermaidDiagram::new_for_test(
                Some(mock_render_image(cx)),
                None,
                None,
            )),
        );
        cache.insert(
            mermaid_contents("graph B modified"),
            Arc::new(CachedMermaidDiagram::new_for_test(
                None,
                Some(original_svg.clone()),
                None,
            )),
        );
        cache.insert(
            mermaid_contents("graph C"),
            Arc::new(CachedMermaidDiagram::new_for_test(
                Some(mock_render_image(cx)),
                None,
                None,
            )),
        );

        let fallback = mermaid_fallback(
            "graph B modified again",
            &new_full_order,
            &old_full_order,
            &cache,
        );

        assert_eq!(
            fallback.as_ref().map(|image| image.id),
            Some(original_svg.id)
        );
    }

    #[gpui::test]
    fn test_mermaid_fallback_with_duplicate_blocks_edit_second(cx: &mut TestAppContext) {
        let old_full_order = mermaid_sequence(&["graph A", "graph A", "graph B"]);
        let new_full_order = mermaid_sequence(&["graph A", "graph A edited", "graph B"]);

        let svg_a = mock_render_image(cx);

        let mut cache: MermaidDiagramCache = HashMap::default();
        cache.insert(
            mermaid_contents("graph A"),
            Arc::new(CachedMermaidDiagram::new_for_test(
                Some(svg_a.clone()),
                None,
                None,
            )),
        );
        cache.insert(
            mermaid_contents("graph B"),
            Arc::new(CachedMermaidDiagram::new_for_test(
                Some(mock_render_image(cx)),
                None,
                None,
            )),
        );

        let fallback = mermaid_fallback("graph A edited", &new_full_order, &old_full_order, &cache);

        assert_eq!(fallback.as_ref().map(|image| image.id), Some(svg_a.id));
    }

    #[gpui::test]
    fn test_mermaid_rerasterize_reuses_parsed_svg(cx: &mut TestAppContext) {
        ensure_theme_initialized(cx);

        let markdown = cx.new(|cx| Markdown::new("".into(), None, None, cx));

        let (parsed_svg, original_image) = markdown.update(cx, |_, cx| {
            let svg_renderer = cx.svg_renderer();
            let parsed_svg = Arc::new(
                svg_renderer
                    .parse_svg(
                        br#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"></svg>"#,
                    )
                    .unwrap(),
            );
            let original_image = svg_renderer.render_parsed(&parsed_svg, 1.0).unwrap();
            (parsed_svg, original_image)
        });

        let contents = mermaid_contents("graph A");
        let mut state = MermaidState::default();
        state.cache.insert(
            contents.clone(),
            Arc::new(CachedMermaidDiagram::new_for_test(
                Some(original_image.clone()),
                None,
                Some(parsed_svg),
            )),
        );

        markdown.update(cx, |_, cx| state.rerasterize_diagram(&contents, 2.0, cx));

        let cached = state.cache.get(&contents).unwrap();
        assert!(
            cached.render_image.get().is_none(),
            "the new raster should still be pending"
        );
        assert_eq!(cached.rasterized_scale, 2.0);
        assert_eq!(
            cached
                .fallback_image
                .as_ref()
                .map(|(image, zoom)| (image.id, *zoom)),
            Some((original_image.id, 1.0)),
            "the old raster should keep being displayed while the new one is pending"
        );

        cx.run_until_parked();

        let cached = state.cache.get(&contents).unwrap();
        let new_image = cached
            .render_image
            .get()
            .expect("render should have completed")
            .as_ref()
            .expect("render should have succeeded");
        let original_size = original_image.size(0);
        let new_size = new_image.size(0);
        assert_eq!(new_size.width.0, original_size.width.0 * 2);
        assert_eq!(new_size.height.0, original_size.height.0 * 2);

        // Re-rasterizing at the zoom the entry is already rasterized at is a
        // no-op.
        let entry_before = Arc::as_ptr(state.cache.get(&contents).unwrap());
        markdown.update(cx, |_, cx| state.rerasterize_diagram(&contents, 2.0, cx));
        assert_eq!(
            Arc::as_ptr(state.cache.get(&contents).unwrap()),
            entry_before
        );
    }

    #[gpui::test]
    fn test_mermaid_zoom_rerasterize_is_debounced(cx: &mut TestAppContext) {
        ensure_theme_initialized(cx);

        let markdown = cx.new(|cx| Markdown::new("".into(), None, None, cx));

        let (parsed_svg, original_image) = markdown.update(cx, |_, cx| {
            let svg_renderer = cx.svg_renderer();
            let parsed_svg = Arc::new(
                svg_renderer
                    .parse_svg(
                        br#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"></svg>"#,
                    )
                    .unwrap(),
            );
            let original_image = svg_renderer.render_parsed(&parsed_svg, 1.0).unwrap();
            (parsed_svg, original_image)
        });

        let contents = mermaid_contents("graph A");
        let source_offset = 0;
        markdown.update(cx, |markdown, _| {
            let parsed = Arc::make_mut(&mut markdown.parsed_markdown);
            parsed.mermaid_diagrams.insert(
                source_offset,
                ParsedMarkdownMermaidDiagram {
                    content_range: 0..contents.contents.len(),
                    contents: contents.clone(),
                },
            );
            markdown.mermaid_state.cache.insert(
                contents.clone(),
                Arc::new(CachedMermaidDiagram::new_for_test(
                    Some(original_image.clone()),
                    None,
                    Some(parsed_svg),
                )),
            );
        });

        let half_debounce = MERMAID_ZOOM_DEBOUNCE / 2;

        markdown.update(cx, |markdown, cx| {
            markdown.set_mermaid_zoom_level(source_offset, 1.5, cx)
        });
        cx.executor().advance_clock(half_debounce);
        cx.run_until_parked();
        markdown.read_with(cx, |markdown, _| {
            let cached = markdown.mermaid_state.cache.get(&contents).unwrap();
            assert_eq!(
                cached.rasterized_scale, 1.0,
                "no re-raster before the debounce elapses"
            );
        });

        // A second zoom change within the debounce window restarts the timer.
        markdown.update(cx, |markdown, cx| {
            markdown.set_mermaid_zoom_level(source_offset, 2.0, cx)
        });
        cx.executor().advance_clock(half_debounce);
        cx.run_until_parked();
        markdown.read_with(cx, |markdown, _| {
            let cached = markdown.mermaid_state.cache.get(&contents).unwrap();
            assert_eq!(
                cached.rasterized_scale, 1.0,
                "the second zoom change should restart the debounce timer"
            );
        });

        cx.executor()
            .advance_clock(half_debounce + Duration::from_millis(1));
        cx.run_until_parked();
        markdown.read_with(cx, |markdown, _| {
            let cached = markdown.mermaid_state.cache.get(&contents).unwrap();
            assert_eq!(cached.rasterized_scale, 2.0);
            let new_image = cached
                .render_image
                .get()
                .expect("render should have completed")
                .as_ref()
                .expect("render should have succeeded");
            let original_size = original_image.size(0);
            let new_size = new_image.size(0);
            assert_eq!(new_size.width.0, original_size.width.0 * 2);
            assert_eq!(new_size.height.0, original_size.height.0 * 2);
        });
    }

    #[test]
    fn test_mermaid_zoom_ticks_is_one_step_per_notch() {
        use gpui::{ScrollDelta, point, px};

        use super::mermaid_zoom_ticks;

        // Discrete wheel notches report varying line counts per platform and
        // device; all must count as exactly one tick.
        for lines in [1.0, 3.0, 5.0] {
            assert_eq!(
                mermaid_zoom_ticks(ScrollDelta::Lines(point(0.0, lines))),
                1.0
            );
            assert_eq!(
                mermaid_zoom_ticks(ScrollDelta::Lines(point(0.0, -lines))),
                -1.0
            );
        }

        // Precise deltas contribute fractional ticks, capped at one tick.
        let half_tick = mermaid_zoom_ticks(ScrollDelta::Pixels(point(px(0.0), px(10.0))));
        assert!(half_tick > 0.0 && half_tick < 1.0);
        assert_eq!(
            mermaid_zoom_ticks(ScrollDelta::Pixels(point(px(0.0), px(500.0)))),
            1.0
        );

        // Horizontal-only scrolling must not zoom.
        assert_eq!(mermaid_zoom_ticks(ScrollDelta::Lines(point(2.0, 0.0))), 0.0);
    }

    #[gpui::test]
    fn test_mermaid_zoom_snap_and_clamp(cx: &mut TestAppContext) {
        let markdown = cx.new(|cx| Markdown::new("".into(), None, None, cx));

        markdown.update(cx, |markdown, cx| {
            // With no raster or layout to compute a fit-to-width scale from,
            // the minimum zoom is 1.0.
            markdown.set_mermaid_zoom_level(0, 0.05, cx);
            assert_eq!(markdown.mermaid_zoom_level(0), 1.0);

            markdown.set_mermaid_zoom_level(0, 10.0, cx);
            assert_eq!(markdown.mermaid_zoom_level(0), 2.0);

            // Values close to 1.0 snap back to the default.
            markdown.set_mermaid_zoom_level(0, 1.04, cx);
            assert_eq!(markdown.mermaid_zoom_level(0), 1.0);

            markdown.set_mermaid_zoom_level(0, 2.0, cx);
            markdown.set_mermaid_zoom_level(0, 0.96, cx);
            assert_eq!(markdown.mermaid_zoom_level(0), 1.0);

            markdown.set_mermaid_zoom_level(0, 1.06, cx);
            assert_eq!(markdown.mermaid_zoom_level(0), 1.06);
        });
    }

    #[gpui::test]
    fn test_mermaid_zoom_to_fit_tracks_container_width(cx: &mut TestAppContext) {
        ensure_theme_initialized(cx);

        let markdown = cx.new(|cx| Markdown::new("".into(), None, None, cx));

        // A raster whose natural (zoom 1.0) width is 200px.
        let (parsed_svg, image) = markdown.update(cx, |_, cx| {
            let svg_renderer = cx.svg_renderer();
            let parsed_svg = Arc::new(
                svg_renderer
                    .parse_svg(
                        br#"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="100"></svg>"#,
                    )
                    .unwrap(),
            );
            let image = svg_renderer.render_parsed(&parsed_svg, 1.0).unwrap();
            (parsed_svg, image)
        });

        let contents = mermaid_contents("graph A");
        let source_offset = 0;
        markdown.update(cx, |markdown, _| {
            let parsed = Arc::make_mut(&mut markdown.parsed_markdown);
            parsed.mermaid_diagrams.insert(
                source_offset,
                ParsedMarkdownMermaidDiagram {
                    content_range: 0..contents.contents.len(),
                    contents: contents.clone(),
                },
            );
            markdown.mermaid_state.cache.insert(
                contents.clone(),
                Arc::new(CachedMermaidDiagram::new_for_test(
                    Some(image),
                    None,
                    Some(parsed_svg),
                )),
            );
            markdown
                .mermaid_views
                .entry(source_offset)
                .or_default()
                .container_width_for_test = Some(px(100.));
        });

        // Zooming out past the floor clamps to fit-to-width (100 / 200).
        markdown.update(cx, |markdown, cx| {
            markdown.set_mermaid_zoom_level(source_offset, 0.05, cx);
            assert_eq!(markdown.mermaid_zoom_level(source_offset), 0.5);
        });

        // A fully zoomed-out diagram stays stuck to fit-to-width when the
        // container is resized.
        markdown.update(cx, |markdown, cx| {
            markdown
                .mermaid_views
                .get_mut(&source_offset)
                .unwrap()
                .container_width_for_test = Some(px(150.));
            assert_eq!(
                markdown.effective_mermaid_zoom_level(source_offset, cx),
                0.75
            );
            assert_eq!(markdown.mermaid_zoom_level(source_offset), 0.75);
        });

        // Zooming in one step starts from the tracked fit-to-width zoom
        // instead of jumping, and stops tracking the container width.
        markdown.update(cx, |markdown, cx| {
            let zoom = markdown.mermaid_zoom_level(source_offset);
            markdown.set_mermaid_zoom_level(source_offset, zoom + 0.1, cx);
            assert!((markdown.mermaid_zoom_level(source_offset) - 0.85).abs() < 1e-5);

            markdown
                .mermaid_views
                .get_mut(&source_offset)
                .unwrap()
                .container_width_for_test = Some(px(100.));
            assert!(
                (markdown.effective_mermaid_zoom_level(source_offset, cx) - 0.85).abs() < 1e-5,
                "a zoom above the floor must not track container resizes"
            );
        });

        // Resetting to the natural size never tracks the container width.
        markdown.update(cx, |markdown, cx| {
            markdown.set_mermaid_zoom_level(source_offset, 1.0, cx);
            markdown
                .mermaid_views
                .get_mut(&source_offset)
                .unwrap()
                .container_width_for_test = Some(px(150.));
            assert_eq!(
                markdown.effective_mermaid_zoom_level(source_offset, cx),
                1.0
            );
        });
    }

    #[gpui::test]
    fn test_mermaid_zoom_retained_across_reparse(cx: &mut TestAppContext) {
        ensure_theme_initialized(cx);

        let source = "```mermaid\ngraph TD;\n```";
        let markdown = cx.new(|cx| {
            Markdown::new_with_options(
                source.into(),
                None,
                None,
                MarkdownOptions {
                    render_mermaid_diagrams: true,
                    ..Default::default()
                },
                cx,
            )
        });
        cx.run_until_parked();

        let source_offset = markdown.read_with(cx, |markdown, _| {
            *markdown
                .parsed_markdown
                .mermaid_diagrams
                .keys()
                .next()
                .expect("the mermaid diagram should have been parsed")
        });
        markdown.update(cx, |markdown, cx| {
            markdown.set_mermaid_zoom_level(source_offset, 2.0, cx)
        });

        // Appending after the diagram keeps its offset, so the zoom is
        // retained across the reparse.
        markdown.update(cx, |markdown, cx| {
            markdown.replace(format!("{source}\n\nmore text"), cx);
        });
        cx.run_until_parked();
        markdown.read_with(cx, |markdown, _| {
            assert_eq!(markdown.mermaid_zoom_level(source_offset), 2.0);
        });

        // Removing the diagram drops its zoom state.
        markdown.update(cx, |markdown, cx| {
            markdown.replace("plain text", cx);
        });
        cx.run_until_parked();
        markdown.read_with(cx, |markdown, _| {
            assert_eq!(markdown.mermaid_zoom_level(source_offset), 1.0);
            assert!(markdown.mermaid_views.is_empty());
        });
    }

    #[gpui::test]
    fn test_mermaid_scroll_handle_retained_across_reparse(cx: &mut TestAppContext) {
        ensure_theme_initialized(cx);

        let source = "```mermaid\ngraph TD;\n```";
        let markdown = cx.new(|cx| {
            Markdown::new_with_options(
                source.into(),
                None,
                None,
                MarkdownOptions {
                    render_mermaid_diagrams: true,
                    ..Default::default()
                },
                cx,
            )
        });
        cx.run_until_parked();

        let source_offset = markdown.read_with(cx, |markdown, _| {
            *markdown
                .parsed_markdown
                .mermaid_diagrams
                .keys()
                .next()
                .expect("the mermaid diagram should have been parsed")
        });
        let scroll_handle = markdown.update(cx, |markdown, _| {
            markdown.mermaid_scroll_handle(source_offset)
        });
        scroll_handle.set_offset(point(px(-42.0), px(0.0)));

        // Appending after the diagram keeps its offset, so the same scroll
        // handle (and thus the scroll position) is retained across the
        // reparse.
        markdown.update(cx, |markdown, cx| {
            markdown.replace(format!("{source}\n\nmore text"), cx);
        });
        cx.run_until_parked();
        let retained_handle = markdown.update(cx, |markdown, _| {
            markdown.mermaid_scroll_handle(source_offset)
        });
        assert_eq!(retained_handle.offset(), point(px(-42.0), px(0.0)));

        // Removing the diagram drops its scroll state.
        markdown.update(cx, |markdown, cx| {
            markdown.replace("plain text", cx);
        });
        cx.run_until_parked();
        markdown.read_with(cx, |markdown, _| {
            assert!(markdown.mermaid_views.is_empty());
        });
    }

    #[gpui::test]
    fn test_mermaid_rendering_replaces_code_block_text(cx: &mut TestAppContext) {
        let rendered = render_markdown_with_options(
            "```mermaid\ngraph TD;\n```",
            MarkdownOptions {
                render_mermaid_diagrams: true,
                ..Default::default()
            },
            cx,
        );

        let text = rendered
            .lines
            .iter()
            .map(|line| line.layout.wrapped_text())
            .collect::<Vec<_>>()
            .join("\n");

        assert!(!text.contains("graph TD;"));
    }

    #[gpui::test]
    fn test_mermaid_source_anchor_maps_inside_block(cx: &mut TestAppContext) {
        struct TestWindow;

        impl Render for TestWindow {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
            }
        }

        ensure_theme_initialized(cx);

        let (_, cx) = cx.add_window_view(|_, _| TestWindow);
        let markdown = cx.new(|cx| {
            Markdown::new_with_options(
                "```mermaid\ngraph TD;\n```".into(),
                None,
                None,
                MarkdownOptions {
                    render_mermaid_diagrams: true,
                    ..Default::default()
                },
                cx,
            )
        });
        cx.run_until_parked();
        let render_image = mock_render_image(cx);
        markdown.update(cx, |markdown, _| {
            let contents = markdown
                .parsed_markdown
                .mermaid_diagrams
                .values()
                .next()
                .unwrap()
                .contents
                .clone();
            markdown.mermaid_state.cache.insert(
                contents.clone(),
                Arc::new(CachedMermaidDiagram::new_for_test(
                    Some(render_image),
                    None,
                    None,
                )),
            );
            markdown.mermaid_state.order = vec![contents];
        });

        let (rendered_text, _) = draw_markdown_element(markdown.clone(), cx);

        let mermaid_diagram = markdown.update(cx, |markdown, _| {
            markdown
                .parsed_markdown
                .mermaid_diagrams
                .values()
                .next()
                .unwrap()
                .clone()
        });
        assert!(
            rendered_text
                .position_for_source_index(mermaid_diagram.content_range.start)
                .is_some()
        );
        assert!(
            rendered_text
                .position_for_source_index(mermaid_diagram.content_range.end.saturating_sub(1))
                .is_some()
        );
    }

    #[gpui::test]
    fn test_search_autoscroll_waits_for_mermaid_render(cx: &mut TestAppContext) {
        ensure_theme_initialized(cx);
        let cx = cx.add_empty_window();
        let source = "héllo\n\n```mermaid\nflowchart TD\nA --> B\n```\n\nneedle";
        let source_index = source.find("needle").expect("search target should exist");
        let markdown = cx.new(|cx| {
            Markdown::new_with_options(
                SharedString::from(source),
                None,
                None,
                MarkdownOptions {
                    render_mermaid_diagrams: true,
                    defer_parsing: true,
                    ..MarkdownOptions::default()
                },
                cx,
            )
        });
        let pending = Arc::new(CachedMermaidDiagram::new_for_test(None, None, None));
        markdown.update(cx, |markdown, cx| {
            markdown
                .mermaid_state
                .cache
                .insert(mermaid_contents("flowchart TD\nA --> B"), pending.clone());
            markdown.request_autoscroll_to_source_index(source_index, cx);
        });

        assert_eq!(draw_markdown_element(markdown.clone(), cx).1, None);
        cx.run_until_parked();
        let (rendered_text, autoscroll) = draw_markdown_element(markdown.clone(), cx);
        assert_eq!(autoscroll, None);
        let target = rendered_text
            .lines
            .iter()
            .find(|line| line.layout.text() == "needle")
            .expect("search target should be rendered");
        assert!(target.layout.bounds().bottom() < px(600.0));
        markdown.read_with(cx, |markdown, _| {
            assert!(!markdown.is_parsing());
            assert!(markdown.has_pending_render());
            assert_eq!(markdown.autoscroll_request, Some(source_index));
        });

        let render_image = cx.update(|_, cx| {
            cx.svg_renderer()
                .render_single_frame(
                    br#"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="1200"></svg>"#,
                    1.0,
                )
                .expect("test diagram should rasterize")
        });
        assert!(pending.render_image.set(Ok(render_image)).is_ok());
        markdown.update(cx, |_, cx| cx.notify());
        let (rendered_text, autoscroll) = draw_markdown_element(markdown.clone(), cx);
        let target = rendered_text
            .lines
            .iter()
            .find(|line| line.layout.text() == "needle")
            .expect("search target should be rendered")
            .layout
            .bounds();
        assert!(target.top() >= px(1200.0));
        let autoscroll = autoscroll.expect("completed diagram should release search autoscroll");
        assert!(autoscroll.top() <= target.top());
        assert!(autoscroll.bottom() >= target.bottom());
        markdown.read_with(cx, |markdown, _| {
            assert!(!markdown.has_pending_render());
            assert_eq!(markdown.autoscroll_request, None);
        });
    }

    #[gpui::test]
    fn test_has_pending_render_until_diagram_completes(cx: &mut TestAppContext) {
        ensure_theme_initialized(cx);
        let markdown = cx.new(|cx| Markdown::new(SharedString::default(), None, None, cx));

        for (source, succeeds) in [("flowchart TD\n  A --> B", true), ("not a diagram", false)] {
            let contents = mermaid_contents(source);
            markdown.update(cx, |markdown, cx| {
                let cached = CachedMermaidDiagram::new(contents.clone(), 1.0, None, false, cx);
                markdown
                    .mermaid_state
                    .cache
                    .insert(contents.clone(), Arc::new(cached));
                assert!(!markdown.is_parsing());
                assert!(markdown.has_pending_render());
            });
            cx.run_until_parked();
            markdown.read_with(cx, |markdown, _| {
                assert!(!markdown.has_pending_render());
                assert_eq!(
                    markdown
                        .mermaid_state
                        .cache
                        .get(&contents)
                        .and_then(|cached| cached.render_image.get())
                        .map(|result| result.is_ok()),
                    Some(succeeds)
                );
            });
        }
    }
    #[gpui::test]
    fn document_code_card_only_offers_source_for_mermaid(cx: &mut TestAppContext) {
        struct TestView {
            markdown: Entity<Markdown>,
            inspected: Rc<std::cell::Cell<bool>>,
            text: Rc<RefCell<Option<crate::RenderedText>>>,
        }
        impl Render for TestView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let inspected = self.inspected.clone();
                let text = self.text.clone();
                div().size_full().child(
                    MarkdownElement::new(self.markdown.clone(), MarkdownStyle::default())
                        .with_document_code_cards()
                        .on_image_click(move |source, name, _, _| {
                            inspected.set(
                                matches!(source, gpui::ImageSource::Render(_))
                                    && name.as_ref() == "Mermaid diagram",
                            );
                        })
                        .on_render(move |result| *text.borrow_mut() = Some(result)),
                )
            }
        }
        ensure_theme_initialized(cx);
        let source = "~~~rust ignore\nlet x = 3;\n~~~\n\n```mermaid\ngraph TD\n A --> B\n```";
        let markdown = cx.new(|cx| {
            Markdown::new_with_options(
                source.into(),
                None,
                None,
                MarkdownOptions {
                    render_mermaid_diagrams: true,
                    ..Default::default()
                },
                cx,
            )
        });
        let inspected = Rc::new(std::cell::Cell::new(false));
        let text = Rc::new(RefCell::new(None));
        let (_, visual) = cx.add_window_view(|_, cx| {
            cx.observe(&markdown, |_, _, cx| cx.notify()).detach();
            TestView {
                markdown: markdown.clone(),
                inspected: inspected.clone(),
                text: text.clone(),
            }
        });
        visual.run_until_parked();
        let click = |visual: &mut gpui::VisualTestContext, selector| {
            let bounds = visual
                .debug_bounds(selector)
                .expect("visible document control");
            visual.simulate_mouse_move(bounds.center(), None, gpui::Modifiers::none());
            visual.simulate_click(bounds.center(), gpui::Modifiers::none());
            visual.run_until_parked();
        };
        let mermaid_offset = source.find("```mermaid").unwrap();
        let diagram_selector = format!("mermaid-diagram-{mermaid_offset}").leak();
        let source_selector = format!("mermaid-source-{mermaid_offset}").leak();
        let text = || {
            text.borrow()
                .as_ref()
                .unwrap()
                .text_for_range(0..source.len())
        };
        assert!(!text().contains("~~~rust"));
        assert!(text().contains("let x = 3;"));
        assert!(
            visual
                .debug_bounds("markdown-code-source-toggle-0")
                .is_none()
        );
        click(visual, source_selector);
        assert!(text().contains("A --> B"));
        click(visual, diagram_selector);
        assert!(!text().contains("A --> B"));
        click(visual, "ICON-Maximize");
        assert!(inspected.get());
    }

    #[gpui::test]
    fn test_mermaid_code_view_is_selectable(cx: &mut TestAppContext) {
        struct TestWindow;
        impl Render for TestWindow {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
            }
        }
        ensure_theme_initialized(cx);
        let source = "é\n\n```mermaid\ngraph TD\nA --> B\nC --> D\n```\n\n😀";
        let (_, cx) = cx.add_window_view(|_, _| TestWindow);
        let markdown = cx.new(|cx| {
            Markdown::new_with_options(
                source.into(),
                None,
                None,
                MarkdownOptions {
                    render_mermaid_diagrams: true,
                    ..Default::default()
                },
                cx,
            )
        });
        cx.run_until_parked();
        let row = source.find("A --> B").unwrap();
        let row = row..row + "A --> B".len();
        let (rendered_text, _) = draw_markdown_element(markdown.clone(), cx);
        assert_eq!(rendered_text.text_for_range(0..source.len()), "é\n😀");
        let emoji = source.find('😀').unwrap();
        let emoji_bounds = rendered_text.bounds_for_source_range(emoji..source.len());
        let separator_and_emoji = rendered_text.source_range_for_utf16_range(1..4);
        assert_eq!(
            rendered_text
                .bounds_for_source_range(separator_and_emoji)
                .first(),
            emoji_bounds.first()
        );

        markdown.update(cx, |markdown, _| {
            markdown.toggle_mermaid_tab(source.find("```").unwrap())
        });
        let (rendered_text, _) = draw_markdown_element(markdown.clone(), cx);
        assert_eq!(rendered_text.text_for_range(row.clone()), "A --> B");
        let whole = rendered_text.text_for_range(0..source.len());
        assert!(whole.starts_with("é\ngraph TD\nA --> B"), "{whole:?}");
        assert!(whole.ends_with("😀"), "{whole:?}");

        let code_line = rendered_text
            .lines
            .iter()
            .find(|line| line.layout.text().starts_with("graph TD"))
            .unwrap();
        let bounds = code_line.layout.bounds();
        let row_y = bounds.top() + code_line.layout.line_height() * 1.5;
        let source_index_at = |x| {
            rendered_text
                .source_index_for_position(point(x, row_y))
                .unwrap_or_else(|source_index| source_index)
        };
        assert_eq!(source_index_at(bounds.left() - px(10.)), row.start);
        assert_eq!(source_index_at(bounds.right() + px(10.)), row.end);
    }
}
