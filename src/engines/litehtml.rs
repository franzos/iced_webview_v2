use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::time::Duration;

use iced::keyboard;
use iced::mouse::{self, Interaction};
use iced::{Point, Rectangle, Size};
use percent_encoding::percent_decode_str;

use super::{Engine, PageType, PixelFormat, ViewId, ViewManager, FRAME_TIME};
use crate::util::resolve_url;
use crate::ImageInfo;

use litehtml::html::decode_data_uri;
use litehtml::pixbuf::PixbufContainer;
use litehtml::selection::Selection;
use litehtml::{
    css_escape_ident, BackgroundLayer, BorderRadiuses, Borders, Color, ConicGradient, Document,
    DocumentContainer, DrawContext, FontDescription, FontHandle, FontMetrics, LinearGradient,
    ListMarker, MediaFeatures, Position, RadialGradient, TextTransform,
};

/// Cap for content-driven pixel buffer height; hostile CSS could otherwise
/// drive multi-gigabyte allocations via huge layout heights.
const MAX_RENDER_HEIGHT_PX: u32 = 32_768;

/// Cap for the pixel buffer in physical pixels, four bytes each.
const MAX_FRAME_BYTES: u32 = 256 << 20;

/// Cap for the page URL and `<base href>`. The key of every relative image contains one of them.
const MAX_BASE_LEN: usize = 2048;

/// iced uploads an image of this size or more in the background, so it shows a few frames late.
const MAX_STRIP_BYTES: u32 = 2 << 20;

/// Browsers apply the overflow of these two to the window, which the widget scrolls.
const USER_CSS: &str = "html, body { overflow: visible !important }";

/// Wrapper around `PixbufContainer` that resolves the URLs of stylesheets and images.
struct WebviewContainer {
    inner: PixbufContainer,
    /// The view's size, which the page is laid out against. The pixmap has the content's height.
    viewport: Size<u32>,
    /// What relative URLs resolve against: the page URL, or the page's first `<base href>`.
    base_url: String,
    has_base: bool,
    caption: String,
    css_cache: RefCell<HashMap<String, String>>,
    /// `data:` images that were decoded, or failed to. litehtml asks again for every element.
    data_images: HashSet<String>,
}

impl WebviewContainer {
    fn new(width: u32, height: u32, scale: f32) -> Self {
        Self {
            inner: PixbufContainer::new_with_scale(width, height, scale),
            viewport: Size::new(width, height),
            base_url: String::new(),
            has_base: false,
            caption: String::new(),
            css_cache: RefCell::new(HashMap::new()),
            data_images: HashSet::new(),
        }
    }

    fn inner(&self) -> &PixbufContainer {
        &self.inner
    }

    fn inner_mut(&mut self) -> &mut PixbufContainer {
        &mut self.inner
    }

    fn set_css_cache(&self, cache: HashMap<String, String>) {
        *self.css_cache.borrow_mut() = cache;
    }

    fn forget_images(&mut self) {
        self.inner.clear_pending_images();
        self.data_images.clear();
    }

    /// The name of an image in `inner`: its address, or `src` if that is a `data:` URL or can't be
    /// resolved.
    fn image_key<'a>(&self, src: &'a str, baseurl: &str) -> Cow<'a, str> {
        let scheme = src.trim_start_matches(|c| c <= ' ').get(..5);
        // An empty `src` would resolve to the stylesheet or page itself.
        if src.is_empty() || scheme.is_some_and(|s| s.eq_ignore_ascii_case("data:")) {
            return src.into();
        }
        let page = Some(self.base_url.as_str()).filter(|url| url.len() <= MAX_BASE_LEN);
        resolve_url(src, baseurl, page.unwrap_or_default())
            .map_or(src.into(), |url| String::from(url).into())
    }
}

// Delegate everything to inner, override import_css, set_base_url, load_image
impl DocumentContainer for WebviewContainer {
    fn create_font(&mut self, descr: &FontDescription) -> (FontHandle, FontMetrics) {
        self.inner.create_font(descr)
    }
    fn delete_font(&mut self, font: FontHandle) {
        self.inner.delete_font(font);
    }
    fn text_width(&self, text: &str, font: FontHandle) -> f32 {
        self.inner.text_width(text, font)
    }
    fn draw_text(
        &mut self,
        hdc: DrawContext,
        text: &str,
        font: FontHandle,
        color: Color,
        pos: Position,
    ) {
        self.inner.draw_text(hdc, text, font, color, pos);
    }
    fn draw_list_marker(&mut self, hdc: DrawContext, marker: &ListMarker) {
        self.inner.draw_list_marker(hdc, marker);
    }
    fn load_image(&mut self, src: &str, baseurl: &str, redraw_on_ready: bool) {
        if self.data_images.contains(src) {
            return;
        }
        if let Some(bytes) = decode_data_uri(src) {
            self.data_images.insert(src.to_string());
            self.inner.load_image_data(src, &bytes);
            return;
        }
        let key = self.image_key(src, baseurl);
        self.inner.load_image(&key, baseurl, redraw_on_ready);
    }
    fn get_image_size(&self, src: &str, baseurl: &str) -> litehtml::Size {
        let key = self.image_key(src, baseurl);
        self.inner.get_image_size(&key, baseurl)
    }
    fn draw_image(&mut self, hdc: DrawContext, layer: &BackgroundLayer, url: &str, base_url: &str) {
        let key = self.image_key(url, base_url);
        self.inner.draw_image(hdc, layer, &key, base_url);
    }
    fn draw_solid_fill(&mut self, hdc: DrawContext, layer: &BackgroundLayer, color: Color) {
        self.inner.draw_solid_fill(hdc, layer, color);
    }
    fn draw_linear_gradient(
        &mut self,
        hdc: DrawContext,
        layer: &BackgroundLayer,
        gradient: &LinearGradient,
    ) {
        self.inner.draw_linear_gradient(hdc, layer, gradient);
    }
    fn draw_radial_gradient(
        &mut self,
        hdc: DrawContext,
        layer: &BackgroundLayer,
        gradient: &RadialGradient,
    ) {
        self.inner.draw_radial_gradient(hdc, layer, gradient);
    }
    fn draw_conic_gradient(
        &mut self,
        hdc: DrawContext,
        layer: &BackgroundLayer,
        gradient: &ConicGradient,
    ) {
        self.inner.draw_conic_gradient(hdc, layer, gradient);
    }
    fn draw_borders(
        &mut self,
        hdc: DrawContext,
        borders: &Borders,
        draw_pos: Position,
        root: bool,
    ) {
        self.inner.draw_borders(hdc, borders, draw_pos, root);
    }
    fn set_caption(&mut self, caption: &str) {
        self.caption = caption.to_string();
        self.inner.set_caption(caption);
    }
    fn set_base_url(&mut self, base_url: &str) {
        if self.has_base || base_url.is_empty() || base_url.len() > MAX_BASE_LEN {
            return;
        }
        self.has_base = true;
        if let Ok(url) = resolve_url(base_url, "", &self.base_url) {
            self.base_url = url.into();
        }
    }
    fn on_anchor_click(&mut self, url: &str) {
        self.inner.on_anchor_click(url);
    }
    fn set_cursor(&mut self, cursor: &str) {
        self.inner.set_cursor(cursor);
    }
    fn transform_text(&self, text: &str, tt: TextTransform) -> String {
        self.inner.transform_text(text, tt)
    }
    fn import_css(&self, url: &str, baseurl: &str) -> (String, Option<String>) {
        // Resolve against the baseurl parameter (stylesheet context)
        let Ok(resolved) = resolve_url(url, baseurl, &self.base_url) else {
            return (String::new(), None);
        };
        let key = resolved.to_string();
        if let Some(cached) = self.css_cache.borrow().get(&key) {
            return (cached.clone(), Some(key));
        }
        // Not in cache — return empty (the CSS wasn't pre-fetched)
        (String::new(), None)
    }
    fn set_clip(&mut self, pos: Position, radius: BorderRadiuses) {
        self.inner.set_clip(pos, radius);
    }
    fn del_clip(&mut self) {
        self.inner.del_clip();
    }
    fn get_viewport(&self) -> Position {
        Position {
            x: 0.0,
            y: 0.0,
            width: self.viewport.width as f32,
            height: self.viewport.height as f32,
        }
    }
    fn get_media_features(&self) -> MediaFeatures {
        let Position { width, height, .. } = self.get_viewport();
        MediaFeatures {
            width,
            height,
            device_width: width,
            device_height: height,
            ..self.inner.get_media_features()
        }
    }
}

type MeasureFn = Box<dyn Fn(&str, FontHandle) -> f32>;

/// Document and selection state of a view. `doc` borrows the view's container.
struct DocumentState {
    doc: Document<'static>,
    measure: MeasureFn,
    selection: Selection<'static>,
}

struct LitehtmlView {
    doc_state: Option<DocumentState>,
    /// From `Box::into_raw`, freed in `drop`.
    container_ptr: *mut WebviewContainer,
    html: String,
    url: String,
    title: String,
    cursor: Interaction,
    last_frame: ImageInfo,
    needs_render: bool,
    /// Images to fetch, as `(key, redraw_on_ready)`.
    pending_images: Vec<(String, bool)>,
    /// Fetched image bytes waiting to be flushed into the container.
    /// Accumulated between render cycles so multiple images cause only
    /// one document rebuild instead of one per image.
    staged_images: Vec<(String, Vec<u8>, bool)>,
    /// Selection highlight rects in logical coords of the document.
    /// Drawn as iced quads by the widget so the base image Handle stays stable.
    selection_rects: Vec<[f32; 4]>,
    scroll_y: f32,
    content_height: f32,
    /// The warning about a page that is cut is logged once per page.
    cut_logged: bool,
    size: Size<u32>,
    drag_origin: Option<(f32, f32)>,
    drag_active: bool,
    /// Where the cursor is in the view.
    pointer: Option<Point>,
    /// Top and bottom of what `:hover` and `:active` changed, in document coordinates.
    changed: Option<(f32, f32)>,
    /// The visible part of `changed`: rows that cover `last_frame`, by their first row.
    patch: Vec<(u32, ImageInfo)>,
}

impl LitehtmlView {
    fn scroll_to(&mut self, y: f32) {
        let max_scroll = (self.content_height - self.size.height as f32).max(0.0);
        let before = std::mem::replace(&mut self.scroll_y, y.clamp(0.0, max_scroll));
        if self.scroll_y == before {
            return;
        }
        // Finding the element at the cursor for every step is too slow on long pages.
        self.unhover();
        if self.drag_origin.is_some() {
            // Releasing the button only clicks a hovered link.
            self.hover();
        }
    }

    /// Update the hover styles and the cursor to what is at `pointer`.
    fn hover(&mut self) {
        let bounds =
            Rectangle::with_size(Size::new(self.size.width as f32, self.size.height as f32));
        let Some(point) = self.pointer.filter(|&point| bounds.contains(point)) else {
            self.unhover();
            self.cursor = Interaction::Idle;
            return;
        };
        if let Some(state) = &mut self.doc_state {
            let y = point.y + self.scroll_y;
            let restyled = state.doc.on_mouse_over(point.x, y, point.x, y);
            self.show_changes(restyled);
        }
        self.cursor = css_cursor_to_interaction(self.container().inner().cursor());
    }

    /// Go back to the styles of `last_frame`.
    fn unhover(&mut self) {
        if let Some(state) = &mut self.doc_state {
            state.doc.on_mouse_leave();
        }
        self.changed = None;
        self.patch.clear();
    }

    /// Paint what a mouse event changed. The outer elements hovered before it can still be.
    fn show_changes(&mut self, restyled: bool) {
        let Some(state) = self.doc_state.as_ref().filter(|_| restyled) else {
            return;
        };
        let mut boxes = state.doc.redraw_boxes();
        if boxes.is_empty() {
            // `tbody` and the like have none.
            boxes.push(Position {
                height: f32::MAX,
                ..Position::default()
            });
        }
        let (top, bottom) = self.changed.unwrap_or((f32::MAX, f32::MIN));
        self.changed = Some(boxes.iter().fold((top, bottom), |(top, bottom), b| {
            (top.min(b.y), bottom.max(b.y + b.height))
        }));
        self.paint_patch();
    }

    fn paint_patch(&mut self) {
        self.patch.clear();
        let Some((top, bottom)) = self.changed else {
            return;
        };
        // Backgrounds are rounded to whole document pixels, so one more on both sides.
        let top = top.max(self.scroll_y) - 1.0;
        let bottom = bottom.min(self.scroll_y + self.size.height as f32) + 1.0;
        let scale = self.container().inner().scale_factor();
        let first = (top * scale).floor() as u32;
        let end = ((bottom * scale).ceil() as u32).min(self.last_frame.image_height());
        if first >= end {
            return;
        }

        // Elements outside of the clip aren't drawn, not even a letter that sticks out into it.
        let clip_top = ((first as f32 / scale).floor() - 20.0).max(0.0);
        let clip_bottom = ((end as f32 / scale).ceil() + 20.0).min(frame_height(self) as f32);
        let clip = Position {
            x: 0.0,
            y: clip_top,
            width: self.size.width as f32,
            height: clip_bottom - clip_top,
        };
        let inner = self.container_mut().inner_mut();
        inner.set_paint_area(0, first, u32::MAX, end - first);
        if let Some(state) = &mut self.doc_state {
            state.doc.draw(DrawContext(0), 0.0, 0.0, Some(clip));
        }

        let inner = self.container().inner();
        let width = inner.width();
        let rows = ((MAX_STRIP_BYTES - 1) / (width * 4)).max(1);
        let strips = inner.pixels().chunks((rows * width * 4) as usize);
        self.patch = (first..)
            .step_by(rows as usize)
            .zip(strips)
            .map(|(row, strip)| {
                let mut pixels = strip.to_vec();
                unpremultiply_rgba(&mut pixels);
                let height = strip.len() as u32 / 4 / width;
                (
                    row,
                    ImageInfo::new(pixels, PixelFormat::Rgba, width, height),
                )
            })
            .collect();
        self.container_mut().inner_mut().set_paint_area(0, 0, 0, 0);
    }

    /// Take over the images the container has found. It can't tell whether it has any.
    fn collect_images(&mut self) {
        let found = self.container_mut().inner_mut().take_pending_images();
        self.pending_images.extend(found);
    }

    fn forget_images(&mut self) {
        self.pending_images.clear();
        self.staged_images.clear();
        self.container_mut().forget_images();
    }

    // SAFETY: `container_ptr` is valid until `drop`. The aliasing rules are violated: a live
    // document holds a `&mut` to the container, and `container_mut` creates a second one.
    // Avoiding that takes a `Document` in litehtml-rs that owns its container.
    fn container(&self) -> &WebviewContainer {
        unsafe { &*self.container_ptr }
    }

    fn container_mut(&mut self) -> &mut WebviewContainer {
        unsafe { &mut *self.container_ptr }
    }
}

impl Drop for LitehtmlView {
    fn drop(&mut self) {
        // Destroying the document calls into the container.
        self.doc_state = None;
        // SAFETY: from `Box::into_raw` in `new_view`, and the document is gone.
        drop(unsafe { Box::from_raw(self.container_ptr) });
    }
}

/// CPU-based HTML rendering engine backed by litehtml.
///
/// No JavaScript, history or text input. It draws the whole page into one image, so scrolling
/// doesn't redraw it. A page is cut at 32,768 px, or earlier if the image would exceed 256 MiB.
///
/// `:hover` and `:active` styles are drawn on top of it and don't change the layout: larger text can
/// be cut off, and elements with `display: none` don't appear. Scrolling the page removes them until
/// the mouse moves.
///
/// Images load over http(s) and from `data:` URLs, up to 128 images and 64 MB per page.
/// Stylesheets that a page links to, and the ones those import, load for [`PageType::Url`] only.
/// While remote content is off, only `data:` images load.
pub struct Litehtml {
    views: ViewManager<LitehtmlView>,
    scale_factor: f32,
    remote_content: bool,
}

impl Default for Litehtml {
    fn default() -> Self {
        Self {
            views: ViewManager::default(),
            scale_factor: 1.0,
            remote_content: true,
        }
    }
}

impl Litehtml {
    /// How often a view needs an update, `None` if it's settled.
    pub(crate) fn tick(&self, id: ViewId) -> Option<Duration> {
        let view = self.views.get(id)?;
        // A view without a size never renders. Resizing it asks for a render.
        let visible = view.size.width > 0 && view.size.height > 0;
        let work =
            view.needs_render || !view.pending_images.is_empty() || !view.staged_images.is_empty();
        (visible && work).then_some(FRAME_TIME)
    }
}

/// The length of a side of the pixel buffer, rounded like in `PixbufContainer`.
fn physical(side: u32, scale: f32) -> u32 {
    ((side as f32 * scale).ceil() as u32).max(1)
}

/// The height in logical pixels at which a page of this width is cut.
fn max_render_height(width: u32, scale: f32) -> u32 {
    let rows = MAX_FRAME_BYTES / 4 / physical(width, scale);
    ((f64::from(rows) / f64::from(scale)) as u32).clamp(1, MAX_RENDER_HEIGHT_PX)
}

/// Lay out the view's HTML from scratch, with the images that arrived since the last time.
fn rebuild_document(view: &mut LitehtmlView) {
    view.doc_state = None;
    view.title.clear();
    view.content_height = 0.0;
    view.selection_rects.clear();
    view.drag_origin = None;
    view.drag_active = false;

    // Flush any staged images while doc_state is None (safe — no Document
    // holds a borrow of the container).
    if !view.staged_images.is_empty() {
        for (url, bytes, _) in std::mem::take(&mut view.staged_images) {
            view.container_mut()
                .inner_mut()
                .load_image_data(&url, &bytes);
        }
    }

    let w = view.size.width;
    let h = view.size.height;

    if w == 0 || h == 0 || view.html.is_empty() {
        return;
    }

    let page_url = view.url.clone();
    let container = view.container_mut();
    container.viewport = Size::new(w, h);
    container.base_url = page_url;
    container.has_base = false;
    container.caption.clear();

    let measure = view.container().inner().text_measure_fn();
    let max_height = max_render_height(w, view.container().inner().scale_factor()) as f32;
    // litehtml takes the HTML as a C string.
    let html = view.html.replace('\0', "\u{fffd}");

    // SAFETY: `Drop` frees the container after the document. For aliasing see `container`.
    let container: &'static mut WebviewContainer = unsafe { &mut *view.container_ptr };

    match Document::from_html(&html, container, None, Some(USER_CSS)) {
        Err(e) => {
            log::warn!("litehtml: from_html failed: {e:?}");
        }
        Ok(mut doc) => {
            let _ = doc.render(w as f32);
            let height = doc.height();
            if height > max_height && !view.cut_logged {
                view.cut_logged = true;
                log::warn!("litehtml: page is {height} px high, cut at {max_height} px");
            }
            // Clamp so scrolling stays within the rendered buffer.
            view.content_height = height.min(max_height);
            view.doc_state = Some(DocumentState {
                doc,
                measure: Box::new(measure),
                selection: Selection::new(),
            });
        }
    }

    view.title = view.container().caption.clone();
    view.scroll_to(view.scroll_y);
}

/// The height of the frame in logical pixels.
fn frame_height(view: &LitehtmlView) -> u32 {
    // `rebuild_document` keeps the content height within `max_render_height`. A short page still
    // paints its background over the whole view.
    let scale = view.container().inner().scale_factor();
    let max_height = max_render_height(view.size.width, scale);
    (view.content_height.ceil() as u32).max(view.size.height.min(max_height))
}

/// Draw the document into the pixel buffer and capture `last_frame`.
///
/// Resizes the pixel buffer to the full content height, which layout doesn't see.
fn capture_frame(view: &mut LitehtmlView) {
    let w = view.size.width;
    let full_h = frame_height(view);

    // Frees the previous frame, or three of them exist below.
    view.last_frame = ImageInfo::blank(1, 1);
    view.container_mut().inner_mut().resize(w, full_h);

    if let Some(ref mut ds) = view.doc_state {
        let clip = Position {
            x: 0.0,
            y: 0.0,
            width: w as f32,
            height: full_h as f32,
        };
        ds.doc.draw(DrawContext(0), 0.0, 0.0, Some(clip));
    }

    let inner = view.container_mut().inner_mut();
    let (phys_w, phys_h) = (inner.width(), inner.height());
    let mut pixels = inner.pixels().to_vec();
    // Frees the buffer and keeps the size of the document, which `paint_patch` needs.
    inner.set_paint_area(0, 0, 0, 0);
    unpremultiply_rgba(&mut pixels);
    view.last_frame = ImageInfo::new(pixels, PixelFormat::Rgba, phys_w, phys_h);
    view.needs_render = false;
}

/// Render the full document into the pixel buffer and update `last_frame`.
///
/// The buffer covers the entire content height so the widget can scroll
/// by offsetting the draw position — no re-render needed per scroll.
fn draw_view(view: &mut LitehtmlView) {
    capture_frame(view);
}

/// Flush staged image bytes into the container and redraw.
///
/// Drops the document first to release its borrow on the container, loads
/// the image data, then rebuilds the document from the stored HTML.
///
/// The rebuild cost is acceptable: `Document::from_html` + `render` is fast
/// for typical HTML, and this path only runs when async image fetches complete.
fn flush_images_and_redraw(view: &mut LitehtmlView) {
    if view.staged_images.is_empty() {
        return;
    }

    let w = view.size.width;
    if w == 0 || view.size.height == 0 {
        return;
    }

    // Drop the document to release its borrow on the container.
    view.doc_state = None;

    // Now safe to mutate the container — no Document holds a borrow.
    for (url, bytes, _) in std::mem::take(&mut view.staged_images) {
        view.container_mut()
            .inner_mut()
            .load_image_data(&url, &bytes);
    }

    // Rebuild the document from stored HTML (includes render + draw).
    rebuild_document(view);
    capture_frame(view);
}

/// Main render entry point: rebuilds the document if needed, then draws.
fn render_view(view: &mut LitehtmlView) {
    let w = view.size.width;
    let h = view.size.height;

    if w == 0 || h == 0 {
        return;
    }

    view.unhover();

    if view.html.is_empty() {
        rebuild_document(view);
        let scale = view.container().inner().scale_factor();
        view.last_frame = ImageInfo::blank(physical(w, scale), physical(h, scale));
        view.needs_render = false;
        return;
    }

    if view.doc_state.is_none() {
        rebuild_document(view);
        draw_view(view);
    } else if !view.staged_images.is_empty() {
        // Document exists — inject images, re-layout, and draw in one
        // pass so the container size stays consistent throughout.
        flush_images_and_redraw(view);
    } else {
        draw_view(view);
    }
    view.hover();
    view.collect_images();
}

/// Convert premultiplied-alpha RGBA pixels to straight alpha, in place.
///
/// litehtml's pixbuf backend (tiny-skia) stores premultiplied RGBA, but
/// iced's `image::Handle::from_rgba` expects straight (unpremultiplied) alpha.
fn unpremultiply_rgba(pixels: &mut [u8]) {
    for chunk in pixels.as_chunks_mut::<4>().0 {
        let a = chunk[3] as u32;
        if a == 255 {
            continue;
        }
        for c in &mut chunk[..3] {
            *c = (*c as u32 * 255 + a / 2)
                .checked_div(a)
                .unwrap_or(0)
                .min(255) as u8;
        }
    }
}

/// Map a CSS cursor value from litehtml to an iced mouse interaction.
fn css_cursor_to_interaction(cursor: &str) -> Interaction {
    match cursor {
        "pointer" => Interaction::Pointer,
        "text" => Interaction::Text,
        "crosshair" => Interaction::Crosshair,
        "grab" => Interaction::Grab,
        "grabbing" => Interaction::Grabbing,
        "not-allowed" | "no-drop" => Interaction::NotAllowed,
        "col-resize" | "ew-resize" => Interaction::ResizingHorizontally,
        "row-resize" | "ns-resize" => Interaction::ResizingVertically,
        _ => Interaction::Idle,
    }
}

/// Store selection rectangles in document coordinates.
/// The widget layer applies the scroll offset when drawing.
fn update_selection_rects(view: &mut LitehtmlView) {
    view.selection_rects.clear();
    if let Some(ref state) = view.doc_state {
        for r in state.selection.rectangles() {
            view.selection_rects.push([r.x, r.y, r.width, r.height]);
        }
    }
}

impl Engine for Litehtml {
    fn takes_tab(&self) -> bool {
        false
    }

    fn handles_urls(&self) -> bool {
        false
    }

    fn update(&mut self) {
        // No-op: litehtml has no async work or background tasks.
    }

    fn render(&mut self) {
        for view in self.views.values_mut() {
            if view.needs_render {
                render_view(view);
            }
        }
    }

    fn request_render(&mut self, id: ViewId) {
        let Some(view) = self.views.get_mut(id) else {
            return;
        };
        if view.needs_render {
            render_view(view);
        }
    }

    fn flush_staged_images(&mut self, id: ViewId, _size: Size<u32>) {
        let Some(view) = self.views.get_mut(id) else {
            return;
        };
        if !view.staged_images.is_empty() {
            render_view(view);
        }
    }

    fn new_view(&mut self, size: Size<u32>, content: Option<PageType>) -> ViewId {
        let w = size.width.max(1);
        let h = size.height.max(1);

        let html = match &content {
            Some(PageType::Html(html)) => html.clone(),
            _ => String::new(),
        };
        let url = match &content {
            Some(PageType::Url(url)) => url.clone(),
            _ => String::new(),
        };

        let container = Box::new(WebviewContainer::new(w, h, self.scale_factor));

        let mut view = LitehtmlView {
            doc_state: None,
            container_ptr: Box::into_raw(container),
            html,
            url,
            title: String::new(),
            cursor: Interaction::Idle,
            last_frame: ImageInfo::blank(w, h),
            needs_render: true,
            pending_images: Vec::new(),
            staged_images: Vec::new(),
            selection_rects: Vec::new(),
            scroll_y: 0.0,
            content_height: 0.0,
            cut_logged: false,
            size,
            drag_origin: None,
            drag_active: false,
            pointer: None,
            changed: None,
            patch: Vec::new(),
        };

        render_view(&mut view);
        self.views.insert(view)
    }

    fn remove_view(&mut self, id: ViewId) {
        self.views.remove(id);
    }

    fn has_view(&self, id: ViewId) -> bool {
        self.views.contains(id)
    }

    fn view_ids(&self) -> Vec<ViewId> {
        self.views.keys()
    }

    fn resize(&mut self, size: Size<u32>) {
        for view in self.views.values_mut() {
            view.doc_state = None;

            view.size = size;
            view.needs_render = true;
        }
    }

    fn set_scale_factor(&mut self, scale: f32) {
        if (self.scale_factor - scale).abs() < f32::EPSILON {
            return;
        }
        self.scale_factor = scale;
        for view in self.views.values_mut() {
            view.doc_state = None;

            let size = view.size;
            view.container_mut()
                .inner_mut()
                .resize_with_scale(size.width, size.height, scale);
            view.needs_render = true;
        }
    }

    fn handle_keyboard_event(&mut self, _id: ViewId, _event: keyboard::Event) {
        // No-op: litehtml has no keyboard interaction.
    }

    // litehtml looks for fixed elements at the client position. The page is painted as a whole,
    // with them where they are when it isn't scrolled, so that's the document position too.
    fn handle_mouse_event(&mut self, id: ViewId, point: Point, event: mouse::Event) {
        match event {
            mouse::Event::WheelScrolled { delta } => {
                self.scroll(id, delta);
            }
            mouse::Event::ButtonPressed(mouse::Button::Left) => {
                let Some(view) = self.views.get_mut(id) else {
                    return;
                };
                view.drag_origin = Some((point.x, point.y));
                view.drag_active = false;
                view.pointer = Some(point);
                if let Some(ref mut state) = view.doc_state {
                    let doc_y = point.y + view.scroll_y;
                    let restyled = state.doc.on_lbutton_down(point.x, doc_y, point.x, doc_y);
                    state.selection.clear();
                    view.show_changes(restyled);
                }
                view.selection_rects.clear();
            }
            mouse::Event::CursorMoved { .. } => {
                let Some(view) = self.views.get_mut(id) else {
                    return;
                };

                view.pointer = Some(point);
                view.hover();

                if let Some((ox, oy)) = view.drag_origin {
                    let dx = point.x - ox;
                    let dy = point.y - oy;

                    if !view.drag_active && (dx * dx + dy * dy).sqrt() >= 4.0 {
                        view.drag_active = true;
                        if let Some(ref mut state) = view.doc_state {
                            let doc_y = oy + view.scroll_y;
                            state.selection.start_at(
                                &state.doc,
                                &*state.measure,
                                ox,
                                doc_y,
                                ox,
                                doc_y,
                            );
                        }
                    }

                    if view.drag_active {
                        if let Some(ref mut state) = view.doc_state {
                            let doc_y = point.y + view.scroll_y;
                            state.selection.extend_to(
                                &state.doc,
                                &*state.measure,
                                point.x,
                                doc_y,
                                point.x,
                                doc_y,
                            );
                        }
                        update_selection_rects(view);
                    }
                }
            }
            mouse::Event::ButtonReleased(mouse::Button::Left) => {
                let Some(view) = self.views.get_mut(id) else {
                    return;
                };
                let was_dragging = view.drag_active;
                view.drag_active = false;
                view.drag_origin = None;

                // Always notify litehtml to clear :active pseudo-class state
                if let Some(ref mut state) = view.doc_state {
                    let doc_y = point.y + view.scroll_y;
                    let restyled = state.doc.on_lbutton_up(point.x, doc_y, point.x, doc_y);
                    view.show_changes(restyled);
                }
                // Discard anchor clicks produced during text selection.
                if was_dragging {
                    view.container_mut().inner_mut().take_anchor_click();
                }
            }
            mouse::Event::CursorLeft => {
                if let Some(view) = self.views.get_mut(id) {
                    view.pointer = None;
                    view.hover();
                }
            }
            _ => {}
        }
        // Styles such as `:hover` can bring in new images.
        if let Some(view) = self.views.get_mut(id) {
            view.collect_images();
        }
    }

    fn scroll(&mut self, id: ViewId, delta: mouse::ScrollDelta) {
        let Some(view) = self.views.get_mut(id) else {
            return;
        };
        let distance = match delta {
            mouse::ScrollDelta::Lines { y, .. } => y * 40.0,
            mouse::ScrollDelta::Pixels { y, .. } => y,
        };
        view.scroll_to(view.scroll_y - distance);
    }

    fn goto(&mut self, id: ViewId, page_type: PageType) {
        let Some(view) = self.views.get_mut(id) else {
            return;
        };
        match page_type {
            PageType::Html(html) => {
                view.doc_state = None;
                // Clear image state from the previous page so stale fetches
                // don't interfere and new images are discovered fresh.
                view.forget_images();
                view.selection_rects.clear();

                view.html = html;
                view.cut_logged = false;
                view.scroll_y = 0.0;
                view.needs_render = true;
            }
            PageType::Url(url) => view.url = url,
        }
    }

    fn refresh(&mut self, id: ViewId) {
        let Some(view) = self.views.get_mut(id) else {
            return;
        };
        view.doc_state = None;
        // The container requests an image only once, and late results are dropped.
        view.forget_images();
        view.needs_render = true;
    }

    fn go_forward(&mut self, _id: ViewId) {
        // No-op: no navigation history.
    }

    fn go_back(&mut self, _id: ViewId) {
        // No-op: no navigation history.
    }

    fn get_url(&self, id: ViewId) -> String {
        let Some(view) = self.views.get(id) else {
            return "about:blank".to_string();
        };
        if view.url.is_empty() {
            "about:blank".to_string()
        } else {
            view.url.clone()
        }
    }

    fn get_title(&self, id: ViewId) -> String {
        self.views
            .get(id)
            .map(|v| v.title.clone())
            .unwrap_or_default()
    }

    fn get_cursor(&self, id: ViewId) -> Interaction {
        self.views
            .get(id)
            .map(|v| v.cursor)
            .unwrap_or(Interaction::Idle)
    }

    fn get_view(&self, id: ViewId) -> &ImageInfo {
        static BLANK: std::sync::LazyLock<ImageInfo> = std::sync::LazyLock::new(ImageInfo::default);
        self.views.get(id).map(|v| &v.last_frame).unwrap_or(&BLANK)
    }

    fn get_patch(&self, id: ViewId) -> &[(u32, ImageInfo)] {
        self.views.get(id).map_or(&[], |v| &v.patch)
    }

    fn has_cursor(&self, id: ViewId) -> bool {
        self.views.get(id).is_some_and(|v| v.pointer.is_some())
    }

    fn get_scroll_y(&self, id: ViewId) -> f32 {
        self.views.get(id).map(|v| v.scroll_y).unwrap_or(0.0)
    }

    fn get_content_height(&self, id: ViewId) -> f32 {
        self.views.get(id).map(|v| v.content_height).unwrap_or(0.0)
    }

    fn get_selected_text(&self, id: ViewId) -> Option<String> {
        self.views
            .get(id)?
            .doc_state
            .as_ref()?
            .selection
            .selected_text()
    }

    fn get_selection_rects(&self, id: ViewId) -> &[[f32; 4]] {
        static EMPTY: &[[f32; 4]] = &[];
        self.views
            .get(id)
            .map(|v| v.selection_rects.as_slice())
            .unwrap_or(EMPTY)
    }

    fn take_anchor_click(&mut self, id: ViewId) -> Option<String> {
        let view = self.views.get_mut(id)?;
        let href = view.container_mut().inner_mut().take_anchor_click()?;
        // Without a page URL there's nothing to navigate to, even with a `<base href>`.
        if view.url.is_empty() && href.starts_with('#') {
            return Some(href);
        }
        match resolve_url(&href, "", &view.container().base_url) {
            Ok(url) => Some(url.into()),
            Err(_) => Some(href),
        }
    }

    fn take_pending_images(&mut self) -> Vec<(ViewId, String, String, bool)> {
        let mut result = Vec::new();
        for (id, view) in self.views.iter_mut() {
            for (key, redraw_on_ready) in view.pending_images.drain(..) {
                result.push((id, key, String::new(), redraw_on_ready));
            }
        }
        if !self.remote_content {
            result.clear();
        }
        result
    }

    fn set_remote_content(&mut self, enabled: bool) -> bool {
        self.remote_content = enabled;
        true
    }

    fn prefetches_css(&self) -> bool {
        self.remote_content
    }

    fn load_image_from_bytes(
        &mut self,
        id: ViewId,
        url: &str,
        bytes: &[u8],
        redraw_on_ready: bool,
    ) {
        let Some(view) = self.views.get_mut(id) else {
            return;
        };
        if let Some(existing) = view.staged_images.iter_mut().find(|(u, _, _)| u == url) {
            existing.1 = bytes.to_vec();
            existing.2 = redraw_on_ready;
        } else {
            view.staged_images
                .push((url.to_string(), bytes.to_vec(), redraw_on_ready));
        }
    }

    fn set_css_cache(&mut self, id: ViewId, cache: HashMap<String, String>) {
        let Some(view) = self.views.get_mut(id) else {
            return;
        };
        view.container().set_css_cache(cache);
    }

    fn scroll_to_fragment(&mut self, id: ViewId, fragment: &str) -> bool {
        let Some(view) = self.views.get_mut(id) else {
            return false;
        };
        let Some(root) = view.doc_state.as_ref().and_then(|state| state.doc.root()) else {
            return false;
        };

        // Try #id first, then [name="fragment"] (matches browser behavior).
        let find = |fragment: &str| {
            // Escape CSS meta-characters so fragments like "foo.bar" don't get
            // misinterpreted as compound selectors.
            let escaped = css_escape_ident(fragment);
            root.select_one(&format!("#{escaped}")).or_else(|| {
                let quoted = fragment.replace('\\', "\\\\").replace('"', "\\\"");
                root.select_one(&format!("[name=\"{quoted}\"]"))
            })
        };
        let decoded = percent_decode_str(fragment).decode_utf8_lossy();
        let y = if fragment.is_empty() {
            0.0
        } else if let Some(el) = find(fragment).or_else(|| find(&decoded)) {
            el.placement().y
        } else if decoded.eq_ignore_ascii_case("top") {
            0.0
        } else {
            return false;
        };
        view.scroll_to(y);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::webview::common::take_link;

    const SIZE: Size<u32> = Size::new(800, 600);
    const RED: [u8; 4] = [255, 0, 0, 255];
    /// 20x30, all red.
    const RED_PNG: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAABQAAAAeCAIAAACjcKk8AAAAHklEQVR42mP4z8BANmIY1TyqeVTzqOZRzaOah7NmAAGbVcdB4qbPAAAAAElFTkSuQmCC";

    fn show(html: &str) -> (Litehtml, ViewId) {
        let mut engine = Litehtml::default();
        let id = engine.new_view(SIZE, Some(PageType::Html(html.into())));
        (engine, id)
    }

    fn show_at(url: &str, html: &str) -> (Litehtml, ViewId) {
        let (mut engine, id) = show("");
        engine.goto(id, PageType::Url(url.into()));
        load(&mut engine, id, html);
        (engine, id)
    }

    fn load(engine: &mut Litehtml, id: ViewId, html: &str) {
        engine.goto(id, PageType::Html(html.into()));
        engine.request_render(id);
    }

    fn resize(engine: &mut Litehtml, id: ViewId, width: u32, height: u32) {
        engine.resize(Size::new(width, height));
        engine.request_render(id);
    }

    fn red_pixels(engine: &Litehtml, id: ViewId) -> usize {
        let pixels = engine.get_view(id).pixels();
        pixels
            .data()
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|&&p| p == RED)
            .count()
    }

    fn click(engine: &mut Litehtml, id: ViewId, x: f32, y: f32) -> Option<String> {
        let point = Point::new(x, y);
        for event in [
            mouse::Event::CursorMoved { position: point },
            mouse::Event::ButtonPressed(mouse::Button::Left),
            mouse::Event::ButtonReleased(mouse::Button::Left),
        ] {
            engine.handle_mouse_event(id, point, event);
        }
        take_link(engine, id).map(String::from)
    }

    #[test]
    fn fixed_elements_are_clicked_where_they_are_drawn() {
        let page = "<style>body{margin:0}a{display:block}#bar{position:fixed;bottom:0;height:60px}</style>\
             <a href='https://a.example/article' style='height:5000px'>x</a>\
             <a id=bar href='https://a.example/bar'>x</a>";
        let (mut engine, id) = show(page);
        engine.scroll(id, mouse::ScrollDelta::Pixels { x: 0.0, y: -500.0 });
        let at = |engine: &mut Litehtml, y| click(engine, id, 3.0, y);
        assert_eq!(at(&mut engine, 70.0).unwrap(), "https://a.example/bar");
        assert_eq!(at(&mut engine, 570.0).unwrap(), "https://a.example/article");
    }

    #[test]
    fn ticks_only_while_there_is_work() {
        let (img, hover) = ("https://a.example/1.png", "https://a.example/2.png");
        let (mut engine, id) = show(&format!(
            "<style>body{{margin:0}} a{{display:block;height:50px}}\
             a:hover{{background:url({hover})}}</style><a href=x>x</a><img src='{img}'>\
             <p style='height:3000px'>"
        ));
        // Whether there was work, and the images found.
        let mut work = |change: &dyn Fn(&mut Litehtml)| {
            change(&mut engine);
            let ticks = engine.tick(id).is_some();
            engine.render();
            let images = engine.take_pending_images();
            assert_eq!(engine.tick(id), None);
            let images: Vec<_> = images.into_iter().map(|(_, src, ..)| src).collect();
            (ticks, images)
        };
        let none = Vec::<String>::new;
        assert_eq!(work(&|_| {}), (true, vec![img.to_string()]));
        assert_eq!(work(&|_| {}), (false, none()));

        let point = Point::new(5.0, 5.0);
        let moved = mouse::Event::CursorMoved { position: point };
        let hovered = work(&|engine| engine.handle_mouse_event(id, point, moved));
        assert_eq!(hovered, (true, vec![hover.to_string()]));
        let again = work(&|engine| engine.handle_mouse_event(id, point, moved));
        assert_eq!(again, (false, none()));

        // The widget moves the image, which needs no render.
        let delta = mouse::ScrollDelta::Lines { x: 0.0, y: -3.0 };
        assert_eq!(work(&|engine| engine.scroll(id, delta)), (false, none()));

        let staged = work(&|engine| {
            engine.load_image_from_bytes(id, img, &decode_data_uri(RED_PNG).unwrap(), false);
            assert!(engine.tick(id).is_some());
            engine.flush_staged_images(id, SIZE);
            assert!(engine.tick(id).is_none());
        });
        assert_eq!(staged, (false, none()));

        assert_eq!(
            work(&|engine| engine.resize(Size::new(0, 300))),
            (false, none())
        );
        assert_eq!(
            work(&|engine| engine.resize(Size::new(300, 300))),
            (true, none())
        );
        assert_eq!(work(&|engine| engine.set_scale_factor(2.0)), (true, none()));
        assert_eq!(
            work(&|engine| engine.refresh(id)),
            (true, vec![img.to_string()])
        );

        let off = work(&|engine| {
            engine.set_remote_content(false);
            engine.refresh(id);
        });
        assert_eq!(off, (true, none()));
        let empty = work(&|engine| engine.goto(id, PageType::Html(String::new())));
        assert_eq!(empty, (true, none()));
        assert_eq!(work(&|engine| engine.remove_view(id)), (false, none()));
    }

    fn mouse(engine: &mut Litehtml, id: ViewId, event: mouse::Event, x: f32, y: f32) {
        engine.handle_mouse_event(id, Point::new(x, y), event);
    }

    fn move_to(engine: &mut Litehtml, id: ViewId, x: f32, y: f32) {
        let position = Point::new(x, y);
        mouse(engine, id, mouse::Event::CursorMoved { position }, x, y);
    }

    fn scroll(engine: &mut Litehtml, id: ViewId, y: f32) {
        engine.scroll(id, mouse::ScrollDelta::Pixels { x: 0.0, y: -y });
    }

    /// The pixels of the frame, with the patch on top.
    fn shown(engine: &Litehtml, id: ViewId) -> Vec<u8> {
        let frame = engine.get_view(id);
        let mut pixels = frame.pixels().data().to_vec();
        for (row, rows) in engine.get_patch(id) {
            assert_eq!(rows.image_width(), frame.image_width());
            let start = (row * frame.image_width() * 4) as usize;
            let rows = rows.pixels();
            pixels[start..][..rows.data().len()].copy_from_slice(rows.data());
        }
        pixels
    }

    const HOVER_PAGE: &str = "<style>body{margin:0} a{display:block;height:50px}\
                              a:hover{background:#f00}</style><a>x</a><a>y</a><a>z</a>";

    #[test]
    fn hover_is_painted_over_the_frame() {
        let (mut engine, id) = show(HOVER_PAGE);
        let frame = engine.get_view(id).as_handle();
        let red_rows = |engine: &Litehtml| {
            let pixels = shown(engine, id);
            let rows = pixels.chunks(800 * 4).enumerate();
            rows.filter_map(|(i, row)| row.ends_with(&RED).then_some(i))
                .collect::<Vec<_>>()
        };
        for (y, expected) in [(75.0, 50..100), (125.0, 100..150), (300.0, 0..0)] {
            move_to(&mut engine, id, 5.0, y);
            assert_eq!(red_rows(&engine), expected.collect::<Vec<_>>());
            assert_eq!(engine.get_view(id).as_handle(), frame);
            assert_eq!(engine.tick(id), None);
        }

        move_to(&mut engine, id, 5.0, 75.0);
        let patch = engine.get_patch(id)[0].1.as_handle();
        move_to(&mut engine, id, 9.0, 80.0);
        assert_eq!(engine.get_patch(id)[0].1.as_handle(), patch);
        mouse(&mut engine, id, mouse::Event::CursorLeft, 9.0, 80.0);
        assert!(engine.get_patch(id).is_empty() && !engine.has_cursor(id));
        assert_eq!(engine.get_view(id).as_handle(), frame);
        assert_eq!(engine.tick(id), None);
    }

    /// The same page with the style on hover, and always.
    fn hovered_and_drawn(size: Size<u32>, scale: f32, page: &str) -> [(Litehtml, ViewId); 2] {
        ["div:hover", "div"].map(|selector| {
            let mut engine = Litehtml::default();
            engine.set_scale_factor(scale);
            let html = format!(
                "<style>body{{margin:0;font:17px/1.13 serif}} div{{padding:3.3px;border:1px solid}}\
                 {selector}{{background:rgba(255,200,0,.5);color:#c00}}</style>{page}"
            );
            let id = engine.new_view(size, Some(PageType::Html(html)));
            (engine, id)
        })
    }

    #[test]
    fn patch_equals_a_full_draw() {
        let page = "<style>html{background:#ccc}</style>".to_string()
            + &"<ul><li>x</ul><p>x</p>".repeat(3)
            + "<div>Lorem <b>ipsum</b></div>";
        for scale in [1.0, 1.25, 1.5, 2.0] {
            for height in [81, 601] {
                let size = Size::new(333, height);
                let [(mut engine, id), (drawn, other)] = hovered_and_drawn(size, scale, &page);
                assert!(shown(&engine, id) != shown(&drawn, other));
                scroll(&mut engine, id, 1e6);
                let bottom = engine.get_content_height(id) - engine.get_scroll_y(id);
                move_to(&mut engine, id, 20.0, bottom - 9.0);
                // At 1.25 and 1.5, the last row of the page isn't a whole one.
                assert!(
                    shown(&engine, id) == shown(&drawn, other),
                    "{scale} {height}"
                );
            }
        }
    }

    type Change<'a> = &'a dyn Fn(&mut Litehtml, ViewId);

    #[test]
    fn hover_follows_every_change() {
        let img = "https://a.example/1.png";
        let page = format!("<p>x</p><img src='{img}'><div>x</div><p style='height:900px'>");
        let style = "<style>div{height:100px} div:hover{background:#f00}</style>";
        let html = format!("{style}{page}");
        let fresh = |change: Change| {
            let (mut engine, id) = show(&html);
            change(&mut engine, id);
            engine.request_render(id);
            (engine, id)
        };
        let png = decode_data_uri(RED_PNG).unwrap();
        let changes: [Change; 6] = [
            &|engine, id| scroll(engine, id, 40.0),
            &|engine, _| engine.resize(Size::new(300, 200)),
            &|engine, _| engine.set_scale_factor(1.5),
            &|engine, id| {
                engine.load_image_from_bytes(id, img, &png, false);
                engine.flush_staged_images(id, SIZE);
            },
            &|engine, id| engine.goto(id, PageType::Html(format!("<p>{html}"))),
            &|engine, id| engine.refresh(id),
        ];
        for (i, change) in changes.iter().enumerate() {
            let (mut engine, id) = show(&html);
            move_to(&mut engine, id, 20.0, 100.0);
            assert!(!engine.get_patch(id).is_empty());
            change(&mut engine, id);
            engine.request_render(id);

            let (mut expected, other) = fresh(*change);
            let unhovered = shown(&expected, other);
            if i == 0 {
                assert!(shown(&engine, id) == unhovered);
                move_to(&mut engine, id, 20.0, 100.0);
            }
            move_to(&mut expected, other, 20.0, 100.0);
            assert!(!expected.get_patch(other).is_empty(), "{i}");
            assert!(shown(&engine, id) == shown(&expected, other), "{i}");
            mouse(&mut engine, id, mouse::Event::CursorLeft, 0.0, 0.0);
            assert!(shown(&engine, id) == unhovered, "{i}");
        }
    }

    #[test]
    fn outer_element_stays_hovered() {
        let (mut engine, id) = show(
            "<style>body{margin:0} div{height:100px} div:hover{background:#f00}\
             a:hover{color:#00f}</style><div><a>x</a></div>",
        );
        move_to(&mut engine, id, 500.0, 5.0);
        let before = shown(&engine, id);
        move_to(&mut engine, id, 3.0, 8.0);
        let after = shown(&engine, id);
        assert!(before != after);
        assert!(before[800 * 4 * 50..] == after[800 * 4 * 50..]);

        load(&mut engine, id, "<p>x");
        assert!(engine.get_patch(id).is_empty());
    }

    #[test]
    fn view_too_small_for_the_cursor_is_not_hovered() {
        let (mut engine, id) = show(HOVER_PAGE);
        move_to(&mut engine, id, 5.0, 75.0);
        resize(&mut engine, id, 300, 60);
        assert!(engine.get_patch(id).is_empty());
    }

    #[test]
    fn pressed_link_is_active() {
        const BLUE: [u8; 4] = [0, 0, 255, 255];
        let (mut engine, id) = show(
            "<style>body{margin:0} a{display:block;height:1000px} a:hover{background:#f00}\
             a:active{background:#00f}</style><a href='https://a.example/'>x</a>",
        );
        let color = |engine: &Litehtml| {
            let first = engine.get_patch(id).first();
            first.map(|(_, rows)| rows.pixels().data().as_chunks().0[20])
        };
        // Without a move before it, like on a touch screen.
        let left = mouse::Button::Left;
        mouse(
            &mut engine,
            id,
            mouse::Event::ButtonPressed(left),
            5.0,
            75.0,
        );
        assert_eq!(color(&engine), Some(BLUE));
        mouse(
            &mut engine,
            id,
            mouse::Event::ButtonReleased(left),
            5.0,
            75.0,
        );
        assert_eq!(color(&engine), Some(RED));
        assert!(take_link(&mut engine, id).is_some());

        // The part that comes into view is painted too.
        mouse(
            &mut engine,
            id,
            mouse::Event::ButtonPressed(left),
            5.0,
            75.0,
        );
        scroll(&mut engine, id, 300.0);
        let rows = |(_, rows): &(u32, ImageInfo)| rows.image_height();
        assert_eq!(engine.get_patch(id).iter().map(rows).sum::<u32>(), 602);
        mouse(
            &mut engine,
            id,
            mouse::Event::ButtonReleased(left),
            5.0,
            75.0,
        );
        assert!(take_link(&mut engine, id).is_some());

        mouse(
            &mut engine,
            id,
            mouse::Event::ButtonPressed(left),
            5.0,
            75.0,
        );
        move_to(&mut engine, id, 5.0, 700.0);
        assert_eq!(color(&engine), None);
        move_to(&mut engine, id, 5.0, 300.0);
        assert_eq!(color(&engine), Some(RED));
    }

    #[test]
    fn restyled_without_a_box_repaints_what_is_visible() {
        let (mut engine, id) = show(
            "<style>body{margin:0} tbody:hover{color:#f00}</style><table><tbody><tr><td>x</table>\
             <p style='height:2000px'>",
        );
        move_to(&mut engine, id, 8.0, 12.0);
        let patch = engine.get_patch(id);
        assert_eq!((patch[0].0, patch[0].1.image_height()), (0, 601));
    }

    #[test]
    fn patch_is_cut_into_strips() {
        let mut engine = Litehtml::default();
        engine.set_scale_factor(2.0);
        let page = "<style>*:hover{color:#f00}</style><p style='height:5000px'>x";
        let id = engine.new_view(Size::new(1920, 1080), Some(PageType::Html(page.into())));
        scroll(&mut engine, id, 1000.0);
        move_to(&mut engine, id, 100.0, 100.0);
        let mut next = 1998;
        for (row, rows) in engine.get_patch(id) {
            assert_eq!(*row, next);
            assert!(rows.pixels().data().len() < 2 << 20);
            next += rows.image_height();
        }
        assert_eq!(next, 2000 + 2160 + 2);
    }

    #[test]
    fn image_of_a_hover_style_shows_once_it_arrives() {
        let img = "https://a.example/1.png";
        let (mut engine, id) = show(&format!(
            "<style>body{{margin:0}} a{{display:block;height:50px}}\
             a:hover{{background:url({img})}}</style><a>x</a>"
        ));
        move_to(&mut engine, id, 5.0, 5.0);
        assert_eq!(pending(&mut engine), [img]);
        engine.load_image_from_bytes(id, img, &decode_data_uri(RED_PNG).unwrap(), true);
        engine.flush_staged_images(id, SIZE);
        assert_eq!(shown(&engine, id)[..4], RED);
        assert_eq!(red_pixels(&engine, id), 0);
        assert!(pending(&mut engine).is_empty());
    }

    #[test]
    fn refresh_requests_images_again() {
        let mut engine = Litehtml::default();
        let html = "<img src='https://a.example/1.png'>".to_string();
        let id = engine.new_view(Size::new(100, 100), Some(PageType::Html(html)));
        assert_eq!(engine.take_pending_images().len(), 1);
        for _ in 0..2 {
            engine.refresh(id);
            engine.request_render(id);
        }
        assert_eq!(engine.take_pending_images().len(), 1);
    }

    #[test]
    fn remote_content_off() {
        let remote = "https://a.example/red.png";
        let other = "https://a.example/other.png";
        let page = format!(
            "<style>body{{margin:0}} img{{display:block}} a{{display:block;height:50px}}\
             a:hover{{background:url({other})}} @media (max-width:700px){{p{{background:url({other})}}}}\
             </style><img src='{remote}'><img src='{RED_PNG}'><a href=x>x</a><p>x"
        );
        let data_only = 20 * 30;
        let (mut engine, id) = show(&page);
        assert!(engine.prefetches_css());
        assert_eq!(engine.take_pending_images().len(), 1);
        let png = decode_data_uri(RED_PNG).unwrap();
        engine.load_image_from_bytes(id, remote, &png, false);
        engine.flush_staged_images(id, SIZE);
        assert_eq!(red_pixels(&engine, id), 2 * data_only);

        assert!(engine.set_remote_content(false));
        assert!(!engine.prefetches_css());
        engine.load_image_from_bytes(id, remote, &png, false);
        engine.refresh(id);
        engine.request_render(id);
        assert_eq!(red_pixels(&engine, id), data_only);
        click(&mut engine, id, 5.0, 40.0);
        resize(&mut engine, id, 600, 600);
        engine.set_scale_factor(2.0);
        engine.request_render(id);
        engine.new_view(SIZE, Some(PageType::Html(page)));
        assert!(engine.take_pending_images().is_empty());

        assert!(engine.set_remote_content(true));
        assert!(engine.take_pending_images().is_empty());
        engine.refresh(id);
        engine.request_render(id);
        let pending = engine.take_pending_images();
        let mut pending: Vec<_> = pending.iter().map(|(_, src, ..)| src.as_str()).collect();
        pending.sort();
        assert_eq!(pending, [other, remote]);
    }

    #[test]
    fn layout_sees_the_view_size() {
        let (mut engine, id) = show(
            "<style>body{margin:0} div{height:10px} @media (max-height:600px){div{height:50vh}}\
             </style><div></div><p style='margin:0;height:3000px'>",
        );
        assert_eq!(engine.get_content_height(id), 3300.0);
        // The content is taller than the view, and must not count as the viewport.
        engine.refresh(id);
        engine.request_render(id);
        assert_eq!(engine.get_content_height(id), 3300.0);
        resize(&mut engine, id, 800, 601);
        assert_eq!(engine.get_content_height(id), 3010.0);
        resize(&mut engine, id, 800, 400);
        assert_eq!(engine.get_content_height(id), 3200.0);
        assert_eq!(engine.get_view(id).image_height(), 3200);
    }

    #[test]
    fn overflow_of_the_page_itself_does_not_clip() {
        for overflow in ["hidden", "auto", "hidden !important"] {
            let (engine, id) = show(&format!(
                "<style>html,body{{height:100%;margin:0;overflow:{overflow}}}</style>\
                 <div style='height:5000px'></div><div style='height:10px;background:#f00'>"
            ));
            assert_eq!(engine.get_content_height(id), 5010.0, "{overflow}");
            assert_eq!(red_pixels(&engine, id), 800 * 10, "{overflow}");
        }
    }

    #[test]
    fn frame_stays_within_the_caps() {
        let bytes = |width, height, scale| {
            u64::from(physical(width, scale)) * u64::from(physical(height, scale)) * 4
        };
        let limit = u64::from(MAX_FRAME_BYTES);
        for scale in [0.5, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0, 2.625, 3.0, 4.0] {
            for width in [1, 333, 800, 1279, 1920, 2560, 3840, 7680] {
                let height = max_render_height(width, scale);
                assert!(bytes(width, height, scale) <= limit, "{width} {scale}");
                assert!(
                    height == MAX_RENDER_HEIGHT_PX || bytes(width, height + 1, scale) > limit,
                    "{width} {scale}: {height} is lower than needed"
                );
            }
        }
        assert_eq!(max_render_height(1920, 2.0), 8738);
    }

    #[test]
    fn cut_page_scrolls_to_the_end_of_its_frame() {
        let mut engine = Litehtml::default();
        engine.set_scale_factor(2.0);
        let page = PageType::Html("<body style='margin:0;height:99999px'>".into());
        let id = engine.new_view(Size::new(1920, 1080), Some(page));
        for (width, scale, height) in [(1920, 2.0, 8738), (100, 2.0, 32_768), (100, 1.5, 32_768)] {
            engine.set_scale_factor(scale);
            resize(&mut engine, id, width, 1080);
            assert_eq!(engine.get_content_height(id), height as f32);
            let frame = engine.get_view(id);
            assert_eq!(frame.image_width(), physical(width, scale));
            assert_eq!(frame.image_height(), physical(height, scale));
            engine.scroll(id, mouse::ScrollDelta::Pixels { x: 0.0, y: -1e9 });
            assert_eq!(engine.get_scroll_y(id), height as f32 - 1080.0);
        }
    }

    #[test]
    fn background_of_a_short_page_fills_the_view() {
        for rule in ["body{background:#f00}", "html{background:#f00}"] {
            let (mut engine, id) = show(&format!("<style>{rule}</style><p>"));
            assert_eq!(red_pixels(&engine, id), 800 * 600, "{rule}");
            assert!(engine.get_content_height(id) < 100.0);
            engine.scroll(id, mouse::ScrollDelta::Pixels { x: 0.0, y: -100.0 });
            assert_eq!(engine.get_scroll_y(id), 0.0);
        }
    }

    #[test]
    fn frame_is_complete_after_an_image_arrives() {
        let src = "https://a.example/red.png";
        let (mut engine, id) = show(&format!(
            "<body style='margin:0'><img src='{src}' style='display:block'>\
             <div style='height:2000px'></div><div style='height:10px;background:#f00'>"
        ));
        assert_eq!(red_pixels(&engine, id), 800 * 10);
        let png = decode_data_uri(RED_PNG).unwrap();
        engine.load_image_from_bytes(id, src, &png, false);
        engine.flush_staged_images(id, SIZE);
        assert_eq!(engine.get_view(id).image_height(), 2040);
        assert_eq!(red_pixels(&engine, id), 800 * 10 + 20 * 30);
    }

    #[test]
    fn alpha_is_unpremultiplied() {
        let mut pixels = [9, 8, 7, 255, 64, 128, 0, 128, 0, 0, 0, 0];
        unpremultiply_rgba(&mut pixels);
        assert_eq!(pixels, [9, 8, 7, 255, 128, 255, 0, 128, 0, 0, 0, 0]);
    }

    #[test]
    fn hidden_preheader_stays_hidden() {
        let (engine, id) = show(
            "<body style='margin:0'><div style='max-height:0;overflow:hidden'>\
             <div style='height:20px;background:#f00'></div></div><div style='height:50px'>",
        );
        assert_eq!(engine.get_content_height(id), 50.0);
        assert_eq!(red_pixels(&engine, id), 0);
    }

    #[test]
    fn scroll_position_stays_in_range_after_widening() {
        let block = "<span style='display:inline-block;width:90px;height:90px'></span>";
        let (mut engine, id) = show(&block.repeat(200));
        resize(&mut engine, id, 100, 600);
        engine.scroll(id, mouse::ScrollDelta::Pixels { x: 0.0, y: -1e9 });
        let narrow = engine.get_scroll_y(id);
        assert_eq!(narrow, engine.get_content_height(id) - 600.0);
        resize(&mut engine, id, 800, 600);
        let wide = engine.get_scroll_y(id);
        assert!(0.0 < wide && wide < narrow, "{wide}, was {narrow}");
        assert_eq!(wide, engine.get_content_height(id) - 600.0);
        resize(&mut engine, id, 20_000, 600);
        assert_eq!(engine.get_scroll_y(id), 0.0);
    }

    #[test]
    fn rebuild_drops_the_selection() {
        let (mut engine, id) = show("<p>x");
        let view = engine.views.get_mut(id).unwrap();
        view.selection_rects.push([0.0; 4]);
        view.drag_origin = Some((1.0, 1.0));
        view.drag_active = true;
        resize(&mut engine, id, 700, 600);
        let view = engine.views.get_mut(id).unwrap();
        assert!(view.selection_rects.is_empty() && view.drag_origin.is_none());
        assert!(!view.drag_active);
    }

    #[test]
    fn empty_page_resets_title_and_height() {
        let (mut engine, id) = show("<title>a</title><p style='height:900px'>");
        assert_eq!(engine.get_title(id), "a");
        assert!(engine.get_content_height(id) > 900.0);
        load(&mut engine, id, "");
        assert_eq!(engine.get_title(id), "");
        assert_eq!(engine.get_content_height(id), 0.0);
    }

    #[test]
    fn nul_does_not_end_the_page() {
        let (engine, id) = show("<title>a\0b</title>\0<div style='height:700px'></div>\0");
        assert_eq!(engine.get_title(id), "a\u{fffd}b");
        assert!(engine.get_content_height(id) > 700.0);
    }

    #[test]
    fn data_images_show_without_a_fetch() {
        let (mut engine, id) = show(&format!(
            "<body style='margin:0'><img src='{RED_PNG}' style='display:block'>\
             <div style='width:20px;height:30px;background:url({RED_PNG})'></div>\
             <img src='data:image/png;base64,AAAA'><img src='cid:a'>"
        ));
        assert_eq!(red_pixels(&engine, id), 2 * 20 * 30);
        let pending = engine.take_pending_images();
        let pending: Vec<_> = pending.iter().map(|(_, src, ..)| src.as_str()).collect();
        assert_eq!(pending, ["cid:a"]);
        engine.refresh(id);
        engine.request_render(id);
        assert_eq!(red_pixels(&engine, id), 2 * 20 * 30);
    }

    /// The addresses of the images to fetch, sorted.
    fn pending(engine: &mut Litehtml) -> Vec<String> {
        let images = engine.take_pending_images();
        let mut images: Vec<_> = images.into_iter().map(|(_, src, ..)| src).collect();
        images.sort();
        images
    }

    #[test]
    fn same_path_in_two_stylesheets_is_two_images() {
        let (mut engine, id) = show_at("https://a.example/", "");
        let sheet = |class| format!(".{class}{{width:20px;height:30px;background:url(i.png)}}");
        let sheets = ["x", "y"].map(|c| (format!("https://a.example/{c}/s.css"), sheet(c)));
        engine.set_css_cache(id, sheets.into());
        let page = "<style>@import 'x/s.css'; @import 'y/s.css'; body{margin:0}</style>\
                    <div class=x></div><div class=y></div>";
        load(&mut engine, id, page);
        let (x, y) = ("https://a.example/x/i.png", "https://a.example/y/i.png");
        assert_eq!(pending(&mut engine), [x, y]);

        let png = decode_data_uri(RED_PNG).unwrap();
        engine.load_image_from_bytes(id, y, &png, true);
        engine.flush_staged_images(id, SIZE);
        assert_eq!(red_pixels(&engine, id), 20 * 30);
        // The second box starts in row 30.
        let pixels = engine.get_view(id).pixels();
        assert_ne!(pixels.data()[..4], RED);
        assert_eq!(pixels.data()[800 * 4 * 30..][..4], RED);
        assert!(pending(&mut engine).is_empty());
    }

    #[test]
    fn image_in_page_and_stylesheet_is_requested_once() {
        let (mut engine, id) = show_at("https://a.example/dir/page", "");
        let sheet = "p{background:url(../i.png)} div{background:url(/i.png)}".to_string();
        let sheets = [("https://a.example/css/s.css".to_string(), sheet)];
        engine.set_css_cache(id, sheets.into());
        let page = "<style>@import '/css/s.css'; body{margin:0} img{display:block}\
                    p,div{margin:0;width:20px;height:30px}</style>\
                    <img src='../i.png'><img src='//a.example/i.png'>\
                    <img src='HTTPS://a.example:443/i.png'><p></p><div></div>";
        load(&mut engine, id, page);
        let address = "https://a.example/i.png";
        assert_eq!(pending(&mut engine), [address]);
        let png = decode_data_uri(RED_PNG).unwrap();
        engine.load_image_from_bytes(id, address, &png, false);
        engine.flush_staged_images(id, SIZE);
        assert_eq!(red_pixels(&engine, id), 5 * 20 * 30);
        assert!(pending(&mut engine).is_empty());
    }

    #[test]
    fn image_keys() {
        const PAGE: &str = "https://a.example/dir/page";
        const SHEET: &str = "https://b.example/css/s.css";
        let long = format!("https://a.example/{}", "a".repeat(MAX_BASE_LEN));
        for (page, sheet, src, key) in [
            (PAGE, SHEET, "i.png", "https://b.example/css/i.png"),
            (PAGE, SHEET, "/i.png", "https://b.example/i.png"),
            (PAGE, SHEET, "//c.example/i.png", "https://c.example/i.png"),
            (PAGE, SHEET, "http://c.example/i", "http://c.example/i"),
            (PAGE, "", "i.png", "https://a.example/dir/i.png"),
            (PAGE, "http://[", "i.png", "https://a.example/dir/i.png"),
            ("", "", "i.png", "i.png"),
            (&long, "", "i.png", "i.png"),
            (&long, SHEET, "i.png", "https://b.example/css/i.png"),
            ("", "", "//c.example/i.png", "//c.example/i.png"),
            ("", "", "https://c.example/i", "https://c.example/i"),
            ("http://[", "http://[", "i.png", "i.png"),
            (PAGE, SHEET, "cid:a@B", "cid:a@B"),
            (PAGE, SHEET, "", ""),
            (PAGE, "", "", ""),
            (PAGE, SHEET, "data:,x y", "data:,x y"),
            (PAGE, SHEET, "\n DaTa:broken", "\n DaTa:broken"),
            (
                PAGE,
                SHEET,
                "d\u{e9}t\u{e9}",
                "https://b.example/css/d%C3%A9t%C3%A9",
            ),
        ] {
            let mut container = WebviewContainer::new(1, 1, 1.0);
            container.base_url = page.to_string();
            assert_eq!(container.image_key(src, sheet), key, "{page} {sheet}");
        }
    }

    #[test]
    fn base_href_applies_to_links_and_images() {
        let page = "https://a.example/dir/page";
        let too_long = format!("<base href='/{}/'>", "a".repeat(MAX_BASE_LEN));
        for (url, base, expected) in [
            (page, "", "https://a.example/dir/"),
            (page, "<base href='/x/'>", "https://a.example/x/"),
            (page, &too_long, "https://a.example/dir/"),
            (
                page,
                "<base target=_blank><base href=/1/><base href=/2/>",
                "https://a.example/1/",
            ),
            (
                page,
                "<base href='http://['><base href=/2/>",
                "https://a.example/dir/",
            ),
            (
                page,
                "<base href='https://b.example/y/'>",
                "https://b.example/y/",
            ),
            (
                "",
                "<base href='https://b.example/y/'>",
                "https://b.example/y/",
            ),
        ] {
            let (mut engine, id) = show_at(
                url,
                &format!(
                    "{base}<a href=next style='display:block;height:50px'></a><img src=i.png>"
                ),
            );
            for _ in 0..2 {
                let link = click(&mut engine, id, 20.0, 20.0);
                assert_eq!(link, Some(format!("{expected}next")), "{base}");
                let (_, src, baseurl, _) = engine.take_pending_images().remove(0);
                let image = resolve_url(&src, &baseurl, &engine.get_url(id)).unwrap();
                assert_eq!(image.as_str(), format!("{expected}i.png"), "{base}");
                engine.refresh(id);
                engine.request_render(id);
            }
        }
    }

    #[test]
    fn base_href_does_not_outlive_its_page() {
        let (mut engine, id) = show_at("https://a.example/", "<base href='https://b.example/'>");
        load(
            &mut engine,
            id,
            "<a href=next style='display:block;height:50px'></a>",
        );
        let link = click(&mut engine, id, 20.0, 20.0);
        assert_eq!(link.as_deref(), Some("https://a.example/next"));
    }

    #[test]
    fn fragments_find_their_element() {
        let ids = ["a%20b", "a b", "\u{e9}", "x.y"];
        let targets = ids.map(|id| format!("<div id='{id}' style='height:1000px'></div>"));
        let html = format!(
            "<body style='margin:0'><div style='height:1000px'></div>{}\
             <a name=named style='display:block;height:1000px'></a>",
            targets.concat()
        );
        let (mut engine, id) = show(&html);
        for (fragment, expected) in [
            ("a%20b", Some(1000.0)),
            ("a b", Some(2000.0)),
            ("a%20%62", Some(2000.0)),
            ("%C3%A9", Some(3000.0)),
            ("\u{e9}", Some(3000.0)),
            ("x.y", Some(4000.0)),
            ("named", Some(5000.0)),
            ("n%61med", Some(5000.0)),
            ("", Some(0.0)),
            ("Top", Some(0.0)),
            ("t%6Fp", Some(0.0)),
            ("missing", None),
        ] {
            engine.scroll(id, mouse::ScrollDelta::Pixels { x: 0.0, y: -500.0 });
            let before = engine.get_scroll_y(id);
            let found = engine.scroll_to_fragment(id, fragment);
            assert_eq!(found, expected.is_some(), "{fragment}");
            assert_eq!(
                engine.get_scroll_y(id),
                expected.unwrap_or(before),
                "{fragment}"
            );
        }

        let (mut engine, id) = show("<div style='height:2000px'></div><p id=top>");
        assert!(engine.scroll_to_fragment(id, "top"));
        assert!(engine.get_scroll_y(id) > 0.0);
    }

    #[test]
    fn fragment_links() {
        const PAGE: &str = "https://a.example/page";
        let base = "<base href='https://b.example/'>";
        for (url, base, href, link) in [
            ("", "", "#part", None),
            ("", base, "#part", None),
            (PAGE, "", "#part", None),
            (PAGE, "<base href='/page'>", "#part", None),
            (PAGE, base, "#part", Some("https://b.example/#part")),
            (PAGE, base, "https://a.example/page#part", None),
        ] {
            let html = format!(
                "{base}<a href='{href}' style='display:block;height:50px'></a>\
                 <div style='height:1000px'></div><p id=part style='height:1000px'>"
            );
            let (mut engine, id) = show_at(url, &html);
            assert_eq!(
                click(&mut engine, id, 20.0, 20.0).as_deref(),
                link,
                "{url} {base}"
            );
            assert_eq!(
                engine.get_scroll_y(id) > 1000.0,
                link.is_none(),
                "{url} {base}"
            );
        }
    }
}
