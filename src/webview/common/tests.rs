use std::collections::BTreeMap;
use std::sync::Mutex;

use iced::advanced::renderer::{self, Headless};
use iced::advanced::widget::Tree;
use iced::advanced::{shell, Layout, Shell, Widget};
use iced::{keyboard, mouse, Event, Point};

use super::*;
use crate::webview::{advanced, basic};
use crate::ImageInfo;

/// Renders nothing, but records what it's told. Like litehtml, it only knows a page's title
/// and images after rendering, and renders a new view at once.
#[derive(Default)]
pub(super) struct Fake {
    views: BTreeMap<ViewId, FakeView>,
    native_urls: bool,
    remote_off: bool,
    focus: Vec<(ViewId, bool)>,
    frame: ImageInfo,
}

#[derive(Default)]
struct FakeView {
    url: String,
    html: String,
    css: HashMap<String, String>,
    title: String,
    dirty: bool,
    renders: usize,
    refreshes: usize,
    wanted: Vec<String>,
    staged: Vec<String>,
    flush_time: Duration,
    shown: Vec<String>,
    clicked: Option<String>,
    selected: Option<String>,
    keys: usize,
    request: Option<ClipboardRequest>,
    pasted: Vec<String>,
    scrolled_to: Option<String>,
}

impl FakeView {
    fn render(&mut self) {
        if std::mem::take(&mut self.dirty) {
            self.renders += 1;
            self.title = format!("title of {}", self.html);
            if self.html.contains("<img>") {
                self.wanted.push("https://img.example/pixel.png".into());
            }
        }
    }
}

impl Engine for Fake {
    fn update(&mut self) {}
    fn render(&mut self) {
        self.views.values_mut().for_each(FakeView::render);
    }
    fn request_render(&mut self, id: ViewId) {
        if let Some(view) = self.views.get_mut(&id) {
            view.render();
        }
    }
    fn new_view(&mut self, _: Size<u32>, content: Option<PageType>) -> ViewId {
        let id = self.views.keys().last().map_or(0, |id| id + 1);
        self.views.insert(id, FakeView::default());
        if let Some(page) = content {
            self.goto(id, page);
            self.request_render(id);
        }
        id
    }
    fn remove_view(&mut self, id: ViewId) {
        self.views.remove(&id);
    }
    fn resize(&mut self, _: Size<u32>) {
        self.views.values_mut().for_each(|view| view.dirty = true);
    }
    fn handles_urls(&self) -> bool {
        self.native_urls
    }
    fn set_scale_factor(&mut self, _: f32) {
        self.views.values_mut().for_each(|view| view.dirty = true);
    }
    fn handle_keyboard_event(&mut self, id: ViewId, _: keyboard::Event) {
        self.view(id).keys += 1;
    }
    fn take_clipboard_request(&mut self, id: ViewId) -> Option<ClipboardRequest> {
        self.view(id).request.take()
    }
    fn paste(&mut self, id: ViewId, field: u64, text: &str) {
        self.view(id).pasted.push(format!("{field} {text}"));
    }
    fn restore_cut(&mut self, id: ViewId, field: u64, text: &str) {
        self.view(id)
            .pasted
            .push(format!("{field} {text} restored"));
    }
    fn get_selected_text(&self, id: ViewId) -> Option<String> {
        self.views[&id].selected.clone()
    }
    fn handle_mouse_event(&mut self, _: ViewId, _: Point, _: mouse::Event) {}
    fn set_focus(&mut self, id: ViewId, focused: bool) {
        self.focus.push((id, focused));
    }
    fn scroll(&mut self, _: ViewId, _: mouse::ScrollDelta) {}
    fn goto(&mut self, id: ViewId, page: PageType) {
        let Some(view) = self.views.get_mut(&id) else {
            return;
        };
        match page {
            PageType::Url(url) => view.url = url,
            PageType::Html(html) => {
                view.html = html;
                view.dirty = true;
                view.wanted.clear();
                view.staged.clear();
                view.shown.clear();
            }
        }
    }
    fn refresh(&mut self, id: ViewId) {
        self.view(id).refreshes += 1;
    }
    fn go_forward(&mut self, _: ViewId) {}
    fn go_back(&mut self, _: ViewId) {}
    fn get_url(&self, id: ViewId) -> String {
        self.views[&id].url.clone()
    }
    fn get_title(&self, id: ViewId) -> String {
        self.views[&id].title.clone()
    }
    fn get_cursor(&self, _: ViewId) -> mouse::Interaction {
        mouse::Interaction::Idle
    }
    fn get_view(&self, _: ViewId) -> &ImageInfo {
        &self.frame
    }
    fn take_anchor_click(&mut self, id: ViewId) -> Option<String> {
        self.view(id).clicked.take()
    }
    fn scroll_to_fragment(&mut self, id: ViewId, fragment: &str) -> bool {
        let view = self.view(id);
        assert!(!view.dirty, "elements are only known after rendering");
        view.scrolled_to = Some(fragment.to_string());
        true
    }
    fn take_pending_images(&mut self) -> Vec<(ViewId, String, String, bool)> {
        let views = self.views.iter_mut();
        views
            .flat_map(|(&id, view)| {
                let wanted = std::mem::take(&mut view.wanted);
                wanted
                    .into_iter()
                    .map(move |src| (id, src, String::new(), false))
            })
            .collect()
    }
    fn set_remote_content(&mut self, enabled: bool) -> bool {
        self.remote_off = !enabled;
        true
    }
    fn prefetches_css(&self) -> bool {
        !self.remote_off
    }
    fn set_css_cache(&mut self, id: ViewId, cache: HashMap<String, String>) {
        self.view(id).css = cache;
    }
    fn load_image_from_bytes(&mut self, id: ViewId, src: &str, _: &[u8], _: bool) {
        self.view(id).staged.push(src.to_string());
    }
    fn flush_staged_images(&mut self, id: ViewId, _: Size<u32>) {
        let view = self.view(id);
        std::thread::sleep(view.flush_time);
        view.shown.append(&mut view.staged);
    }
}

impl Fake {
    fn view(&mut self, id: ViewId) -> &mut FakeView {
        self.views.get_mut(&id).unwrap()
    }
}

type Log = Arc<Mutex<Vec<String>>>;
type Task = iced::Task<String>;

/// Both webviews behind one interface, so that every test runs on each. Mapped actions and
/// callbacks are logged. Tasks aren't run: iced has no public way to, and it would need the
/// network.
trait Webview: Sized {
    fn new() -> Self;
    fn with_mapper(self, log: &Log) -> Self;
    fn with_callbacks(self, log: &Log) -> Self;
    fn engine(&mut self) -> &mut Fake;
    fn loads(&mut self) -> &mut Loads;
    fn observer(&self) -> &AtomicU32;
    fn focus(&self) -> &Focus;
    fn set_focus(&mut self, id: ViewId, focused: bool);
    /// Creates a view and, in `basic`, makes it the current one.
    fn create(&mut self, page: PageType) -> ViewId;
    fn close(&mut self, id: ViewId);
    fn go_to(&mut self, id: ViewId, url: &str) -> Task;
    fn refresh(&mut self, id: ViewId) -> Task;
    fn click(&mut self, id: ViewId);
    fn press_key(&mut self, id: ViewId);
    fn key(&mut self, id: ViewId, event: keyboard::Event) -> Task;
    fn paste(&mut self, id: ViewId, field: u64, epoch: u64, text: PastedText);
    fn copy(&mut self, id: ViewId);
    fn resize(&mut self, size: Size<u32>);
    fn scale(&mut self, factor: f32);
    fn set_remote(&mut self, enabled: bool);
    fn tick(&mut self) -> Task;
    fn page_arrives(&mut self, id: ViewId, url: &str, result: FetchHtmlResult, epoch: u64);
    fn image_arrives(&mut self, id: ViewId, src: &str, result: Result<Vec<u8>, String>, epoch: u64);
    fn url(&self, id: ViewId) -> String;
    fn title(&self, id: ViewId) -> String;

    fn view(&mut self, id: ViewId) -> &mut FakeView {
        self.engine().view(id)
    }
    fn load(&mut self, id: ViewId) -> &mut Load {
        self.loads().get_mut(&id).unwrap()
    }
    fn epoch(&mut self, id: ViewId) -> u64 {
        self.load(id).epoch
    }
    fn page(&mut self, id: ViewId, url: &str, html: &str, epoch: u64) {
        self.page_arrives(id, url, Ok((html.to_string(), HashMap::new())), epoch);
    }
    fn image(&mut self, id: ViewId, src: &str, epoch: u64) {
        self.image_arrives(id, src, Ok(Vec::new()), epoch);
    }
    /// Lets the page find images, and a tick fetch them. Returns how many were requested.
    fn find_images(&mut self, id: ViewId, count: usize) -> usize {
        let wanted = (0..count).map(|i| format!("https://img.example/{i}.png"));
        self.view(id).wanted.extend(wanted);
        self.tick().units()
    }
}

fn key_press() -> keyboard::Event {
    keyboard::Event::ModifiersChanged(keyboard::Modifiers::empty())
}

const RELEASE: mouse::Event = mouse::Event::ButtonReleased(mouse::Button::Left);

type Basic = basic::WebView<Fake, String>;

impl Basic {
    fn show(&mut self, id: ViewId) {
        let index = self.engine.views.keys().position(|&key| key == id);
        let _ = self.update(basic::Action::ChangeView(index.unwrap() as u32));
    }
}

impl Webview for Basic {
    fn new() -> Self {
        Self::default()
    }
    fn with_mapper(self, log: &Log) -> Self {
        let log = Arc::clone(log);
        self.on_action(move |action| {
            if let basic::Action::GoToUrl(url) = action {
                log.lock().unwrap().push(format!("go to {url}"));
            }
            String::new()
        })
    }
    fn with_callbacks(self, log: &Log) -> Self {
        let (urls, titles, copies) = (Arc::clone(log), Arc::clone(log), Arc::clone(log));
        self.on_url_change(move |url| {
            urls.lock().unwrap().push(format!("url {url}"));
            String::new()
        })
        .on_title_change(move |title| {
            titles.lock().unwrap().push(title);
            String::new()
        })
        .on_copy(move |text| {
            copies.lock().unwrap().push(format!("copy {text}"));
            String::new()
        })
    }
    fn engine(&mut self) -> &mut Fake {
        &mut self.engine
    }
    fn loads(&mut self) -> &mut Loads {
        &mut self.loads
    }
    fn observer(&self) -> &AtomicU32 {
        &self.scale_observer
    }
    fn focus(&self) -> &Focus {
        &self.focus
    }
    fn set_focus(&mut self, id: ViewId, focused: bool) {
        let _ = self.update(basic::Action::Focus(id, focused));
    }
    fn create(&mut self, page: PageType) -> ViewId {
        let _ = self.update(basic::Action::CreateView(page));
        let id = *self.engine.views.keys().last().unwrap();
        self.show(id);
        id
    }
    fn close(&mut self, id: ViewId) {
        self.show(id);
        let _ = self.update(basic::Action::CloseCurrentView);
    }
    fn go_to(&mut self, id: ViewId, url: &str) -> Task {
        self.show(id);
        self.update(basic::Action::GoToUrl(Url::parse(url).unwrap()))
    }
    fn refresh(&mut self, id: ViewId) -> Task {
        self.show(id);
        self.update(basic::Action::Refresh)
    }
    fn click(&mut self, id: ViewId) {
        self.show(id);
        let _ = self.update(basic::Action::SendMouseEvent(RELEASE, Point::ORIGIN));
    }
    fn press_key(&mut self, id: ViewId) {
        self.show(id);
        let _ = self.update(basic::Action::SendKeyboardEvent(key_press()));
    }
    fn key(&mut self, id: ViewId, event: keyboard::Event) -> Task {
        self.show(id);
        self.update(basic::Action::SendKeyboardEvent(event))
    }
    fn paste(&mut self, id: ViewId, field: u64, epoch: u64, text: PastedText) {
        let _ = self.update(basic::Action::Paste(id, field, epoch, text));
    }
    fn copy(&mut self, id: ViewId) {
        self.show(id);
        let _ = self.update(basic::Action::CopySelection);
    }
    fn resize(&mut self, size: Size<u32>) {
        let _ = self.update(basic::Action::Resize(size));
    }
    fn scale(&mut self, factor: f32) {
        let _ = self.update(basic::Action::SetScaleFactor(factor));
    }
    fn set_remote(&mut self, enabled: bool) {
        assert!(self.set_remote_content(enabled));
    }
    fn tick(&mut self) -> Task {
        self.update(basic::Action::Update)
    }
    fn page_arrives(&mut self, id: ViewId, url: &str, result: FetchHtmlResult, epoch: u64) {
        let _ = self.update(basic::Action::FetchComplete(id, url.into(), result, epoch));
    }
    fn image_arrives(
        &mut self,
        id: ViewId,
        src: &str,
        result: Result<Vec<u8>, String>,
        epoch: u64,
    ) {
        let action = basic::Action::ImageFetchComplete(id, src.into(), result, false, epoch);
        let _ = self.update(action);
    }
    fn url(&self, _: ViewId) -> String {
        self.current_url().to_string()
    }
    fn title(&self, _: ViewId) -> String {
        self.current_title().to_string()
    }
}

type Advanced = advanced::WebView<Fake, String>;

impl Webview for Advanced {
    fn new() -> Self {
        Self::default()
    }
    fn with_mapper(self, log: &Log) -> Self {
        let log = Arc::clone(log);
        self.on_action(move |action| {
            if let advanced::Action::GoToUrl(_, url) = action {
                log.lock().unwrap().push(format!("go to {url}"));
            }
            String::new()
        })
    }
    fn with_callbacks(self, log: &Log) -> Self {
        let (urls, titles, copies) = (Arc::clone(log), Arc::clone(log), Arc::clone(log));
        self.on_url_change(move |_, url| {
            urls.lock().unwrap().push(format!("url {url}"));
            String::new()
        })
        .on_title_change(move |_, title| {
            titles.lock().unwrap().push(title);
            String::new()
        })
        .on_copy(move |text| {
            copies.lock().unwrap().push(format!("copy {text}"));
            String::new()
        })
    }
    fn engine(&mut self) -> &mut Fake {
        &mut self.engine
    }
    fn loads(&mut self) -> &mut Loads {
        &mut self.loads
    }
    fn observer(&self) -> &AtomicU32 {
        &self.scale_observer
    }
    fn focus(&self) -> &Focus {
        &self.focus
    }
    fn set_focus(&mut self, id: ViewId, focused: bool) {
        let _ = self.update(advanced::Action::Focus(id, focused));
    }
    fn create(&mut self, page: PageType) -> ViewId {
        let _ = self.update(advanced::Action::CreateView(page));
        *self.engine.views.keys().last().unwrap()
    }
    fn close(&mut self, id: ViewId) {
        let _ = self.update(advanced::Action::CloseView(id));
    }
    fn go_to(&mut self, id: ViewId, url: &str) -> Task {
        self.update(advanced::Action::GoToUrl(id, Url::parse(url).unwrap()))
    }
    fn refresh(&mut self, id: ViewId) -> Task {
        self.update(advanced::Action::Refresh(id))
    }
    fn click(&mut self, id: ViewId) {
        let _ = self.update(advanced::Action::SendMouseEvent(id, RELEASE, Point::ORIGIN));
    }
    fn press_key(&mut self, id: ViewId) {
        let _ = self.update(advanced::Action::SendKeyboardEvent(id, key_press()));
    }
    fn key(&mut self, id: ViewId, event: keyboard::Event) -> Task {
        self.update(advanced::Action::SendKeyboardEvent(id, event))
    }
    fn paste(&mut self, id: ViewId, field: u64, epoch: u64, text: PastedText) {
        let _ = self.update(advanced::Action::Paste(id, field, epoch, text));
    }
    fn copy(&mut self, id: ViewId) {
        let _ = self.update(advanced::Action::CopySelection(id));
    }
    fn resize(&mut self, size: Size<u32>) {
        let _ = self.update(advanced::Action::Resize(size));
    }
    fn scale(&mut self, factor: f32) {
        let _ = self.update(advanced::Action::SetScaleFactor(factor));
    }
    fn set_remote(&mut self, enabled: bool) {
        assert!(self.set_remote_content(enabled));
    }
    fn tick(&mut self) -> Task {
        self.update(advanced::Action::UpdateAll)
    }
    fn page_arrives(&mut self, id: ViewId, url: &str, result: FetchHtmlResult, epoch: u64) {
        let action = advanced::Action::FetchComplete(id, url.into(), result, epoch);
        let _ = self.update(action);
    }
    fn image_arrives(
        &mut self,
        id: ViewId,
        src: &str,
        result: Result<Vec<u8>, String>,
        epoch: u64,
    ) {
        let action = advanced::Action::ImageFetchComplete(id, src.into(), result, false, epoch);
        let _ = self.update(action);
    }
    fn url(&self, id: ViewId) -> String {
        self.url_for(id).unwrap().to_string()
    }
    fn title(&self, id: ViewId) -> String {
        self.title_for(id).unwrap().to_string()
    }
}

macro_rules! on_both {
    ($($name:ident)*) => {
        mod in_basic {
            $(#[test] fn $name() { super::$name::<super::Basic>(); })*
        }
        mod in_advanced {
            $(#[test] fn $name() { super::$name::<super::Advanced>(); })*
        }
    };
}

on_both! {
    slow_page_does_not_replace_a_newer_one
    page_changes_as_a_whole
    failed_page_shows_an_error
    late_images_are_dropped
    images_show_when_the_last_one_ends
    images_show_after_a_second
    images_wait_longer_on_a_slow_page
    background_view_shows_its_images
    image_limit_is_per_view_and_page
    closing_during_a_fetch
    refresh_while_loading_fetches_the_pending_page
    refresh_fetches_a_url_again
    refresh_of_html_stays_local
    engine_with_url_support_navigates_itself
    callbacks_run_after_the_action
    url_and_title_without_callbacks
    link_goes_through_the_mapper
    link_without_a_mapper_is_followed
    link_found_on_a_tick
    link_on_the_same_page_scrolls
    fragment_is_scrolled_to
    without_a_mapper_images_are_dropped
    remote_content_off_stops_images_at_once
    remote_content_on_needs_a_new_load
    remote_content_on_spares_the_page_being_left
    session_without_a_tick
    new_scale_renders_at_once
    observed_scale_wins
    copy_key_copies_once_per_press
    clipboard_requests_are_answered
    late_paste_is_dropped
    one_view_has_the_focus
    view_nothing_shows_loses_the_focus
    closed_view_loses_the_focus
}

const A: &str = "https://a.example/";
const B: &str = "https://b.example/";

fn html(html: &str) -> PageType {
    PageType::Html(html.to_string())
}

fn mapped<W: Webview>() -> W {
    W::new().with_mapper(&Log::default())
}

/// A view that shows page A.
fn showing_a<W: Webview>(webview: &mut W) -> ViewId {
    let id = webview.create(PageType::Url(A.into()));
    let epoch = webview.epoch(id);
    webview.page(id, A, "page a", epoch);
    assert_eq!(webview.view(id).html, "page a");
    id
}

fn slow_page_does_not_replace_a_newer_one<W: Webview>() {
    let mut webview = mapped::<W>();
    let id = webview.create(html("start"));
    let _ = webview.go_to(id, A);
    let epoch_a = webview.epoch(id);
    let _ = webview.go_to(id, B);
    let epoch_b = webview.epoch(id);

    webview.page(id, B, "page b", epoch_b);
    webview.page(id, A, "page a", epoch_a);
    assert_eq!(webview.view(id).html, "page b");
    assert_eq!(webview.url(id), B);

    let _ = webview.go_to(id, A);
    let epoch_a = webview.epoch(id);
    let _ = webview.go_to(id, B);
    webview.page(id, A, "page a", epoch_a);
    assert_eq!(webview.view(id).html, "page b");
    assert_eq!(webview.load(id).pending.as_deref(), Some(B));
}

fn page_changes_as_a_whole<W: Webview>() {
    let mut webview = mapped::<W>();
    let id = showing_a(&mut webview);
    assert_eq!(webview.go_to(id, B).units(), 1);
    assert_eq!(webview.view(id).url, A);
    assert_eq!(webview.view(id).html, "page a");
    assert_eq!(webview.url(id), A);

    let css = HashMap::from([("a.css".to_string(), "p{}".to_string())]);
    let epoch = webview.epoch(id);
    let redirected = "https://b.example/new";
    webview.page_arrives(id, redirected, Ok(("page b".into(), css.clone())), epoch);
    assert_eq!(webview.view(id).url, redirected);
    assert_eq!(webview.view(id).html, "page b");
    assert_eq!(webview.view(id).css, css);
    assert_eq!(webview.url(id), redirected);
}

fn failed_page_shows_an_error<W: Webview>() {
    let mut webview = mapped::<W>();
    let id = showing_a(&mut webview);
    webview.view(id).css = HashMap::from([(String::new(), String::new())]);
    let _ = webview.go_to(id, B);
    let epoch = webview.epoch(id);
    webview.page_arrives(id, B, Err("<timed out>".into()), epoch);
    assert_eq!(webview.url(id), B);
    assert!(webview.view(id).html.contains("&lt;timed out&gt;"));
    assert!(webview.view(id).css.is_empty());
    assert!(webview.load(id).pending.is_none());

    webview.page_arrives(
        id,
        "https://me:hunter2@b.example/",
        Err("x".into()),
        epoch + 1,
    );
    assert!(webview.view(id).html.contains("<p>https://b.example/</p>"));
}

fn late_images_are_dropped<W: Webview>() {
    let mut webview = mapped::<W>();
    let id = showing_a(&mut webview);
    assert_eq!(webview.find_images(id, 1), 1);
    let shown = webview.epoch(id);
    let _ = webview.go_to(id, B);
    assert_eq!(webview.find_images(id, 1), 1);
    let waiting = webview.epoch(id);

    webview.page(id, B, "page b", waiting);
    assert_eq!(webview.find_images(id, 1), 1);
    webview.image(id, "of a", shown);
    webview.image(id, "of a, requested while b was loading", waiting);
    assert!(webview.view(id).staged.is_empty());
    assert_eq!(webview.load(id).inflight, 1);

    let epoch = webview.epoch(id);
    webview.image(id, "of b", epoch);
    let _ = webview.tick();
    assert_eq!(webview.view(id).shown, ["of b"]);
}

fn images_show_when_the_last_one_ends<W: Webview>() {
    let mut webview = mapped::<W>();
    let id = webview.create(html("page"));
    let other = webview.create(html("other"));
    webview.find_images(id, 3);
    webview.find_images(other, 1);
    let epoch = webview.epoch(id);

    webview.image(id, "1", epoch);
    webview.image(id, "2", epoch);
    let _ = webview.tick();
    assert!(webview.view(id).shown.is_empty());

    webview.image_arrives(id, "3", Err("404".into()), epoch);
    let _ = webview.tick();
    assert_eq!(webview.view(id).shown, ["1", "2"]);
    assert_eq!(webview.load(other).inflight, 1);
}

fn images_show_after_a_second<W: Webview>() {
    let mut webview = mapped::<W>();
    let id = webview.create(html("page"));
    webview.find_images(id, 2);
    let epoch = webview.epoch(id);
    webview.image(id, "1", epoch);
    let _ = webview.tick();
    assert!(webview.view(id).shown.is_empty());

    let since = webview.load(id).staged_since.as_mut().unwrap();
    *since = since.checked_sub(FLUSH_DELAY).unwrap();
    let _ = webview.tick();
    assert_eq!(webview.view(id).shown, ["1"]);
    assert!(webview.load(id).staged_since.is_none());
}

fn images_wait_longer_on_a_slow_page<W: Webview>() {
    let mut webview = mapped::<W>();
    let id = webview.create(html("page"));
    webview.find_images(id, 3);
    let epoch = webview.epoch(id);
    webview.view(id).flush_time = Duration::from_millis(300);
    for (src, waited, shown) in [("1", 1, 1), ("2", 1, 1), ("2", 60, 2)] {
        webview.image(id, src, epoch);
        webview.load(id).inflight = 1;
        let since = webview.load(id).staged_since.as_mut().unwrap();
        *since = since.checked_sub(Duration::from_secs(waited)).unwrap();
        let _ = webview.tick();
        webview.view(id).shown.dedup();
        assert_eq!(webview.view(id).shown.len(), shown, "after {waited} s");
    }
}

fn background_view_shows_its_images<W: Webview>() {
    let mut webview = mapped::<W>();
    let background = webview.create(html("page"));
    webview.find_images(background, 1);
    webview.create(html("in front"));
    let epoch = webview.epoch(background);
    webview.image(background, "1", epoch);
    let _ = webview.tick();
    assert_eq!(webview.view(background).shown, ["1"]);
}

fn image_limit_is_per_view_and_page<W: Webview>() {
    let mut webview = mapped::<W>();
    let first = showing_a(&mut webview);
    let second = webview.create(html("second"));
    assert_eq!(webview.find_images(first, MAX_IMAGES + 1), MAX_IMAGES);
    assert_eq!(webview.find_images(second, 1), 1);
    assert_eq!(webview.find_images(first, 1), 0);
    let budget = Arc::clone(&webview.load(first).budget);
    assert!(!Arc::ptr_eq(&budget, &webview.load(second).budget));

    let _ = webview.go_to(first, B);
    let epoch = webview.epoch(first);
    webview.page(first, B, "page b", epoch);
    assert_eq!(webview.find_images(first, 1), 1);
    assert!(!Arc::ptr_eq(&budget, &webview.load(first).budget));
}

fn closing_during_a_fetch<W: Webview>() {
    let mut webview = mapped::<W>();
    let other = webview.create(html("other"));
    let id = showing_a(&mut webview);
    webview.find_images(id, 1);
    let images = webview.epoch(id);
    let _ = webview.go_to(id, B);
    let page = webview.epoch(id);

    webview.close(id);
    webview.image(id, "1", images);
    webview.page(id, B, "page b", page);
    webview.page(id, B, "page b", 0);
    assert_eq!(webview.loads().keys().collect::<Vec<_>>(), [&other]);
    assert_eq!(webview.engine().views.len(), 1);
    assert_eq!(webview.view(other).html, "other");
}

fn refresh_while_loading_fetches_the_pending_page<W: Webview>() {
    let mut webview = mapped::<W>();
    let id = webview.create(PageType::Url(A.into()));
    assert_eq!(webview.refresh(id).units(), 1);
    assert_eq!(webview.view(id).refreshes, 0);
    let epoch = webview.epoch(id);
    webview.page(id, A, "page a", epoch);
    assert_eq!(webview.view(id).html, "page a");

    let _ = webview.go_to(id, B);
    assert_eq!(webview.refresh(id).units(), 1);
    assert_eq!(webview.load(id).pending.as_deref(), Some(B));
}

fn refresh_fetches_a_url_again<W: Webview>() {
    let mut webview = mapped::<W>();
    let id = showing_a(&mut webview);
    assert_eq!(webview.refresh(id).units(), 1);
    assert_eq!(webview.load(id).pending.as_deref(), Some(A));
    let epoch = webview.epoch(id);
    webview.page(id, A, "newer page a", epoch);
    assert_eq!(webview.view(id).html, "newer page a");
    assert_eq!(webview.view(id).refreshes, 0);
}

fn refresh_of_html_stays_local<W: Webview>() {
    let mut webview = mapped::<W>();
    let id = webview.create(html("page"));
    webview.find_images(id, 1);
    let epoch = webview.epoch(id);
    assert_eq!(webview.refresh(id).units(), 0);
    assert_eq!(webview.view(id).refreshes, 1);
    webview.image(id, "from before", epoch);
    assert!(webview.view(id).staged.is_empty());
}

fn engine_with_url_support_navigates_itself<W: Webview>() {
    let mut webview = mapped::<W>();
    webview.engine().native_urls = true;
    let id = webview.create(PageType::Url(A.into()));
    assert_eq!(webview.view(id).url, A);
    assert_eq!(webview.go_to(id, B).units(), 0);
    assert_eq!(webview.url(id), B);
    assert_eq!(webview.refresh(id).units(), 0);
    assert_eq!(webview.view(id).refreshes, 1);
}

fn callbacks_run_after_the_action<W: Webview>() {
    let log = Log::default();
    let mut webview = mapped::<W>().with_callbacks(&log);
    let id = showing_a(&mut webview);
    assert_eq!(
        log.lock().unwrap()[..],
        [format!("url {A}"), "title of page a".into()]
    );

    log.lock().unwrap().clear();
    let _ = webview.go_to(id, B);
    assert!(log.lock().unwrap().is_empty());
    let epoch = webview.epoch(id);
    webview.page(id, B, "page b", epoch);
    let _ = webview.tick();
    assert_eq!(
        log.lock().unwrap()[..],
        [format!("url {B}"), "title of page b".into()]
    );
}

fn url_and_title_without_callbacks<W: Webview>() {
    let mut webview = mapped::<W>();
    let id = showing_a(&mut webview);
    assert_eq!(webview.url(id), A);
    assert_eq!(webview.title(id), "title of page a");
}

fn link_goes_through_the_mapper<W: Webview>() {
    let log = Log::default();
    let mut webview = W::new().with_mapper(&log);
    let id = showing_a(&mut webview);
    for input in [W::click, W::press_key] {
        webview.view(id).clicked = Some("/next".into());
        input(&mut webview, id);
        let action = log.lock().unwrap().pop();
        assert_eq!(action.as_deref(), Some("go to https://a.example/next"));
        assert!(webview.load(id).pending.is_none());
    }
}

fn link_without_a_mapper_is_followed<W: Webview>() {
    for input in [W::click, W::press_key] {
        let mut webview = W::new();
        webview.engine().native_urls = true;
        let id = webview.create(PageType::Url(A.into()));
        webview.view(id).clicked = Some(B.into());
        input(&mut webview, id);
        assert_eq!(webview.view(id).url, B);
    }
}

/// Servo and CEF report links to a new window this way.
fn link_found_on_a_tick<W: Webview>() {
    for mapped in [true, false] {
        let log = Log::default();
        let mut webview = W::new();
        if mapped {
            webview = webview.with_mapper(&log);
        }
        webview.engine().native_urls = true;
        let id = webview.create(PageType::Url(A.into()));
        for link in ["file:///etc/passwd", "javascript:x", "data:,x", "/x", ""] {
            webview.view(id).clicked = Some(link.into());
            assert_eq!(webview.tick().units(), 0, "{link}");
        }
        assert_eq!(webview.view(id).url, A);
        // The first one is on the page that is shown.
        for link in ["https://a.example/#part", B] {
            webview.view(id).clicked = Some(link.into());
            let _ = webview.tick();
            let _ = webview.tick();
            if mapped {
                assert_eq!(log.lock().unwrap()[..], [format!("go to {link}")]);
                assert_eq!(webview.view(id).url, A);
                log.lock().unwrap().clear();
            } else {
                assert_eq!(webview.view(id).url, link);
            }
        }
    }
}

#[test]
fn link_of_a_background_view() {
    let log = Log::default();
    let mut webview = Basic::new().with_mapper(&log);
    webview.engine().native_urls = true;
    let first = webview.create(PageType::Url(A.into()));
    let second = webview.create(PageType::Url(A.into()));
    webview.engine().view(first).clicked = Some(B.into());
    let _ = webview.tick();
    webview.show(first);
    let _ = webview.tick();
    assert!(log.lock().unwrap().is_empty());

    // In `advanced`, the action tells which view it's about.
    let mut webview = Advanced::new();
    webview.engine().native_urls = true;
    for _ in [first, second] {
        webview.create(PageType::Url(A.into()));
    }
    webview.engine().view(first).clicked = Some(B.into());
    let _ = webview.update(advanced::Action::Update(second));
    assert_eq!(webview.engine().view(first).url, B);
}

fn link_on_the_same_page_scrolls<W: Webview>() {
    let log = Log::default();
    let mut webview = W::new().with_mapper(&log);
    let id = showing_a(&mut webview);
    webview.view(id).clicked = Some("#part".into());
    webview.click(id);
    assert_eq!(webview.view(id).scrolled_to.as_deref(), Some("part"));
    assert!(log.lock().unwrap().is_empty());
}

fn fragment_is_scrolled_to<W: Webview>() {
    let mut webview = mapped::<W>();
    let id = webview.create(PageType::Url(A.into()));
    let epoch = webview.epoch(id);
    webview.page(id, "https://a.example/#part", "page a", epoch);
    assert_eq!(webview.view(id).scrolled_to.as_deref(), Some("part"));
}

fn without_a_mapper_images_are_dropped<W: Webview>() {
    let mut webview = W::new();
    let id = webview.create(html("page"));
    assert_eq!(webview.find_images(id, 1), 0);
    assert!(webview.view(id).wanted.is_empty());
    assert_eq!(webview.load(id).inflight, 0);
}

fn remote_content_off_stops_images_at_once<W: Webview>() {
    let mut webview = mapped::<W>();
    let id = showing_a(&mut webview);
    let background = webview.create(html("page"));
    webview.view(id).wanted.push("found before".into());
    webview.set_remote(false);
    assert_eq!(webview.find_images(id, 1), 0);
    assert_eq!(webview.find_images(background, 1), 0);
    // Neither page started loading since.
    webview.view(id).wanted.push("found while off".into());
    webview.set_remote(true);
    assert_eq!(webview.find_images(id, 1), 0);
    assert_eq!(webview.find_images(background, 1), 0);
}

#[test]
fn reported_url_has_no_credentials() {
    let reported = |url: &str| without_credentials(url.to_string());
    assert_eq!(
        reported("https://bank.example@evil.example/a@b"),
        "https://evil.example/a@b"
    );
    for url in ["https://a.example/x@y", "about:blank", "http://["] {
        assert_eq!(reported(url), url);
    }
}

fn remote_content_on_needs_a_new_load<W: Webview>() {
    let mut webview = mapped::<W>();
    webview.set_remote(false);
    let mail = webview.create(html("mail <img>"));
    let url = webview.create(PageType::Url(A.into()));
    webview.set_remote(true);
    // The page was requested while it was off, and arrives after.
    let epoch = webview.epoch(url);
    webview.page(url, A, "page a", epoch);
    let other = webview.create(html("other"));
    assert_eq!(webview.find_images(mail, 1), 0);
    assert_eq!(webview.find_images(url, 1), 0);
    assert_eq!(webview.find_images(other, 1), 1);

    let _ = webview.refresh(mail);
    assert_eq!(webview.find_images(mail, 1), 1);
    let _ = webview.refresh(url);
    let epoch = webview.epoch(url);
    webview.page(url, A, "page a", epoch);
    assert_eq!(webview.find_images(url, 1), 1);
}

fn remote_content_on_spares_the_page_being_left<W: Webview>() {
    let mut webview = mapped::<W>();
    webview.set_remote(false);
    let id = webview.create(html("mail <img>"));
    webview.set_remote(true);
    let _ = webview.go_to(id, A);
    assert_eq!(webview.find_images(id, 1), 0);
    let epoch = webview.epoch(id);
    webview.page(id, A, "page a", epoch);
    assert_eq!(webview.find_images(id, 1), 1);
}

#[cfg(feature = "blitz")]
#[test]
fn blitz_page_requested_while_remote_content_was_off() {
    use crate::fetch::tests::{send, serve};

    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _guard = runtime.enter();
    let requests = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&requests);
    let server = serve(move |_, _, stream| {
        counter.fetch_add(1, Ordering::Relaxed);
        send(stream, "200 OK", "", "");
    });
    let mut webview = basic::WebView::<crate::Blitz, String>::new().on_action(|_| String::new());
    let arrive = |webview: &mut basic::WebView<crate::Blitz, String>| {
        let id = webview.engine.view_ids()[0];
        let epoch = webview.loads[&id].epoch;
        let html = format!("<img src='{server}a.png'>");
        let result = Ok((html, HashMap::new()));
        let _ = webview.update(basic::Action::FetchComplete(id, A.into(), result, epoch));
        while runtime.metrics().num_alive_tasks() > 0 {
            std::thread::sleep(Duration::from_millis(5));
        }
        requests.load(Ordering::Relaxed)
    };

    assert!(webview.set_remote_content(false));
    let _ = webview.update(basic::Action::CreateView(PageType::Url(A.into())));
    let _ = webview.update(basic::Action::ChangeView(0));
    assert!(webview.set_remote_content(true));
    assert_eq!(arrive(&mut webview), 0);
    let _ = webview.update(basic::Action::Refresh);
    assert_eq!(arrive(&mut webview), 1);
}

fn session_without_a_tick<W: Webview>() {
    let mut webview = mapped::<W>();
    let id = webview.create(html("mail <img>"));
    webview.resize(Size::new(300, 200));
    webview.scale(2.0);
    webview.click(id);
    webview.press_key(id);
    // A refresh starts counting again.
    assert!(!webview.view(id).wanted.is_empty());
    assert_eq!(webview.load(id).fetched, 0);
    let _ = webview.refresh(id);
    assert_eq!(webview.title(id), "title of mail <img>");
    assert!(!webview.view(id).wanted.is_empty());
    assert_eq!(webview.load(id).fetched, 0);

    let _ = webview.go_to(id, A);
    let epoch = webview.epoch(id);
    webview.page(id, A, "page a <img>", epoch);
    webview.click(id);
    assert_eq!(webview.title(id), "title of page a <img>");
    assert_eq!(webview.view(id).wanted.len(), 1);
    assert_eq!(webview.load(id).fetched, 0);
}

/// `basic` alone also renders at once after creating, changing and resizing.
#[test]
fn basic_renders_without_a_tick() {
    let mut webview = Basic::default();
    let _ = webview.update(basic::Action::CreateView(html("mail")));
    assert_eq!(webview.engine.view(0).renders, 1);
    webview.engine.view(0).dirty = true;
    let _ = webview.update(basic::Action::ChangeView(0));
    assert_eq!(webview.engine.view(0).renders, 2);
    assert_eq!(webview.current_title(), "title of mail");
    webview.resize(Size::new(300, 200));
    assert_eq!(webview.engine.view(0).renders, 3);
    webview.resize(Size::new(300, 200));
    assert_eq!(webview.engine.view(0).renders, 3);
}

#[test]
fn advanced_reports_a_view_when_it_is_created() {
    let log = Log::default();
    let mut webview = Advanced::new().with_callbacks(&log);
    webview.engine.native_urls = true;
    webview.create(PageType::Url(A.into()));
    assert_eq!(log.lock().unwrap()[..], [format!("url {A}")]);
}

#[test]
fn advanced_updates_images_with_a_single_view_too() {
    let mut webview = mapped::<Advanced>();
    let id = webview.create(html("<img>"));
    assert_eq!(webview.update(advanced::Action::Update(id)).units(), 1);
    webview.image(id, "1", 0);
    let _ = webview.update(advanced::Action::Update(id));
    assert_eq!(webview.engine.view(id).shown, ["1"]);
}

fn new_scale_renders_at_once<W: Webview>() {
    let mut webview = W::new();
    let id = webview.create(html("mail"));
    let renders = webview.view(id).renders;
    webview.scale(2.0);
    assert_eq!(webview.view(id).renders, renders + 1);
    webview.scale(2.0);
    assert_eq!(webview.view(id).renders, renders + 1);
}

/// The window scale queried from iced lacks the app's own factor.
fn observed_scale_wins<W: Webview>() {
    let mut webview = W::new();
    let id = webview.create(html("mail"));
    webview
        .observer()
        .store(1.5f32.to_bits(), Ordering::Relaxed);
    webview.scale(1.5);
    let renders = webview.view(id).renders;
    webview.scale(1.0);
    assert_eq!(webview.view(id).renders, renders);
    // Only the widget compares the scale. Another window can have stored a different one.
    webview.observer().store(3f32.to_bits(), Ordering::Relaxed);
    let _ = webview.tick();
    assert_eq!(webview.view(id).renders, renders);
}

use keyboard::key::{Code, Physical};

fn press(
    character: &str,
    code: Code,
    modifiers: keyboard::Modifiers,
    repeat: bool,
) -> keyboard::Event {
    let key = keyboard::Key::Character(character.into());
    keyboard::Event::KeyPressed {
        modified_key: key.clone(),
        key,
        physical_key: Physical::Code(code),
        location: keyboard::Location::Standard,
        modifiers,
        text: None,
        repeat,
    }
}

fn copy_key_copies_once_per_press<W: Webview>() {
    let command = keyboard::Modifiers::COMMAND;
    let log = Log::default();
    let mut webview = W::new().with_callbacks(&log);
    let id = webview.create(html("mail"));
    log.lock().unwrap().clear();
    let copies = || std::mem::take(&mut *log.lock().unwrap());

    let _ = webview.key(id, press("c", Code::KeyC, command, false));
    assert!(copies().is_empty(), "nothing is selected");

    webview.view(id).selected = Some("text".into());
    let _ = webview.key(id, press("c", Code::KeyC, command, false));
    let _ = webview.key(id, press("c", Code::KeyC, command, true));
    assert_eq!(copies(), ["copy text"]);
    let _ = webview.key(id, press("\u{441}", Code::KeyC, command, false));
    assert_eq!(copies(), ["copy text"], "Cyrillic layout");
    let _ = webview.key(
        id,
        press("c", Code::KeyC, keyboard::Modifiers::empty(), false),
    );
    let _ = webview.key(id, press("v", Code::KeyV, command, false));
    assert!(copies().is_empty());
    assert_eq!(webview.view(id).keys, 6, "the engine gets every key");

    webview.copy(id);
    assert_eq!(copies(), ["copy text"]);
}

fn clipboard_requests_are_answered<W: Webview>() {
    let copy = || press("c", Code::KeyC, keyboard::Modifiers::COMMAND, false);
    let requests: [fn() -> ClipboardRequest; 3] = [
        || ClipboardRequest::Copy("text".into()),
        || ClipboardRequest::Cut(1, "text".into()),
        || ClipboardRequest::Paste(1),
    ];
    // Whether the app set `on_copy` and `on_action`, and how often iced's clipboard is used.
    for (on_copy, on_action, expected) in [
        (true, true, [0, 0, 1]),
        (true, false, [0, 0, 0]),
        (false, true, [1, 1, 1]),
        (false, false, [1, 1, 0]),
    ] {
        let log = Log::default();
        let mut webview = W::new();
        if on_copy {
            webview = webview.with_callbacks(&log);
        }
        if on_action {
            webview = webview.with_mapper(&log);
        }
        let id = webview.create(html("mail"));
        webview.view(id).selected = Some("other text".into());
        log.lock().unwrap().clear();
        let used = requests.map(|request| {
            webview.view(id).request = Some(request());
            webview.key(id, copy()).units()
        });
        assert_eq!(used, expected, "{on_copy} {on_action}");
        let copied = if on_copy { 2 } else { 0 };
        assert_eq!(log.lock().unwrap()[..], vec!["copy text"; copied]);
        assert_eq!(webview.view(id).pasted.len(), 0);

        // Only a key gives a page access to the clipboard.
        webview.view(id).request = Some(ClipboardRequest::Paste(1));
        webview.click(id);
        assert_eq!(webview.tick().units(), 0);
    }
}

fn late_paste_is_dropped<W: Webview>() {
    let mut webview = mapped::<W>();
    let text = || PastedText::from_clipboard("text");
    let other = webview.create(html("other"));
    let id = showing_a(&mut webview);
    let epoch = webview.epoch(id);
    webview.paste(id, 7, epoch, text());
    webview.paste(id, 7, epoch, PastedText::restored("cut"));
    assert_eq!(webview.view(id).pasted, ["7 text", "7 cut restored"]);

    let _ = webview.refresh(id);
    webview.paste(id, 7, epoch, text());
    webview.paste(id, 7, epoch, PastedText::restored("cut"));
    let epoch = webview.epoch(id);
    webview.page(id, A, "page a", epoch);
    webview.paste(id, 7, epoch, text());
    let epoch = webview.epoch(id);
    let _ = webview.go_to(id, B);
    webview.paste(id, 7, epoch, text());
    assert_eq!(webview.view(id).pasted.len(), 2);

    let epoch = webview.epoch(id);
    webview.close(id);
    webview.paste(id, 7, epoch, text());
    assert!(webview.view(other).pasted.is_empty());
}

#[test]
fn pasted_text_is_cut_and_never_printed() {
    // One byte more, so that the limit is inside of an emoji.
    let long = "a".to_string() + &"\u{1f600}".repeat(1024 * 1024 / 4);
    let text = PastedText::from_clipboard(&long);
    assert_eq!(text.text.len(), MAX_PASTE - 3);
    assert!(long.starts_with(&*text.text));

    let secret = PastedText::from_clipboard("hunter2");
    let expected = "Paste(1, 2, 3, PastedText(7 bytes))";
    let printed = format!("{:?}", basic::Action::Paste(1, 2, 3, secret.clone()));
    assert_eq!(printed, expected);
    let printed = format!("{:#?}", advanced::Action::Paste(1, 2, 3, secret));
    assert!(!printed.contains("hunter2"), "{printed}");
}

#[test]
fn printed_actions_have_no_credentials() {
    let url = "https://me:hunter2@a.example/x";
    let parsed = Url::parse(url).unwrap();
    let html = "<a href='https://me:hunter2@a.example/'>".to_string();
    let modifiers = keyboard::Event::ModifiersChanged(keyboard::Modifiers::SHIFT);
    let released = keyboard::Event::KeyReleased {
        key: keyboard::Key::Character("h".into()),
        modified_key: keyboard::Key::Character("h".into()),
        physical_key: keyboard::key::Physical::Code(keyboard::key::Code::KeyH),
        location: keyboard::Location::Standard,
        modifiers: keyboard::Modifiers::empty(),
    };
    let css = HashMap::from([(url.to_string(), String::new())]);
    macro_rules! printed {
        ($webview:ident, $go_to_url:expr) => {{
            use $webview::Action;
            [
                $go_to_url,
                Action::CreateView(PageType::Url(url.into())),
                Action::CreateView(PageType::Html(html.clone())),
                Action::FetchComplete(1, url.into(), Ok((html.clone(), css.clone())), 2),
                Action::FetchComplete(1, url.into(), Err("timed out".into()), 2),
                Action::ImageFetchComplete(1, url.into(), Ok(b"image".to_vec()), true, 2),
            ]
            .map(|action| {
                assert!(!format!("{action:#?}").contains("hunter2"));
                format!("{action:?}")
            })
        }};
    }
    let rest = [
        "CreateView(Url(\"https://a.example/x\"))",
        "CreateView(Html(40))",
        "FetchComplete(1, \"https://a.example/x\", Ok(40), 2)",
        "FetchComplete(1, \"https://a.example/x\", Err(\"timed out\"), 2)",
        "ImageFetchComplete(1, \"https://a.example/x\", Ok(5), true, 2)",
    ];
    let basic = printed!(basic, Action::GoToUrl(parsed.clone()));
    assert_eq!(basic[0], "GoToUrl(\"https://a.example/x\")");
    assert_eq!(basic[1..], rest);
    let advanced = printed!(advanced, Action::GoToUrl(7, parsed.clone()));
    assert_eq!(advanced[0], "GoToUrl(7, \"https://a.example/x\")");
    assert_eq!(advanced[1..], rest);
    for (event, basic, advanced) in [
        (
            released,
            "SendKeyboardEvent(\"released\")",
            "SendKeyboardEvent(7, \"released\")",
        ),
        (
            modifiers,
            "SendKeyboardEvent(\"modifiers\")",
            "SendKeyboardEvent(7, \"modifiers\")",
        ),
    ] {
        let action = basic::Action::SendKeyboardEvent(event.clone());
        assert_eq!(format!("{action:?}"), basic);
        let action = advanced::Action::SendKeyboardEvent(7, event);
        assert_eq!(format!("{action:?}"), advanced);
    }
}

/// What the engine was told since the last call.
fn told<W: Webview>(webview: &mut W) -> Vec<(ViewId, bool)> {
    std::mem::take(&mut webview.engine().focus)
}

fn one_view_has_the_focus<W: Webview>() {
    let mut webview = W::new();
    let claim = webview.focus().claim();
    let first = webview.create(html("first"));
    webview.engine().native_urls = true;
    let second = webview.create(PageType::Url(A.into()));
    assert_eq!(told(&mut webview), [(first, false), (second, false)]);

    webview.set_focus(first, true);
    webview.set_focus(first, true);
    webview.set_focus(second, true);
    // The widget of the first view can be later in the tree.
    webview.set_focus(first, false);
    let _ = webview.tick();
    let expected = [(first, true), (first, false), (second, true)];
    assert_eq!(told(&mut webview), expected);
    drop(claim);
    webview.set_focus(second, false);
    webview.set_focus(second, false);
    assert_eq!(told(&mut webview), [(second, false)]);
}

fn view_nothing_shows_loses_the_focus<W: Webview>() {
    let mut webview = W::new();
    let id = webview.create(html("page"));
    let claim = webview.focus().claim();
    webview.set_focus(id, true);
    let _ = webview.tick();
    told(&mut webview);
    drop(claim);
    let _ = webview.tick();
    let _ = webview.tick();
    assert_eq!(told(&mut webview), [(id, false)]);
}

fn closed_view_loses_the_focus<W: Webview>() {
    let mut webview = W::new();
    let _claim = webview.focus().claim();
    let id = webview.create(html("page"));
    webview.set_focus(id, true);
    told(&mut webview);
    webview.close(id);
    assert_eq!(told(&mut webview), [(id, false)]);
    let next = webview.create(html("next"));
    assert_eq!(told(&mut webview), [(next, false)]);
}

#[test]
fn changing_the_view_moves_the_focus() {
    let mut webview = Basic::new();
    let _claim = webview.focus().claim();
    let first = webview.create(html("first"));
    let second = webview.create(html("second"));
    told(&mut webview);
    webview.show(first);
    assert_eq!(told(&mut webview), []);
    webview.set_focus(first, true);
    webview.show(second);
    let expected = [(first, true), (first, false), (second, true)];
    assert_eq!(told(&mut webview), expected);
}

/// Views next to each other, 100 pixels wide, in iced's widget tree.
struct Screen {
    renderer: iced::Renderer,
    trees: Vec<Tree>,
}

impl Screen {
    fn new() -> Self {
        let settings = renderer::Settings::default();
        let renderer = <iced::Renderer as Headless>::new(settings, Some("vello-cpu"));
        Self {
            renderer: iced::futures::executor::block_on(renderer).unwrap(),
            trees: Vec::new(),
        }
    }

    /// Shows these views, and passes on what they publish. Returns whether one captured the event.
    fn send<E: Engine + Default>(
        &mut self,
        webview: &mut advanced::WebView<E, String>,
        views: &[ViewId],
        event: Event,
        x: f32,
    ) -> bool {
        let cursor = mouse::Cursor::Available(Point::new(x, 50.0));
        let mut bus = shell::Bus::new();
        let mut shell = Shell::new(&iced::window::Headless, shell::Waker::noop(), &mut bus);
        self.trees.truncate(views.len());
        for (index, &id) in views.iter().enumerate() {
            let mut view: iced::Element<'_, advanced::Action> = webview.view(id);
            if index == self.trees.len() {
                self.trees.push(Tree::new(&view));
            }
            let tree = &mut self.trees[index];
            tree.diff(&mut view);
            let layout = Layout::new(iced::Size::new(100.0, 100.0));
            let layout = layout.move_to(Point::new(index as f32 * 100.0, 0.0));
            let bounds = layout.bounds();
            view.update(
                tree,
                &event,
                layout,
                cursor,
                &self.renderer,
                &mut shell,
                &bounds,
            );
        }
        let captured = shell.is_event_captured();
        for action in bus {
            let _ = webview.update(action);
        }
        captured
    }

    fn click<E: Engine + Default>(
        &mut self,
        webview: &mut advanced::WebView<E, String>,
        views: &[ViewId],
        x: f32,
    ) {
        let button = mouse::Button::Left;
        for event in [
            mouse::Event::ButtonPressed(button),
            mouse::Event::ButtonReleased(button),
        ] {
            self.send(webview, views, Event::Mouse(event), x);
        }
    }
}

#[test]
fn focus_moves_between_widgets_of_one_view() {
    let mut webview = Advanced::new();
    let id = webview.create(html("page"));
    told(&mut webview);
    let mut screen = Screen::new();
    let views = [id, id];
    // To the widget before and to the one after.
    for x in [150.0, 50.0, 150.0] {
        screen.click(&mut webview, &views, x);
        assert_eq!(webview.focus.view, Some(id), "{x}");
    }
    assert_eq!(told(&mut webview), [(id, true)]);
    screen.click(&mut webview, &views, 500.0);
    assert_eq!(told(&mut webview), [(id, false)]);
}

#[test]
fn focus_follows_the_widgets() {
    let mut webview = Advanced::new();
    let first = webview.create(html("first"));
    let second = webview.create(html("second"));
    told(&mut webview);
    let mut screen = Screen::new();
    let views = [first, second];
    for (x, expected) in [
        (50.0, [(first, true)].as_slice()),
        (150.0, &[(first, false), (second, true)]),
        (50.0, &[(second, false), (first, true)]),
    ] {
        screen.click(&mut webview, &views, x);
        assert_eq!(told(&mut webview), expected);
    }
    let window = |event| Event::Window(event);
    screen.send(
        &mut webview,
        &views,
        window(iced::window::Event::Unfocused),
        0.0,
    );
    assert_eq!(told(&mut webview), [(first, false)]);
    screen.send(
        &mut webview,
        &views,
        window(iced::window::Event::Focused),
        0.0,
    );
    assert_eq!(told(&mut webview), [(first, true)]);

    screen.click(&mut webview, &views, 150.0);
    told(&mut webview);
    let redraw = iced::window::Event::RedrawRequested(Instant::now());
    screen.send(&mut webview, &[first], window(redraw), 0.0);
    assert_eq!(told(&mut webview), [(second, false)]);
}

/// Before its page arrives, too.
#[cfg(feature = "litehtml")]
#[test]
fn tab_leaves_a_view_in_litehtml() {
    let mut webview = advanced::WebView::<crate::Litehtml, String>::new();
    let _ = webview.update(advanced::Action::CreateView(PageType::Url(A.into())));
    let views = webview.engine.view_ids();
    let mut screen = Screen::new();
    screen.click(&mut webview, &views, 50.0);
    assert_eq!(webview.focus.view, Some(views[0]));
    let key = keyboard::Key::Named(keyboard::key::Named::Tab);
    let tab = keyboard::Event::KeyPressed {
        modified_key: key.clone(),
        key,
        physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Tab),
        location: keyboard::Location::Standard,
        modifiers: keyboard::Modifiers::empty(),
        text: None,
        repeat: false,
    };
    assert!(!screen.send(&mut webview, &views, Event::Keyboard(tab), 50.0));
}

/// `subscription()` with litehtml in both webviews: it ends with the work.
#[cfg(feature = "litehtml")]
mod subscription {
    use super::*;
    use crate::Litehtml;

    macro_rules! in_webview {
        ($name:ident, $webview:ident, $update:expr, $show:expr, $go_to:expr) => {
            #[test]
            fn $name() {
                type Web = $webview::WebView<Litehtml, String>;
                let open = |mut web: Web, page: &str| {
                    let _ = web.update($webview::Action::CreateView(html(page)));
                    let id = web.engine.view_ids()[0];
                    $show(&mut web);
                    (web, id)
                };
                let images = |count| -> String {
                    let image = |i| format!("<img src='https://a.example/{i}.png'>");
                    (0..count).map(image).collect()
                };
                let mapped = || Web::new().on_action(|_| String::new());
                let arrive = |web: &mut Web, id: ViewId| {
                    let (src, epoch) = ("https://a.example/0.png".into(), web.loads[&id].epoch);
                    let result = Ok(Vec::new());
                    let action =
                        $webview::Action::ImageFetchComplete(id, src, result, false, epoch);
                    let _ = web.update(action);
                };
                assert_eq!(Web::new().subscription().units(), 0);

                let mut remote_off = mapped();
                remote_off.set_remote_content(false);
                for (web, page, requests) in [
                    (mapped(), images(0), 0),
                    (mapped(), images(MAX_IMAGES + 1), MAX_IMAGES),
                    (
                        mapped(),
                        "<img src='ftp://a.example/1.png'><img src='cid:a'>".into(),
                        0,
                    ),
                    (Web::new(), images(2), 0),
                    (remote_off, images(2), 0),
                ] {
                    let (mut web, id) = open(web, &page);
                    assert_eq!(web.subscription().units(), usize::from(!page.is_empty()));
                    assert_eq!(web.update($update).units(), requests);
                    assert_eq!(web.subscription().units(), 0);
                    // Nothing that was dropped comes back.
                    web.set_remote_content(true);
                    assert_eq!(web.update($update).units(), 0);
                    assert_eq!(web.loads[&id].inflight, requests);
                }

                // One of two images never arrives.
                let (mut web, id) = open(mapped(), &images(2));
                let _ = web.update($update);
                arrive(&mut web, id);
                let _ = web.update($update);
                assert_eq!(web.subscription().units(), 1);
                let since = &mut web.loads.get_mut(&id).unwrap().staged_since;
                *since = since.unwrap().checked_sub(FLUSH_DELAY);
                let _ = web.update($update);
                assert_eq!(web.subscription().units(), 0);

                // The next page takes its time.
                arrive(&mut web, id);
                let _ = web.update($go_to(id));
                assert!(web.loads[&id].pending.is_some());
                let _ = web.update($update);
                assert_eq!(web.subscription().units(), 0);
            }
        };
    }

    in_webview!(
        in_basic,
        basic,
        basic::Action::Update,
        |web: &mut Web| drop(web.update(basic::Action::ChangeView(0))),
        |_| basic::Action::GoToUrl(Url::parse(B).unwrap())
    );
    in_webview!(
        in_advanced,
        advanced,
        advanced::Action::UpdateAll,
        |_: &mut Web| {},
        |id| advanced::Action::GoToUrl(id, Url::parse(B).unwrap())
    );

    #[test]
    fn background_view_in_basic_catches_up() {
        let mut web = basic::WebView::<Litehtml, String>::new().on_action(|_| String::new());
        for page in ["<img src='https://a.example/0.png'>", "<p>x"] {
            let _ = web.update(basic::Action::CreateView(html(page)));
        }
        let _ = web.update(basic::Action::ChangeView(1));
        assert_eq!(web.subscription().units(), 0);
        let _ = web.update(basic::Action::ChangeView(0));
        assert_eq!(web.subscription().units(), 1);
        assert_eq!(web.update(basic::Action::Update).units(), 1);
        assert_eq!(web.subscription().units(), 0);
    }
}

#[cfg(feature = "blitz")]
#[test]
fn background_view_in_basic_catches_up_with_blitz() {
    use crate::fetch::tests::{send, serve};

    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _guard = runtime.enter();
    let (release, held) = std::sync::mpsc::channel();
    let held = Mutex::new(held);
    let server = serve(move |_, _, stream| {
        let _ = held.lock().unwrap().recv();
        send(stream, "200 OK", "", "p{color:red}");
    });
    let mut web = basic::WebView::<crate::Blitz, String>::new();
    let page = format!("<link rel=stylesheet href='{server}'><p>x");
    for page in [page.as_str(), "<p>x"] {
        let _ = web.update(basic::Action::CreateView(html(page)));
    }
    let _ = web.update(basic::Action::ChangeView(1));
    assert_eq!(web.subscription().units(), 0);
    let _ = web.update(basic::Action::ChangeView(0));
    assert_eq!(web.subscription().units(), 1);

    let _ = web.update(basic::Action::ChangeView(1));
    release.send(()).unwrap();
    while runtime.metrics().num_alive_tasks() > 0 {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(web.subscription().units(), 0);
    let id = web.engine.view_ids().into_iter().min().unwrap();
    let _ = web.update(basic::Action::ChangeView(0));
    while web.subscription().units() > 0 {
        let _ = web.update(basic::Action::Update);
    }
    let frame = web.engine.gpu_frame(id).unwrap();
    let frame = frame.lock().unwrap();
    let encoding = frame.as_ref().unwrap().scene.encoding();
    assert!(!encoding.resources.glyphs.is_empty());
}
