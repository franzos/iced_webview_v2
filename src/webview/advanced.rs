use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::AtomicU32;
use std::sync::Arc;

use iced::keyboard;
use iced::mouse;
#[cfg(any(feature = "litehtml", feature = "blitz"))]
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
    /// Creates a view. [`WebView::on_create_view`] gets its id.
    CreateView(PageType),
    /// Servo and CEF only, the others keep no history
    GoBackward(ViewId),
    /// Servo and CEF only, the others keep no history
    GoForward(ViewId),
    GoToUrl(ViewId, Url),
    /// Loads the page of a view again
    Refresh(ViewId),
    SendKeyboardEvent(ViewId, keyboard::Event),
    SendMouseEvent(ViewId, mouse::Event, Point),
    /// Lets the engine work and draws a view if it changed
    Update(ViewId),
    /// Lets the engine work and draws all views that changed. `subscription()` sends it.
    UpdateAll,
    /// Resizes all views. The widget sends it.
    Resize(Size<u32>),
    /// Hands the selected text to [`WebView::on_copy`]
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
    /// Internal: carries text from the clipboard to the text field that asked for it.
    /// The first u64 is the field, the second one the navigation epoch.
    #[doc(hidden)]
    Paste(ViewId, u64, u64, common::PastedText),
    /// Internal: carries the window scale factor queried from iced.
    #[doc(hidden)]
    SetScaleFactor(f32),
    /// Internal: a view gained or lost the keyboard focus.
    #[doc(hidden)]
    Focus(ViewId, bool),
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
            Self::Paste(id, field, epoch, text) => print("Paste", &[id, field, epoch, text]),
            Self::SetScaleFactor(scale) => print("SetScaleFactor", &[scale]),
            Self::Focus(id, focused) => print("Focus", &[id, focused]),
        }
    }
}

/// The Advanced WebView widget that creates and shows webview(s).
///
/// **Important:** Use `subscription()`, or send [`Action::UpdateAll`] from a timer with CEF. Without
/// updates, Servo and CEF show nothing, and litehtml and Blitz don't redraw after a resize.
///
/// ```rust,ignore
/// fn subscription(&self) -> iced::Subscription<Message> {
///     self.webview.subscription().map(Message::WebView)
/// }
/// ```
///
/// All views have the same size. To show views of different sizes next to each other, use a
/// `WebView` for each size. Servo and CEF allow only one per process.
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
    on_copy: common::OnCopy<Message>,
    action_mapper: Option<common::Mapper<Action, Message>>,
    max_page_size: usize,
    pub(super) loads: common::Loads,
    /// Window scale factor observed by the widget (f32 bits; `0` = unset).
    pub(super) scale_observer: Arc<AtomicU32>,
    pub(super) focus: common::Focus,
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
            focus: common::Focus::default(),
        }
    }
}

impl<Engine: engines::Engine + Default, Message: Send + Clone + 'static> WebView<Engine, Message> {
    /// Create new Advanced Webview widget
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the display scale factor for HiDPI rendering.
    /// The engine renders at `logical_size * scale_factor` pixels.
    ///
    /// The widget detects the scale of the window and overwrites this value with it once it's
    /// drawn.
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
    /// Returns whether the engine enforces it. If it returns `false`, as with CEF, remote
    /// content loads either way.
    ///
    /// Turning it off stops new requests at once. Requests already running aren't cancelled:
    /// their images still show unless the page is refreshed, and a page that is being fetched
    /// may still get its stylesheets. Images that have loaded stay until [`Action::Refresh`].
    ///
    /// Turning it on applies to pages that start loading afterwards. Use [`Action::Refresh`] to
    /// apply it to the current page.
    ///
    /// The page itself is always fetched, redirects included, and so are links the user follows.
    ///
    /// Servo runs scripts. While it's off, they can't load anything, or request another page without
    /// a click or Enter. Turning it on or off starts a new history for a view with its next page or
    /// refresh. WebSockets stay open until then.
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

    /// Subscribe to changes of the URL of any view.
    ///
    /// It's `about:blank` for [`PageType::Html`], and for a URL until its first page has arrived.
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

    /// Called with the selected text on Ctrl+C / Cmd+C in a focused view, and on
    /// [`Action::CopySelection`]. The app puts it on the clipboard.
    ///
    /// Works with litehtml and Blitz. Servo and CEF use the system clipboard on their own and don't
    /// call this.
    ///
    /// In Blitz it also gets what is copied or cut in text fields, except for passwords. Without it,
    /// the keys write to the clipboard directly in Blitz, and do nothing in litehtml. If that write
    /// fails, text that was cut goes back into its field. Without [`WebView::on_action`] too, it's
    /// lost, with a warning in the log.
    pub fn on_copy(mut self, on_copy: impl Fn(String) -> Message + 'static) -> Self {
        self.on_copy = Some(Box::new(on_copy));
        self
    }

    /// Provide a mapper from [`Action`] to `Message` so the webview can spawn
    /// async tasks that route back through the iced update loop. **Required**
    /// for litehtml and Blitz: without it, they load no URLs, litehtml no
    /// remote images, and Blitz doesn't paste.
    ///
    /// With both, a clicked http(s) link arrives here as [`Action::GoToUrl`]. Pass it to `update`
    /// to follow it. Links with other schemes, such as `mailto:`, do nothing.
    ///
    /// Servo and CEF follow links on their own, except for links to a new window
    /// (`target=_blank`, `window.open()`). Those arrive here too if the user clicked or pressed
    /// Enter in the last two seconds, at most one per click. Without this mapper, they open in the
    /// same view.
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
        self.focus.release_abandoned(&mut self.engine);
        let mut tasks = vec![self.apply(action)];
        if report {
            self.report_changes(&mut tasks);
        }
        Task::batch(tasks)
    }

    /// Store the URL and title of every view, and tell the app which ones changed.
    fn report_changes(&mut self, tasks: &mut Vec<Task<Message>>) {
        for (&id, url) in &mut self.urls {
            let engine_url = common::without_credentials(self.engine.get_url(id));
            if *url != engine_url {
                *url = engine_url;
                if let Some(on_url_change) = &self.on_url_change {
                    tasks.push(Task::done(on_url_change(id, url.clone())));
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

    /// Follow the links that were found while the engine worked, which it does for all views.
    fn follow_links(&mut self, tasks: &mut Vec<Task<Message>>) {
        let ids: Vec<_> = self.urls.keys().copied().collect();
        tasks.extend(ids.into_iter().map(|id| self.follow_link(id)));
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
                self.focus.set(&mut self.engine, id, false);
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
                tasks.push(common::send_key(
                    &mut self.engine,
                    &self.loads,
                    id,
                    event,
                    &self.on_copy,
                    &self.action_mapper,
                    Action::Paste,
                ));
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
                self.follow_links(&mut tasks);

                self.engine.request_render(id);
                tasks.push(self.update_images());
                return Task::batch(tasks);
            }
            Action::UpdateAll => {
                self.engine.update();
                self.follow_links(&mut tasks);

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
                return common::copy_selection(&self.engine, id, &self.on_copy);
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
            Action::Paste(view_id, field, epoch, text) => {
                common::paste(&mut self.engine, &self.loads, view_id, field, epoch, &text);
                self.engine.request_render(view_id);
            }
            Action::SetScaleFactor(f) => {
                self.set_scale_factor(common::detected_scale(&self.scale_observer, f));
            }
            Action::Focus(id, focused) => {
                // `update` has blurred the view unless another widget of it has the focus.
                if focused {
                    self.focus.set(&mut self.engine, id, true);
                }
                self.engine.request_render(id);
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
    ///
    /// A click inside gives the view the keyboard focus, a click outside takes it away, and so does
    /// `iced::widget::operation::focus` for another widget. The view has no id, but `focus_next`
    /// and `focus_previous` reach it. In Blitz, Servo and CEF, Tab then moves the focus inside the
    /// page and doesn't leave it. litehtml only knows Ctrl+C / Cmd+C, which copies.
    ///
    /// Pages without a background are shown on white.
    pub fn view<'a, T: 'a>(&'a self, id: usize) -> Element<'a, Action, T> {
        widget::view(
            &self.engine,
            id,
            self.view_size,
            self.scale_factor,
            &self.scale_observer,
            &self.focus,
            move |event| match event {
                ViewEvent::Focus(id, focused) => Action::Focus(id, focused),
                ViewEvent::Resize(size) => Action::Resize(size),
                ViewEvent::Scale(scale) => Action::SetScaleFactor(scale),
                ViewEvent::Keyboard(event) => Action::SendKeyboardEvent(id, event),
                ViewEvent::Mouse(event, point) => Action::SendMouseEvent(id, event, point),
            },
        )
    }
}

#[cfg(feature = "servo")]
impl<Message: Send + Clone + 'static> WebView<crate::engines::servo::Servo, Message> {
    /// Yields [`Action::UpdateAll`] whenever Servo has work to do, and every 500 ms in case that
    /// was missed. Use it instead of a timer.
    pub fn subscription(&self) -> iced::Subscription<Action> {
        self.engine.subscription().map(|_| Action::UpdateAll)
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

#[cfg(feature = "blitz")]
impl<Message: Send + Clone + 'static> WebView<crate::engines::blitz::Blitz, Message> {
    /// Yields [`Action::UpdateAll`] while a view renders, loads or animates, and nothing once
    /// all are settled. Use it instead of a timer.
    pub fn subscription(&self) -> Subscription<Action> {
        let rates = self.urls.keys().filter_map(|&id| self.engine.tick(id));
        rates.min().map_or_else(Subscription::none, |rate| {
            time::every(rate).map(|_| Action::UpdateAll)
        })
    }
}
