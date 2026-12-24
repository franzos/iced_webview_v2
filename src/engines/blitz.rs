use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use iced::keyboard;
use iced::mouse::{self, Interaction};
use iced::{Point, Size};

use super::{Engine, GpuFrame, GpuFrameHandle, PageType, ViewId, ViewManager};
use crate::ImageInfo;

use anyrender_vello::VelloScenePainter;
use blitz_dom::{Document, DocumentConfig};
use blitz_html::HtmlDocument;
use blitz_net::Provider;
use blitz_paint::paint_scene;
use blitz_traits::events::{
    BlitzKeyEvent, BlitzPointerEvent, BlitzPointerId, BlitzWheelDelta, BlitzWheelEvent,
    BlitzWheelPhase, BlitzWheelSource, KeyState, MouseEventButton, MouseEventButtons,
    PointerCoords, PointerDetails, UiEvent, UiEventData,
};
use blitz_traits::navigation::{NavigationOptions, NavigationProvider};
use blitz_traits::net::{AbortController, AbortSignal, Method, NetProvider};
use blitz_traits::shell::{ColorScheme, ShellProvider, Viewport};
use blitz_traits::time::Timestamp;
use cursor_icon::CursorIcon;
use keyboard_types::{Code, Key, Location, Modifiers};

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
    document: Option<HtmlDocument>,
    net_provider: Arc<dyn NetProvider>,
    /// Ends the requests of the document.
    abort: AbortController,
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
    /// Until when the view is rendered periodically, which picks up the images and
    /// stylesheets that blitz_net fetched. Resolving large documents is expensive.
    resource_deadline: Option<Instant>,
    /// When the last of these renders was due.
    last_resolve: Instant,
    size: Size<u32>,
    scale: f32,
}

/// HTML rendering engine backed by Blitz (Stylo + Taffy + Vello).
///
/// Supports modern CSS (flexbox, grid, Firefox CSS engine via Stylo),
/// but no JavaScript. Builds a `vello::Scene` per frame which the shader
/// widget rasterizes directly using iced's wgpu device — no CPU readback.
pub struct Blitz {
    views: ViewManager<BlitzView>,
    scale_factor: f32,
    color_scheme: ColorScheme,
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

/// Create a new net provider for sub-resource fetching.
fn new_net_provider() -> Arc<dyn NetProvider> {
    Provider::shared(None)
}

/// Rounded up, or a view at a fractional position lacks its last column.
fn physical_size(size: Size<u32>, scale: f32) -> (u32, u32) {
    let physical = |side: u32| (side as f32 * scale).ceil() as u32;
    (physical(size.width), physical(size.height))
}

/// A mouse event at a point relative to the view.
fn pointer_event(
    doc: &HtmlDocument,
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

/// Parse HTML into a Blitz document with the given configuration.
#[allow(clippy::too_many_arguments)]
fn create_document(
    html: &str,
    base_url: &str,
    net: &Arc<dyn NetProvider>,
    nav: &Arc<LinkCapture>,
    shell: &Arc<WebviewShell>,
    size: Size<u32>,
    scale: f32,
    color_scheme: ColorScheme,
    abort: AbortSignal,
) -> HtmlDocument {
    let (phys_w, phys_h) = physical_size(size, scale);

    let config = DocumentConfig {
        base_url: if base_url.is_empty() {
            None
        } else {
            Some(base_url.to_string())
        },
        net_provider: Some(Arc::clone(net)),
        navigation_provider: Some(Arc::clone(nav) as Arc<dyn NavigationProvider>),
        shell_provider: Some(Arc::clone(shell) as Arc<dyn ShellProvider>),
        viewport: Some(Viewport::new(phys_w, phys_h, scale, color_scheme)),
        abort_signal: Some(abort),
        time_origin: now(),
        ..Default::default()
    };

    HtmlDocument::from_html(html, config)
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
        doc.resolve_and_settle(now(), None);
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

/// How long to wait for the resources of a new page.
const RESOURCE_DRAIN_WINDOW: Duration = Duration::from_secs(30);

/// Interval between the renders that pick up resources.
const RESOLVE_INTERVAL: Duration = Duration::from_secs(1);

/// Extract the `<title>` text. Blitz has no JavaScript, so the title is
/// fixed once the document is parsed.
fn document_title(doc: &HtmlDocument) -> String {
    doc.find_title_node()
        .map(|node| node.text_content().trim().to_string())
        .unwrap_or_default()
}

impl Engine for Blitz {
    /// Blitz cannot fetch the initial HTML page from a URL — the widget layer
    /// handles that via `fetch_html`. However, all sub-resource fetching
    /// (images, CSS `@import`) is handled internally by `blitz_net::Provider`,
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
            // Pick up Blitz's internal request_redraw signal (scroll, hover,
            // resource arrival, IME, etc.) and convert it to a render request.
            if view.redraw_requested.swap(false, Ordering::AcqRel) {
                view.needs_render = true;
            }
            // Blitz doesn't request redraws while animating.
            if view.document.as_ref().is_some_and(|doc| doc.is_animating()) {
                view.needs_render = true;
            }
            if let Some(deadline) = view.resource_deadline {
                let now = Instant::now();
                if now >= deadline {
                    view.resource_deadline = None;
                    view.needs_render = true;
                } else if now.duration_since(view.last_resolve) >= RESOLVE_INTERVAL {
                    view.last_resolve = now;
                    view.needs_render = true;
                }
            }
        }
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

    fn new_view(&mut self, size: Size<u32>, content: Option<PageType>) -> ViewId {
        let w = size.width.max(1);
        let h = size.height.max(1);
        let size = Size::new(w, h);

        let nav_capture = Arc::new(Mutex::new(None));
        let cursor_icon = Arc::new(Mutex::new(CursorIcon::Default));
        let redraw_requested = Arc::new(AtomicBool::new(false));
        let net = new_net_provider();
        let nav = Arc::new(LinkCapture(Arc::clone(&nav_capture)));
        let shell = Arc::new(WebviewShell {
            cursor: Arc::clone(&cursor_icon),
            redraw_requested: Arc::clone(&redraw_requested),
        });

        let (html, url) = match &content {
            Some(PageType::Html(html)) => (html.clone(), String::new()),
            Some(PageType::Url(url)) => (String::new(), url.clone()),
            None => (String::new(), String::new()),
        };

        let abort = AbortController::default();
        let document = if !html.is_empty() {
            Some(create_document(
                &html,
                &url,
                &net,
                &nav,
                &shell,
                size,
                self.scale_factor,
                self.color_scheme,
                abort.signal.clone(),
            ))
        } else {
            None
        };
        let has_document = document.is_some();

        let title = document.as_ref().map(document_title).unwrap_or_default();

        let mut view = BlitzView {
            document,
            net_provider: net,
            abort,
            nav_capture,
            cursor_icon,
            redraw_requested,
            url,
            title,
            cursor: Interaction::Idle,
            last_frame: ImageInfo::blank(1, 1),
            gpu_frame: Arc::new(Mutex::new(None)),
            needs_render: true,
            mouse_buttons: MouseEventButtons::None,
            resource_deadline: has_document.then(|| Instant::now() + RESOURCE_DRAIN_WINDOW),
            last_resolve: Instant::now(),
            size,
            scale: self.scale_factor,
        };

        render_view(&mut view);
        self.views.insert(view)
    }

    fn remove_view(&mut self, id: ViewId) {
        if let Some(view) = self.views.remove(id) {
            view.abort.abort();
        }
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
        let color_scheme = self.color_scheme;
        let Some(view) = self.views.get_mut(id) else {
            return;
        };
        match page_type {
            PageType::Html(html) => {
                let nav = Arc::new(LinkCapture(Arc::clone(&view.nav_capture)));
                let shell = Arc::new(WebviewShell {
                    cursor: Arc::clone(&view.cursor_icon),
                    redraw_requested: Arc::clone(&view.redraw_requested),
                });
                let net = new_net_provider();
                view.net_provider = Arc::clone(&net);
                std::mem::take(&mut view.abort).abort();

                let doc = create_document(
                    &html,
                    &view.url,
                    &net,
                    &nav,
                    &shell,
                    view.size,
                    view.scale,
                    color_scheme,
                    view.abort.signal.clone(),
                );
                view.title = document_title(&doc);
                view.document = Some(doc);
                view.needs_render = true;
                view.resource_deadline = Some(Instant::now() + RESOURCE_DRAIN_WINDOW);
                view.last_resolve = Instant::now();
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
        view.needs_render = true;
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
        let found = doc.scroll_to_fragment(fragment);
        view.needs_render |= found;
        found
    }

    fn get_selected_text(&self, id: ViewId) -> Option<String> {
        self.views.get(id)?.document.as_ref()?.get_selected_text()
    }

    fn take_anchor_click(&mut self, id: ViewId) -> Option<String> {
        self.views.get_mut(id)?.nav_capture.lock().unwrap().take()
    }
}

fn iced_keyboard_to_blitz(event: keyboard::Event) -> Option<BlitzKeyEvent> {
    let (keyboard::Event::KeyPressed {
        key,
        modified_key,
        physical_key,
        location,
        modifiers,
        ..
    }
    | keyboard::Event::KeyReleased {
        key,
        modified_key,
        physical_key,
        location,
        modifiers,
    }) = &event
    else {
        return None;
    };

    let shortcut = modifiers
        .command()
        .then(|| key.to_latin(*physical_key))
        .flatten();
    // Blitz would delete the text without a clipboard to put it on.
    if shortcut == Some('x') {
        return None;
    }
    let (state, text, is_auto_repeating) = match &event {
        keyboard::Event::KeyPressed { text, repeat, .. } => {
            (KeyState::Pressed, text.clone(), *repeat)
        }
        _ => (KeyState::Released, None, false),
    };
    let space = keyboard::Key::Named(keyboard::key::Named::Space);
    let key = match (shortcut, &text) {
        (Some(c), _) => Key::Character(c.to_string()),
        // A dead key followed by space is reported as space, with the accent as its text.
        (None, Some(text)) if *modified_key == space => Key::Character(text.to_string()),
        _ => super::keys::key(modified_key)?,
    };

    Some(BlitzKeyEvent {
        key,
        code: Code::Unidentified,
        modifiers: super::keys::modifiers(*modifiers),
        location: match location {
            keyboard::Location::Standard => Location::Standard,
            keyboard::Location::Left => Location::Left,
            keyboard::Location::Right => Location::Right,
            keyboard::Location::Numpad => Location::Numpad,
        },
        is_auto_repeating,
        is_composing: false,
        state,
        text,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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
            repeat: true,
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
        let doc = engine.views.get(id).unwrap().document.as_ref().unwrap();
        let input = doc.query_selector("input").unwrap().unwrap();
        let input = doc.get_node(input).unwrap().element_data().unwrap();
        let input = input.text_input_data().unwrap();
        input.editor.raw_text().to_string()
    }

    const MOVED: mouse::Event = mouse::Event::CursorMoved {
        position: Point::ORIGIN,
    };

    #[test]
    fn keys_are_typed_with_their_modifiers() {
        let event = |key, modified, modifiers| {
            iced_keyboard_to_blitz(press(character(key), character(modified), modifiers))
        };
        let shift = event("a", "A", IcedModifiers::SHIFT).unwrap();
        assert_eq!(shift.key, Key::Character("A".to_string()));
        assert_eq!(shift.modifiers, Modifiers::SHIFT);
        assert_eq!(shift.location, Location::Numpad);
        assert!(shift.is_auto_repeating);

        let mut accent = press(
            IcedKey::Named(Named::Space),
            IcedKey::Named(Named::Space),
            IcedModifiers::empty(),
        );
        if let keyboard::Event::KeyPressed { text, .. } = &mut accent {
            *text = Some("'".into());
        }
        let accent = iced_keyboard_to_blitz(accent).unwrap();
        assert_eq!(accent.key, Key::Character("'".to_string()));

        // Shortcuts work on other layouts, here with a Cyrillic key. Cutting does nothing.
        let command = IcedModifiers::COMMAND;
        assert!(event("ч", "ч", command).is_none());
        assert!(event("x", "X", command | IcedModifiers::SHIFT).is_none());
        let all = event("a", "a", command).unwrap();
        assert_eq!(all.key, Key::Character("a".to_string()));
    }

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

        send(character("a"), character("a"), IcedModifiers::COMMAND);
        for key in ["x", "c", "v"] {
            let text = send(character(key), character(key), IcedModifiers::COMMAND);
            assert_eq!(text, "Aa@b", "{key}");
        }
        assert_eq!(send(character("c"), character("c"), none), "c");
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
        std::thread::sleep(Duration::from_millis(600));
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
            engine.views.get_mut(id).unwrap().resource_deadline = None;
            std::thread::sleep(Duration::from_millis(100));
            for _ in 0..10 {
                engine.update();
                engine.render();
            }
            engine.update();
            let dirty = engine.views.get(id).unwrap().needs_render;
            assert_eq!(dirty, animating, "{duration}");
        }
    }
}
