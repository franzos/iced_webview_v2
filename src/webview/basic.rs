use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::AtomicU32;
use std::sync::Arc;

use iced::keyboard;
use iced::mouse;
#[cfg(feature = "litehtml")]
use iced::{time, Subscription};
use iced::{Element, Point, Size, Task};
use url::Url;

use crate::webview::common;
use crate::webview::widget::{self, ViewEvent};
use crate::{engines, PageType, ViewId};

#[allow(missing_docs)]
#[derive(Clone, PartialEq)]
/// Handles Actions for Basic webview
pub enum Action {
    /// Changes view to the desired view index
    ChangeView(u32),
    /// Closes current window & makes last used view the current one
    CloseCurrentView,
    /// Closes specific view index
    CloseView(u32),
    /// Creates a new view and makes its index view + 1
    CreateView(PageType),
    GoBackward,
    GoForward,
    GoToUrl(Url),
    Refresh,
    SendKeyboardEvent(keyboard::Event),
    SendMouseEvent(mouse::Event, Point),
    /// Allows users to control when the browser engine proccesses interactions in subscriptions
    Update,
    Resize(Size<u32>),
    /// Copy the current text selection to clipboard
    CopySelection,
    /// Internal: carries the result of a URL fetch for engines without native URL support.
    /// On success returns `(html, css_cache)`. The String is the URL after redirects, or the
    /// requested one on error. The u64 is the navigation epoch, stale results are discarded.
    #[doc(hidden)]
    FetchComplete(
        ViewId,
        String,
        Result<(String, HashMap<String, String>), String>,
        u64,
    ),
    /// Internal: carries the result of an image fetch.
    /// The bool is `redraw_on_ready` — when true, the image doesn't affect
    /// layout so `doc.render()` can be skipped (redraw only).
    /// The u64 is the navigation epoch — stale results are discarded.
    #[doc(hidden)]
    ImageFetchComplete(ViewId, String, Result<Vec<u8>, String>, bool, u64),
    /// Internal: carries the window scale factor queried from iced.
    #[doc(hidden)]
    SetScaleFactor(f32),
}

impl fmt::Debug for Action {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut print = |name, fields: &[&dyn fmt::Debug]| common::debug_action(f, name, fields);
        match self {
            Self::ChangeView(index) => print("ChangeView", &[index]),
            Self::CloseCurrentView => print("CloseCurrentView", &[]),
            Self::CloseView(index) => print("CloseView", &[index]),
            Self::CreateView(page) => print("CreateView", &[page]),
            Self::GoBackward => print("GoBackward", &[]),
            Self::GoForward => print("GoForward", &[]),
            Self::GoToUrl(url) => {
                let url = common::without_credentials(url.to_string());
                print("GoToUrl", &[&url])
            }
            Self::Refresh => print("Refresh", &[]),
            Self::SendKeyboardEvent(event) => {
                print("SendKeyboardEvent", &[&common::key_event_kind(event)])
            }
            Self::SendMouseEvent(event, point) => print("SendMouseEvent", &[event, point]),
            Self::Update => print("Update", &[]),
            Self::Resize(size) => print("Resize", &[size]),
            Self::CopySelection => print("CopySelection", &[]),
            Self::ImageFetchComplete(id, url, result, redraw_on_ready, epoch) => {
                let url = common::without_credentials(url.clone());
                let size = result.as_ref().map(Vec::len);
                let fields: [&dyn fmt::Debug; 5] = [id, &url, &size, redraw_on_ready, epoch];
                print("ImageFetchComplete", &fields)
            }
            Self::FetchComplete(id, url, result, epoch) => {
                let url = common::without_credentials(url.clone());
                let size = result.as_ref().map(|(html, _)| html.len());
                print("FetchComplete", &[id, &url, &size, epoch])
            }
            Self::SetScaleFactor(scale) => print("SetScaleFactor", &[scale]),
        }
    }
}

/// The Basic WebView widget that creates and shows webview(s).
///
/// **Important:** Use `subscription()` with litehtml and Servo. With Blitz and CEF, send
/// [`Action::Update`] from a timer. Without updates, litehtml loads no remote images, and the other
/// engines can stay blank.
///
/// ```rust,ignore
/// fn subscription(&self) -> iced::Subscription<Message> {
///     self.webview.subscription().map(Message::WebView)
/// }
/// ```
pub struct WebView<Engine, Message>
where
    Engine: engines::Engine,
{
    pub(super) engine: Engine,
    view_size: Size<u32>,
    scale_factor: f32,
    current_view_index: Option<usize>, // the index corresponding to the view_ids list of ViewIds
    view_ids: Vec<ViewId>, // allow users to index by simple id like 0 or 1 instead of a true id
    on_close_view: Option<Message>,
    on_create_view: Option<Message>,
    on_url_change: Option<Box<dyn Fn(String) -> Message>>,
    url: String,
    on_title_change: Option<Box<dyn Fn(String) -> Message>>,
    title: String,
    on_copy: Option<Box<dyn Fn(String) -> Message>>,
    action_mapper: Option<common::Mapper<Action, Message>>,
    max_page_size: usize,
    pub(super) loads: common::Loads,
    /// Window scale factor observed by the shader pipeline (f32 bits; `0` = unset).
    pub(super) scale_observer: Arc<AtomicU32>,
}

impl<Engine: engines::Engine + Default, Message: Send + Clone + 'static> WebView<Engine, Message> {
    fn get_current_view_id(&self) -> Option<ViewId> {
        self.current_view_index
            .and_then(|idx| self.view_ids.get(idx))
            .copied()
    }

    fn index_as_view_id(&self, index: u32) -> Option<usize> {
        self.view_ids.get(index as usize).copied()
    }
}

impl<Engine: engines::Engine + Default, Message: Send + Clone + 'static> Default
    for WebView<Engine, Message>
{
    fn default() -> Self {
        Self::with_engine(Engine::default())
    }
}

impl<Engine: engines::Engine, Message: Send + Clone + 'static> WebView<Engine, Message> {
    /// Create a webview widget from a pre-built engine instance, e.g. one
    /// constructed fallibly via the engine's `try_new()`.
    pub fn with_engine(engine: Engine) -> Self {
        WebView {
            engine,
            view_size: Size {
                width: 1920,
                height: 1080,
            },
            scale_factor: 1.0,
            current_view_index: None,
            view_ids: Vec::new(),
            on_close_view: None,
            on_create_view: None,
            on_url_change: None,
            url: String::new(),
            on_title_change: None,
            title: String::new(),
            on_copy: None,
            action_mapper: None,
            max_page_size: common::MAX_PAGE_SIZE,
            loads: common::Loads::new(),
            scale_observer: Arc::new(AtomicU32::new(0)),
        }
    }
}

impl<Engine: engines::Engine + Default, Message: Send + Clone + 'static> WebView<Engine, Message> {
    /// Create new basic WebView widget
    pub fn new() -> Self {
        Self::default()
    }

    /// Override the display scale factor for HiDPI rendering.
    /// The engine renders at `logical_size * scale_factor` pixels. The library
    /// auto-detects the window scale factor, so calling this is only needed to
    /// force a specific value.
    pub fn set_scale_factor(&mut self, scale: f32) {
        if (self.scale_factor - scale).abs() <= f32::EPSILON {
            return;
        }
        self.scale_factor = scale;
        self.engine.set_scale_factor(scale);
        if let Some(view_id) = self.get_current_view_id() {
            self.engine.request_render(view_id);
        }
    }

    /// Turn loading of remote images, stylesheets and other resources on or off, for all views.
    /// It's on by default. `data:` images always show.
    ///
    /// Returns whether the engine enforces it. Only litehtml does. Blitz, Servo and CEF return
    /// `false` and load remote content either way.
    ///
    /// Turning it off stops new requests at once. Requests already running aren't cancelled:
    /// their images still show unless the page is refreshed, and a page that is being fetched
    /// may still get its stylesheets. Images that have loaded stay until [`Action::Refresh`].
    ///
    /// Turning it on applies to pages that start loading afterwards. Use [`Action::Refresh`] to
    /// apply it to the current page.
    ///
    /// The page itself is always fetched, redirects included, and so are links the user follows.
    pub fn set_remote_content(&mut self, enabled: bool) -> bool {
        if !enabled {
            common::block_remote(&mut self.loads);
        }
        self.engine.set_remote_content(enabled)
    }

    /// Set the largest page to load from a URL, in bytes. The default is 2 MB, a larger page shows an
    /// error.
    ///
    /// It applies to pages requested afterwards with litehtml and Blitz. Servo and CEF have no limit.
    /// Layout blocks the app, for longer the larger a page is, so raise it only for pages you trust.
    pub fn set_max_page_size(&mut self, bytes: usize) {
        self.max_page_size = bytes;
    }

    fn query_scale_factor(&self) -> Task<Message> {
        common::query_scale_factor(&self.action_mapper, Action::SetScaleFactor)
    }

    /// subscribe to create view events
    pub fn on_create_view(mut self, on_create_view: Message) -> Self {
        self.on_create_view = Some(on_create_view);
        self
    }

    /// subscribe to close view events
    pub fn on_close_view(mut self, on_close_view: Message) -> Self {
        self.on_close_view = Some(on_close_view);
        self
    }

    /// subscribe to url change events
    pub fn on_url_change(mut self, on_url_change: impl Fn(String) -> Message + 'static) -> Self {
        self.on_url_change = Some(Box::new(on_url_change));
        self
    }

    /// subscribe to title change events
    pub fn on_title_change(
        mut self,
        on_title_change: impl Fn(String) -> Message + 'static,
    ) -> Self {
        self.on_title_change = Some(Box::new(on_title_change));
        self
    }

    /// Subscribe to copy events (text selection copied via Ctrl+C / Cmd+C)
    pub fn on_copy(mut self, on_copy: impl Fn(String) -> Message + 'static) -> Self {
        self.on_copy = Some(Box::new(on_copy));
        self
    }

    /// Provide a mapper from [`Action`] to `Message` so the webview can spawn
    /// async tasks that route back through the iced update loop. **Required**
    /// for litehtml and blitz engines — without it, URL navigation and image
    /// loading will not work.
    ///
    /// A clicked link arrives here as [`Action::GoToUrl`]. Pass it to `update`
    /// to follow it.
    pub fn on_action(mut self, mapper: impl Fn(Action) -> Message + Send + Sync + 'static) -> Self {
        self.action_mapper = Some(Arc::new(mapper));
        self
    }

    /// Set the initial viewport size used before the first resize event.
    /// Defaults to 1920x1080.
    pub fn with_initial_size(mut self, size: Size<u32>) -> Self {
        self.view_size = size;
        self
    }

    /// Passes update to webview
    pub fn update(&mut self, action: Action) -> Task<Message> {
        // Poll only on ticks and navigation actions, not per-event actions
        // like SendMouseEvent (get_url/get_title can be FFI calls).
        let report = matches!(
            action,
            Action::Update
                | Action::ChangeView(_)
                | Action::GoToUrl(_)
                | Action::GoBackward
                | Action::GoForward
                | Action::Refresh
                | Action::FetchComplete(..)
        );
        let mut tasks = vec![self.apply(action)];
        if report {
            self.report_changes(&mut tasks);
        }
        Task::batch(tasks)
    }

    /// Store the current view's URL and title, and tell the app if they changed.
    fn report_changes(&mut self, tasks: &mut Vec<Task<Message>>) {
        let Some(view_id) = self.get_current_view_id() else {
            return;
        };
        // CEF keeps an HTML page in its URL, so reading it copies the page.
        if self.on_url_change.is_some() || !self.engine.handles_urls() {
            let url = common::without_credentials(self.engine.get_url(view_id));
            if self.url != url {
                self.url = url;
                if let Some(on_url_change) = &self.on_url_change {
                    tasks.push(Task::done(on_url_change(self.url.clone())));
                }
            }
        }
        let title = self.engine.get_title(view_id);
        if self.title != title {
            self.title = title;
            if let Some(on_title_change) = &self.on_title_change {
                tasks.push(Task::done(on_title_change(self.title.clone())));
            }
        }
    }

    /// Hand the selected text of a view to the app.
    fn copy_selection(&self, view_id: ViewId) -> Task<Message> {
        match (&self.on_copy, self.engine.get_selected_text(view_id)) {
            (Some(on_copy), Some(text)) => Task::done(on_copy(text)),
            _ => Task::none(),
        }
    }

    /// Go where a clicked link leads, through the app if it set a mapper.
    fn follow_link(&mut self, view_id: ViewId) -> Task<Message> {
        let Some(url) = common::take_link(&mut self.engine, view_id) else {
            return Task::none();
        };
        match &self.action_mapper {
            Some(mapper) => Task::done(mapper(Action::GoToUrl(url))),
            None => self.update(Action::GoToUrl(url)),
        }
    }

    /// Show the images that arrived and fetch the ones found during layout.
    fn update_images(&mut self) -> Task<Message> {
        common::flush_images(&mut self.engine, &mut self.loads, self.view_size);

        #[cfg(any(feature = "litehtml", feature = "blitz"))]
        return common::dispatch_images(
            &mut self.engine,
            &mut self.loads,
            &self.action_mapper,
            Action::ImageFetchComplete,
        );
        #[cfg(not(any(feature = "litehtml", feature = "blitz")))]
        Task::none()
    }

    fn apply(&mut self, action: Action) -> Task<Message> {
        let mut tasks = Vec::new();

        match action {
            Action::ChangeView(index) => {
                if let Some(view_id) = self.index_as_view_id(index) {
                    self.current_view_index = Some(index as usize);
                    self.engine.request_render(view_id);
                    tasks.push(self.query_scale_factor());
                } else {
                    log::error!(
                        "iced_webview: ChangeView index {} is invalid or already closed",
                        index
                    );
                }
            }
            Action::CloseCurrentView => {
                if let Some(idx) = self.current_view_index {
                    if let Some(view_id) = self.get_current_view_id() {
                        self.engine.remove_view(view_id);
                        self.loads.remove(&view_id);
                        self.view_ids.remove(idx);
                        self.current_view_index = None;
                        if let Some(on_view_close) = &self.on_close_view {
                            tasks.push(Task::done(on_view_close.clone()));
                        }
                    } else {
                        log::error!(
                            "iced_webview: CloseCurrentView failed — view index {} is stale",
                            idx
                        );
                        self.current_view_index = None;
                    }
                }
            }
            Action::CloseView(index) => {
                if let Some(view_id) = self.index_as_view_id(index) {
                    self.engine.remove_view(view_id);
                    self.loads.remove(&view_id);
                    self.view_ids.remove(index as usize);

                    // Adjust current_view_index after removal
                    if let Some(current) = self.current_view_index {
                        if current == index as usize {
                            self.current_view_index = None;
                        } else if current > index as usize {
                            self.current_view_index = Some(current - 1);
                        }
                    }

                    if let Some(on_view_close) = &self.on_close_view {
                        tasks.push(Task::done(on_view_close.clone()))
                    }
                } else {
                    log::error!(
                        "iced_webview: CloseView index {} is invalid or already closed",
                        index
                    );
                }
            }
            Action::CreateView(page_type) => {
                let (id, task) = common::create_view(
                    &mut self.engine,
                    &mut self.loads,
                    self.view_size,
                    page_type,
                    self.max_page_size,
                    &self.action_mapper,
                    Action::FetchComplete,
                );
                tasks.push(task);
                self.view_ids.push(id);

                if let Some(on_view_create) = &self.on_create_view {
                    tasks.push(Task::done(on_view_create.clone()))
                }
                tasks.push(self.query_scale_factor());
            }
            Action::GoBackward => {
                if let Some(view_id) = self.get_current_view_id() {
                    self.engine.go_back(view_id);
                }
            }
            Action::GoForward => {
                if let Some(view_id) = self.get_current_view_id() {
                    self.engine.go_forward(view_id);
                }
            }
            Action::GoToUrl(url) => {
                if let Some(view_id) = self.get_current_view_id() {
                    tasks.push(common::navigate(
                        &mut self.engine,
                        &mut self.loads,
                        view_id,
                        url.into(),
                        self.max_page_size,
                        &self.action_mapper,
                        Action::FetchComplete,
                    ));
                }
            }
            Action::Refresh => {
                if let Some(view_id) = self.get_current_view_id() {
                    tasks.push(common::refresh(
                        &mut self.engine,
                        &mut self.loads,
                        view_id,
                        self.max_page_size,
                        &self.action_mapper,
                        Action::FetchComplete,
                    ));
                }
            }
            Action::SendKeyboardEvent(event) => {
                if let Some(view_id) = self.get_current_view_id() {
                    let copy = common::is_copy(&event);
                    self.engine.handle_keyboard_event(view_id, event);
                    if copy {
                        tasks.push(self.copy_selection(view_id));
                    }
                    tasks.push(self.follow_link(view_id));
                }
            }
            Action::SendMouseEvent(event, point) => {
                if let Some(view_id) = self.get_current_view_id() {
                    self.engine.handle_mouse_event(view_id, point, event);
                    tasks.push(self.follow_link(view_id));
                }

                // Don't request_render here — the periodic Update tick handles
                // it. Re-rendering inline on every mouse event (especially
                // scroll) creates a new image Handle each time, causing GPU
                // texture churn and visible gray flashes.
                return Task::batch(tasks);
            }
            Action::Update => {
                self.engine.update();

                if let Some(view_id) = self.get_current_view_id() {
                    self.engine.request_render(view_id);
                }

                tasks.push(self.update_images());
                return Task::batch(tasks);
            }
            Action::Resize(size) => {
                if self.view_size != size {
                    self.view_size = size;
                    self.engine.resize(size);
                    tasks.push(self.query_scale_factor());
                } else {
                    // No-op resize: skip request_render to avoid texture churn.
                    return Task::batch(tasks);
                }
            }
            Action::CopySelection => {
                return self
                    .get_current_view_id()
                    .map_or_else(Task::none, |view_id| self.copy_selection(view_id));
            }
            Action::FetchComplete(view_id, url, result, epoch) => {
                if !common::commit(
                    &mut self.engine,
                    &mut self.loads,
                    view_id,
                    url,
                    result,
                    epoch,
                ) {
                    return Task::batch(tasks);
                }
            }
            Action::ImageFetchComplete(view_id, src, result, redraw_on_ready, epoch) => {
                common::stage_image(
                    &mut self.engine,
                    &mut self.loads,
                    view_id,
                    &src,
                    result,
                    redraw_on_ready,
                    epoch,
                );
                // Don't call request_render here: the next `Update` shows staged images.
                return Task::batch(tasks);
            }
            Action::SetScaleFactor(f) => {
                self.set_scale_factor(common::detected_scale(&self.scale_observer, f));
            }
        };

        if let Some(view_id) = self.get_current_view_id() {
            self.engine.request_render(view_id);
        }

        Task::batch(tasks)
    }

    /// Returns webview widget for the current view
    pub fn view<'a, T: 'a>(&'a self) -> Element<'a, Action, T> {
        let id = match self.get_current_view_id() {
            Some(id) => id,
            None => return iced::widget::Column::new().into(),
        };
        widget::view(
            &self.engine,
            id,
            self.view_size,
            self.scale_factor,
            &self.scale_observer,
            move |event| match event {
                ViewEvent::Resize(size) => Action::Resize(size),
                ViewEvent::Scale(scale) => Action::SetScaleFactor(scale),
                ViewEvent::Keyboard(event) => Action::SendKeyboardEvent(event),
                ViewEvent::Mouse(event, point) => Action::SendMouseEvent(event, point),
            },
        )
    }

    /// Get the current view's image info for direct rendering
    pub fn current_image(&self) -> Option<&crate::ImageInfo> {
        self.get_current_view_id()
            .map(|id| self.engine.get_view(id))
    }

    /// Get the current view's URL
    pub fn current_url(&self) -> &str {
        &self.url
    }

    /// Get the current view's title
    pub fn current_title(&self) -> &str {
        &self.title
    }
}

#[cfg(feature = "servo")]
impl<Message: Send + Clone + 'static> WebView<crate::engines::servo::Servo, Message> {
    /// Event-driven subscription for the Servo engine — yields
    /// [`Action::Update`] whenever Servo wakes the embedder, with a 500ms
    /// fallback tick. Use this in place of a hardcoded `time::every(...)`
    /// timer when running with the `servo` feature.
    pub fn subscription(&self) -> iced::Subscription<Action> {
        self.engine.subscription()
    }
}

#[cfg(feature = "litehtml")]
impl<Message: Send + Clone + 'static> WebView<crate::engines::litehtml::Litehtml, Message> {
    /// Yields [`Action::Update`] while the current view has something to render or images to
    /// load, and nothing once it's settled. Use it instead of a timer. A view in the background
    /// catches up when it's shown.
    pub fn subscription(&self) -> Subscription<Action> {
        self.get_current_view_id()
            .and_then(|id| self.engine.tick(id))
            .map_or_else(Subscription::none, |rate| {
                time::every(rate).map(|_| Action::Update)
            })
    }
}
