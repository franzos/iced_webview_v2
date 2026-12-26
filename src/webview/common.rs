//! Logic shared between the basic and advanced webviews. Behavior here is
//! identical for both; only the `Action` enums differ, which callers bridge
//! by passing variant constructors as `make_action`.

use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use iced::{clipboard, keyboard, Size, Task};
use url::Url;

use crate::engines::{ClipboardRequest, Engine};
use crate::webview::ON_ACTION_REQUIRED;
use crate::{PageType, ViewId};

/// The default for `set_max_page_size`.
pub(crate) const MAX_PAGE_SIZE: usize = 2 * 1024 * 1024;

/// Max number of images to request per page.
#[cfg(any(feature = "litehtml", feature = "blitz"))]
const MAX_IMAGES: usize = 128;
/// Max size of all images of a page together.
const MAX_IMAGE_BYTES: usize = 64 * 1024 * 1024;
/// How long an image waits for the others of its page before it's shown.
const FLUSH_DELAY: Duration = Duration::from_secs(1);

/// Max length of pasted text in bytes. Layout runs on the app's thread.
const MAX_PASTE: usize = 64 * 1024;

/// Result of loading a page: `(html, css_cache)` on success.
pub(crate) type FetchHtmlResult = Result<(String, HashMap<String, String>), String>;

/// Constructor for a widget's `FetchComplete` action variant.
pub(crate) type MakePageAction<A> = fn(ViewId, String, FetchHtmlResult, u64) -> A;

/// Constructor for a widget's `ImageFetchComplete` action variant.
#[cfg(any(feature = "litehtml", feature = "blitz"))]
pub(crate) type MakeImageAction<A> = fn(ViewId, String, Result<Vec<u8>, String>, bool, u64) -> A;

/// Constructor for a widget's `Paste` action variant.
pub(crate) type MakePasteAction<A> = fn(ViewId, u64, u64, PastedText) -> A;

/// Text on its way into a text field. `Debug` only prints its length, because apps log actions.
#[derive(Clone, PartialEq)]
pub struct PastedText {
    text: Arc<str>,
    /// Whether it was cut from the field and the clipboard didn't take it.
    restored: bool,
}

impl PastedText {
    fn from_clipboard(text: &str) -> Self {
        let end = text.floor_char_boundary(MAX_PASTE);
        if end < text.len() {
            log::warn!("iced_webview: pasted {end} of {} bytes", text.len());
        }
        Self {
            text: text[..end].into(),
            restored: false,
        }
    }

    fn restored(text: &str) -> Self {
        Self {
            text: text.into(),
            restored: true,
        }
    }
}

impl fmt::Debug for PastedText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PastedText({} bytes)", self.text.len())
    }
}

/// The app's callback for copied text, set with `on_copy`.
pub(crate) type OnCopy<Message> = Option<Box<dyn Fn(String) -> Message>>;

/// The app's mapper from actions to its own messages, set with `on_action`.
pub(crate) type Mapper<A, Message> = Arc<dyn Fn(A) -> Message + Send + Sync>;

/// Which view has the keyboard focus. At most one does.
#[derive(Default)]
pub(crate) struct Focus {
    pub(super) view: Option<ViewId>,
    /// The widget that shows the focused view holds a clone.
    claim: Arc<()>,
}

impl Focus {
    pub(crate) fn claim(&self) -> Arc<()> {
        Arc::clone(&self.claim)
    }

    /// The focused view, if no widget shows it anymore.
    pub(crate) fn abandoned(&self) -> Option<ViewId> {
        self.view.filter(|_| Arc::strong_count(&self.claim) == 1)
    }

    pub(crate) fn set<E: Engine>(&mut self, engine: &mut E, id: ViewId, focused: bool) {
        if focused == (self.view == Some(id)) {
            return;
        }
        if focused {
            if let Some(previous) = self.view.replace(id) {
                engine.set_focus(previous, false);
            }
        } else {
            self.view = None;
        }
        engine.set_focus(id, focused);
    }

    /// Give the focus to another view if there is one to give.
    pub(crate) fn move_to<E: Engine>(&mut self, engine: &mut E, id: ViewId) {
        if self.view.is_some() {
            self.set(engine, id, true);
        }
    }

    pub(crate) fn release_abandoned<E: Engine>(&mut self, engine: &mut E) {
        if let Some(id) = self.abandoned() {
            self.set(engine, id, false);
        }
    }
}

/// What a view is loading. Exists from creating the view until it's closed.
#[cfg_attr(not(any(feature = "litehtml", feature = "blitz")), allow(dead_code))]
pub(crate) struct Load {
    /// Sent along with every fetch. A result with another epoch is dropped.
    epoch: u64,
    /// Images being fetched.
    inflight: usize,
    /// Images requested so far.
    fetched: usize,
    /// Bytes left for images.
    budget: Arc<AtomicUsize>,
    /// When the first image arrived that isn't shown yet.
    staged_since: Option<Instant>,
    /// How long it waits for the others.
    flush_delay: Duration,
    /// The page being fetched.
    pending: Option<String>,
    /// Whether remote content was on when the page being fetched was requested.
    pending_remote: bool,
    /// The same for the page shown.
    remote: bool,
}

pub(crate) type Loads = HashMap<ViewId, Load>;

impl Load {
    fn new(epoch: u64, remote: bool) -> Self {
        Self {
            epoch,
            inflight: 0,
            fetched: 0,
            budget: Arc::new(AtomicUsize::new(MAX_IMAGE_BYTES)),
            staged_since: None,
            flush_delay: FLUSH_DELAY,
            pending: None,
            pending_remote: remote,
            remote,
        }
    }

    fn restart(&mut self, remote: bool) {
        *self = Self::new(self.epoch + 1, remote);
    }
}

/// Remote content was turned off. Turning it on again takes a new load to have an effect.
pub(crate) fn block_remote(loads: &mut Loads) {
    for load in loads.values_mut() {
        load.remote = false;
        load.pending_remote = false;
    }
}

/// The URL to show or log, without the credentials, which can look like a host.
pub(crate) fn without_credentials(url: String) -> String {
    match Url::parse(&url) {
        Ok(mut parsed) if !parsed.username().is_empty() || parsed.password().is_some() => {
            let _ = parsed.set_username("");
            let _ = parsed.set_password(None);
            parsed.into()
        }
        _ => url,
    }
}

/// `Debug` for a variant of an `Action`. Apps log actions, so addresses have to pass through
/// [`without_credentials`] and key events through [`key_event_kind`].
pub(crate) fn debug_action(
    f: &mut fmt::Formatter<'_>,
    name: &str,
    fields: &[&dyn fmt::Debug],
) -> fmt::Result {
    let mut tuple = f.debug_tuple(name);
    for field in fields {
        tuple.field(field);
    }
    tuple.finish()
}

/// What `Debug` shows of a key event, which can be a part of a password.
pub(crate) fn key_event_kind(event: &keyboard::Event) -> &'static str {
    match event {
        keyboard::Event::KeyPressed { .. } => "pressed",
        keyboard::Event::KeyReleased { .. } => "released",
        keyboard::Event::ModifiersChanged(_) => "modifiers",
    }
}

/// Where a clicked anchor should take the view.
pub(crate) enum AnchorTarget {
    /// Same-page link: scroll to this fragment.
    Fragment(String),
    /// Cross-page http(s) link: navigate here.
    Navigate(Url),
}

/// Resolve a clicked anchor `href` against the current page URL.
/// Non-http(s) schemes, same-page links without a fragment, and
/// unresolvable hrefs (logged) yield `None`.
pub(crate) fn resolve_anchor_click(href: &str, current_url: &str) -> Option<AnchorTarget> {
    // `about:blank`, the URL of a page without one, can't be navigated to.
    if let Some(fragment) = href.strip_prefix('#') {
        return Some(AnchorTarget::Fragment(fragment.to_string()));
    }
    let base = Url::parse(current_url).ok();
    match Url::parse(href).or_else(|_| {
        base.as_ref()
            .ok_or(url::ParseError::RelativeUrlWithoutBase)
            .and_then(|b| b.join(href))
    }) {
        Ok(resolved) => {
            let scheme = resolved.scheme();
            if scheme != "http" && scheme != "https" {
                return None;
            }
            let is_same_page = base
                .as_ref()
                .is_some_and(|cur| crate::util::is_same_page(&resolved, cur));
            if is_same_page {
                resolved
                    .fragment()
                    .map(|fragment| AnchorTarget::Fragment(fragment.to_string()))
            } else {
                Some(AnchorTarget::Navigate(resolved))
            }
        }
        Err(e) => {
            log::warn!("iced_webview: failed to resolve the address of a link: {e}");
            None
        }
    }
}

/// Query the window scale factor from iced and route it back as an action.
pub(crate) fn query_scale_factor<A, Message>(
    action_mapper: &Option<Mapper<A, Message>>,
    make_action: fn(f32) -> A,
) -> Task<Message>
where
    A: 'static,
    Message: Send + 'static,
{
    if let Some(mapper) = action_mapper {
        let mapper = mapper.clone();
        iced::window::latest()
            .and_then(iced::window::scale_factor)
            .map(move |f| mapper(make_action(f)))
    } else {
        Task::none()
    }
}

/// The scale the widget observed, which includes the app's own scale factor, or `fallback`
/// before it was drawn.
pub(crate) fn detected_scale(observer: &AtomicU32, fallback: f32) -> f32 {
    match observer.load(Ordering::Relaxed) {
        0 => fallback,
        bits => f32::from_bits(bits),
    }
}

/// Whether this is Ctrl+C, or Cmd+C on macOS. A key that is held down counts once.
pub(crate) fn is_copy(event: &keyboard::Event) -> bool {
    matches!(
        event,
        keyboard::Event::KeyPressed { key, physical_key, modifiers, repeat: false, .. }
            if modifiers.command() && key.to_latin(*physical_key) == Some('c')
    )
}

/// Hand the selected text of a view to the app.
pub(crate) fn copy_selection<E, Message>(
    engine: &E,
    view_id: ViewId,
    on_copy: &OnCopy<Message>,
) -> Task<Message>
where
    E: Engine,
    Message: Send + 'static,
{
    match (on_copy, engine.get_selected_text(view_id)) {
        (Some(on_copy), Some(text)) => Task::done(on_copy(text)),
        _ => Task::none(),
    }
}

/// Send a keyboard event to a view, and do what it wants from the clipboard.
pub(crate) fn send_key<E, A, Message>(
    engine: &mut E,
    loads: &Loads,
    view_id: ViewId,
    event: keyboard::Event,
    on_copy: &OnCopy<Message>,
    mapper: &Option<Mapper<A, Message>>,
    make_action: MakePasteAction<A>,
) -> Task<Message>
where
    E: Engine,
    A: 'static,
    Message: Send + 'static,
{
    let copy = is_copy(&event);
    engine.handle_keyboard_event(view_id, event);
    let Some(request) = engine.take_clipboard_request(view_id) else {
        return if copy {
            copy_selection(engine, view_id, on_copy)
        } else {
            Task::none()
        };
    };
    let epoch = loads.get(&view_id).map_or(0, |load| load.epoch);
    let (text, cut_from) = match request {
        ClipboardRequest::Copy(text) => (text, None),
        ClipboardRequest::Cut(field, text) => (text, Some(field)),
        ClipboardRequest::Paste(field) => {
            let Some(mapper) = mapper.clone() else {
                log::error!("{ON_ACTION_REQUIRED}");
                return Task::none();
            };
            return clipboard::read_text().then(move |text| match text {
                Ok(text) => {
                    let text = PastedText::from_clipboard(&text);
                    Task::done(mapper(make_action(view_id, field, epoch, text)))
                }
                Err(_) => Task::none(),
            });
        }
    };
    if let Some(on_copy) = on_copy {
        return Task::done(on_copy(text));
    }

    let restore = cut_from.zip(mapper.clone()).map(|(field, mapper)| {
        let text = PastedText::restored(&text);
        move || mapper(make_action(view_id, field, epoch, text.clone()))
    });
    clipboard::write(text).then(move |result| {
        if result.is_ok() {
            return Task::none();
        }
        log::warn!("iced_webview: the clipboard didn't take the text");
        restore
            .as_ref()
            .map_or_else(Task::none, |restore| Task::done(restore()))
    })
}

/// Insert the text into its field, unless the view was closed or has started another load since.
pub(crate) fn paste<E: Engine>(
    engine: &mut E,
    loads: &Loads,
    view_id: ViewId,
    field: u64,
    epoch: u64,
    text: &PastedText,
) {
    if loads.get(&view_id).is_none_or(|load| load.epoch != epoch) {
        return;
    }
    if text.restored {
        engine.restore_cut(view_id, field, &text.text);
    } else {
        engine.paste(view_id, field, &text.text);
    }
}

/// Take the link clicked in a view. Scrolls to it if it's on the same page, otherwise
/// returns where it leads. Engines with URL support only report links to a new window.
pub(crate) fn take_link<E: Engine>(engine: &mut E, view_id: ViewId) -> Option<Url> {
    let href = engine.take_anchor_click(view_id)?;
    if engine.handles_urls() {
        let url = Url::parse(&href).ok()?;
        return matches!(url.scheme(), "http" | "https").then_some(url);
    }
    match resolve_anchor_click(&href, &engine.get_url(view_id))? {
        AnchorTarget::Fragment(fragment) => {
            engine.scroll_to_fragment(view_id, &fragment);
            None
        }
        AnchorTarget::Navigate(url) => Some(url),
    }
}

pub(crate) fn create_view<E, A, Message>(
    engine: &mut E,
    loads: &mut Loads,
    size: Size<u32>,
    page: PageType,
    max_page_size: usize,
    mapper: &Option<Mapper<A, Message>>,
    make_action: MakePageAction<A>,
) -> (ViewId, Task<Message>)
where
    E: Engine,
    A: 'static,
    Message: Send + 'static,
{
    match page {
        PageType::Url(url) if !engine.handles_urls() => {
            let id = engine.new_view(size, None);
            loads.insert(id, Load::new(0, engine.prefetches_css()));
            let task = navigate(engine, loads, id, url, max_page_size, mapper, make_action);
            (id, task)
        }
        page => {
            let id = engine.new_view(size, Some(page));
            // Views in Servo and CEF start with the focus.
            engine.set_focus(id, false);
            loads.insert(id, Load::new(0, engine.prefetches_css()));
            (id, Task::none())
        }
    }
}

/// Start loading a URL. Without URL support in the engine, the view keeps its page and URL
/// until [`commit`].
pub(crate) fn navigate<E, A, Message>(
    engine: &mut E,
    loads: &mut Loads,
    view_id: ViewId,
    url: String,
    max_page_size: usize,
    mapper: &Option<Mapper<A, Message>>,
    make_action: MakePageAction<A>,
) -> Task<Message>
where
    E: Engine,
    A: 'static,
    Message: Send + 'static,
{
    let Some(load) = loads.get_mut(&view_id) else {
        return Task::none();
    };
    let remote = engine.prefetches_css();
    if engine.handles_urls() {
        load.restart(remote);
        engine.goto(view_id, PageType::Url(url));
        return Task::none();
    }

    #[cfg(any(feature = "litehtml", feature = "blitz"))]
    if let Some(mapper) = mapper {
        let staged_since = load.staged_since;
        load.restart(load.remote);
        // What has arrived still shows on the old page.
        load.staged_since = staged_since;
        load.pending = Some(url.clone());
        load.pending_remote = remote;
        engine.page_requested(view_id);
        let epoch = load.epoch;
        let mapper = mapper.clone();
        return Task::perform(
            crate::fetch::fetch_html(url, remote, max_page_size),
            move |(url, result)| mapper(make_action(view_id, url, result, epoch)),
        );
    }

    #[cfg(not(any(feature = "litehtml", feature = "blitz")))]
    let _ = (max_page_size, mapper, make_action);

    log::error!("{ON_ACTION_REQUIRED}");
    Task::none()
}

/// Load the page again: the one being fetched if there is one, otherwise the one shown.
pub(crate) fn refresh<E, A, Message>(
    engine: &mut E,
    loads: &mut Loads,
    view_id: ViewId,
    max_page_size: usize,
    mapper: &Option<Mapper<A, Message>>,
    make_action: MakePageAction<A>,
) -> Task<Message>
where
    E: Engine,
    A: 'static,
    Message: Send + 'static,
{
    let Some(load) = loads.get_mut(&view_id) else {
        return Task::none();
    };
    let url = load.pending.take().or_else(|| {
        let url = engine.get_url(view_id);
        let is_http = Url::parse(&url).is_ok_and(|url| matches!(url.scheme(), "http" | "https"));
        (is_http && !engine.handles_urls()).then_some(url)
    });
    if let Some(url) = url {
        return navigate(
            engine,
            loads,
            view_id,
            url,
            max_page_size,
            mapper,
            make_action,
        );
    }
    load.restart(engine.prefetches_css());
    engine.refresh(view_id);
    Task::none()
}

/// Show a fetched page, or why it failed. Returns `false` if the view was closed or has
/// started another load since.
pub(crate) fn commit<E: Engine>(
    engine: &mut E,
    loads: &mut Loads,
    view_id: ViewId,
    url: String,
    result: FetchHtmlResult,
    epoch: u64,
) -> bool {
    let Some(load) = loads.get_mut(&view_id).filter(|load| load.epoch == epoch) else {
        return false;
    };
    // The old page can request images until here, and they must not reach the new one.
    load.restart(load.pending_remote);

    let (html, css_cache) = result.unwrap_or_else(|e| {
        let html = format!(
            "<html><body><h1>Failed to load</h1><p>{}</p><p>{}</p></body></html>",
            crate::util::html_escape(&without_credentials(url.clone())),
            crate::util::html_escape(&e),
        );
        (html, HashMap::new())
    });
    let parsed = Url::parse(&url).ok();
    engine.goto(view_id, PageType::Url(url));
    engine.set_css_cache(view_id, css_cache);
    engine.goto(view_id, PageType::Html(html));

    if let Some(fragment) = parsed.as_ref().and_then(Url::fragment) {
        // litehtml only has elements to scroll to after rendering.
        engine.request_render(view_id);
        engine.scroll_to_fragment(view_id, fragment);
    }
    true
}

/// Fetch the images found during layout. They are dropped without a mapper, or if remote content
/// was off when the page started loading.
#[cfg(any(feature = "litehtml", feature = "blitz"))]
pub(crate) fn dispatch_images<E, A, Message>(
    engine: &mut E,
    loads: &mut Loads,
    mapper: &Option<Mapper<A, Message>>,
    make_action: MakeImageAction<A>,
) -> Task<Message>
where
    E: Engine,
    A: 'static,
    Message: Send + 'static,
{
    let pending = engine.take_pending_images();
    let Some(mapper) = mapper else {
        return Task::none();
    };
    let mut tasks = Vec::new();
    for (view_id, src, baseurl, redraw_on_ready) in pending {
        let Some(load) = loads.get_mut(&view_id).filter(|load| load.remote) else {
            continue;
        };
        // Resolve against the baseurl context (e.g. stylesheet URL),
        // falling back to the page URL.
        let page_url = engine.get_url(view_id);
        let Ok(url) = crate::util::resolve_url(&src, &baseurl, &page_url) else {
            continue;
        };
        let page = Url::parse(&page_url).ok();
        if !matches!(url.scheme(), "http" | "https")
            || crate::fetch::has_foreign_credentials(&url, page.as_ref())
            || load.fetched >= MAX_IMAGES
        {
            continue;
        }
        load.fetched += 1;
        load.inflight += 1;
        let epoch = load.epoch;
        let mapper = mapper.clone();
        tasks.push(Task::perform(
            crate::fetch::fetch_image(url, Arc::clone(&load.budget)),
            move |result| mapper(make_action(view_id, src, result, redraw_on_ready, epoch)),
        ));
    }
    Task::batch(tasks)
}

/// Hand a fetched image to the engine, which keeps it until [`flush_images`].
pub(crate) fn stage_image<E: Engine>(
    engine: &mut E,
    loads: &mut Loads,
    view_id: ViewId,
    src: &str,
    result: Result<Vec<u8>, String>,
    redraw_on_ready: bool,
    epoch: u64,
) {
    let Some(load) = loads.get_mut(&view_id).filter(|load| load.epoch == epoch) else {
        return;
    };
    load.inflight = load.inflight.saturating_sub(1);
    match result {
        Ok(bytes) => {
            engine.load_image_from_bytes(view_id, src, &bytes, redraw_on_ready);
            load.staged_since.get_or_insert_with(Instant::now);
        }
        Err(e) => {
            let src = without_credentials(src.to_string());
            log::warn!("iced_webview: failed to fetch image '{src}': {e}");
        }
    }
}

/// Show fetched images, in as few redraws as possible: once a view has no more fetches
/// running, or its first image has waited long enough.
pub(crate) fn flush_images<E: Engine>(engine: &mut E, loads: &mut Loads, size: Size<u32>) {
    for (&view_id, load) in loads {
        let due = load
            .staged_since
            .is_some_and(|since| load.inflight == 0 || since.elapsed() >= load.flush_delay);
        if due {
            load.staged_since = None;
            let start = Instant::now();
            engine.flush_staged_images(view_id, size);
            // Leaves the app most of the time if the images of a slow page trickle in.
            load.flush_delay = FLUSH_DELAY.max(4 * start.elapsed());
        }
    }
}

#[cfg(all(test, any(feature = "litehtml", feature = "blitz")))]
mod tests;
