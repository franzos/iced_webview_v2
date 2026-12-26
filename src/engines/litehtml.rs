use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use iced::keyboard;
use iced::mouse::{self, Interaction};
use iced::{Point, Rectangle, Size};
use percent_encoding::percent_decode_str;

use super::{Engine, PageType, PixelFormat, ViewId, ViewManager, FRAME_TIME};
use crate::fetch::MAX_CSS_BYTES;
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

/// Cap for the images collected from a page. More than are fetched, because some can't be.
const MAX_IMAGE_KEYS: usize = 1024;

/// iced uploads an image of this size or more in the background, so it shows a few frames late.
const MAX_STRIP_BYTES: u32 = 2 << 20;

/// How long the wheel stays with the page after scrolling it, even if an element that scrolls comes
/// under the cursor. Looking for one is slow on long pages.
const WHEEL_LATCH: Duration = Duration::from_millis(500);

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
    /// Bytes of stylesheets left for the document being built. litehtml parses a sheet again for
    /// every link to it.
    css_left: Cell<usize>,
    /// `data:` images that were decoded, or failed to. litehtml asks again for every element.
    data_images: HashSet<String>,
    /// The names of the other images.
    image_keys: HashSet<String>,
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
            css_left: Cell::new(MAX_CSS_BYTES),
            data_images: HashSet::new(),
            image_keys: HashSet::new(),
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
        self.image_keys.clear();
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
        if self.image_keys.len() < MAX_IMAGE_KEYS && self.image_keys.insert(key.to_string()) {
            self.inner.load_image(&key, baseurl, redraw_on_ready);
        }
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
            if let Some(left) = self.css_left.get().checked_sub(cached.len()) {
                self.css_left.set(left);
                return (cached.clone(), Some(key));
            }
        }
        // Not fetched, or too much.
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
    /// one layout instead of one per image.
    staged_images: Vec<(String, Vec<u8>, bool)>,
    /// Selection highlight rects in logical coords of the document.
    /// Drawn as iced quads by the widget so the base image Handle stays stable.
    selection_rects: Vec<[f32; 4]>,
    scroll_y: f32,
    /// When the wheel scrolled the page, if that was the last thing it did.
    page_wheel: Option<Instant>,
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
    /// The same for elements that scrolled since `last_frame` was drawn.
    scrolled: Vec<(f32, f32)>,
    /// The visible part of `changed` and `scrolled`: rows that cover `last_frame`, by their first
    /// row.
    patch: Vec<(u32, ImageInfo)>,
    /// Whether `patch` lacks the last change.
    stale: bool,
}

impl LitehtmlView {
    fn clamp_scroll(&self, y: f32) -> f32 {
        let max_scroll = (self.content_height - self.size.height as f32).max(0.0);
        y.clamp(0.0, max_scroll)
    }

    fn scroll_to(&mut self, y: f32) {
        let y = self.clamp_scroll(y);
        if std::mem::replace(&mut self.scroll_y, y) == y {
            return;
        }
        // Finding the element at the cursor for every step is too slow on long pages.
        self.unhover();
        if self.drag_origin.is_some() {
            // Releasing the button only clicks a hovered link.
            self.hover();
        }
    }

    /// Scroll the elements at `point`, and the page if none of them can move up or down.
    fn wheel(&mut self, point: Option<Point>, delta: mouse::ScrollDelta) {
        let (x, y) = match delta {
            mouse::ScrollDelta::Lines { x, y } => (x * 40.0, y * 40.0),
            mouse::ScrollDelta::Pixels { x, y } => (x, y),
        };
        let [dx, dy] = [x, y].map(|d| if d.is_finite() { -d } else { 0.0 });
        let before = self.scroll_y;
        if self.page_wheel.is_some_and(|at| at.elapsed() < WHEEL_LATCH) {
            self.scroll_to(before + dy);
        }
        if self.scroll_y == before {
            let moved = point.map_or(0.0, |point| self.scroll_panes(point, dx, dy));
            if moved == 0.0 {
                self.scroll_to(before + dy);
            }
        }
        self.page_wheel = (self.scroll_y != before).then(Instant::now);
        if self.drag_active {
            self.extend_selection();
        }
    }

    /// Returns the distance moved up or down.
    fn scroll_panes(&mut self, point: Point, dx: f32, dy: f32) -> f32 {
        let Some(state) = &mut self.doc_state else {
            return 0.0;
        };
        let y = point.y + self.scroll_y;
        let moved = state.doc.on_scroll(dx, dy, point.x, y, point.x, y);
        if moved.x == 0.0 && moved.y == 0.0 {
            return 0.0;
        }
        for pane in state.doc.redraw_boxes() {
            let mut area = (pane.y, pane.y + pane.height);
            self.scrolled.retain(|&(top, bottom)| {
                let apart = bottom < area.0 || area.1 < top;
                if !apart {
                    area = (area.0.min(top), area.1.max(bottom));
                }
                apart
            });
            self.scrolled.push(area);
        }
        self.stale = true;
        self.recompute_selection();
        self.hover();
        moved.y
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
            self.add_changes(restyled);
        }
        self.cursor = css_cursor_to_interaction(self.container().inner().cursor());
    }

    /// Go back to the styles of `last_frame`.
    fn unhover(&mut self) {
        if let Some(state) = &mut self.doc_state {
            state.doc.on_mouse_leave();
        }
        self.stale |= self.changed.take().is_some();
    }

    /// Note what a mouse event changed. The outer elements hovered before it can still be.
    fn add_changes(&mut self, restyled: bool) {
        let Some(state) = self.doc_state.as_ref().filter(|_| restyled) else {
            return;
        };
        let boxes = state.doc.redraw_boxes();
        let (top, bottom) = self.changed.unwrap_or((f32::MAX, f32::MIN));
        self.changed = Some(boxes.iter().fold((top, bottom), |(top, bottom), b| {
            (top.min(b.y), bottom.max(b.y + b.height))
        }));
        self.stale = true;
    }

    fn end_selection(&mut self) {
        if let Some(state) = &mut self.doc_state {
            state.selection.clear();
        }
        self.selection_rects.clear();
        self.drag_origin = None;
        self.drag_active = false;
    }

    /// Select the text from where the button was pressed up to `pointer`.
    fn extend_selection(&mut self) {
        let Some((state, point)) = self.doc_state.as_mut().zip(self.pointer) else {
            return;
        };
        let (x, y) = (point.x, point.y + self.scroll_y);
        state
            .selection
            .extend_to(&state.doc, &*state.measure, x, y, x, y);
        self.show_selection();
    }

    /// Move the highlight to where the text is now.
    fn recompute_selection(&mut self) {
        if let Some(state) = &mut self.doc_state {
            let measure = &*state.measure;
            state.selection.recompute_rectangles(&state.doc, measure);
        }
        self.show_selection();
    }

    fn show_selection(&mut self) {
        self.selection_rects.clear();
        if let Some(state) = &self.doc_state {
            let rectangles = state.selection.rectangles().iter();
            self.selection_rects
                .extend(rectangles.map(|r| [r.x, r.y, r.width, r.height]));
        }
    }

    /// Paint the visible part of what differs from `last_frame`, unless `patch` has it.
    fn paint_patch(&mut self) {
        if self.doc_state.is_none() {
            // The old page shows until the next render.
            return;
        }
        let (top, bottom) = (self.scroll_y, self.scroll_y + self.size.height as f32);
        let visible = self.changed.iter().chain(&self.scrolled);
        let visible = visible
            .map(|area| (area.0.max(top), area.1.min(bottom)))
            .filter(|(top, bottom)| top <= bottom)
            .reduce(|a, b| (a.0.min(b.0), a.1.max(b.1)));
        // Backgrounds are rounded to whole document pixels, so one more on both sides.
        let scale = self.container().inner().scale_factor();
        let (first, end) = visible.map_or((0, 0), |(top, bottom)| {
            let end = ((bottom + 1.0) * scale).ceil() as u32;
            let first = ((top - 1.0) * scale).floor() as u32;
            (first, end.min(self.last_frame.image_height()))
        });
        if first >= end {
            self.patch.clear();
            return;
        }
        let rows = |(_, rows): &(u32, ImageInfo)| rows.image_height();
        let height: u32 = self.patch.iter().map(rows).sum();
        let start = self.patch.first().map_or(0, |(row, _)| *row);
        if !self.stale && start <= first && end <= start + height {
            return;
        }
        self.stale = false;
        self.patch.clear();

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
/// the page doesn't redraw it. A page is cut at 32,768 px, or earlier if the image would exceed 256 MiB.
///
/// `:hover` and `:active` styles are drawn on top of it and don't change the layout: larger text can
/// be cut off, and elements with `display: none` don't appear. Scrolling the page removes them until
/// the mouse moves.
///
/// The mouse wheel scrolls elements with `overflow: auto` or `overflow: scroll`, and the page once
/// they are at their end. `overflow-x` and `overflow-y` on their own have no effect. A refresh, a new
/// size and a new scale factor put them back to their start.
///
/// Images load over http(s) and from `data:` URLs, up to 128 images and 64 MB per page.
/// Stylesheets that a page links to, and the ones those import, load for [`PageType::Url`] only, up
/// to 4 MB per page. One that is linked twice counts twice.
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

fn load_staged_images(view: &mut LitehtmlView) {
    for (url, bytes, _) in std::mem::take(&mut view.staged_images) {
        let inner = view.container_mut().inner_mut();
        inner.load_image_data(&url, &bytes);
    }
}

/// Lay out the view's HTML from scratch, with the images that arrived since the last time.
fn rebuild_document(view: &mut LitehtmlView) {
    view.doc_state = None;
    view.title.clear();
    view.content_height = 0.0;
    view.end_selection();
    load_staged_images(view);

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
    container.css_left.set(MAX_CSS_BYTES);
    container.caption.clear();

    let measure = view.container().inner().text_measure_fn();
    // litehtml takes the HTML as a C string.
    let html = view.html.replace('\0', "\u{fffd}");

    // SAFETY: `Drop` frees the container after the document. For aliasing see `container`.
    let container: &'static mut WebviewContainer = unsafe { &mut *view.container_ptr };

    match Document::from_html(&html, container, None, Some(USER_CSS)) {
        Err(e) => {
            log::warn!("litehtml: from_html failed: {e:?}");
        }
        Ok(doc) => {
            view.doc_state = Some(DocumentState {
                doc,
                measure: Box::new(measure),
                selection: Selection::new(),
            });
        }
    }

    view.title = view.container().caption.clone();
    lay_out(view);
}

/// Lay out the document. Elements inside of it keep their scroll offsets.
fn lay_out(view: &mut LitehtmlView) {
    let w = view.size.width;
    let max_height = max_render_height(w, view.container().inner().scale_factor()) as f32;
    if let Some(state) = &mut view.doc_state {
        let _ = state.doc.render(w as f32);
        let height = state.doc.height();
        if height > max_height && !view.cut_logged {
            view.cut_logged = true;
            log::warn!("litehtml: page is {height} px high, cut at {max_height} px");
        }
        // Clamp so scrolling stays within the rendered buffer.
        view.content_height = height.min(max_height);
    }
    view.scroll_y = view.clamp_scroll(view.scroll_y);
    view.recompute_selection();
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
    view.patch.clear();
    view.scrolled.clear();
    view.stale = false;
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
        view.patch.clear();
        view.needs_render = false;
        return;
    }

    if view.doc_state.is_none() {
        rebuild_document(view);
    } else {
        load_staged_images(view);
        lay_out(view);
    }
    capture_frame(view);
    view.hover();
    view.paint_patch();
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
            page_wheel: None,
            content_height: 0.0,
            cut_logged: false,
            size,
            drag_origin: None,
            drag_active: false,
            pointer: None,
            changed: None,
            scrolled: Vec::new(),
            patch: Vec::new(),
            stale: false,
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
                if let Some(view) = self.views.get_mut(id) {
                    view.wheel(Some(point), delta);
                }
            }
            mouse::Event::ButtonPressed(mouse::Button::Left) => {
                let Some(view) = self.views.get_mut(id) else {
                    return;
                };
                view.end_selection();
                view.drag_origin = Some((point.x, point.y));
                view.pointer = Some(point);
                if let Some(ref mut state) = view.doc_state {
                    let doc_y = point.y + view.scroll_y;
                    let restyled = state.doc.on_lbutton_down(point.x, doc_y, point.x, doc_y);
                    let (measure, x) = (&*state.measure, point.x);
                    state
                        .selection
                        .start_at(&state.doc, measure, x, doc_y, x, doc_y);
                    view.add_changes(restyled);
                }
            }
            mouse::Event::CursorMoved { .. } => {
                let Some(view) = self.views.get_mut(id) else {
                    return;
                };

                if view.pointer.replace(point) != Some(point) {
                    view.page_wheel = None;
                }
                view.hover();

                if let Some((ox, oy)) = view.drag_origin {
                    let dx = point.x - ox;
                    let dy = point.y - oy;

                    if !view.drag_active && (dx * dx + dy * dy).sqrt() >= 4.0 {
                        view.drag_active = true;
                    }
                    if view.drag_active {
                        view.extend_selection();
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
                    view.add_changes(restyled);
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
            view.paint_patch();
            view.collect_images();
        }
    }

    fn scroll(&mut self, id: ViewId, delta: mouse::ScrollDelta) {
        let Some(view) = self.views.get_mut(id) else {
            return;
        };
        view.wheel(view.pointer, delta);
        view.paint_patch();
        view.collect_images();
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
                view.page_wheel = None;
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
        view.paint_patch();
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
        engine.views.get_mut(id).unwrap().page_wheel = None;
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
    fn hover_style_of_a_table_body_shows() {
        let (mut engine, id) = show(
            "<style>body{margin:0} p{margin:0;width:50px;height:50px} tbody:hover td{background:#f00}\
             tbody:hover{color:#f00}</style><table><tbody><tr><td><p>x</table>",
        );
        move_to(&mut engine, id, 20.0, 20.0);
        let pixels = shown(&engine, id);
        let red = pixels.as_chunks::<4>().0.iter().filter(|&&p| p == RED);
        assert!(red.count() >= 50 * 50);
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

    /// Turn the wheel at a point of the view. Positive distances go right and down.
    fn wheel(engine: &mut Litehtml, id: ViewId, at: (f32, f32), dx: f32, dy: f32) {
        let delta = mouse::ScrollDelta::Pixels { x: -dx, y: -dy };
        mouse(
            engine,
            id,
            mouse::Event::WheelScrolled { delta },
            at.0,
            at.1,
        );
    }

    /// Whether the visible rows show what a new frame of the same document has there.
    fn is_up_to_date(engine: &mut Litehtml, id: ViewId) -> bool {
        let shown = shown(engine, id);
        let view = engine.views.get_mut(id).unwrap();
        let (scrolled, stale) = (view.scrolled.clone(), view.stale);
        let (frame, patch) = (view.last_frame.clone(), view.patch.clone());
        let pointer = view.pointer;
        view.unhover();
        capture_frame(view);
        let redrawn = std::mem::replace(&mut view.last_frame, frame);
        (view.scrolled, view.stale, view.patch) = (scrolled, stale, patch);
        assert!(pointer.is_none(), "hover styles aren't part of a frame");
        let row = redrawn.image_width() as usize * 4;
        let scale = view.container().inner().scale_factor();
        let first = (view.scroll_y * scale).ceil() as usize * row;
        let end = first + (view.size.height as f32 * scale) as usize * row;
        let visible = first..end.min(shown.len());
        shown[visible.clone()] == redrawn.pixels().data()[visible]
    }

    /// 100 lines of 20 px and a red one in an element with this style, and 1000 px below it.
    fn pane(style: &str) -> String {
        format!(
            "<style>body{{margin:0}} div{{overflow:auto;{style}}} p{{margin:0;height:20px}}</style>\
             <div>{}<p style='background:#f00'></div><p style='height:1000px'>",
            "<p>word</p>".repeat(100)
        )
    }

    /// The first row that is red up to the right edge.
    fn red_row(engine: &Litehtml, id: ViewId) -> Option<usize> {
        let width = engine.get_view(id).image_width() as usize * 4;
        shown(engine, id)
            .chunks(width)
            .position(|row| row.ends_with(&RED))
    }

    #[test]
    fn pane_scrolls_to_its_end_before_the_page() {
        let (mut engine, id) = show(&pane("height:100vh"));
        let frame = engine.get_view(id).as_handle();
        assert_eq!(red_row(&engine, id), None);
        // The rest of the distance is dropped at the end of the pane.
        for (y, page) in [(1000.0, 0.0), (1000.0, 0.0), (300.0, 300.0)] {
            wheel(&mut engine, id, (5.0, 5.0), 0.0, y);
            assert_eq!(engine.get_scroll_y(id), page);
            assert!(is_up_to_date(&mut engine, id));
        }
        assert_eq!(red_row(&engine, id), Some(580));
        assert_eq!(engine.get_view(id).as_handle(), frame);
        assert_eq!(engine.tick(id), None);
    }

    #[test]
    fn wheel_stays_with_the_page_until_the_cursor_moves() {
        let (mut engine, id) = show(&pane("height:300px"));
        let (page, pane) = ((5.0, 450.0), (5.0, 5.0));
        wheel(&mut engine, id, page, 0.0, 100.0);
        wheel(&mut engine, id, pane, 0.0, 50.0);
        assert_eq!(engine.get_scroll_y(id), 150.0);
        // Unless the page can't move.
        wheel(&mut engine, id, pane, 0.0, -1e6);
        assert!(engine.get_patch(id).is_empty());
        wheel(&mut engine, id, pane, 0.0, -50.0);
        wheel(&mut engine, id, pane, 0.0, 50.0);
        assert_eq!(engine.get_scroll_y(id), 0.0);
        assert!(!engine.get_patch(id).is_empty());

        wheel(&mut engine, id, page, 0.0, 100.0);
        move_to(&mut engine, id, pane.0, pane.1);
        wheel(&mut engine, id, pane, 0.0, 50.0);
        assert_eq!(engine.get_scroll_y(id), 100.0);
        // Without a cursor position, there's no element to scroll.
        mouse(&mut engine, id, mouse::Event::CursorLeft, 5.0, 5.0);
        scroll(&mut engine, id, 20.0);
        assert_eq!(engine.get_scroll_y(id), 120.0);
    }

    #[test]
    fn each_axis_scrolls_the_innermost_element_that_can_move() {
        let (mut engine, id) = show(
            "<style>body{margin:0} div{overflow:auto} p{margin:0;height:50px}</style>\
             <div style='height:300px'><div style='width:100px'>\
             <p style='width:200px;background:linear-gradient(90deg,#fff 50%,#f00 50%)'></div>\
             <p style='height:900px'></div><p style='height:900px'>",
        );
        let red = |engine: &Litehtml| {
            let pixels = shown(engine, id);
            pixels
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|&&p| p == RED)
                .count()
        };
        wheel(&mut engine, id, (5.0, 5.0), 40.0, 0.0);
        assert_eq!(red(&engine), 40 * 50);
        wheel(&mut engine, id, (5.0, 5.0), 40.0, 20.0);
        assert_eq!((red(&engine), engine.get_scroll_y(id)), (80 * 30, 0.0));
        // The wide one can't move down, and the outer one is at its end.
        wheel(&mut engine, id, (5.0, 5.0), 0.0, -20.0);
        wheel(&mut engine, id, (200.0, 5.0), 0.0, 1e6);
        wheel(&mut engine, id, (200.0, 5.0), 0.0, 40.0);
        assert_eq!((red(&engine), engine.get_scroll_y(id)), (0, 40.0));
        assert!(is_up_to_date(&mut engine, id));
    }

    #[test]
    fn broken_distances_scroll_nothing() {
        let (mut engine, id) = show(&pane("height:300px"));
        for y in [5.0, 400.0] {
            for d in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
                wheel(&mut engine, id, (5.0, y), d, d);
            }
        }
        let delta = mouse::ScrollDelta::Lines {
            x: 0.0,
            y: f32::MIN,
        };
        engine.scroll(id, delta);
        assert_eq!(engine.get_scroll_y(id), 0.0);
        assert!(engine.get_patch(id).is_empty());
    }

    #[test]
    fn scrolled_pane_stays_as_it_is() {
        let html = "<p style='height:700px'></p>".to_string() + &pane("height:300px");
        for scale in [1.0, 1.25, 2.0] {
            let mut engine = Litehtml::default();
            engine.set_scale_factor(scale);
            let id = engine.new_view(SIZE, Some(PageType::Html(html.clone())));
            scroll(&mut engine, id, 400.0);
            wheel(&mut engine, id, (5.0, 310.0), 0.0, 77.3);
            assert!(is_up_to_date(&mut engine, id));
            // Out of view, back into it, and only a part of it.
            for y in [-1e6, 150.0, 50.0, 1e6, -500.0] {
                scroll(&mut engine, id, y);
                assert!(is_up_to_date(&mut engine, id), "{scale} {y}");
            }
            move_to(&mut engine, id, 5.0, 5.0);
            mouse(&mut engine, id, mouse::Event::CursorLeft, 5.0, 5.0);
            assert!(!engine.get_patch(id).is_empty());
            assert!(is_up_to_date(&mut engine, id));

            scroll(&mut engine, id, -1e6);
            assert!(engine.get_patch(id).is_empty());
            engine.refresh(id);
            engine.request_render(id);
            assert!(engine.views.get(id).unwrap().scrolled.is_empty());
            assert!(is_up_to_date(&mut engine, id));
        }
    }

    #[test]
    fn page_scrolls_without_a_repaint_where_nothing_changed() {
        let (mut engine, id) = show(&pane("height:100px"));
        wheel(&mut engine, id, (5.0, 5.0), 0.0, 50.0);
        let patch = |engine: &Litehtml| {
            let rows = engine.get_patch(id).first();
            rows.map(|(_, rows)| rows.as_handle())
        };
        let before = patch(&engine);
        wheel(&mut engine, id, (5.0, 300.0), 0.0, 50.0);
        assert_eq!(patch(&engine), before);
        wheel(&mut engine, id, (5.0, 300.0), 0.0, 200.0);
        assert_eq!(patch(&engine), None);
    }

    #[test]
    fn offsets_survive_an_arriving_image() {
        let img = "https://a.example/1.png";
        let html = format!(
            "<img src='{img}' style='display:block'>{0}{0}",
            pane("height:200px")
        );
        let (mut engine, id) = show(&html);
        wheel(&mut engine, id, (5.0, 5.0), 0.0, 1e6);
        scroll(&mut engine, id, 1200.0);
        wheel(&mut engine, id, (5.0, 5.0), 0.0, 1e6);
        engine.load_image_from_bytes(id, img, &decode_data_uri(RED_PNG).unwrap(), false);
        engine.flush_staged_images(id, SIZE);
        // Both panes moved down by the image's 30 px, and their red line is the last one.
        let pixels = shown(&engine, id);
        let rows: Vec<_> = pixels.chunks(800 * 4).enumerate().collect();
        let red = rows.iter().filter(|(_, row)| row.ends_with(&RED));
        let red: Vec<_> = red.map(|(i, _)| *i).collect();
        assert_eq!(red, (210..230).chain(1410..1430).collect::<Vec<_>>());
        assert_eq!(
            (engine.get_scroll_y(id), engine.get_content_height(id)),
            (1200.0, 2430.0)
        );
        assert!(engine.get_patch(id).is_empty());
        wheel(&mut engine, id, (5.0, 35.0), 0.0, -20.0);
        assert!(is_up_to_date(&mut engine, id));

        load(&mut engine, id, &html);
        assert_eq!(red_row(&engine, id), None);
    }

    #[test]
    fn arriving_image_moves_no_superscript() {
        let img = "https://a.example/1.png";
        let (mut engine, id) = show(&format!(
            "<style>sup{{position:relative;top:-4px;left:9px}}</style><p>a<sup>2</sup> b</p>\
             <img src='{img}'>"
        ));
        let png = decode_data_uri(RED_PNG).unwrap();
        let mut arrive = || {
            engine.load_image_from_bytes(id, img, &png, false);
            engine.flush_staged_images(id, SIZE);
            shown(&engine, id)
        };
        assert!(arrive() == arrive());
    }

    #[test]
    fn image_that_arrives_while_the_button_is_down() {
        let img = "https://a.example/1.png";
        let html = format!(
            "<style>body{{margin:0}} div{{height:90px;overflow:auto}} a{{display:block;\
             height:500px}}</style><div><a href='https://a.example/x'>one two</a></div>\
             <img src='{img}'>"
        );
        let left = mouse::Button::Left;
        let png = decode_data_uri(RED_PNG).unwrap();
        for (scrolled, dragged) in [(true, true), (true, false), (false, true), (false, false)] {
            let (mut engine, id) = show(&html);
            if scrolled {
                wheel(&mut engine, id, (5.0, 5.0), 0.0, 3.0);
            }
            let event = mouse::Event::ButtonPressed(left);
            mouse(&mut engine, id, event, 1.0, 9.0);
            if dragged {
                move_to(&mut engine, id, 500.0, 9.0);
            }
            engine.load_image_from_bytes(id, img, &png, false);
            engine.flush_staged_images(id, SIZE);
            let event = mouse::Event::ButtonReleased(left);
            mouse(&mut engine, id, event, 1.0, 9.0);
            assert_eq!(take_link(&mut engine, id).is_none(), dragged, "{scrolled}");
            let text = dragged.then(|| "one two".to_string());
            assert_eq!(engine.get_selected_text(id), text, "{scrolled}");
        }
    }

    #[test]
    fn mouse_hits_what_a_scrolled_pane_shows() {
        let links: String = (0..50)
            .map(|i| format!("<a href='https://a.example/{i}'>x</a>"))
            .collect();
        let (mut engine, id) = show(&format!(
            "<style>body{{margin:0}} div{{height:200px;overflow:auto}} a{{display:block;\
             height:20px}} a:hover{{background:#f00}}</style><div>{links}</div>"
        ));
        move_to(&mut engine, id, 5.0, 45.0);
        assert_eq!(red_row(&engine, id), Some(40));
        assert_eq!(engine.get_cursor(id), Interaction::Pointer);
        wheel(&mut engine, id, (5.0, 45.0), 0.0, 110.0);
        assert_eq!(red_row(&engine, id), Some(30));
        assert_eq!(
            click(&mut engine, id, 5.0, 45.0).unwrap(),
            "https://a.example/7"
        );
        // Not the link the button was pressed on.
        let left = mouse::Button::Left;
        mouse(
            &mut engine,
            id,
            mouse::Event::ButtonPressed(left),
            5.0,
            45.0,
        );
        wheel(&mut engine, id, (5.0, 45.0), 0.0, 100.0);
        mouse(
            &mut engine,
            id,
            mouse::Event::ButtonReleased(left),
            5.0,
            45.0,
        );
        assert_eq!(take_link(&mut engine, id), None);
    }

    /// Selects lines `first` to `last` of what `pane` shows at the top of the view.
    fn drag(engine: &mut Litehtml, id: ViewId, first: f32, last: f32) {
        let (from, to) = (first * 20.0 + 10.0, last * 20.0 + 10.0);
        let left = mouse::Button::Left;
        mouse(engine, id, mouse::Event::ButtonPressed(left), 0.0, from);
        move_to(engine, id, 300.0, to);
    }

    #[test]
    fn selection_moves_with_its_pane() {
        let (mut engine, id) = show(&pane("height:200px"));
        let rows = |engine: &Litehtml| {
            let rects = engine.get_selection_rects(id).iter();
            rects.map(|r| (r[1], r[3])).collect::<Vec<_>>()
        };
        let released = mouse::Event::ButtonReleased(mouse::Button::Left);
        drag(&mut engine, id, 2.0, 4.0);
        mouse(&mut engine, id, released, 300.0, 90.0);
        let before = rows(&engine);
        assert_eq!(before.len(), 3);
        let text = engine.get_selected_text(id);
        assert_eq!(text.as_ref().unwrap().matches("word").count(), 3);

        let at = (5.0, 5.0);
        wheel(&mut engine, id, at, 0.0, 40.0);
        let moved: Vec<_> = before.iter().map(|r| (r.0 - 40.0, r.1)).collect();
        assert_eq!(rows(&engine), moved);
        wheel(&mut engine, id, at, 0.0, 20.0);
        assert_eq!(rows(&engine).len(), 2);
        wheel(&mut engine, id, at, 0.0, 10.0);
        let cut = rows(&engine)[0];
        assert!(cut.0 == 0.0 && cut.1 < before[0].1);
        wheel(&mut engine, id, at, 0.0, 1000.0);
        assert!(rows(&engine).is_empty());
        assert_eq!(engine.get_selected_text(id), text);
        wheel(&mut engine, id, at, 0.0, -1e6);
        assert_eq!(rows(&engine), before);
    }

    #[test]
    fn drag_goes_on_while_a_pane_scrolls() {
        let (mut engine, id) = show(&pane("height:200px"));
        let words = |engine: &Litehtml| {
            let text = engine.get_selected_text(id).unwrap_or_default();
            text.matches("word").count()
        };
        drag(&mut engine, id, 2.0, 4.0);
        wheel(&mut engine, id, (300.0, 90.0), 0.0, 100.0);
        // Lines 2 to 9, of which 5 to 9 are visible.
        assert_eq!(words(&engine), 8);
        let rects = engine.get_selection_rects(id);
        assert_eq!(rects.len(), 5);
        assert!(rects.iter().all(|r| r[1] >= 0.0 && r[1] + r[3] <= 100.0));
        move_to(&mut engine, id, 300.0, 110.0);
        assert_eq!(words(&engine), 9);
        // The page scrolls under the cursor too, once the pane is at its end.
        wheel(&mut engine, id, (300.0, 110.0), 0.0, 1e6);
        wheel(&mut engine, id, (300.0, 110.0), 0.0, 20.0);
        assert_eq!((words(&engine), engine.get_scroll_y(id)), (96, 20.0));

        // Pressed, scrolled, and only then moved.
        load(&mut engine, id, &pane("height:200px"));
        let pressed = mouse::Event::ButtonPressed(mouse::Button::Left);
        mouse(&mut engine, id, pressed, 0.0, 30.0);
        wheel(&mut engine, id, (0.0, 30.0), 0.0, 100.0);
        move_to(&mut engine, id, 300.0, 30.0);
        assert_eq!(words(&engine), 6);
        assert_eq!(engine.get_selection_rects(id).len(), 2);
    }

    #[test]
    fn selection_beyond_a_pane_is_cut_to_it() {
        let html = "<p>above</p>".to_string() + &pane("height:200px") + "<p>below";
        let (mut engine, id) = show(&html);
        let rows = |engine: &Litehtml| {
            let rects = engine.get_selection_rects(id).iter();
            rects.map(|r| r[1].floor()).collect::<Vec<_>>()
        };
        drag(&mut engine, id, 0.0, 3.0);
        let released = mouse::Event::ButtonReleased(mouse::Button::Left);
        mouse(&mut engine, id, released, 300.0, 70.0);
        let (text, before) = (engine.get_selected_text(id), rows(&engine));
        assert_eq!(before.len(), 4);
        wheel(&mut engine, id, (5.0, 100.0), 0.0, 20.0);
        assert_eq!(rows(&engine), before[..3]);
        wheel(&mut engine, id, (5.0, 100.0), 0.0, 500.0);
        assert_eq!(rows(&engine), before[..1]);
        assert_eq!(engine.get_selected_text(id), text);
        wheel(&mut engine, id, (5.0, 100.0), 0.0, -1e6);
        assert_eq!(rows(&engine), before);
    }

    #[test]
    fn engine_scroll_finds_images_of_hover_styles() {
        let img = "https://a.example/1.png";
        let (mut engine, id) = show(&format!(
            "<style>body{{margin:0}} div{{height:90px;overflow:auto}} a,p{{display:block;margin:0;\
             height:200px}} a:hover{{background:url({img})}}</style><div><p></p><a>x</a></div>"
        ));
        move_to(&mut engine, id, 5.0, 5.0);
        assert!(pending(&mut engine).is_empty());
        scroll(&mut engine, id, 200.0);
        assert_eq!(pending(&mut engine), [img]);
    }

    #[test]
    fn selection_survives_an_arriving_image() {
        let img = "https://a.example/1.png";
        let html = format!(
            "<img src='{img}' style='display:block'>{}",
            pane("height:200px")
        );
        let (mut engine, id) = show(&html);
        drag(&mut engine, id, 1.0, 3.0);
        let rows = |engine: &Litehtml| {
            let rects = engine.get_selection_rects(id).iter();
            rects.map(|r| r[1]).collect::<Vec<_>>()
        };
        let (text, before) = (engine.get_selected_text(id), rows(&engine));
        assert_eq!(before.len(), 3);
        engine.load_image_from_bytes(id, img, &decode_data_uri(RED_PNG).unwrap(), false);
        engine.flush_staged_images(id, SIZE);
        let moved: Vec<_> = before.iter().map(|y| y + 30.0).collect();
        assert_eq!(rows(&engine), moved);
        assert_eq!(engine.get_selected_text(id), text);
        // The drag goes on.
        move_to(&mut engine, id, 300.0, 150.0);
        assert_eq!(rows(&engine).len(), 6);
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
    fn stylesheets_share_a_limit_per_build() {
        let half = format!("/*{}*/", "x".repeat(MAX_CSS_BYTES / 2 - 4));
        let sheets = [("half", half.as_str()), ("last", "p{height:700px}")]
            .map(|(name, css)| (format!("https://a.example/{name}"), css.to_string()));
        for (halves, fits) in [(1, true), (2, false)] {
            let (mut engine, id) = show_at("https://a.example/", "");
            engine.set_css_cache(id, sheets.clone().into());
            let links = "<link rel=stylesheet href=half>".repeat(halves);
            load(
                &mut engine,
                id,
                &format!("{links}<link rel=stylesheet href=last><p>"),
            );
            for _ in 0..3 {
                assert_eq!(engine.get_content_height(id) >= 700.0, fits);
                resize(&mut engine, id, 800, 600);
            }
        }
    }

    #[test]
    fn image_addresses_are_limited() {
        let same = "<img src=same>".repeat(5000);
        let other: String = (0..5000).map(|i| format!("<img src={i}>")).collect();
        let (mut engine, id) = show_at("https://a.example/", &format!("{same}{other}"));
        assert_eq!(pending(&mut engine).len(), MAX_IMAGE_KEYS);
        engine.refresh(id);
        engine.request_render(id);
        assert_eq!(pending(&mut engine).len(), MAX_IMAGE_KEYS);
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
