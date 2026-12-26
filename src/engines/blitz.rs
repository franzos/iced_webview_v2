use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use iced::keyboard;
use iced::mouse::{self, Interaction};
use iced::{Point, Size};

use super::blitz_net::{embeds_images, Provider};
use super::{
    ClipboardRequest, Engine, GpuFrame, GpuFrameHandle, PageType, ViewId, ViewManager, FRAME_TIME,
};
use crate::ImageInfo;

use anyrender_vello::VelloScenePainter;
use blitz_dom::{
    local_name, BaseDocument, Document, DocumentConfig, DocumentMutator, ElementData, NodeId,
};
use blitz_html::DocumentHtmlParser;
use blitz_paint::paint_scene;
use blitz_traits::events::{
    BlitzImeEvent, BlitzKeyEvent, BlitzPointerEvent, BlitzPointerId, BlitzWheelDelta,
    BlitzWheelEvent, BlitzWheelPhase, BlitzWheelSource, KeyState, MouseEventButton,
    MouseEventButtons, PointerCoords, PointerDetails, UiEvent, UiEventData,
};
use blitz_traits::navigation::{NavigationOptions, NavigationProvider};
use blitz_traits::net::{Method, NetProvider};
use blitz_traits::shell::{ColorScheme, ShellProvider, Viewport};
use blitz_traits::time::Timestamp;
use cursor_icon::CursorIcon;
use html5ever::tendril::TendrilSink;
use html5ever::tree_builder::{Tracer, TreeBuilderOpts};
use html5ever::ParseOpts;
use keyboard_types::Modifiers;
use url::Url;

/// Styling, layout and painting recurse. Grids need the most stack, 4.5 KB per level.
const MAX_DEPTH: usize = 256;

/// How often `subscription()` looks for finished requests.
const LOADING_TIME: Duration = Duration::from_millis(100);

/// Layout takes about 4 seconds for this many in an optimized build.
const MAX_ELEMENTS: usize = 100_000;

const PARSE_TIME: Duration = Duration::from_secs(2);

/// Small enough that one chunk of nested tags doesn't overflow the stack while it is parsed.
const PARSE_CHUNK: usize = 4 * 1024;

const TOO_COMPLEX: &str = "<title>Failed to load</title><h1>Failed to load</h1>\
                        <p>This page is too complex to display.</p>";

/// The time on the clock all documents share. Without it, any two clicks on the same spot
/// would count as a double click.
fn now() -> Timestamp {
    static START: LazyLock<Instant> = LazyLock::new(Instant::now);
    Timestamp::from_duration(START.elapsed())
}

/// Captures link clicks from the Blitz document.
struct LinkCapture(Arc<Mutex<Option<String>>>);

impl NavigationProvider for LinkCapture {
    fn navigate_to(&self, options: NavigationOptions) {
        // A link is followed with GET, so a form sent with POST would lose its content.
        if options.method == Method::GET {
            *self.0.lock().unwrap() = Some(options.url.to_string());
        }
    }
}

/// Shell provider that tracks cursor changes and redraw requests from Blitz.
struct WebviewShell {
    cursor: Arc<Mutex<CursorIcon>>,
    redraw_requested: Arc<AtomicBool>,
}

impl ShellProvider for WebviewShell {
    fn set_cursor(&self, icon: Option<CursorIcon>) {
        *self.cursor.lock().unwrap() = icon.unwrap_or_default();
    }

    fn request_redraw(&self) {
        self.redraw_requested.store(true, Ordering::Release);
    }
}

struct BlitzView {
    document: Option<BaseDocument>,
    /// The source of the document, for `refresh`.
    html: String,
    net: Arc<Provider>,
    /// Whether remote content was on when the page being fetched was requested.
    pending_remote: bool,
    /// Where to scroll to once the page has a layout.
    fragment: Option<String>,
    nav_capture: Arc<Mutex<Option<String>>>,
    cursor_icon: Arc<Mutex<CursorIcon>>,
    redraw_requested: Arc<AtomicBool>,
    url: String,
    title: String,
    cursor: Interaction,
    /// Holds no pixels, see `render_view`.
    last_frame: ImageInfo,
    /// Scene published to the shader pipeline. Replaces the CPU pixel readback.
    gpu_frame: GpuFrameHandle,
    needs_render: bool,
    /// Tracked across CursorMoved events so PointerMove dispatches carry
    /// accurate button state — Blitz uses it to detect drag-selection.
    mouse_buttons: MouseEventButtons,
    /// The element that gets the focus back with the view.
    unfocused: Option<NodeId>,
    /// Only a key press sets it.
    clipboard: Option<ClipboardRequest>,
    size: Size<u32>,
    scale: f32,
}

impl Drop for BlitzView {
    fn drop(&mut self) {
        self.net.block_remote();
    }
}

/// HTML rendering engine backed by Blitz (Stylo + Taffy + Vello).
///
/// Supports modern CSS (flexbox, grid, Firefox CSS engine via Stylo),
/// but no floats and no JavaScript. Builds a `vello::Scene` per frame, which the shader
/// widget draws on iced's wgpu device. It needs iced's `wgpu` renderer.
///
/// Images, stylesheets and fonts load over http(s) and from `data:` URLs, up to 512 requests and
/// 64 MB per page. While remote content is off, only `data:` URLs load.
///
/// ## Input
///
/// Keys go to the text field that has the focus, and Tab moves it. They don't scroll the page.
/// Submitting a form follows a link if its method is GET, otherwise it does nothing.
///
/// Ctrl+C, Ctrl+X and Ctrl+V, or Cmd on macOS, copy, cut and paste in text fields, and Shift+Delete
/// cuts. Password fields only paste, `readonly` ones only copy. There is no undo.
///
/// Pasting needs `on_action`. It inserts up to 64 KB, in an `<input>` without line breaks, and only
/// if the field still has the focus when the clipboard answers.
///
/// ## Nesting
///
/// A page with more than 256 nested elements shows a notice instead. Up to there, 2 MB of stack
/// are enough if the dependencies are optimized. Without optimization, 8 MB can overflow, so set
/// this in the app's `Cargo.toml`:
///
/// ```toml
/// [profile.dev.package."*"]
/// opt-level = "s"
/// ```
///
/// The main thread on Windows has 1 MB of stack, which nested grids can still overflow.
///
/// ## Slow pages
///
/// The cost of CSS selectors isn't limited. A page of 100 KB with 6,000 elements and one `a ~ b` rule
/// blocks the app's thread for 10 seconds, and the time grows with the cube of the elements.
///
/// ## Color scheme
///
/// `prefers-color-scheme` follows the environment variable `ICED_WEBVIEW_COLOR_SCHEME` (`dark` or
/// `light`), or else a `GTK_THEME` with `dark` in its name. It's read when the engine is created.
pub struct Blitz {
    views: ViewManager<BlitzView>,
    scale_factor: f32,
    color_scheme: ColorScheme,
    remote_content: bool,
}

impl Blitz {
    /// How often a view needs an update, `None` if it's settled.
    pub(crate) fn tick(&self, id: ViewId) -> Option<Duration> {
        let view = self.views.get(id)?;
        // Read before the redraw flag, which a request sets before it ends.
        let loading = view.net.is_busy();
        let animating = view.document.as_ref().is_some_and(|doc| doc.is_animating());
        if view.needs_render || animating || view.redraw_requested.load(Ordering::Acquire) {
            Some(FRAME_TIME)
        } else {
            loading.then_some(LOADING_TIME)
        }
    }
}

fn detect_color_scheme() -> ColorScheme {
    if let Ok(val) = std::env::var("ICED_WEBVIEW_COLOR_SCHEME") {
        return match val.to_lowercase().as_str() {
            "dark" => ColorScheme::Dark,
            _ => ColorScheme::Light,
        };
    }
    if let Ok(theme) = std::env::var("GTK_THEME") {
        if theme.to_lowercase().contains("dark") {
            return ColorScheme::Dark;
        }
    }
    ColorScheme::Light
}

impl Default for Blitz {
    fn default() -> Self {
        Self {
            views: ViewManager::default(),
            scale_factor: 1.0,
            color_scheme: detect_color_scheme(),
            remote_content: true,
        }
    }
}

fn cursor_icon_to_interaction(icon: CursorIcon) -> Interaction {
    match icon {
        CursorIcon::Pointer => Interaction::Pointer,
        CursorIcon::Text => Interaction::Text,
        CursorIcon::Crosshair => Interaction::Crosshair,
        CursorIcon::Grab => Interaction::Grab,
        CursorIcon::Grabbing => Interaction::Grabbing,
        CursorIcon::NotAllowed | CursorIcon::NoDrop => Interaction::NotAllowed,
        CursorIcon::ColResize | CursorIcon::EwResize => Interaction::ResizingHorizontally,
        CursorIcon::RowResize | CursorIcon::NsResize => Interaction::ResizingVertically,
        CursorIcon::ZoomIn => Interaction::ZoomIn,
        CursorIcon::ZoomOut => Interaction::ZoomOut,
        CursorIcon::Wait | CursorIcon::Progress => Interaction::Idle,
        _ => Interaction::Idle,
    }
}

/// Rounded up, or a view at a fractional position lacks its last column.
fn physical_size(size: Size<u32>, scale: f32) -> (u32, u32) {
    let physical = |side: u32| (side as f32 * scale).ceil() as u32;
    (physical(size.width), physical(size.height))
}

/// A mouse event at a point relative to the view.
fn pointer_event(
    doc: &BaseDocument,
    point: Point,
    button: MouseEventButton,
    buttons: MouseEventButtons,
) -> BlitzPointerEvent {
    let scroll = doc.viewport_scroll();
    BlitzPointerEvent {
        id: BlitzPointerId::MOUSE,
        is_primary: true,
        coords: PointerCoords {
            page_x: point.x + scroll.x as f32,
            page_y: point.y + scroll.y as f32,
            screen_x: point.x,
            screen_y: point.y,
            client_x: point.x,
            client_y: point.y,
        },
        button,
        buttons,
        mods: Modifiers::empty(),
        details: PointerDetails::default(),
        element: Default::default(),
        active_pointers: Default::default(),
    }
}

/// Counts the open and the formatting elements of the parser. A page has at most as many of
/// each as it is deep.
#[derive(Default)]
struct OpenElements(Cell<usize>);

impl Tracer for OpenElements {
    type Handle = NodeId;

    fn trace_handle(&self, _: &NodeId) {
        self.0.set(self.0.get() + 1);
    }
}

/// Parse a page until it ends, the time is up, or it is certainly too deep. Always as HTML, like
/// a browser does with `text/html`, while blitz-html parses mails with an XHTML doctype as XML.
fn parse(mutator: &mut DocumentMutator, mut html: &str, time: Duration) {
    // The options of blitz-html.
    let options = ParseOpts {
        tree_builder: TreeBuilderOpts {
            scripting_enabled: false,
            drop_doctype: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let start = Instant::now();
    let mut parser = html5ever::parse_document(DocumentHtmlParser::new(mutator), options);
    loop {
        let (chunk, rest) = html.split_at(html.floor_char_boundary(PARSE_CHUNK));
        parser.process(chunk.into());
        html = rest;
        let open = OpenElements::default();
        parser.tokenizer.sink.trace_handles(&open);
        if html.is_empty() || open.0.get() > 3 * MAX_DEPTH {
            break;
        }
        if start.elapsed() > time {
            log::warn!("blitz: page cut off, {} bytes left to parse", html.len());
            break;
        }
    }
    parser.finish();
}

/// The inline SVGs of a page, or `None` if it's nested too deeply or has too many elements.
fn check_elements(doc: &BaseDocument) -> Option<Vec<NodeId>> {
    let mut svgs = Vec::new();
    let mut elements = 0;
    let mut stack = vec![(doc.root_node(), 0, false)];
    while let Some((node, depth, in_svg)) = stack.pop() {
        elements += 1;
        if depth > MAX_DEPTH || elements > MAX_ELEMENTS {
            return None;
        }
        let name = node
            .element_data()
            .map(|element| element.name.local.as_ref());
        let is_svg = name == Some("svg");
        if is_svg && !in_svg {
            svgs.push(node.id);
        }
        let children = node.children.iter().filter_map(|id| doc.get_node(*id));
        let children = children.filter(|child| child.is_element());
        stack.extend(children.map(|child| (child, depth + 1, in_svg || is_svg)));
    }
    Some(svgs)
}

/// Parse the HTML of a view into a document.
fn create_document(view: &BlitzView, color_scheme: ColorScheme) -> BaseDocument {
    let (phys_w, phys_h) = physical_size(view.size, view.scale);

    let config = DocumentConfig {
        base_url: (!view.url.is_empty()).then(|| view.url.clone()),
        net_provider: Some(Arc::clone(&view.net) as Arc<dyn NetProvider>),
        navigation_provider: Some(Arc::new(LinkCapture(Arc::clone(&view.nav_capture)))),
        shell_provider: Some(Arc::new(WebviewShell {
            cursor: Arc::clone(&view.cursor_icon),
            redraw_requested: Arc::clone(&view.redraw_requested),
        })),
        viewport: Some(Viewport::new(phys_w, phys_h, view.scale, color_scheme)),
        time_origin: now(),
        ..Default::default()
    };

    let mut doc = BaseDocument::new(config);
    let _styles = view.net.lock_styles();
    parse(&mut doc.mutate(), &view.html, PARSE_TIME);
    doc
}

/// Show a page, and end the requests of the one before.
fn load_html(view: &mut BlitzView, html: String, remote: bool, color_scheme: ColorScheme) {
    view.net.block_remote();
    let mut net = Provider::new(remote);
    net.page = Url::parse(&view.url).ok();
    view.net = Arc::new(net);
    view.fragment = None;
    view.unfocused = None;
    view.html = html;
    let mut doc = create_document(view, color_scheme);
    let Some(svgs) = check_elements(&doc) else {
        let html = std::mem::take(&mut view.html);
        load_html(view, TOO_COMPLEX.to_string(), remote, color_scheme);
        view.html = html;
        return;
    };
    let styles = view.net.lock_styles();
    for id in svgs {
        let source = doc.get_node(id).map(|svg| svg.svg_source());
        if source.is_some_and(|svg| embeds_images(&svg)) {
            doc.mutate().remove_and_drop_all_children(id);
        }
    }
    drop(styles);
    view.title = document_title(&doc);
    view.document = Some(doc);
    view.needs_render = true;
}

/// Render a view if it changed or Blitz asked for it, as it does when a resource arrives.
fn render_if_needed(view: &mut BlitzView) {
    // Cleared first, so that what arrives during the render causes another one.
    let requested = view.redraw_requested.swap(false, Ordering::AcqRel);
    if requested || view.needs_render {
        render_view(view);
    }
}

/// Paint the visible viewport into a `vello::Scene` and publish it for the
/// shader pipeline to rasterize on iced's wgpu device.
fn render_view(view: &mut BlitzView) {
    view.needs_render = false;
    let (width, height) = physical_size(view.size, view.scale);
    if width == 0 || height == 0 {
        return;
    }

    let mut scene = vello::Scene::new();
    if let Some(doc) = view.document.as_mut() {
        // Applies loaded resources, hover styles, a new size and the state of animations.
        let styles = view.net.lock_styles();
        doc.resolve_and_settle(now(), None);
        drop(styles);
        if !doc.has_pending_critical_resources() {
            if let Some(fragment) = view.fragment.take() {
                doc.scroll_to_fragment(&fragment);
            }
        }
        let mut painter = VelloScenePainter::new(&mut scene);
        // From beta.8 on, the third argument is a zoom on top of the scale and has to be 1.0.
        paint_scene(&mut painter, doc, view.scale as f64, width, height, 0, 0);
    }

    *view.gpu_frame.lock().unwrap() = Some(GpuFrame {
        scene,
        width,
        height,
    });
    // Its generation tells the shader pipeline that there is a new scene.
    view.last_frame = ImageInfo::blank(1, 1);
}

/// The element with the focus. Blitz itself falls back to the root element.
fn focused_element(doc: &BaseDocument) -> Option<NodeId> {
    let id = doc.get_focussed_node_id()?;
    doc.get_node(id)?.is_focussed().then_some(id)
}

fn text_field(doc: &BaseDocument, id: NodeId) -> Option<&ElementData> {
    let element = doc.get_node(id)?.element_data()?;
    element.text_input_data().is_some().then_some(element)
}

fn is_password(field: &ElementData) -> bool {
    field
        .attr(local_name!("type"))
        .is_some_and(|kind| kind.eq_ignore_ascii_case("password"))
}

/// Replace the selection of the text field that has the focus.
fn replace_selection(doc: &mut BaseDocument, text: String) {
    // `UiEventData::Paste` wouldn't scroll the field to the caret.
    let commit = UiEventData::Ime(BlitzImeEvent::Commit(text));
    doc.handle_ui_event(UiEvent::new(commit, now()));
}

/// The text selected in the field that has the focus, or had it when the view lost it, otherwise
/// the text selected on the page.
fn selected_text(view: &BlitzView) -> Option<String> {
    let doc = view.document.as_ref()?;
    let field = focused_element(doc).or(view.unfocused);
    let field = field.and_then(|id| text_field(doc, id));
    let selected = field.and_then(|field| {
        let text = field.text_input_data()?.editor.selected_text()?;
        Some((!is_password(field)).then(|| text.to_string()))
    });
    selected.unwrap_or_else(|| doc.get_selected_text())
}

/// `x`, `c` or `v` if the key cuts, copies or pastes.
fn clipboard_key(event: &keyboard::Event) -> Option<char> {
    let keyboard::Event::KeyPressed {
        key,
        modified_key,
        physical_key,
        modifiers,
        ..
    } = event
    else {
        return None;
    };
    let delete = keyboard::Key::Named(keyboard::key::Named::Delete);
    if *modifiers == keyboard::Modifiers::SHIFT && *modified_key == delete {
        return Some('x');
    }
    let latin = modifiers.command().then(|| key.to_latin(*physical_key))?;
    latin.filter(|key| matches!(key, 'x' | 'c' | 'v'))
}

/// Do the part of a clipboard key that needs no clipboard, and return the rest.
fn press_clipboard_key(view: &mut BlitzView, key: char) -> Option<ClipboardRequest> {
    if key == 'c' {
        return selected_text(view).map(ClipboardRequest::Copy);
    }
    let doc = view.document.as_mut()?;
    let id = focused_element(doc)?;
    let field = text_field(doc, id)?;
    if field.has_attr(local_name!("readonly")) || field.has_attr(local_name!("disabled")) {
        return None;
    }
    if key == 'v' {
        return Some(ClipboardRequest::Paste(id.as_u64()));
    }
    if is_password(field) {
        return None;
    }
    let text = field.text_input_data()?.editor.selected_text()?.to_string();
    replace_selection(doc, String::new());
    Some(ClipboardRequest::Cut(id.as_u64(), text))
}

/// Extract the `<title>` text. Blitz has no JavaScript, so the title is
/// fixed once the document is parsed.
fn document_title(doc: &BaseDocument) -> String {
    doc.find_title_node()
        .map(|node| node.text_content().trim().to_string())
        .unwrap_or_default()
}

impl Engine for Blitz {
    /// Blitz cannot fetch the initial HTML page from a URL — the widget layer
    /// handles that via `fetch_html`. However, all sub-resource fetching
    /// (images, stylesheets, fonts) is handled internally by its net provider,
    /// so the widget layer's image pipeline (`take_pending_images`,
    /// `load_image_from_bytes`) is not used. Returning `false` here is correct
    /// for its intended purpose: telling the widget layer to fetch page HTML.
    fn handles_urls(&self) -> bool {
        false
    }

    fn prefetches_css(&self) -> bool {
        false
    }

    fn update(&mut self) {
        for view in self.views.values_mut() {
            // Blitz doesn't request redraws while animating.
            view.needs_render |= view.document.as_ref().is_some_and(|doc| doc.is_animating());
        }
    }

    fn render(&mut self) {
        self.views.values_mut().for_each(render_if_needed);
    }

    fn request_render(&mut self, id: ViewId) {
        if let Some(view) = self.views.get_mut(id) {
            render_if_needed(view);
        }
    }

    fn new_view(&mut self, size: Size<u32>, content: Option<PageType>) -> ViewId {
        let mut view = BlitzView {
            document: None,
            html: String::new(),
            net: Arc::new(Provider::new(self.remote_content)),
            pending_remote: true,
            fragment: None,
            nav_capture: Arc::default(),
            cursor_icon: Arc::new(Mutex::new(CursorIcon::Default)),
            redraw_requested: Arc::default(),
            url: String::new(),
            title: String::new(),
            cursor: Interaction::Idle,
            last_frame: ImageInfo::blank(1, 1),
            gpu_frame: Arc::default(),
            needs_render: true,
            mouse_buttons: MouseEventButtons::None,
            unfocused: None,
            clipboard: None,
            size: Size::new(size.width.max(1), size.height.max(1)),
            scale: self.scale_factor,
        };
        match content {
            Some(PageType::Html(html)) => {
                load_html(&mut view, html, self.remote_content, self.color_scheme);
            }
            Some(PageType::Url(url)) => view.url = url,
            None => {}
        }

        render_if_needed(&mut view);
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
            view.size = size;
            if let Some(ref mut doc) = view.document {
                doc.viewport_mut().window_size = physical_size(size, view.scale);
            }
            view.needs_render = true;
        }
    }

    fn set_scale_factor(&mut self, scale: f32) {
        if (self.scale_factor - scale).abs() < f32::EPSILON {
            return;
        }
        self.scale_factor = scale;
        for view in self.views.values_mut() {
            view.scale = scale;
            if let Some(ref mut doc) = view.document {
                let mut vp = doc.viewport_mut();
                vp.window_size = physical_size(view.size, scale);
                vp.set_hidpi_scale(scale);
            }
            view.needs_render = true;
        }
    }

    fn handle_keyboard_event(&mut self, id: ViewId, event: keyboard::Event) {
        let Some(view) = self.views.get_mut(id) else {
            return;
        };
        view.clipboard = None;
        if let Some(key) = clipboard_key(&event) {
            let repeat = matches!(event, keyboard::Event::KeyPressed { repeat: true, .. });
            if !repeat {
                view.clipboard = press_clipboard_key(view, key);
            }
            return;
        }
        if let Some(ref mut doc) = view.document {
            if let Some(ke) = iced_keyboard_to_blitz(event) {
                let data = if ke.state == KeyState::Pressed {
                    UiEventData::KeyDown(ke)
                } else {
                    UiEventData::KeyUp(ke)
                };
                doc.handle_ui_event(UiEvent::new(data, now()));
            }
        }
    }

    fn take_clipboard_request(&mut self, id: ViewId) -> Option<ClipboardRequest> {
        self.views.get_mut(id)?.clipboard.take()
    }

    fn paste(&mut self, id: ViewId, field: u64, text: &str) {
        let view = self.views.get_mut(id);
        let Some(doc) = view.and_then(|view| view.document.as_mut()) else {
            return;
        };
        let focused = focused_element(doc).filter(|id| id.as_u64() == field);
        let input = focused
            .and_then(|id| text_field(doc, id))
            .and_then(ElementData::text_input_data);
        let Some(input) = input else {
            return;
        };
        let text = if input.is_multiline {
            text.replace("\r\n", "\n").replace('\r', "\n")
        } else {
            text.replace(['\r', '\n'], "")
        };
        if !text.is_empty() {
            replace_selection(doc, text);
        }
    }

    fn restore_cut(&mut self, id: ViewId, field: u64, text: &str) {
        let Some(view) = self.views.get_mut(id) else {
            return;
        };
        let Some(doc) = view.document.as_mut() else {
            return;
        };
        let field = NodeId::from_u64(field);
        doc.with_text_input(field, |mut driver| {
            driver.collapse_selection();
            driver.insert_or_replace_selection(text);
        });
        // Blitz only does this for the field that has the focus.
        if let Some(node) = doc.get_node_mut(field) {
            let layout = node.final_layout();
            let (width, height) = (layout.content_box_width(), layout.content_box_height());
            let element = node.element_data_mut();
            if let Some(input) = element.and_then(ElementData::text_input_data_mut) {
                input.clamp_scroll_offset(width, height);
            }
        }
        view.needs_render = true;
    }

    fn set_focus(&mut self, id: ViewId, focused: bool) {
        let Some(view) = self.views.get_mut(id) else {
            return;
        };
        let Some(ref mut doc) = view.document else {
            return;
        };
        let current = focused_element(doc);
        if !focused {
            if current.is_some() {
                view.unfocused = current;
                doc.clear_focus();
            }
        } else if let Some(element) = view.unfocused.take().filter(|_| current.is_none()) {
            doc.set_focus_to(element);
        }
    }

    fn handle_mouse_event(&mut self, id: ViewId, point: Point, event: mouse::Event) {
        match event {
            mouse::Event::WheelScrolled { delta } => {
                self.scroll(id, delta);
            }
            mouse::Event::ButtonPressed(btn) => {
                let (button, mask) = match btn {
                    mouse::Button::Left => (MouseEventButton::Main, MouseEventButtons::Primary),
                    mouse::Button::Right => {
                        (MouseEventButton::Secondary, MouseEventButtons::Secondary)
                    }
                    mouse::Button::Middle => {
                        (MouseEventButton::Auxiliary, MouseEventButtons::Auxiliary)
                    }
                    mouse::Button::Back => (MouseEventButton::Fourth, MouseEventButtons::Fourth),
                    mouse::Button::Forward => (MouseEventButton::Fifth, MouseEventButtons::Fifth),
                    _ => return,
                };
                let Some(view) = self.views.get_mut(id) else {
                    return;
                };
                view.mouse_buttons |= mask;
                let buttons = view.mouse_buttons;
                if let Some(ref mut doc) = view.document {
                    let event = pointer_event(doc, point, button, buttons);
                    doc.handle_ui_event(UiEvent::new(UiEventData::PointerDown(event), now()));
                }
            }
            mouse::Event::CursorMoved { .. } => {
                let Some(view) = self.views.get_mut(id) else {
                    return;
                };
                let buttons = view.mouse_buttons;
                if let Some(ref mut doc) = view.document {
                    // Dispatch as PointerMove (not direct set_hover_to) so
                    // Blitz handles drag-selection logic when a button is held.
                    let event = pointer_event(doc, point, MouseEventButton::Main, buttons);
                    doc.handle_ui_event(UiEvent::new(UiEventData::PointerMove(event), now()));
                }
                let doc_cursor = view.document.as_ref().and_then(|d| d.get_cursor());
                let shell_cursor = *view.cursor_icon.lock().unwrap();
                let icon = doc_cursor.unwrap_or(shell_cursor);
                view.cursor = cursor_icon_to_interaction(icon);
            }
            mouse::Event::ButtonReleased(btn) => {
                let (button, mask) = match btn {
                    mouse::Button::Left => (MouseEventButton::Main, MouseEventButtons::Primary),
                    mouse::Button::Right => {
                        (MouseEventButton::Secondary, MouseEventButtons::Secondary)
                    }
                    mouse::Button::Middle => {
                        (MouseEventButton::Auxiliary, MouseEventButtons::Auxiliary)
                    }
                    mouse::Button::Back => (MouseEventButton::Fourth, MouseEventButtons::Fourth),
                    mouse::Button::Forward => (MouseEventButton::Fifth, MouseEventButtons::Fifth),
                    _ => return,
                };
                let Some(view) = self.views.get_mut(id) else {
                    return;
                };
                view.mouse_buttons.remove(mask);
                let buttons = view.mouse_buttons;
                if let Some(ref mut doc) = view.document {
                    let event = pointer_event(doc, point, button, buttons);
                    doc.handle_ui_event(UiEvent::new(UiEventData::PointerUp(event), now()));
                }
            }
            mouse::Event::CursorLeft => {
                if let Some(view) = self.views.get_mut(id) {
                    let buttons = view.mouse_buttons;
                    if let Some(ref mut doc) = view.document {
                        let event = pointer_event(doc, point, MouseEventButton::Main, buttons);
                        doc.handle_ui_event(UiEvent::new(UiEventData::PointerLeave(event), now()));
                    }
                    view.cursor = Interaction::Idle;
                }
            }
            _ => {}
        }
    }

    fn scroll(&mut self, id: ViewId, delta: mouse::ScrollDelta) {
        let Some(view) = self.views.get_mut(id) else {
            return;
        };
        view.fragment = None;
        let Some(ref mut doc) = view.document else {
            return;
        };

        // iced and Blitz agree on sign: positive y = scroll up. Blitz
        // clamps to the document bounds and calls request_redraw internally.
        let (delta, source) = match delta {
            mouse::ScrollDelta::Lines { x, y } => (
                BlitzWheelDelta::Pixels(x as f64 * 40.0, y as f64 * 40.0),
                BlitzWheelSource::Wheel,
            ),
            mouse::ScrollDelta::Pixels { x, y } => (
                BlitzWheelDelta::Pixels(x as f64, y as f64),
                BlitzWheelSource::Unknown,
            ),
        };

        let event = BlitzWheelEvent {
            delta,
            phase: BlitzWheelPhase::default(),
            source,
            coords: PointerCoords {
                page_x: 0.0,
                page_y: 0.0,
                screen_x: 0.0,
                screen_y: 0.0,
                client_x: 0.0,
                client_y: 0.0,
            },
            buttons: MouseEventButtons::None,
            mods: Modifiers::empty(),
            element: Default::default(),
        };
        doc.handle_ui_event(UiEvent::new(UiEventData::Wheel(event), now()));
    }

    fn goto(&mut self, id: ViewId, page_type: PageType) {
        let Some(view) = self.views.get_mut(id) else {
            return;
        };
        match page_type {
            PageType::Html(html) => {
                let requested = std::mem::replace(&mut view.pending_remote, true);
                let remote = self.remote_content && requested;
                load_html(view, html, remote, self.color_scheme);
            }
            PageType::Url(url) => {
                view.url = url;
            }
        }
    }

    fn refresh(&mut self, id: ViewId) {
        let Some(view) = self.views.get_mut(id) else {
            return;
        };
        let Some(scroll) = view.document.as_ref().map(|doc| doc.viewport_scroll()) else {
            return;
        };
        let html = std::mem::take(&mut view.html);
        load_html(view, html, self.remote_content, self.color_scheme);
        if let Some(doc) = &mut view.document {
            doc.set_viewport_scroll(scroll);
        }
    }

    fn set_remote_content(&mut self, enabled: bool) -> bool {
        self.remote_content = enabled;
        if !enabled {
            for view in self.views.values_mut() {
                view.net.block_remote();
                view.pending_remote = false;
            }
        }
        true
    }

    fn page_requested(&mut self, id: ViewId) {
        if let Some(view) = self.views.get_mut(id) {
            view.pending_remote = self.remote_content;
        }
    }

    fn go_forward(&mut self, _id: ViewId) {}

    fn go_back(&mut self, _id: ViewId) {}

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

    fn gpu_frame(&self, id: ViewId) -> Option<GpuFrameHandle> {
        self.views.get(id).map(|v| Arc::clone(&v.gpu_frame))
    }

    fn get_scroll_y(&self, id: ViewId) -> f32 {
        self.views
            .get(id)
            .and_then(|v| v.document.as_ref())
            .map(|d| d.viewport_scroll().y as f32)
            .unwrap_or(0.0)
    }

    /// Returning 0 tells the widget layer the engine manages scrolling
    /// itself, which routes the view through the shader widget.
    fn get_content_height(&self, _id: ViewId) -> f32 {
        0.0
    }

    fn scroll_to_fragment(&mut self, id: ViewId, fragment: &str) -> bool {
        let Some(view) = self.views.get_mut(id) else {
            return false;
        };
        let Some(ref mut doc) = view.document else {
            return false;
        };
        if doc.has_pending_critical_resources() {
            view.fragment = Some(fragment.to_string());
            return false;
        }
        let found = doc.scroll_to_fragment(fragment);
        view.needs_render |= found;
        found
    }

    fn get_selected_text(&self, id: ViewId) -> Option<String> {
        selected_text(self.views.get(id)?)
    }

    fn take_anchor_click(&mut self, id: ViewId) -> Option<String> {
        self.views.get_mut(id)?.nav_capture.lock().unwrap().take()
    }
}

fn iced_keyboard_to_blitz(event: keyboard::Event) -> Option<BlitzKeyEvent> {
    let converted = super::keys::convert(&event)?;
    let (state, text) = match event {
        keyboard::Event::KeyPressed { text, .. } => (KeyState::Pressed, text),
        keyboard::Event::KeyReleased { .. } => (KeyState::Released, None),
        keyboard::Event::ModifiersChanged(_) => return None,
    };

    Some(BlitzKeyEvent {
        key: converted.key,
        code: converted.code,
        modifiers: converted.modifiers,
        location: converted.location,
        is_auto_repeating: converted.repeat,
        is_composing: converted.is_composing,
        state,
        text,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::blitz_net::tests::Gate;

    #[test]
    fn render_publishes_a_scene_with_a_new_generation() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _guard = runtime.enter();
        let mut engine = Blitz::default();
        let generation = |engine: &Blitz, id| engine.get_view(id).pixels().generation;
        let size = |engine: &Blitz, id| {
            let handle = engine.gpu_frame(id).unwrap();
            let frame = handle.lock().unwrap();
            frame.as_ref().map(|frame| (frame.width, frame.height))
        };

        // Without a document too, or the view would show nothing instead of white.
        let id = engine.new_view(Size::new(33, 20), None);
        assert_eq!(size(&engine, id), Some((33, 20)));
        let empty = generation(&engine, id);
        engine.request_render(id);
        assert_eq!(generation(&engine, id), empty);

        engine.goto(id, PageType::Html("<p>page</p>".to_string()));
        engine.request_render(id);
        let page = generation(&engine, id);
        assert_ne!(page, empty);

        engine.set_scale_factor(1.25);
        engine.request_render(id);
        assert_ne!(generation(&engine, id), page);
        assert_eq!(size(&engine, id), Some((42, 25)));
    }

    use iced::keyboard::key::{Code as KeyCode, Named, Physical};
    use iced::keyboard::{Key as IcedKey, Modifiers as IcedModifiers};

    /// A press of a key, `modified` being what it stands for with Shift or AltGr held.
    fn press(key: IcedKey, modified: IcedKey, modifiers: IcedModifiers) -> keyboard::Event {
        keyboard::Event::KeyPressed {
            key,
            modified_key: modified,
            physical_key: Physical::Code(KeyCode::KeyX),
            location: keyboard::Location::Numpad,
            modifiers,
            text: None,
            repeat: false,
        }
    }

    fn character(key: &str) -> IcedKey {
        IcedKey::Character(key.into())
    }

    fn page(html: &str) -> (Blitz, ViewId) {
        let mut engine = Blitz::default();
        let page = PageType::Html(html.to_string());
        let id = engine.new_view(Size::new(400, 300), Some(page));
        (engine, id)
    }

    fn mouse(engine: &mut Blitz, id: ViewId, x: f32, event: mouse::Event) {
        engine.handle_mouse_event(id, Point::new(x, 10.0), event);
    }

    fn click(engine: &mut Blitz, id: ViewId, x: f32) {
        let button = mouse::Button::Left;
        mouse(engine, id, x, mouse::Event::ButtonPressed(button));
        mouse(engine, id, x, mouse::Event::ButtonReleased(button));
        engine.request_render(id);
    }

    fn input_text(engine: &Blitz, id: ViewId) -> String {
        field_text(engine, id, "input")
    }

    fn field_text(engine: &Blitz, id: ViewId, selector: &str) -> String {
        let doc = engine.views.get(id).unwrap().document.as_ref().unwrap();
        let input = doc.query_selector(selector).unwrap().unwrap();
        let input = doc.get_node(input).unwrap().element_data().unwrap();
        let input = input.text_input_data().unwrap();
        input.editor.raw_text().to_string()
    }

    const MOVED: mouse::Event = mouse::Event::CursorMoved {
        position: Point::ORIGIN,
    };

    #[test]
    fn typing_into_a_text_field() {
        let (mut engine, id) =
            page("<style>body{margin:0}</style><input style='width:300px;height:30px'>");
        click(&mut engine, id, 20.0);

        let none = IcedModifiers::empty();
        let named = |named| IcedKey::Named(named);
        let mut send = |key: IcedKey, modified: IcedKey, modifiers| {
            engine.handle_keyboard_event(id, press(key, modified, modifiers));
            input_text(&engine, id)
        };
        send(character("a"), character("A"), IcedModifiers::SHIFT);
        send(character("a"), character("a"), none);
        let text = send(character("2"), character("@"), IcedModifiers::SHIFT);
        assert_eq!(text, "Aa@");
        assert_eq!(send(named(Named::Space), named(Named::Space), none), "Aa@ ");
        let shift = IcedModifiers::SHIFT;
        send(named(Named::ArrowLeft), named(Named::ArrowLeft), shift);
        assert_eq!(send(character("b"), character("b"), none), "Aa@b");

        assert_eq!(shortcut(&mut engine, id, "a"), "");
        assert_eq!(shortcut(&mut engine, id, "c"), "copy Aa@b");
        assert_eq!(input_text(&engine, id), "Aa@b");
        assert_eq!(shortcut(&mut engine, id, "x"), "cut Aa@b");
        assert_eq!(input_text(&engine, id), "");
        assert_eq!(shortcut(&mut engine, id, "x"), "");
        assert_eq!(shortcut(&mut engine, id, "c"), "");
        assert_eq!(shortcut(&mut engine, id, "v"), "paste");
        assert_eq!(input_text(&engine, id), "");
        let key = character("c");
        engine.handle_keyboard_event(id, press(key.clone(), key, none));
        assert_eq!(input_text(&engine, id), "c");
    }

    /// What the last key wanted from the clipboard.
    fn request(engine: &mut Blitz, id: ViewId) -> String {
        match engine.take_clipboard_request(id) {
            Some(ClipboardRequest::Copy(text)) => format!("copy {text}"),
            Some(ClipboardRequest::Cut(_, text)) => format!("cut {text}"),
            Some(ClipboardRequest::Paste(_)) => "paste".to_string(),
            None => String::new(),
        }
    }

    fn shortcut(engine: &mut Blitz, id: ViewId, key: &str) -> String {
        let key = character(key);
        engine.handle_keyboard_event(id, press(key.clone(), key, IcedModifiers::COMMAND));
        request(engine, id)
    }

    fn named(engine: &mut Blitz, id: ViewId, key: Named, modifiers: IcedModifiers) {
        let key = IcedKey::Named(key);
        engine.handle_keyboard_event(id, press(key.clone(), key, modifiers));
    }

    /// Pastes into the field that has the focus.
    fn paste(engine: &mut Blitz, id: ViewId, text: &str) {
        let key = character("v");
        engine.handle_keyboard_event(id, press(key.clone(), key, IcedModifiers::COMMAND));
        if let Some(ClipboardRequest::Paste(field)) = engine.take_clipboard_request(id) {
            engine.paste(id, field, text);
        }
    }

    #[test]
    fn clipboard_keys() {
        let shift = IcedModifiers::SHIFT;
        let (mut engine, id) = page("<input value=text>");
        named(&mut engine, id, Named::Tab, IcedModifiers::empty());

        named(&mut engine, id, Named::Delete, shift);
        assert_eq!(request(&mut engine, id), "");
        assert_eq!(input_text(&engine, id), "text");
        shortcut(&mut engine, id, "a");
        named(&mut engine, id, Named::Delete, shift);
        assert_eq!(request(&mut engine, id), "cut text");
        assert_eq!(input_text(&engine, id), "");
        named(&mut engine, id, Named::Insert, shift);
        assert_eq!(request(&mut engine, id), "");

        paste(&mut engine, id, "more");
        shortcut(&mut engine, id, "a");
        for key in ["c", "x", "v"] {
            let mut event = press(character(key), character(key), IcedModifiers::COMMAND);
            if let keyboard::Event::KeyPressed { repeat, .. } = &mut event {
                *repeat = true;
            }
            engine.handle_keyboard_event(id, event);
            assert_eq!(request(&mut engine, id), "", "{key} held down");
        }
        assert_eq!(input_text(&engine, id), "more");
        // `press` sends the physical X.
        assert_eq!(shortcut(&mut engine, id, "ч"), "cut more");

        // A request nobody took ends with the next key.
        let key = character("v");
        engine.handle_keyboard_event(id, press(key.clone(), key, IcedModifiers::COMMAND));
        named(&mut engine, id, Named::ArrowLeft, shift);
        assert_eq!(request(&mut engine, id), "");
    }

    #[test]
    fn paste_goes_to_the_field_that_asked() {
        let none = IcedModifiers::empty();
        let (mut engine, id) = page("<input id=a><input id=b><button>");
        assert_eq!(shortcut(&mut engine, id, "v"), "", "no field has the focus");
        named(&mut engine, id, Named::Tab, none);
        let key = character("v");
        engine.handle_keyboard_event(id, press(key.clone(), key, IcedModifiers::COMMAND));
        let Some(ClipboardRequest::Paste(field)) = engine.take_clipboard_request(id) else {
            panic!("no paste");
        };
        let texts = |engine: &Blitz| ["#a", "#b"].map(|input| field_text(engine, id, input));

        for _ in 0..2 {
            named(&mut engine, id, Named::Tab, none);
            engine.paste(id, field, "text");
            assert_eq!(texts(&engine), ["", ""]);
        }
        assert_eq!(shortcut(&mut engine, id, "v"), "", "a button has the focus");
        for _ in 0..2 {
            named(&mut engine, id, Named::Tab, IcedModifiers::SHIFT);
        }
        engine.set_focus(id, false);
        engine.paste(id, field, "text");
        assert_eq!(texts(&engine), ["", ""]);

        engine.set_focus(id, true);
        engine.request_render(id);
        settle(&mut engine, id);
        engine.paste(id, field, "text");
        assert_eq!(texts(&engine), ["text", ""]);
        settle(&mut engine, id);
        engine.remove_view(id);
        engine.paste(id, field, "text");
    }

    #[test]
    fn pasted_text_fits_the_field() {
        let none = IcedModifiers::empty();
        let (mut engine, id) = page("<input value=old><textarea>old</textarea>");
        for (selector, lines, trailing) in [
            ("input", "abc\u{1f468}\u{200d}\u{1f469}e\u{301}", ""),
            (
                "textarea",
                "a\nb\nc\n\u{1f468}\u{200d}\u{1f469}e\u{301}",
                "\n",
            ),
        ] {
            named(&mut engine, id, Named::Tab, none);
            shortcut(&mut engine, id, "a");
            paste(&mut engine, id, "");
            assert_eq!(field_text(&engine, id, selector), "old");
            paste(
                &mut engine,
                id,
                "a\r\nb\rc\n\u{1f468}\u{200d}\u{1f469}e\u{301}",
            );
            assert_eq!(field_text(&engine, id, selector), lines);
            paste(&mut engine, id, "\r\n");
            let expected = format!("{lines}{trailing}");
            assert_eq!(field_text(&engine, id, selector), expected);
        }
    }

    #[test]
    fn failed_cut_puts_the_text_back() {
        let none = IcedModifiers::empty();
        let cut = |engine: &mut Blitz, id| {
            named(engine, id, Named::Tab, none);
            shortcut(engine, id, "a");
            let key = character("x");
            engine.handle_keyboard_event(id, press(key.clone(), key, IcedModifiers::COMMAND));
            match engine.take_clipboard_request(id) {
                Some(ClipboardRequest::Cut(field, text)) => (field, text),
                _ => panic!("nothing was cut"),
            }
        };
        let html = "<input value=text><button>";

        let (mut engine, id) = page(html);
        let (field, text) = cut(&mut engine, id);
        paste(&mut engine, id, "abc");
        shortcut(&mut engine, id, "a");
        engine.restore_cut(id, field, &text);
        assert_eq!(input_text(&engine, id), "abctext");
        paste(&mut engine, id, "!");
        assert_eq!(input_text(&engine, id), "abctext!");

        // The button has the focus and keeps it, then the view has none.
        let (mut engine, id) = page(html);
        let (field, text) = cut(&mut engine, id);
        named(&mut engine, id, Named::Tab, none);
        let focus = |engine: &Blitz| {
            focused_element(engine.views.get(id).unwrap().document.as_ref().unwrap())
        };
        let button = focus(&engine);
        assert!(button.is_some_and(|button| button.as_u64() != field));
        settle(&mut engine, id);
        engine.restore_cut(id, field, &text);
        assert_eq!(input_text(&engine, id), "text");
        assert_eq!(focus(&engine), button);
        assert_eq!(engine.tick(id), Some(FRAME_TIME));
        settle(&mut engine, id);
        engine.set_focus(id, false);
        engine.restore_cut(id, field, &text);
        assert_eq!(input_text(&engine, id), "texttext");
        assert_eq!(focus(&engine), None);

        // Neither a button nor an unknown element takes text.
        engine.restore_cut(id, button.unwrap().as_u64(), &text);
        engine.restore_cut(id, u64::MAX, &text);
        engine.remove_view(id);
        engine.restore_cut(id, field, &text);
    }

    /// Where a field is scrolled to, after checking that its caret can be seen.
    fn scrolled_to_caret(engine: &Blitz, id: ViewId, selector: &str) -> f32 {
        let doc = engine.views.get(id).unwrap().document.as_ref().unwrap();
        let node = doc.query_selector(selector).unwrap().unwrap();
        let node = doc.get_node(node).unwrap();
        let input = node.element_data().unwrap().text_input_data().unwrap();
        let caret = input.editor.cursor_geometry(1.5).unwrap();
        let (start, end, visible) = if input.is_multiline {
            (caret.y0, caret.y1, node.final_layout().content_box_height())
        } else {
            (caret.x0, caret.x1, node.final_layout().content_box_width())
        };
        let shown = input.scroll_offset..=input.scroll_offset + visible;
        assert!(shown.contains(&(start as f32)), "{start} not in {shown:?}");
        assert!(end as f32 <= shown.end() + 0.1, "{end} not in {shown:?}");
        input.scroll_offset
    }

    #[test]
    fn field_scrolls_to_the_caret() {
        let style = "<style>input,textarea{width:100px;height:40px}</style>";
        let (mut engine, id) = page(&format!("{style}<input><textarea></textarea>"));
        for (selector, text) in [
            ("input", "a long line ".repeat(20)),
            ("textarea", "line\n".repeat(20)),
        ] {
            named(&mut engine, id, Named::Tab, IcedModifiers::empty());
            settle(&mut engine, id);
            paste(&mut engine, id, &text);
            assert!(scrolled_to_caret(&engine, id, selector) > 100.0);
            settle(&mut engine, id);
            assert!(scrolled_to_caret(&engine, id, selector) > 100.0);

            shortcut(&mut engine, id, "a");
            let key = character("x");
            engine.handle_keyboard_event(id, press(key.clone(), key, IcedModifiers::COMMAND));
            let Some(ClipboardRequest::Cut(field, text)) = engine.take_clipboard_request(id) else {
                panic!("nothing was cut");
            };
            assert_eq!(scrolled_to_caret(&engine, id, selector), 0.0);
            engine.set_focus(id, false);
            engine.restore_cut(id, field, &text);
            assert!(scrolled_to_caret(&engine, id, selector) > 100.0);
            engine.set_focus(id, true);
        }
    }

    #[test]
    fn protected_fields() {
        let tab = |engine: &mut Blitz, id| named(engine, id, Named::Tab, IcedModifiers::empty());
        for (kind, copied, pasted) in [
            ("type=password", "", "new"),
            ("readonly", "copy text", "text"),
            ("disabled", "copy text", "text"),
        ] {
            let (mut engine, id) = page(&format!("<input value=text {kind}>"));
            tab(&mut engine, id);
            shortcut(&mut engine, id, "a");
            assert_eq!(shortcut(&mut engine, id, "c"), copied, "{kind}");
            let selected = engine.get_selected_text(id).unwrap_or_default();
            assert_eq!(selected, copied.trim_start_matches("copy "), "{kind}");
            engine.set_focus(id, false);
            let selected = engine.get_selected_text(id).unwrap_or_default();
            assert_eq!(selected, copied.trim_start_matches("copy "), "{kind}");
            engine.set_focus(id, true);
            assert_eq!(shortcut(&mut engine, id, "x"), "", "{kind}");
            named(&mut engine, id, Named::Delete, IcedModifiers::SHIFT);
            assert_eq!(request(&mut engine, id), "", "{kind}");
            assert_eq!(input_text(&engine, id), "text", "{kind}");
            paste(&mut engine, id, "new");
            assert_eq!(input_text(&engine, id), pasted, "{kind}");
        }
    }

    #[test]
    fn copy_prefers_the_field_with_the_focus() {
        let none = IcedModifiers::empty();
        let (mut engine, id) = page(
            "<style>body{margin:0}</style><p style='margin:0'>some words</p><input value=field>",
        );
        let button = mouse::Button::Left;
        mouse(&mut engine, id, 0.0, mouse::Event::ButtonPressed(button));
        for x in [10.0, 200.0, 390.0] {
            mouse(&mut engine, id, x, MOVED);
        }
        mouse(&mut engine, id, 390.0, mouse::Event::ButtonReleased(button));
        assert_eq!(shortcut(&mut engine, id, "x"), "");
        assert_eq!(shortcut(&mut engine, id, "c"), "copy some words");
        named(&mut engine, id, Named::Tab, none);
        assert_eq!(shortcut(&mut engine, id, "c"), "copy some words");
        shortcut(&mut engine, id, "a");
        assert_eq!(shortcut(&mut engine, id, "c"), "copy field");

        // A button of the app takes the focus before it asks for the selection.
        engine.set_focus(id, false);
        assert_eq!(engine.get_selected_text(id).as_deref(), Some("field"));
        engine.set_focus(id, true);
        assert_eq!(shortcut(&mut engine, id, "x"), "cut field");
        assert_eq!(shortcut(&mut engine, id, "c"), "copy some words");
    }

    #[test]
    fn focus_leaves_and_returns() {
        let field = "<style>body{margin:0}</style><input style='width:300px;height:30px'>";
        let (mut engine, id) = page(field);
        let type_a = |engine: &mut Blitz| {
            engine.request_render(id);
            let key = character("a");
            engine.handle_keyboard_event(id, press(key.clone(), key, IcedModifiers::empty()));
            input_text(engine, id)
        };
        // Without a focused element there is nothing to leave or return to.
        engine.set_focus(id, false);
        engine.set_focus(id, true);
        assert_eq!(type_a(&mut engine), "");

        click(&mut engine, id, 20.0);
        assert_eq!(type_a(&mut engine), "a");
        engine.set_focus(id, false);
        engine.set_focus(id, false);
        assert!(engine.tick(id).is_some());
        engine.request_render(id);
        assert_eq!(engine.tick(id), None);
        assert_eq!(type_a(&mut engine), "a");
        engine.set_focus(id, true);
        assert_eq!(type_a(&mut engine), "aa");
        engine.request_render(id);
        assert_eq!(engine.tick(id), None);

        engine.set_focus(id, false);
        engine.goto(id, PageType::Html(field.to_string()));
        engine.set_focus(id, true);
        assert_eq!(type_a(&mut engine), "");
    }

    #[test]
    fn selected_text() {
        let (mut engine, id) = page("<style>body{margin:0}</style><p style='margin:0'>some words");
        assert_eq!(engine.get_selected_text(id), None);
        let button = mouse::Button::Left;
        mouse(&mut engine, id, 0.0, mouse::Event::ButtonPressed(button));
        for x in [10.0, 200.0, 390.0] {
            mouse(&mut engine, id, x, MOVED);
        }
        mouse(&mut engine, id, 390.0, mouse::Event::ButtonReleased(button));
        let selected = engine.get_selected_text(id);
        assert_eq!(selected.as_deref(), Some("some words"));
    }

    #[test]
    fn slow_clicks_are_no_double_click() {
        let (mut engine, id) = page(
            "<style>body{margin:0}</style>\
             <input value='some words' style='width:300px;height:30px'>",
        );
        click(&mut engine, id, 20.0);
        std::thread::sleep(std::time::Duration::from_millis(600));
        click(&mut engine, id, 20.0);
        let key = character("-");
        engine.handle_keyboard_event(id, press(key.clone(), key, IcedModifiers::empty()));
        // A double click would have selected the word that is typed over.
        assert_eq!(input_text(&engine, id).len(), "some words-".len());
    }

    #[test]
    fn only_get_is_navigated() {
        for (method, expected) in [("get", Some("https://a.test/?q=x")), ("post", None)] {
            let (mut engine, id) = page(&format!(
                "<style>body{{margin:0}}</style><form action='https://a.test/' method={method}>\
                 <input type=hidden name=q value=x><button style='width:90px;height:30px'>go"
            ));
            click(&mut engine, id, 20.0);
            let clicked = engine.take_anchor_click(id);
            assert_eq!(clicked.as_deref(), expected, "{method}");
        }
    }

    #[test]
    fn page_is_redrawn_while_it_animates() {
        for (duration, animating) in [("60s", true), ("50ms", false)] {
            let (mut engine, id) = page(&format!(
                "<style>@keyframes in{{from{{opacity:0}}to{{opacity:1}}}}\
                 p{{animation:in {duration}}}</style><p>x"
            ));
            std::thread::sleep(std::time::Duration::from_millis(100));
            for _ in 0..10 {
                engine.update();
                engine.render();
            }
            engine.update();
            let dirty = engine.views.get(id).unwrap().needs_render;
            assert_eq!(dirty, animating, "{duration}");
        }
    }

    #[test]
    fn page_parses_as_in_blitz_html() {
        let long = "<p title='ä'>über 😀 <b>x<i>y</b>z</i>\r\n".repeat(1000);
        for html in [
            "",
            "\u{feff}<!DOCTYPE html><noscript><p>x</p></noscript><table><p>y<tr><td>z<br/>",
            &long,
        ] {
            let (engine, id) = page(html);
            let doc = engine.views.get(id).unwrap().document.as_ref().unwrap();
            let expected = blitz_html::HtmlDocument::from_html(html, DocumentConfig::default());
            let source = |doc: &BaseDocument| doc.try_root_element().map(|root| root.outer_html());
            assert_eq!(source(doc), source(&expected));
        }
    }

    #[test]
    fn mail_with_an_xhtml_doctype_is_html() {
        let body =
            "<html xmlns='http://www.w3.org/1999/xhtml'><body><p>a&nbsp;b<br>c<p>d</body></html>";
        let doctype = "<!DOCTYPE html PUBLIC '-//W3C//DTD XHTML 1.0 Transitional//EN'>";
        for html in [
            format!("{doctype}{body}"),
            format!("<?xml version='1.0'?>{body}"),
        ] {
            let (engine, id) = page(&html);
            let doc = engine.views.get(id).unwrap().document.as_ref().unwrap();
            let paragraphs = doc.query_selector_all("body > p").unwrap();
            let text = |id| doc.get_node(id).unwrap().text_content();
            let texts: Vec<_> = paragraphs.into_iter().map(text).collect();
            assert_eq!(texts, ["a\u{a0}bc", "d"]);
        }
    }

    #[test]
    fn parsing_stops_when_the_time_is_up() {
        let mut doc = BaseDocument::new(DocumentConfig::default());
        let html = "<p>x</p>".repeat(PARSE_CHUNK);
        parse(&mut doc.mutate(), &html, Duration::ZERO);
        let paragraphs = doc.query_selector_all("p").unwrap().len();
        assert_eq!(paragraphs, PARSE_CHUNK / "<p>x</p>".len());
    }

    #[test]
    fn too_deep_page_shows_a_notice() {
        let too_deep = |engine: &Blitz, id| engine.get_title(id) == "Failed to load";
        // `html` and `body` count too.
        let deep = |depth| "<div>".repeat(depth - 2) + "x";
        let (mut engine, id) = page(&deep(MAX_DEPTH));
        assert!(!too_deep(&engine, id));
        let html = deep(MAX_DEPTH + 1);
        engine.goto(id, PageType::Html(html.clone()));
        assert!(too_deep(&engine, id));
        engine.refresh(id);
        engine.request_render(id);
        assert!(too_deep(&engine, id) && paints_text(&engine, id));
        assert_eq!(engine.views.get(id).unwrap().html, html);
        engine.goto(id, PageType::Html("<title>t</title>".into()));
        assert_eq!(engine.get_title(id), "t");
    }

    #[test]
    fn too_deep_page_ends_its_requests() {
        let runtime = Runtime::new().unwrap();
        let _guard = runtime.enter();
        let (gate, server) = Gate::serve();
        let images: String = (0..100)
            .map(|i| format!("<img src='{server}{i}'>"))
            .collect();
        page(&(images + &"<div>".repeat(4000)));
        gate.release();
        // Time for the queued ones to arrive.
        std::thread::sleep(Duration::from_millis(200));
        assert!(gate.requests() <= 8, "{}", gate.requests());
    }

    use crate::fetch::tests::{send, serve, stay_silent};
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;
    use tokio::runtime::Runtime;

    const SVG: &str = "<svg xmlns='http://www.w3.org/2000/svg' width='20' height='30'/>";

    /// Ticks until the condition holds.
    fn tick_until(engine: &mut Blitz, what: &str, done: impl Fn(&Blitz) -> bool) {
        let start = Instant::now();
        while !done(engine) {
            assert!(start.elapsed() < Duration::from_secs(20), "no {what}");
            std::thread::sleep(Duration::from_millis(5));
            engine.update();
            engine.render();
        }
    }

    /// Ticks until every request has its answer and what arrived is shown.
    fn tick_until_loaded(engine: &mut Blitz, runtime: &Runtime) {
        tick_until(engine, "end of requests", |engine| {
            // A request asks for a redraw before it ends, so in this order.
            runtime.metrics().num_alive_tasks() == 0
                && engine.views.values().all(|view| {
                    !view.needs_render && !view.redraw_requested.load(Ordering::Acquire)
                })
        });
    }

    fn paints_text(engine: &Blitz, id: ViewId) -> bool {
        let frame = engine.gpu_frame(id).unwrap();
        let frame = frame.lock().unwrap();
        let encoding = frame.as_ref().unwrap().scene.encoding();
        !encoding.resources.glyphs.is_empty()
    }

    fn width(engine: &Blitz, id: ViewId, selector: &str) -> f32 {
        let doc = engine.views.get(id).unwrap().document.as_ref().unwrap();
        let node = doc.query_selector(selector).unwrap().unwrap();
        doc.get_node(node).unwrap().final_layout().size.width
    }

    /// Updates as `subscription()` does, until nothing is left to do.
    fn settle(engine: &mut Blitz, id: ViewId) {
        let start = Instant::now();
        while let Some(rate) = engine.tick(id) {
            assert!(start.elapsed() < Duration::from_secs(20), "never settles");
            std::thread::sleep(rate);
            engine.update();
            engine.render();
        }
    }

    #[test]
    fn ticks_only_while_there_is_work() {
        let (mut engine, id) =
            page("<style>body{margin:0} p{height:2000px} p:hover{color:red}</style><p>x");
        let scroll = mouse::Event::WheelScrolled {
            delta: mouse::ScrollDelta::Lines { x: 0.0, y: -3.0 },
        };
        type Change<'a> = &'a dyn Fn(&mut Blitz);
        let changes: [(&str, Change); 8] = [
            ("hover", &|engine| mouse(engine, id, 10.0, MOVED)),
            ("leave", &|engine| {
                mouse(engine, id, 10.0, mouse::Event::CursorLeft)
            }),
            ("scroll", &|engine| mouse(engine, id, 10.0, scroll)),
            ("resize", &|engine| engine.resize(Size::new(300, 200))),
            ("scale", &|engine| engine.set_scale_factor(2.0)),
            ("refresh", &|engine| engine.refresh(id)),
            ("fragment", &|engine| {
                engine.scroll_to_fragment(id, "");
            }),
            ("page", &|engine| {
                engine.goto(id, PageType::Html("<b>x</b>".into()))
            }),
        ];
        settle(&mut engine, id);
        for (name, change) in changes {
            assert_eq!(engine.tick(id), None, "before {name}");
            let shown = engine.get_view(id).pixels().generation;
            change(&mut engine);
            assert_eq!(engine.tick(id), Some(FRAME_TIME), "{name}");
            settle(&mut engine, id);
            assert_ne!(engine.get_view(id).pixels().generation, shown, "{name}");
        }
        engine.remove_view(id);
        assert_eq!(engine.tick(id), None);
    }

    #[test]
    fn ticks_until_an_animation_ends() {
        let (mut engine, id) = page(
            "<style>@keyframes in{from{width:0}to{width:90px}}\
             p{width:90px;animation:in 200ms}</style><p>x",
        );
        assert_eq!(engine.tick(id), Some(FRAME_TIME));
        settle(&mut engine, id);
        assert_eq!(width(&engine, id, "p"), 90.0);

        let (mut engine, id) = page(
            "<style>@keyframes in{from{width:0}to{width:90px}}\
             p{animation:in 1s infinite}</style><p>x",
        );
        for _ in 0..5 {
            engine.update();
            engine.render();
            assert_eq!(engine.tick(id), Some(FRAME_TIME));
        }
    }

    #[test]
    fn ticks_slowly_while_requests_run() {
        let runtime = Runtime::new().unwrap();
        let _guard = runtime.enter();
        let (gate, server) = Gate::serve();
        let html = format!("<link rel=stylesheet href='{server}'><p>x");
        let (mut engine, id) = page(&html);
        let fragment = "part";
        assert!(!engine.scroll_to_fragment(id, fragment));
        engine.update();
        engine.render();
        assert_eq!(engine.tick(id), Some(LOADING_TIME));
        gate.release();
        settle(&mut engine, id);
        assert!(paints_text(&engine, id));
        assert!(engine.views.get(id).unwrap().fragment.is_none());

        // Refused at once, so nothing is loading.
        engine.set_remote_content(false);
        engine.refresh(id);
        assert_eq!(engine.tick(id), Some(FRAME_TIME));
        engine.render();
        settle(&mut engine, id);
        assert!(paints_text(&engine, id));
        assert_eq!(gate.requests(), 1);
    }

    #[test]
    fn page_settles_with_everything_its_stylesheet_brings_in() {
        let runtime = Runtime::new().unwrap();
        let _guard = runtime.enter();
        let server = serve(|path, _, stream| {
            std::thread::sleep(Duration::from_millis(30));
            match path {
                "/a.css" => send(stream, "200 OK", "", "@import 'b.css';"),
                "/b.css" => send(
                    stream,
                    "200 OK",
                    "",
                    "@font-face{font-family:f;src:url(f.ttf)}\
                     p{width:70px;height:30px;font-family:f;background:url(late.svg)}",
                ),
                "/late.svg" | "/i.svg" => {
                    send(stream, "200 OK", "Content-Type: image/svg+xml\r\n", SVG)
                }
                _ => send(stream, "404 Not Found", "", ""),
            }
        });
        let html =
            format!("<link rel=stylesheet href='{server}a.css'><p>x</p><img src='{server}i.svg'>");
        let (mut engine, id) = page(&html);
        settle(&mut engine, id);
        assert_eq!(runtime.metrics().num_alive_tasks(), 0);
        assert_eq!(width(&engine, id, "p"), 70.0);
        assert_eq!(width(&engine, id, "img"), 20.0);
        // What a page that never stops ticking shows is the same.
        let shown = engine.get_view(id).pixels().generation;
        for _ in 0..5 {
            engine.update();
            engine.render();
        }
        assert_eq!(engine.get_view(id).pixels().generation, shown);
    }

    #[test]
    fn stylesheets_in_the_head_that_fail() {
        let runtime = Runtime::new().unwrap();
        let _guard = runtime.enter();
        let server = serve(|path, _, stream| match path {
            "/silent.css" => stay_silent(stream),
            "/ok.css" => send(stream, "200 OK", "", "@import 'nested.css';"),
            "/nested.css" => send(stream, "200 OK", "", "p{width:70px}"),
            _ => send(stream, "404 Not Found", "", "p{width:50px}"),
        });
        for (name, expected) in [("missing", 200.0), ("silent", 200.0), ("ok", 70.0)] {
            let mut engine = Blitz::default();
            let id = engine.new_view(Size::new(200, 100), None);
            let view = engine.views.get_mut(id).unwrap();
            let mut net = Provider::new(true);
            net.load_time = Duration::from_secs(1);
            view.net = Arc::new(net);
            view.html = format!(
                "<head><link rel=stylesheet href='{server}{name}.css'></head>\
                 <body style='margin:0'><p>x"
            );
            view.document = Some(create_document(view, ColorScheme::Light));
            view.needs_render = true;
            engine.render();
            tick_until(&mut engine, name, |engine| {
                paints_text(engine, id) && width(engine, id, "p") == expected
            });
        }
    }

    #[test]
    fn images_show_and_an_idle_page_is_not_rendered() {
        let runtime = Runtime::new().unwrap();
        let _guard = runtime.enter();
        let server = serve(|path, _, stream| match path {
            "/old.svg" => send(stream, "302 Found", "Location: /new.svg\r\n", ""),
            "/new.svg" => send(stream, "200 OK", "", SVG),
            _ => send(stream, "404 Not Found", "", ""),
        });
        let (mut engine, id) = page(&format!(
            "<style>p{{background:url('{server}missing.png')}}</style>\
             <img id=a src='{server}old.svg'><img id=b src=\"data:image/svg+xml,{SVG}\">\
             <img src='file:///x.png'><p>x"
        ));
        tick_until(&mut engine, "images", |engine| {
            width(engine, id, "#a") == 20.0 && width(engine, id, "#b") == 20.0
        });
        tick_until_loaded(&mut engine, &runtime);
        let shown = engine.get_view(id).pixels().generation;
        for _ in 0..200 {
            std::thread::sleep(Duration::from_millis(5));
            engine.update();
            engine.request_render(id);
        }
        assert_eq!(engine.get_view(id).pixels().generation, shown);
    }

    /// A server that counts requests, and a page that makes five and two more when hovered.
    fn tracking() -> (Arc<AtomicUsize>, String) {
        let requests = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&requests);
        let server = serve(move |path, _, stream| {
            counter.fetch_add(1, Ordering::Relaxed);
            let body = if path == "/a.css" {
                "@import 'b.css';"
            } else {
                ""
            };
            send(stream, "200 OK", "", body);
        });
        let html = format!(
            "<style>@import '{server}a.css'; @font-face{{font-family:f;src:url('{server}f.ttf')}}\
             body{{margin:0}} p{{height:50px;background:url('{server}c.png')}}\
             p:hover{{background:url('{server}hover.png')}}\
             @media(min-width:900px){{p{{background:url('{server}wide.png')}}}}</style>\
             <p>x</p><img src='{server}d.png'>"
        );
        (requests, html)
    }

    #[test]
    fn remote_content_is_set_per_page() {
        let runtime = Runtime::new().unwrap();
        let _guard = runtime.enter();
        let (requests, html) = tracking();
        let seen = || requests.swap(0, Ordering::Relaxed);
        let mut engine = Blitz::default();
        assert!(engine.set_remote_content(false));
        let size = Size::new(400, 300);
        let mail = engine.new_view(size, Some(PageType::Html(html.clone())));
        tick_until_loaded(&mut engine, &runtime);
        let requested = engine.new_view(size, None);
        engine.page_requested(requested);

        // Switched on, the mail stays as it is, whatever happens to it.
        engine.set_remote_content(true);
        engine.goto(requested, PageType::Html(html.clone()));
        mouse(&mut engine, mail, 10.0, MOVED);
        tick_until_loaded(&mut engine, &runtime);
        engine.resize(Size::new(1000, 300));
        tick_until_loaded(&mut engine, &runtime);
        assert_eq!(seen(), 0);

        engine.resize(size);
        let other = engine.new_view(size, Some(PageType::Html(html)));
        tick_until_loaded(&mut engine, &runtime);
        assert_eq!(seen(), 5);
        engine.refresh(mail);
        tick_until_loaded(&mut engine, &runtime);
        assert_eq!(seen(), 5);

        // Switched off, all of them stop.
        engine.set_remote_content(false);
        engine.resize(Size::new(1000, 300));
        tick_until_loaded(&mut engine, &runtime);
        engine.refresh(other);
        tick_until_loaded(&mut engine, &runtime);
        assert_eq!(seen(), 0);
    }

    #[test]
    fn leaving_a_page_ends_its_requests() {
        let runtime = Runtime::new().unwrap();
        let _guard = runtime.enter();
        let leave: [fn(&mut Blitz, ViewId); 3] = [
            |engine, id| engine.goto(id, PageType::Html("<p>x".into())),
            |engine, id| engine.remove_view(id),
            |engine, _| *engine = Blitz::default(),
        ];
        for leave in leave {
            let (gate, server) = Gate::serve();
            let html: String = (0..12)
                .map(|i| format!("<img src='{server}{i}'><iframe src='{server}f{i}'></iframe>"))
                .collect();
            let (mut engine, id) = page(&html);
            gate.wait_for(8);
            leave(&mut engine, id);
            gate.release();
            // Time for the queued ones to arrive.
            std::thread::sleep(Duration::from_millis(200));
            assert_eq!(gate.requests(), 8);
        }
    }

    #[test]
    fn refresh_keeps_the_scroll_position() {
        let (mut engine, id) = page("<title>t</title><div style='height:2000px'>x");
        engine.scroll(id, mouse::ScrollDelta::Pixels { x: 0.0, y: -500.0 });
        engine.refresh(id);
        engine.request_render(id);
        assert_eq!(engine.get_scroll_y(id), 500.0);
        assert_eq!(engine.get_title(id), "t");
        assert!(paints_text(&engine, id));
    }

    #[test]
    fn fragment_waits_for_the_stylesheets() {
        let runtime = Runtime::new().unwrap();
        let _guard = runtime.enter();
        let ready = Arc::new(AtomicBool::new(false));
        let released = Arc::clone(&ready);
        let server = serve(move |_, _, stream| {
            while !released.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(5));
            }
            send(stream, "200 OK", "", "#space{height:700px}");
        });
        let html = format!(
            "<head><link rel=stylesheet href='{server}a.css'></head>\
             <body style='margin:0'><div id=space></div><p id=part>x</p>\
             <div style='height:2000px'>"
        );
        let wheel = mouse::ScrollDelta::Pixels { x: 0.0, y: -1.0 };
        for (scrolled, expected) in [(false, 700.0..750.0), (true, 0.0..1.0)] {
            ready.store(false, Ordering::Relaxed);
            let (mut engine, id) = page(&html);
            assert!(!paints_text(&engine, id));
            assert!(!engine.scroll_to_fragment(id, "part"));
            if scrolled {
                engine.scroll(id, wheel);
            }
            ready.store(true, Ordering::Relaxed);
            tick_until(&mut engine, "layout", |engine| {
                width(engine, id, "#part") > 0.0
            });
            let y = engine.get_scroll_y(id);
            assert!(expected.contains(&y), "{y}");
        }
    }
}
