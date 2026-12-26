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
pub enum Action {
    CloseView(ViewId),
    CreateView(PageType),
    GoBackward(ViewId),
    GoForward(ViewId),
    GoToUrl(ViewId, Url),
    Refresh(ViewId),
    SendKeyboardEvent(ViewId, keyboard::Event),
    SendMouseEvent(ViewId, mouse::Event, Point),
    /// Lets the engine work and draws a view if it changed
    Update(ViewId),
    /// Lets the engine work and draws all views that changed. `subscription()` sends it.
    UpdateAll,
    Resize(Size<u32>),
    /// Copy the current text selection to clipboard
    CopySelection(ViewId),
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
    /// The bool is `redraw_on_ready`, the u64 is the navigation epoch.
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
            Self::CloseView(id) => print("CloseView", &[id]),
            Self::CreateView(page) => print("CreateView", &[page]),
            Self::GoBackward(id) => print("GoBackward", &[id]),
            Self::GoForward(id) => print("GoForward", &[id]),
            Self::GoToUrl(id, url) => {
                let url = common::without_credentials(url.to_string());
                print("GoToUrl", &[id, &url])
            }
            Self::Refresh(id) => print("Refresh", &[id]),
            Self::SendKeyboardEvent(id, event) => {
                print("SendKeyboardEvent", &[id, &common::key_event_kind(event)])
            }
            Self::SendMouseEvent(id, event, point) => print("SendMouseEvent", &[id, event, point]),
            Self::Update(id) => print("Update", &[id]),
            Self::UpdateAll => print("UpdateAll", &[]),
            Self::Resize(size) => print("Resize", &[size]),
            Self::CopySelection(id) => print("CopySelection", &[id]),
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

/// The Advanced WebView widget that creates and shows webview(s).
///
/// **Important:** Use `subscription()` with litehtml. With the other engines, send
/// [`Action::UpdateAll`] from a timer. Without updates, litehtml loads no remote images and doesn't
/// redraw after a resize, and the other engines can stay blank.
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
    on_close_view: Option<Box<dyn Fn(ViewId) -> Message>>,
    on_create_view: Option<Box<dyn Fn(ViewId) -> Message>>,
    on_url_change: Option<Box<dyn Fn(ViewId, String) -> Message>>,
    urls: HashMap<ViewId, String>,
    on_title_change: Option<Box<dyn Fn(ViewId, String) -> Message>>,
    titles: HashMap<ViewId, String>,
    on_copy: Option<Box<dyn Fn(String) -> Message>>,
    action_mapper: Option<common::Mapper<Action, Message>>,
    max_page_size: usize,
    pub(super) loads: common::Loads,
    /// Window scale factor observed by the shader pipeline (f32 bits; `0` = unset).
    pub(super) scale_observer: Arc<AtomicU32>,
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
            view_size: Size::new(1920, 1080),
            scale_factor: 1.0,
            on_close_view: None,
            on_create_view: None,
            on_url_change: None,
            urls: HashMap::new(),
            on_title_change: None,
            titles: HashMap::new(),
            on_copy: None,
            action_mapper: None,
            max_page_size: common::MAX_PAGE_SIZE,
            loads: common::Loads::new(),
            scale_observer: Arc::new(AtomicU32::new(0)),
        }
    }
}

impl<Engine: engines::Engine + Default, Message: Send + Clone + 'static> WebView<Engine, Message> {
    /// Create new Advanced Webview widget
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
        self.engine.render();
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

    /// Subscribe to create view events
    pub fn on_create_view(mut self, on_create_view: impl Fn(usize) -> Message + 'static) -> Self {
        self.on_create_view = Some(Box::new(on_create_view));
        self
    }

    /// Subscribe to close view events
    pub fn on_close_view(mut self, on_close_view: impl Fn(usize) -> Message + 'static) -> Self {
        self.on_close_view = Some(Box::new(on_close_view));
        self
    }

    /// Subscribe to url change events
    pub fn on_url_change(
        mut self,
        on_url_change: impl Fn(ViewId, String) -> Message + 'static,
    ) -> Self {
        self.on_url_change = Some(Box::new(on_url_change));
        self
    }

    /// Subscribe to title change events
    pub fn on_title_change(
        mut self,
        on_title_change: impl Fn(ViewId, String) -> Message + 'static,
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
            Action::Update(_)
                | Action::UpdateAll
                | Action::CreateView(_)
                | Action::GoToUrl(..)
                | Action::GoBackward(_)
                | Action::GoForward(_)
                | Action::Refresh(_)
                | Action::FetchComplete(..)
        );
        let mut tasks = vec![self.apply(action)];
        if report {
            self.report_changes(&mut tasks);
        }
        Task::batch(tasks)
    }

    /// Store the URL and title of every view, and tell the app which ones changed.
    fn report_changes(&mut self, tasks: &mut Vec<Task<Message>>) {
        // CEF keeps an HTML page in its URL, so reading it copies the page.
        if self.on_url_change.is_some() || !self.engine.handles_urls() {
            for (&id, url) in &mut self.urls {
                let engine_url = common::without_credentials(self.engine.get_url(id));
                if *url != engine_url {
                    *url = engine_url;
                    if let Some(on_url_change) = &self.on_url_change {
                        tasks.push(Task::done(on_url_change(id, url.clone())));
                    }
                }
            }
        }
        for (&id, title) in &mut self.titles {
            let engine_title = self.engine.get_title(id);
            if *title != engine_title {
                *title = engine_title;
                if let Some(on_title_change) = &self.on_title_change {
                    tasks.push(Task::done(on_title_change(id, title.clone())));
                }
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
            Some(mapper) => Task::done(mapper(Action::GoToUrl(view_id, url))),
            None => self.update(Action::GoToUrl(view_id, url)),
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
            Action::CloseView(id) => {
                self.engine.remove_view(id);
                self.loads.remove(&id);
                self.urls.remove(&id);
                self.titles.remove(&id);

                if let Some(on_view_close) = &self.on_close_view {
                    tasks.push(Task::done((on_view_close)(id)))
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
                self.urls.insert(id, String::new());
                self.titles.insert(id, String::new());

                if let Some(on_view_create) = &self.on_create_view {
                    tasks.push(Task::done((on_view_create)(id)))
                }
                tasks.push(self.query_scale_factor());
            }
            Action::GoBackward(id) => {
                self.engine.go_back(id);
                self.engine.request_render(id);
            }
            Action::GoForward(id) => {
                self.engine.go_forward(id);
                self.engine.request_render(id);
            }
            Action::GoToUrl(id, url) => {
                tasks.push(common::navigate(
                    &mut self.engine,
                    &mut self.loads,
                    id,
                    url.into(),
                    self.max_page_size,
                    &self.action_mapper,
                    Action::FetchComplete,
                ));
                self.engine.request_render(id);
            }
            Action::Refresh(id) => {
                tasks.push(common::refresh(
                    &mut self.engine,
                    &mut self.loads,
                    id,
                    self.max_page_size,
                    &self.action_mapper,
                    Action::FetchComplete,
                ));
                self.engine.request_render(id);
            }
            Action::SendKeyboardEvent(id, event) => {
                let copy = common::is_copy(&event);
                self.engine.handle_keyboard_event(id, event);
                if copy {
                    tasks.push(self.copy_selection(id));
                }
                tasks.push(self.follow_link(id));
                self.engine.request_render(id);
            }
            Action::SendMouseEvent(id, event, point) => {
                self.engine.handle_mouse_event(id, point, event);
                tasks.push(self.follow_link(id));
                return Task::batch(tasks);
            }
            Action::Update(id) => {
                self.engine.update();

                self.engine.request_render(id);
                tasks.push(self.update_images());
                return Task::batch(tasks);
            }
            Action::UpdateAll => {
                self.engine.update();

                self.engine.render();
                tasks.push(self.update_images());
                return Task::batch(tasks);
            }
            Action::Resize(size) => {
                if self.view_size != size {
                    self.view_size = size;
                    self.engine.resize(size);
                    tasks.push(self.query_scale_factor());
                }
                // Always skip the per-action render below; the Update/UpdateAll
                // tick handles it. Avoids texture churn on no-op resizes; real
                // resizes are picked up on the next tick.
                return Task::batch(tasks);
            }
            Action::CopySelection(id) => {
                return self.copy_selection(id);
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
                self.engine.request_render(view_id);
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
                return Task::batch(tasks);
            }
            Action::SetScaleFactor(f) => {
                self.set_scale_factor(common::detected_scale(&self.scale_observer, f));
            }
        };

        Task::batch(tasks)
    }

    /// Get the URL for a specific view
    pub fn url_for(&self, id: ViewId) -> Option<&str> {
        self.urls.get(&id).map(|s| s.as_str())
    }

    /// Get the title for a specific view
    pub fn title_for(&self, id: ViewId) -> Option<&str> {
        self.titles.get(&id).map(|s| s.as_str())
    }

    /// Like a normal `view()` method in iced, but takes an id of the desired view
    pub fn view<'a, T: 'a>(&'a self, id: usize) -> Element<'a, Action, T> {
        widget::view(
            &self.engine,
            id,
            self.view_size,
            self.scale_factor,
            &self.scale_observer,
            move |event| match event {
                ViewEvent::Resize(size) => Action::Resize(size),
                ViewEvent::Scale(scale) => Action::SetScaleFactor(scale),
                ViewEvent::Keyboard(event) => Action::SendKeyboardEvent(id, event),
                ViewEvent::Mouse(event, point) => Action::SendMouseEvent(id, event, point),
            },
        )
    }
}

#[cfg(feature = "litehtml")]
impl<Message: Send + Clone + 'static> WebView<crate::engines::litehtml::Litehtml, Message> {
    /// Yields [`Action::UpdateAll`] while a view has something to render or images to load, and
    /// nothing once all are settled. Use it instead of a timer.
    pub fn subscription(&self) -> Subscription<Action> {
        let rates = self.urls.keys().filter_map(|&id| self.engine.tick(id));
        rates.min().map_or_else(Subscription::none, |rate| {
            time::every(rate).map(|_| Action::UpdateAll)
        })
    }
}
