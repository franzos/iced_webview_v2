use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::hash::{Hash, Hasher};
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use iced::keyboard;
use iced::mouse::{self, Interaction};
use iced::{Point, Size};
use tokio::sync::Notify;

use super::{Engine, PageType, PixelFormat, ViewId, ViewManager, CLICK_TIMEOUT};
use crate::ImageInfo;

use dpi::PhysicalSize;
use keyboard_types::{Key, KeyState, NamedKey};
use servo::profile_traits::{generic_channel, time::ProfilerChan};
use servo::{
    CreateNewWebViewRequest, Cursor, InputEvent, KeyboardEvent, MouseButton as ServoMouseButton,
    MouseButtonAction, MouseButtonEvent, MouseLeftViewportEvent, MouseMoveEvent, NavigationRequest,
    Preferences, RenderingContext, Servo as ServoInstance, ServoBuilder, ServoDelegate,
    SoftwareRenderingContext, TraversalId, WebDriverCommandMsg, WebDriverLoadStatus,
    WebDriverLoadStatusMessage, WebResourceLoad, WebResourceResponse, WebView, WebViewBuilder,
    WebViewDelegate, WheelDelta, WheelEvent, WheelMode,
};
use servo::{
    DeviceIndependentPixel, DeviceIntRect, DeviceIntSize, DevicePixel, DevicePoint, WebViewPoint,
};
use url::{Position, Url};

/// Event-driven waker that Servo calls (from any thread) whenever it wants the
/// embedder to spin its event loop. The `Notify` coalesces multiple wake signals
/// into a single pending notification, so a burst of calls produces at most one
/// wake-up on the consumer side.
#[derive(Clone)]
struct ServoWaker {
    notify: Arc<Notify>,
}

impl servo::EventLoopWaker for ServoWaker {
    fn clone_box(&self) -> Box<dyn servo::EventLoopWaker> {
        Box::new(self.clone())
    }

    fn wake(&self) {
        self.notify.notify_one();
    }
}

/// Hashable handle used to give the Servo wake subscription a stable identity
/// in the iced runtime. Hashing the `Arc`'s pointer address is enough —
/// each `Servo` instance has its own `Notify`, so two different engines get
/// two distinct subscriptions.
#[derive(Clone)]
struct WakeSubId(Arc<Notify>);

impl Hash for WakeSubId {
    fn hash<H: Hasher>(&self, state: &mut H) {
        (Arc::as_ptr(&self.0) as usize).hash(state);
    }
}

/// Whether a `Servo` was created. Its options can only be set once per process.
static CREATED: AtomicBool = AtomicBool::new(false);

/// How often a page is asked for that Servo hasn't requested yet.
const RETRY_INTERVAL: Duration = Duration::from_millis(250);
/// When to give up on the page that is in the way.
const RETRY_TIME: Duration = Duration::from_secs(2);

/// A page the app asked for. Servo drops it without a word while another one is loading.
#[derive(Clone, Copy)]
struct Retry {
    since: Instant,
    sent: Instant,
}

impl Retry {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            since: now,
            sent: now,
        }
    }
}

/// A step back or forward that Servo hasn't finished.
struct Traversal {
    id: TraversalId,
    /// The entry of the history it leads to.
    index: usize,
    /// The page of that entry, until Servo requests it. It doesn't if the page is in memory.
    url: Option<Url>,
}

/// Shared mutable state populated by the `WebViewDelegate` callbacks and
/// drained each `update()` tick.
struct DelegateState {
    url: RefCell<Option<Url>>,
    /// The history Servo reported last, and the index of the page shown.
    history: RefCell<(Vec<Url>, usize)>,
    /// Whether that was another page than before.
    arrived: Cell<bool>,
    cursor: Cell<Cursor>,
    frame_ready: Cell<bool>,
    /// Whether this `WebView` loads remote content. Once off it stays off: Servo doesn't tell
    /// which page a request belongs to, so turning it on takes a new `WebView`.
    remote: Cell<bool>,
    /// The same when the `WebView` was opened.
    opened_remote: bool,
    /// Whether the page is a local file.
    local: Cell<bool>,
    /// The last click or Enter that hasn't led to a navigation or a new window.
    clicked: Cell<Option<Instant>>,
    /// The page the app asked for, until Servo requests it.
    requested: RefCell<Option<Url>>,
    /// Set if Servo can drop the load of that page.
    retry: Cell<Option<Retry>>,
    /// Where the app goes back or forward to, the last step at the end.
    traversals: RefCell<Vec<Traversal>>,
    /// The page of the app that Servo has requested, until it's shown or the load ends.
    loading: RefCell<Option<Url>>,
    /// Tells when loads start and end. Servo has no callback for a load that ends without a page.
    load_status: Option<generic_channel::GenericReceiver<WebDriverLoadStatusMessage>>,
    /// The page a click led to, until Servo requests it.
    approved: RefCell<Option<Url>>,
    /// The page Servo may be about to request when the app asks for another one.
    superseded: RefCell<Option<Url>>,
    /// The window a script or a `_blank` link opened, and when the click was. Exists until it has a
    /// link.
    popup: RefCell<Option<(WebView, Instant)>>,
    /// Where the window was meant to go.
    link: RefCell<Option<Url>>,
}

impl DelegateState {
    /// When the user clicked or pressed Enter, if that was just now. Uses up the click.
    fn take_click(&self) -> Option<Instant> {
        self.clicked.take().filter(|&clicked| is_recent(clicked))
    }

    /// The app goes to another page, which must not use the click, nor open its link.
    fn forget_click(&self) {
        self.clicked.set(None);
        self.popup.take();
        self.link.take();
    }

    /// The app asks for a page.
    fn request(&self, url: Url) {
        self.leave();
        *self.requested.borrow_mut() = Some(url);
        self.retry.set(Some(Retry::new()));
    }

    /// The app goes somewhere else than to the page it asked for, or a click led to.
    fn leave(&self) {
        self.forget_click();
        self.loading.take();
        self.supersede(self.approved.take().or(self.requested.take()));
    }

    fn supersede(&self, page: Option<Url>) {
        self.retry.set(None);
        let mut superseded = self.superseded.borrow_mut();
        *superseded = superseded.take().or(page);
    }

    /// The page the app asked for last, if it's not shown yet.
    fn awaited(&self) -> Option<Url> {
        let traversals = self.traversals.borrow();
        let requested = self.requested.borrow().clone();
        requested
            .or_else(|| traversals.last()?.url.clone())
            .or_else(|| self.loading.borrow().clone())
    }

    /// Whether a page may be requested while remote content is off. Uses up the permission.
    fn take_permission(&self, url: &Url, is_get: bool) -> bool {
        let take = |allowed: &mut Option<Url>| allowed.take_if(|page| is_same_page(page, url));
        if take(&mut self.approved.borrow_mut()).is_some() {
            self.loading.take();
            self.supersede(self.requested.take());
            return true;
        }
        if !is_get {
            return false;
        }
        let mut page = take(&mut self.requested.borrow_mut());
        if page.is_some() {
            self.retry.set(None);
        } else {
            let mut traversals = self.traversals.borrow_mut();
            page = traversals.iter_mut().find_map(|step| take(&mut step.url));
        }
        if page.is_some() {
            *self.loading.borrow_mut() = page;
            return true;
        }
        take(&mut self.superseded.borrow_mut()).is_some()
    }
}

fn is_recent(clicked: Instant) -> bool {
    clicked.elapsed() <= CLICK_TIMEOUT
}

/// Servo can change http to https, which also drops port 443.
fn upgraded(url: &Url) -> Cow<'_, Url> {
    let mut url = Cow::Borrowed(url);
    if url.scheme() == "http" {
        let _ = url.to_mut().set_scheme("https");
    }
    url
}

/// Without the fragment.
fn is_same_page(a: &Url, b: &Url) -> bool {
    upgraded(a)[..Position::AfterQuery] == upgraded(b)[..Position::AfterQuery]
}

fn is_in(expected: &RefCell<Option<Url>>, url: &Url) -> bool {
    let expected = expected.borrow();
    expected
        .as_ref()
        .is_some_and(|expected| is_same_page(expected, url))
}

/// Per-webview delegate that writes into a shared `DelegateState`.
struct ViewDelegate {
    state: Rc<DelegateState>,
}

impl WebViewDelegate for ViewDelegate {
    // Also called for frames, and when a script changes the history.
    fn notify_history_changed(&self, _webview: WebView, entries: Vec<Url>, current: usize) {
        let state = &self.state;
        let url = entries[current].clone();
        state.local.set(url.scheme() == "file");
        let (previous, index) = state.history.replace((entries, current));
        let previous = previous.get(index);
        if !previous.is_some_and(|previous| is_same_page(previous, &url)) {
            // Or the next page could use the click that led to it.
            state.clicked.set(None);
            state.superseded.take();
            state.loading.take();
            state.arrived.set(true);
            // Servo doesn't tell about the request if the port is blocked. A script can only claim
            // a page of its own origin.
            let is_new_origin = previous.is_none_or(|previous| previous.origin() != url.origin());
            if is_new_origin && is_in(&state.requested, &url) {
                state.requested.take();
                state.retry.set(None);
            }
        } else if is_in(&state.loading, &url) {
            state.loading.take();
        }
        *state.url.borrow_mut() = Some(url);
    }

    fn notify_traversal_complete(&self, _webview: WebView, id: TraversalId) {
        self.state
            .traversals
            .borrow_mut()
            .retain(|step| step.id != id);
    }

    fn notify_cursor_changed(&self, _webview: WebView, cursor: Cursor) {
        self.state.cursor.set(cursor);
    }

    fn notify_new_frame_ready(&self, _webview: WebView) {
        self.state.frame_ready.set(true);
    }

    // Servo asks for links, forms, scripts, `<meta>` refreshes and reloads, but not for
    // `<iframe src>` and the history.
    fn request_navigation(&self, _webview: WebView, request: NavigationRequest) {
        let state = &self.state;
        let scheme = request.url.scheme();
        if scheme == "file" && !state.local.get() {
            return request.deny();
        }
        let needs_click = matches!(scheme, "http" | "https") && !state.remote.get();
        let clicked = if needs_click {
            state.take_click().is_some()
        } else {
            state.clicked.get().is_some_and(is_recent)
        };
        if clicked {
            *state.approved.borrow_mut() = Some(request.url.clone());
        } else if needs_click || is_in(&state.requested, &request.url) {
            // Servo doesn't tell the page's own request for that page from the app's.
            request.deny();
        }
    }

    fn load_web_resource(&self, _webview: WebView, load: WebResourceLoad) {
        let (request, state) = (&load.request, &self.state);
        let scheme = request.url.scheme();
        // Also set for a frame that a link or a script navigates.
        let allowed = if request.is_for_main_frame {
            state.local.set(scheme == "file");
            // Redirects come with the first URL.
            request.is_redirect
                || state.take_permission(request.url.as_url(), request.method == "GET")
        } else {
            false
        };
        if !allowed && is_blocked(scheme, state.remote.get(), state.local.get()) {
            block(load);
        }
    }

    // Servo only tells where a new window goes once there is one.
    fn request_create_new(&self, parent: WebView, request: CreateNewWebViewRequest) {
        let state = &self.state;
        if state.popup.borrow().is_some() {
            return;
        }
        let Some(clicked) = state.take_click() else {
            return;
        };
        let popup = request
            .builder(parent.rendering_context())
            .delegate(Rc::new(PopupDelegate {
                opener: Rc::downgrade(state),
                clicked,
            }))
            .build();
        // It would paint over the page, whose context it shares.
        popup.hide();
        *state.popup.borrow_mut() = Some((popup, clicked));
    }
}

/// For a window that is never shown. It only tells its opener where it was meant to go.
struct PopupDelegate {
    /// `Weak`, because the opener's state holds the window.
    opener: Weak<DelegateState>,
    clicked: Instant,
}

impl WebViewDelegate for PopupDelegate {
    fn request_navigation(&self, _webview: WebView, request: NavigationRequest) {
        if let Some(opener) = self.opener.upgrade() {
            if is_recent(self.clicked) && matches!(request.url.scheme(), "http" | "https") {
                let mut link = opener.link.borrow_mut();
                link.get_or_insert_with(|| request.url.clone());
            }
        }
        request.deny();
    }

    fn load_web_resource(&self, _webview: WebView, load: WebResourceLoad) {
        if is_blocked(load.request.url.scheme(), false, false) {
            block(load);
        }
    }
}

/// Handles the requests Servo doesn't assign to a view: `navigator.sendBeacon`, and what a closed
/// view still sends.
struct NoViewDelegate {
    /// Cleared the first time remote content is turned off, and never set again.
    remote: Rc<Cell<bool>>,
}

impl ServoDelegate for NoViewDelegate {
    fn load_web_resource(&self, load: WebResourceLoad) {
        // The page of a closed view would be requested twice if the view was opened again.
        let is_page = load.request.is_for_main_frame;
        if is_page || is_blocked(load.request.url.scheme(), self.remote.get(), false) {
            block(load);
        }
    }
}

/// Whether a page may not load a resource. WebSockets arrive as `http` or `https`.
fn is_blocked(scheme: &str, remote: bool, local: bool) -> bool {
    match scheme {
        "http" | "https" => !remote,
        "file" => !local,
        _ => false,
    }
}

/// Answer with an empty response instead of loading.
fn block(load: WebResourceLoad) {
    let is_websocket = load.request.headers.contains_key("upgrade");
    let response = WebResourceResponse::new(load.request.url.clone().into_url());
    let load = load.intercept(response);
    // A WebSocket waits forever after an ordinary response.
    if is_websocket {
        load.cancel();
    }
}

struct ServoView {
    webview: WebView,
    delegate_state: Rc<DelegateState>,
    rendering_context: Rc<SoftwareRenderingContext>,
    /// The URL of the page shown, `about:blank` for `PageType::Html`.
    url: String,
    cursor: Interaction,
    last_frame: ImageInfo,
    needs_render: bool,
    size: Size<u32>,
    last_cursor: DevicePoint,
    /// The mouse buttons pressed in the view.
    pressed: Vec<mouse::Button>,
}

/// Full browser engine backed by [Servo](https://servo.org/) (HTML5, CSS3, JS).
///
/// Servo handles its own networking, scrolling, and JavaScript execution.
/// Rendering is software-based via `SoftwareRenderingContext`, producing RGBA
/// pixel buffers that are uploaded to a texture. It needs iced's `wgpu` renderer.
///
/// Servo allows one instance per process. After the first, [`Servo::try_new`] returns an error and
/// [`Servo::default`] panics, even if the first one was dropped.
///
/// ## Loading a page while another one loads
///
/// Servo ignores a page that is asked for while another one is loading. The view asks again until
/// Servo requests it, so the first page can show briefly before the second one. If the first page
/// takes more than two seconds, the second one replaces it and starts a new history. Asking again
/// for a page that is already on its way does nothing.
///
/// ## Links to a new window
///
/// Links with `target=_blank`, links clicked with the middle button and `window.open()` arrive in
/// `on_action` as `GoToUrl`, before the link is requested. Without `on_action` they open in the
/// same view.
///
/// - It takes a click or Enter in the page within the last two seconds. A script can use any click
///   for that, and gets one link per click.
/// - The link has to be http(s). A form that uses POST arrives as a plain URL, without its data.
/// - `window.open()` returns a window that is never shown. It's closed once it has a link, or two
///   seconds after the click. It loads nothing while remote content is off. Otherwise a script in
///   it can still send a beacon, and its favicon is requested.
///
/// ## Security
///
/// Servo runs in the app's process, without a sandbox. A page that exploits a bug in Servo or
/// SpiderMonkey has the rights of the app.
///
/// Shared workers are turned off, because Servo keeps them running after their page is gone.
///
/// Pages can't load or navigate to `file:` URLs, unless the page itself is a local file that the
/// app opened with [`PageType::Url`]. A local page that shows a remote one in a frame can lose
/// that access until it is refreshed.
///
/// ## Remote content
///
/// While `set_remote_content` is off, pages load nothing over the network: no images,
/// stylesheets, fonts, scripts, frames, `fetch`, WebSockets or beacons. Scripts still run. A page
/// can only request another one within two seconds of a click or Enter in it, so a script or a
/// `<meta>` refresh can't on its own. A script can use any click for that, not only one on a link.
///
/// - A script can go back to a page of the view's history that is still in memory. That sends no
///   request for the page, and what it loads is blocked.
/// - The first `goto` or refresh after turning it on or off starts a new history for that view, and
///   nothing of its earlier pages is left, except for one whose script never ends: Servo can't stop
///   it, and its workers keep their sockets. A link followed before that leads to a page without
///   remote content.
/// - `goto`, a refresh, back and forward each request one page at most, with GET. Only back and
///   forward can send a `Referer`, the one that the page was first requested with. A page that a
///   form led to is requested without the form's data. If Servo has dropped it from memory, going
///   back to it shows an empty page until it is refreshed.
/// - A refresh loads the page like `goto` does. It adds an entry to the history, and there is
///   nothing to go forward to afterwards.
/// - A script can change the page's address within its site (`history.replaceState`), as in
///   browsers. A refresh, or going back, then requests that address, with any data in it.
/// - A WebSocket that is open when it's turned off stays open until then. Call `refresh` or `goto`
///   afterwards.
/// - After it has been off once, `navigator.sendBeacon` stays blocked, because Servo doesn't tell
///   which page uses it.
///
/// ## Text selection / clipboard
///
/// Servo copies and pastes through the system clipboard on its own (Ctrl+C, Ctrl+X, Ctrl+V). It
/// has no API for the selected text, so `get_selected_text()` returns `None` and `on_copy` isn't
/// called.
pub struct Servo {
    instance: ServoInstance,
    /// For views that can't get a context of their own.
    fallback_context: Rc<SoftwareRenderingContext>,
    views: ViewManager<ServoView>,
    scale_factor: f32,
    remote_content: Rc<Cell<bool>>,
    /// The same for requests without a view.
    no_view_remote: Rc<Cell<bool>>,
    /// Shared with `ServoWaker` — Servo signals this whenever it wants the
    /// embedder to call `spin_event_loop`. The iced subscription exposed by
    /// [`Servo::subscription`] awaits the same handle.
    notify: Arc<Notify>,
}

impl Default for Servo {
    /// Panics if [`Servo::try_new`] fails.
    fn default() -> Self {
        Self::try_new().expect("failed to initialize Servo engine")
    }
}

impl Servo {
    /// Create the Servo engine, returning an error if the software
    /// rendering context cannot be created, or if the process already
    /// created a `Servo`, even if that one was dropped.
    pub fn try_new() -> Result<Self, String> {
        let fallback_context = SoftwareRenderingContext::new(PhysicalSize::new(1, 1))
            .map_err(|e| format!("failed to create SoftwareRenderingContext: {e:?}"))?;

        if CREATED.swap(true, Ordering::Relaxed) {
            return Err("a process can create only one Servo engine".to_string());
        }

        let notify = Arc::new(Notify::new());
        let waker = ServoWaker {
            notify: Arc::clone(&notify),
        };

        let preferences = Preferences {
            // They run until the process ends, with any socket they opened.
            dom_sharedworker_enabled: false,
            ..Preferences::default()
        };
        let instance = ServoBuilder::default()
            .preferences(preferences)
            .event_loop_waker(Box::new(waker))
            .build();
        let no_view_remote = Rc::new(Cell::new(true));
        instance.set_delegate(Rc::new(NoViewDelegate {
            remote: Rc::clone(&no_view_remote),
        }));

        Ok(Self {
            instance,
            fallback_context: Rc::new(fallback_context),
            views: ViewManager::default(),
            scale_factor: 1.0,
            remote_content: Rc::new(Cell::new(true)),
            no_view_remote,
            notify,
        })
    }

    /// An iced [`Subscription`] that yields [`Action::Update`] whenever Servo
    /// signals it has work to do, plus a 500ms safety tick so the event loop
    /// still runs if a wake is somehow missed. The webviews have one of their
    /// own that calls this.
    ///
    /// [`Subscription`]: iced::Subscription
    /// [`Action::Update`]: crate::Action::Update
    pub fn subscription(&self) -> iced::Subscription<crate::Action> {
        use iced::futures::SinkExt;

        let id = WakeSubId(Arc::clone(&self.notify));

        let wake_stream = iced::Subscription::run_with(id, |id| {
            let notify = Arc::clone(&id.0);
            iced::stream::channel(1, async move |mut output| loop {
                notify.notified().await;
                let _ = output.send(crate::Action::Update).await;
            })
        });

        let fallback = iced::time::every(Duration::from_millis(500)).map(|_| crate::Action::Update);

        iced::Subscription::batch([wake_stream, fallback])
    }

    fn open(
        &self,
        context: &Rc<SoftwareRenderingContext>,
        url: Option<Url>,
        remote: bool,
    ) -> (WebView, Rc<DelegateState>) {
        let (sender, load_status) = generic_channel::channel(ProfilerChan(None)).unzip();
        let state = Rc::new(DelegateState {
            url: RefCell::new(None),
            history: RefCell::default(),
            arrived: Cell::new(false),
            cursor: Cell::new(Cursor::Default),
            frame_ready: Cell::new(false),
            remote: Cell::new(remote),
            opened_remote: remote,
            local: Cell::new(false),
            clicked: Cell::new(None),
            requested: RefCell::new(url.clone()),
            retry: Cell::new(None),
            traversals: RefCell::default(),
            loading: RefCell::new(None),
            load_status,
            approved: RefCell::new(None),
            superseded: RefCell::new(None),
            popup: RefCell::new(None),
            link: RefCell::new(None),
        });
        let mut builder = WebViewBuilder::new(
            &self.instance,
            Rc::clone(context) as Rc<dyn RenderingContext>,
        )
        .hidpi_scale_factor(euclid::Scale::new(self.scale_factor))
        .delegate(Rc::new(ViewDelegate {
            state: Rc::clone(&state),
        }));
        if let Some(url) = url {
            builder = builder.url(url);
        }
        let webview = builder.build();
        if let Some(sender) = sender {
            self.instance
                .execute_webdriver_command(WebDriverCommandMsg::AddLoadStatusSender(
                    webview.id(),
                    sender,
                ));
        }
        (webview, state)
    }

    fn load(&mut self, id: ViewId, url: Url) {
        let Some(view) = self.views.get(id) else {
            return;
        };
        let (state, remote) = (&view.delegate_state, self.remote_content.get());
        // Servo keeps earlier pages in memory, with the workers and WebSockets they opened.
        if (state.opened_remote, state.remote.get()) != (remote, remote) {
            self.reopen(id, url, remote);
            return;
        }
        if state.awaited().as_ref() == Some(&url) {
            state.forget_click();
            return;
        }
        state.request(url.clone());
        view.webview.load(url);
    }

    /// Load a page in a new `WebView`, which starts a new history.
    fn reopen(&mut self, id: ViewId, url: Url, remote: bool) {
        let Some(view) = self.views.get(id) else {
            return;
        };
        let (webview, state) = self.open(&view.rendering_context, Some(url), remote);
        webview.set_focused(view.webview.focused());
        let Some(view) = self.views.get_mut(id) else {
            return;
        };
        view.webview = webview;
        view.delegate_state = state;
        view.pressed.clear();
    }

    fn traverse(&mut self, id: ViewId, forward: bool) {
        let Some(view) = self.views.get(id) else {
            return;
        };
        let state = &view.delegate_state;
        let mut traversals = state.traversals.borrow_mut();
        let (entries, current) = &*state.history.borrow();
        let from = traversals.last().map_or(*current, |step| step.index);
        let index = if forward {
            from + 1
        } else {
            from.wrapping_sub(1)
        };
        let url = entries.get(index).cloned();
        if url.is_none() {
            return;
        }
        state.leave();
        let id = if forward {
            view.webview.go_forward(1)
        } else {
            view.webview.go_back(1)
        };
        traversals.push(Traversal { id, index, url });
    }
}

fn page_url(page: &PageType) -> Option<Url> {
    match page {
        PageType::Url(url) => match Url::parse(url).ok()? {
            // Servo doesn't report a request for it.
            url if url.as_str().eq_ignore_ascii_case("about:blank") => {
                page_url(&PageType::Html(String::new()))
            }
            url => Some(url),
        },
        PageType::Html(html) => {
            let html = urlencoding::encode(html);
            Url::parse(&format!("data:text/html;charset=utf-8,{html}")).ok()
        }
    }
}

/// A `data:` URL is the whole page, and the app only knows it as HTML without a URL.
fn reported_url(url: &Url) -> String {
    match url.scheme() {
        "data" => "about:blank".to_string(),
        _ => url.to_string(),
    }
}

fn cursor_to_interaction(cursor: Cursor) -> Interaction {
    match cursor {
        Cursor::Pointer => Interaction::Pointer,
        Cursor::Text | Cursor::VerticalText => Interaction::Text,
        Cursor::Crosshair | Cursor::Cell => Interaction::Crosshair,
        Cursor::Grab | Cursor::AllScroll => Interaction::Grab,
        Cursor::Grabbing => Interaction::Grabbing,
        Cursor::NotAllowed | Cursor::NoDrop => Interaction::NotAllowed,
        Cursor::ColResize | Cursor::EwResize | Cursor::EResize | Cursor::WResize => {
            Interaction::ResizingHorizontally
        }
        Cursor::RowResize | Cursor::NsResize | Cursor::NResize | Cursor::SResize => {
            Interaction::ResizingVertically
        }
        Cursor::ZoomIn => Interaction::ZoomIn,
        Cursor::ZoomOut => Interaction::ZoomOut,
        _ => Interaction::Idle,
    }
}

/// Logical (device-independent) size → physical device pixels. Servo lays out
/// CSS at `device_size / hidpi`, so we feed it a physical-sized buffer and a
/// matching hidpi factor — otherwise content is scaled twice on HiDPI displays.
fn physical_size(size: Size<u32>, scale: f32) -> PhysicalSize<u32> {
    PhysicalSize::new(
        (size.width as f32 * scale).ceil().max(1.0) as u32,
        (size.height as f32 * scale).ceil().max(1.0) as u32,
    )
}

/// Paint a webview and capture the pixel buffer into `ImageInfo`.
fn capture_frame(view: &mut ServoView, scale: f32) {
    let phys = physical_size(view.size, scale);
    let (w, h) = (phys.width, phys.height);
    if w == 0 || h == 0 {
        return;
    }

    view.webview.paint();

    let rect = DeviceIntRect::from_size(DeviceIntSize::new(w as i32, h as i32));

    if let Some(image_buf) = view.rendering_context.read_to_image(rect) {
        let pixels = image_buf.into_raw();
        view.last_frame = ImageInfo::new(pixels, PixelFormat::Rgba, w, h);
    } else {
        log::warn!(
            "iced_webview: servo read_to_image returned no data ({w}x{h}); keeping previous frame"
        );
    }

    view.needs_render = false;
}

impl Engine for Servo {
    fn handles_urls(&self) -> bool {
        true
    }

    fn update(&mut self) {
        self.instance.spin_event_loop();

        let mut stuck = Vec::new();
        for (id, view) in self.views.iter_mut() {
            // Drain delegate state
            let state = &view.delegate_state;
            let arrived = state.arrived.take();
            let load_status = state.load_status.as_ref();
            let last = std::iter::from_fn(|| load_status?.try_recv().ok()).last();
            if last.is_some_and(|last| last.status != WebDriverLoadStatus::NavigationStart) {
                state.loading.take();
            }
            let requested = state.requested.borrow().clone();
            if let Some((mut retry, page)) = state.retry.get().zip(requested) {
                let is_due = retry.sent.elapsed() >= RETRY_INTERVAL;
                let is_late = retry.sent > retry.since && retry.since.elapsed() >= RETRY_TIME;
                if is_due && is_late {
                    stuck.push((id, page, state.remote.get()));
                } else if is_due || arrived {
                    // Servo drops it again while a page is loading, this one included.
                    view.webview.load(page);
                }
                // A page can arrive again and again by changing its URL.
                if is_due {
                    retry.sent = Instant::now();
                    state.retry.set(Some(retry));
                }
            }
            if let Some(url) = state.url.take() {
                view.url = reported_url(&url);
            }
            view.cursor = cursor_to_interaction(state.cursor.get());
            if state.frame_ready.take() {
                view.needs_render = true;
            }
            let popup_is_done =
                state.popup.borrow().as_ref().is_some_and(|(_, clicked)| {
                    state.link.borrow().is_some() || !is_recent(*clicked)
                });
            // Not in a callback, where Servo still uses it.
            if popup_is_done {
                state.popup.take();
            }
        }
        for (id, page, remote) in stuck {
            self.reopen(id, page, remote);
        }
    }

    fn render(&mut self) {
        let scale = self.scale_factor;
        for view in self.views.values_mut() {
            if view.needs_render {
                capture_frame(view, scale);
            }
        }
    }

    fn request_render(&mut self, id: ViewId) {
        let scale = self.scale_factor;
        let Some(view) = self.views.get_mut(id) else {
            return;
        };
        if view.needs_render {
            capture_frame(view, scale);
        }
    }

    fn new_view(&mut self, size: Size<u32>, content: Option<PageType>) -> ViewId {
        let w = size.width.max(1);
        let h = size.height.max(1);
        let size = Size::new(w, h);

        // WebRender paints everything that shares a context into one frame.
        let phys = physical_size(size, self.scale_factor);
        let rendering_context = match SoftwareRenderingContext::new(phys) {
            Ok(context) => Rc::new(context),
            Err(e) => {
                log::error!("iced_webview: no rendering context for a new servo view: {e:?}");
                Rc::clone(&self.fallback_context)
            }
        };
        let url = content.as_ref().and_then(page_url);
        let (webview, delegate_state) =
            self.open(&rendering_context, url, self.remote_content.get());
        webview.resize(phys);

        let view = ServoView {
            webview,
            delegate_state,
            rendering_context,
            url: "about:blank".to_string(),
            cursor: Interaction::Idle,
            last_frame: ImageInfo::blank(phys.width, phys.height),
            needs_render: true,
            size,
            last_cursor: DevicePoint::new(phys.width as f32 / 2.0, phys.height as f32 / 2.0),
            pressed: Vec::new(),
        };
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
        let phys = physical_size(size, self.scale_factor);
        for view in self.views.values_mut() {
            view.size = size;
            view.webview.resize(phys);
            view.needs_render = true;
        }
    }

    fn set_scale_factor(&mut self, scale: f32) {
        if (self.scale_factor - scale).abs() < f32::EPSILON {
            return;
        }
        self.scale_factor = scale;
        for view in self.views.values_mut() {
            view.webview.set_hidpi_scale_factor(euclid::Scale::<
                f32,
                DeviceIndependentPixel,
                DevicePixel,
            >::new(scale));
            let phys = physical_size(view.size, scale);
            view.webview.resize(phys);
            view.needs_render = true;
        }
    }

    fn handle_keyboard_event(&mut self, id: ViewId, event: keyboard::Event) {
        let Some(view) = self.views.get_mut(id) else {
            return;
        };
        if let Some(event) = super::keys::convert(&event) {
            let enter = Key::Named(NamedKey::Enter);
            if event.state == KeyState::Down && !event.repeat && event.key == enter {
                view.delegate_state.clicked.set(Some(Instant::now()));
            }
            view.webview
                .notify_input_event(InputEvent::Keyboard(KeyboardEvent { event }));
        }
    }

    fn set_focus(&mut self, id: ViewId, focused: bool) {
        if let Some(view) = self.views.get(id) {
            view.webview.set_focused(focused);
        }
    }

    fn handle_mouse_event(&mut self, id: ViewId, point: Point, event: mouse::Event) {
        let scale = self.scale_factor;
        let Some(view) = self.views.get_mut(id) else {
            return;
        };
        // Servo ignores events outside the view, and would miss the end of a drag.
        let size = physical_size(view.size, scale);
        let device_point = DevicePoint::new(
            (point.x * scale).clamp(0.0, (size.width - 1) as f32),
            (point.y * scale).clamp(0.0, (size.height - 1) as f32),
        );
        view.last_cursor = device_point;

        match event {
            mouse::Event::ButtonPressed(button) => {
                view.pressed.push(button);
                if let Some(servo_btn) = iced_button_to_servo(button) {
                    view.webview.notify_input_event(InputEvent::MouseButton(
                        MouseButtonEvent::new(
                            MouseButtonAction::Down,
                            servo_btn,
                            WebViewPoint::Device(device_point),
                        ),
                    ));
                }
            }
            mouse::Event::ButtonReleased(button) => {
                // Something above the view can have taken the press.
                if view.pressed.contains(&button) {
                    view.pressed.retain(|&pressed| pressed != button);
                    view.delegate_state.clicked.set(Some(Instant::now()));
                }
                if let Some(servo_btn) = iced_button_to_servo(button) {
                    view.webview.notify_input_event(InputEvent::MouseButton(
                        MouseButtonEvent::new(
                            MouseButtonAction::Up,
                            servo_btn,
                            WebViewPoint::Device(device_point),
                        ),
                    ));
                }
            }
            mouse::Event::CursorMoved { .. } => {
                view.webview
                    .notify_input_event(InputEvent::MouseMove(MouseMoveEvent {
                        point: WebViewPoint::Device(device_point),
                        is_compatibility_event_for_touch: false,
                    }));
            }
            mouse::Event::CursorLeft => {
                view.webview
                    .notify_input_event(InputEvent::MouseLeftViewport(
                        MouseLeftViewportEvent::default(),
                    ));
            }
            mouse::Event::WheelScrolled { delta } => {
                let _ = view;
                self.scroll(id, delta);
            }
            _ => {}
        }
    }

    fn scroll(&mut self, id: ViewId, delta: mouse::ScrollDelta) {
        let scale = self.scale_factor;
        let Some(view) = self.views.get_mut(id) else {
            return;
        };
        view.webview
            .notify_input_event(InputEvent::Wheel(WheelEvent {
                delta: wheel_delta(delta, scale),
                point: WebViewPoint::Device(view.last_cursor),
            }));
    }

    fn goto(&mut self, id: ViewId, page_type: PageType) {
        if let Some(url) = page_url(&page_type) {
            self.load(id, url);
        }
    }

    fn refresh(&mut self, id: ViewId) {
        let Some(view) = self.views.get(id) else {
            return;
        };
        let state = &view.delegate_state;
        if self.remote_content.get() && state.remote.get() {
            state.forget_click();
            // The page asked for last is still to be requested.
            if state.retry.get().is_none() {
                view.webview.reload();
            }
        } else if let Some(url) = state.awaited().or_else(|| view.webview.url()) {
            // Servo asks whether a reload may navigate, as it does for the page's own navigations.
            self.load(id, url);
        }
    }

    fn set_remote_content(&mut self, enabled: bool) -> bool {
        self.remote_content.set(enabled);
        if !enabled {
            self.no_view_remote.set(false);
            for view in self.views.values() {
                view.delegate_state.remote.set(false);
                // Given while a script could navigate without a click.
                view.delegate_state.approved.take();
            }
        }
        true
    }

    fn go_forward(&mut self, id: ViewId) {
        self.traverse(id, true);
    }

    fn go_back(&mut self, id: ViewId) {
        self.traverse(id, false);
    }

    fn get_url(&self, id: ViewId) -> String {
        self.views
            .get(id)
            .map_or_else(|| "about:blank".to_string(), |view| view.url.clone())
    }

    fn get_title(&self, id: ViewId) -> String {
        self.views
            .get(id)
            .and_then(|view| view.webview.page_title())
            .unwrap_or_default()
    }

    fn take_anchor_click(&mut self, id: ViewId) -> Option<String> {
        let link = self.views.get(id)?.delegate_state.link.take();
        link.map(Into::into)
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
}

fn iced_button_to_servo(button: mouse::Button) -> Option<ServoMouseButton> {
    match button {
        mouse::Button::Left => Some(ServoMouseButton::Primary),
        mouse::Button::Right => Some(ServoMouseButton::Secondary),
        mouse::Button::Middle => Some(ServoMouseButton::Auxiliary),
        mouse::Button::Back => Some(ServoMouseButton::Back),
        mouse::Button::Forward => Some(ServoMouseButton::Forward),
        mouse::Button::Other(n) => Some(ServoMouseButton::Other(n)),
    }
}

/// Servo takes physical pixels. A line is 76 pixels, as in its own example.
fn wheel_delta(delta: mouse::ScrollDelta, scale: f32) -> WheelDelta {
    let (x, y) = match delta {
        mouse::ScrollDelta::Lines { x, y } => (x * 76.0, y * 76.0),
        mouse::ScrollDelta::Pixels { x, y } => (x, y),
    };
    WheelDelta {
        x: f64::from(x * scale),
        y: f64::from(y * scale),
        z: 0.0,
        mode: WheelMode::DeltaPixel,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_page() {
        let same =
            |a: &str, b: &str| is_same_page(&Url::parse(a).unwrap(), &Url::parse(b).unwrap());
        assert!(same("http://a.example/x?q#1", "https://a.example/x?q"));
        for other in [
            "http://b.example/x?q",
            "http://a.example/x",
            "http://a.example:81/x?q",
        ] {
            assert!(!same("http://a.example/x?q", other), "{other}");
        }
        // Without port 443 once it's https.
        assert!(same("http://a.example:443/x", "https://a.example/x"));
        assert!(same("http://a.example:81/x", "https://a.example:81/x"));
        assert!(!same("http://a.example:81/x", "https://a.example/x"));
        assert!(same(
            "http://me:pw@a.example/x",
            "https://me:pw@a.example/x"
        ));
        assert!(!same("http://me:pw@a.example/x", "http://a.example/x"));
        assert!(!same("data:a.example/x+xml,y", "http://a.example/x+xml,y"));
    }

    #[test]
    fn wheel() {
        let delta = |delta, scale| {
            let WheelDelta { x, y, mode, .. } = wheel_delta(delta, scale);
            assert_eq!(mode, WheelMode::DeltaPixel);
            (x, y)
        };
        let lines = mouse::ScrollDelta::Lines { x: 1.0, y: -2.0 };
        assert_eq!(delta(lines, 1.0), (76.0, -152.0));
        assert_eq!(delta(lines, 2.0), (152.0, -304.0));
        let pixels = mouse::ScrollDelta::Pixels { x: 3.0, y: -5.0 };
        assert_eq!(delta(pixels, 2.0), (6.0, -10.0));
    }

    #[test]
    fn blocked_schemes() {
        for remote in [true, false] {
            for local in [true, false] {
                assert_eq!(is_blocked("http", remote, local), !remote);
                assert_eq!(is_blocked("https", remote, local), !remote);
                assert_eq!(is_blocked("file", remote, local), !local);
                assert!(!is_blocked("data", remote, local));
                assert!(!is_blocked("blob", remote, local));
            }
        }
    }

    #[test]
    fn urls() {
        let html = page_url(&PageType::Html("<p>50% #1 ü".into())).unwrap();
        assert_eq!(html.fragment(), None);
        assert_eq!(reported_url(&html), "about:blank");
        for url in ["about:blank", " About:Blank"] {
            let blank = page_url(&PageType::Url(url.into())).unwrap();
            assert_eq!(blank.scheme(), "data", "{url}");
            assert_eq!(reported_url(&blank), "about:blank");
        }
        let url = "https://a.example/b?c#d";
        let page = page_url(&PageType::Url(url.into())).unwrap();
        assert_eq!(reported_url(&page), url);
    }
}
