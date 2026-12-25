use std::cell::RefCell;
use std::collections::HashMap;
use std::os::raw::c_int;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Instant;

use iced::advanced::mouse::{click, Click};
use iced::keyboard::{self, key::Named};
use iced::mouse::{self, Interaction};
use iced::{Point, Size};

use super::{Engine, PageType, PixelFormat, ViewId, ViewManager, CLICK_TIMEOUT};
use crate::ImageInfo;

// Pull in all CEF types, traits, and macros. The wrap_*! macros reference
// ImplClient, WrapClient, Client, etc. by unqualified name, so a glob
// import is the simplest way to satisfy them.
use cef::args::Args;
use cef::*;

/// Shared mutable state populated by CEF handler callbacks and drained
/// each `update()` tick.
struct SharedState {
    frame_buffer: Option<(Vec<u8>, u32, u32)>,
    popup: Option<Popup>,
    popup_changed: bool,
    url: Option<String>,
    title: Option<String>,
    /// The last click or Enter that hasn't led to a new window.
    clicked: Option<Instant>,
    /// Where a click meant to open a new window.
    link: Option<String>,
    cursor_type: CursorType,
    size: Size<u32>,
    scale_factor: f32,
}

/// The open list of a `<select>`, or a picker for dates or colors.
#[derive(Default)]
struct Popup {
    /// In logical pixels of the view.
    position: (c_int, c_int),
    image: Option<ImageInfo>,
}

impl SharedState {
    fn new(size: Size<u32>, scale_factor: f32) -> Self {
        Self {
            frame_buffer: None,
            popup: None,
            popup_changed: false,
            url: None,
            title: None,
            clicked: None,
            link: None,
            cursor_type: CursorType::POINTER,
            size,
            scale_factor,
        }
    }

    fn show_popup(&mut self, show: bool) {
        self.popup = show.then(Popup::default);
        self.popup_changed = true;
    }

    fn move_popup(&mut self, position: (c_int, c_int)) {
        if let Some(popup) = self
            .popup
            .as_mut()
            .filter(|popup| popup.position != position)
        {
            popup.position = position;
            self.popup_changed = true;
        }
    }

    /// Keep the pixels, but no more than the view can show.
    fn paint_popup(&mut self, bgra: &[u8], width: u32, height: u32) {
        let Some(popup) = &mut self.popup else {
            return;
        };
        if byte_len(width, height) != Some(bgra.len()) {
            return;
        }
        let limit = |length: u32| (f64::from(length) * f64::from(self.scale_factor)).ceil() as u32;
        let columns = width.min(limit(self.size.width));
        let rows = height.min(limit(self.size.height));
        let pixels: Vec<u8> = bgra
            .chunks_exact(width as usize * 4)
            .take(rows as usize)
            .flat_map(|row| &row[..columns as usize * 4])
            .copied()
            .collect();
        popup.image = Some(ImageInfo::new(pixels, PixelFormat::Bgra, columns, rows));
        self.popup_changed = true;
    }

    /// The page with the open popup on top.
    fn compose(&self, page: &ImageInfo) -> ImageInfo {
        let Some(Popup {
            position: (x, y),
            image: Some(image),
        }) = &self.popup
        else {
            return page.clone();
        };
        let scaled = |v: c_int| (f64::from(v) * f64::from(self.scale_factor)).floor() as i32;
        overlay(page, image, scaled(*x), scaled(*y))
    }

    /// The app goes to another page, which must not use the click, nor open its link.
    fn forget_click(&mut self) {
        self.clicked = None;
        self.link = None;
    }

    /// Keep the address of a new window for the app. Chromium lets a script open any number of them
    /// for five seconds after any key or click.
    fn new_window(&mut self, url: Option<&CefString>, user_gesture: c_int) {
        // `window.open()` has no address.
        let url = url.map(CefString::to_string).filter(|url| !url.is_empty());
        if user_gesture == 1 && url.is_some() {
            let clicked = self.clicked.take();
            if clicked.is_some_and(|at| at.elapsed() <= CLICK_TIMEOUT) {
                self.link = url;
            }
        }
    }
}

// -- CEF App handler --

wrap_app! {
    struct OsrApp;

    impl App {
        fn on_before_command_line_processing(
            &self,
            _process_type: Option<&CefString>,
            command_line: Option<&mut CommandLine>,
        ) {
            if let Some(cmd) = command_line {
                // CEF defaults to X11. When WAYLAND_DISPLAY is set, tell
                // Chromium's ozone layer to use the Wayland backend.
                if std::env::var("WAYLAND_DISPLAY").is_ok() {
                    cmd.append_switch_with_value(
                        Some(&CefString::from("ozone-platform")),
                        Some(&CefString::from("wayland")),
                    );
                }

                // OSR delivers pixels via on_paint(), so GPU compositing
                // inside CEF isn't needed. Containers and Flatpak may have
                // no driver access either.
                cmd.append_switch(Some(&CefString::from("disable-gpu")));
                cmd.append_switch(Some(&CefString::from("disable-gpu-compositing")));
            }
        }
    }
}

// -- CEF handler implementations via wrap macros --

wrap_render_handler! {
    struct OsrRenderHandler {
        shared: Rc<RefCell<SharedState>>,
    }

    impl RenderHandler {
        fn view_rect(&self, _browser: Option<&mut Browser>, rect: Option<&mut Rect>) {
            if let Some(rect) = rect {
                let shared = self.shared.borrow();
                rect.x = 0;
                rect.y = 0;
                rect.width = shared.size.width as c_int;
                rect.height = shared.size.height as c_int;
            }
        }

        fn screen_info(
            &self,
            _browser: Option<&mut Browser>,
            screen_info: Option<&mut ScreenInfo>,
        ) -> c_int {
            if let Some(info) = screen_info {
                let shared = self.shared.borrow();
                info.device_scale_factor = shared.scale_factor;
                return 1;
            }
            0
        }

        fn on_paint(
            &self,
            _browser: Option<&mut Browser>,
            type_: PaintElementType,
            _dirty_rects: Option<&[Rect]>,
            buffer: *const u8,
            width: c_int,
            height: c_int,
        ) {
            let (Ok(w), Ok(h)) = (u32::try_from(width), u32::try_from(height)) else {
                return;
            };
            let Some(len) = byte_len(w, h).filter(|_| !buffer.is_null()) else {
                return;
            };
            // SAFETY: buffer is non-null and CEF guarantees it points to
            // width*height BGRA pixels valid for the duration of this
            // callback; len is overflow-checked above.
            let pixels = unsafe { std::slice::from_raw_parts(buffer, len) };
            let mut shared = self.shared.borrow_mut();
            if type_ == PaintElementType::VIEW {
                shared.frame_buffer = Some((pixels.to_vec(), w, h));
            } else {
                shared.paint_popup(pixels, w, h);
            }
        }

        fn on_popup_show(&self, _browser: Option<&mut Browser>, show: c_int) {
            self.shared.borrow_mut().show_popup(show == 1);
        }

        fn on_popup_size(&self, _browser: Option<&mut Browser>, rect: Option<&Rect>) {
            if let Some(rect) = rect {
                self.shared.borrow_mut().move_popup((rect.x, rect.y));
            }
        }
    }
}

wrap_display_handler! {
    struct OsrDisplayHandler {
        shared: Rc<RefCell<SharedState>>,
    }

    impl DisplayHandler {
        fn on_address_change(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            url: Option<&CefString>,
        ) {
            let is_main = frame.is_some_and(|frame| frame.is_main() == 1);
            if let Some(url) = url.filter(|_| is_main) {
                self.shared.borrow_mut().url = Some(reported_url(url.to_string()));
            }
        }

        fn on_title_change(
            &self,
            _browser: Option<&mut Browser>,
            title: Option<&CefString>,
        ) {
            if let Some(title) = title {
                self.shared.borrow_mut().title = Some(title.to_string());
            }
        }

        fn on_cursor_change(
            &self,
            _browser: Option<&mut Browser>,
            _cursor: std::os::raw::c_ulong,
            type_: CursorType,
            _custom_cursor_info: Option<&CursorInfo>,
        ) -> c_int {
            self.shared.borrow_mut().cursor_type = type_;
            0
        }
    }
}

wrap_load_handler! {
    struct OsrLoadHandler {
        shared: Rc<RefCell<SharedState>>,
    }

    impl LoadHandler {
        fn on_load_start(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            _transition_type: TransitionType,
        ) {
            // Or the next page could use the click that led to it.
            if frame.is_some_and(|frame| frame.is_main() == 1) {
                self.shared.borrow_mut().clicked = None;
            }
        }

        // `on_address_change` isn't called for Chromium's error page.
        fn on_load_error(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            error_code: Errorcode,
            _error_text: Option<&CefString>,
            failed_url: Option<&CefString>,
        ) {
            let is_main = frame.is_some_and(|frame| frame.is_main() == 1);
            if let Some(url) = failed_url.filter(|_| is_main && error_code != Errorcode::ABORTED) {
                self.shared.borrow_mut().url = Some(reported_url(url.to_string()));
            }
        }
    }
}

wrap_life_span_handler! {
    struct OsrLifeSpanHandler {
        shared: Rc<RefCell<SharedState>>,
    }

    impl LifeSpanHandler {
        // A popup would open a window of its own.
        fn on_before_popup(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            _popup_id: c_int,
            target_url: Option<&CefString>,
            _target_frame_name: Option<&CefString>,
            _target_disposition: WindowOpenDisposition,
            user_gesture: c_int,
            _popup_features: Option<&PopupFeatures>,
            _window_info: Option<&mut WindowInfo>,
            _client: Option<&mut Option<Client>>,
            _settings: Option<&mut BrowserSettings>,
            _extra_info: Option<&mut Option<DictionaryValue>>,
            _no_javascript_access: Option<&mut c_int>,
        ) -> c_int {
            self.shared.borrow_mut().new_window(target_url, user_gesture);
            1
        }
    }
}

wrap_request_handler! {
    struct OsrRequestHandler {
        shared: Rc<RefCell<SharedState>>,
    }

    impl RequestHandler {
        // For a middle click or Ctrl+click, which would load the link in this view.
        fn on_open_urlfrom_tab(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            target_url: Option<&CefString>,
            target_disposition: WindowOpenDisposition,
            user_gesture: c_int,
        ) -> c_int {
            if target_disposition == WindowOpenDisposition::CURRENT_TAB {
                return 0;
            }
            self.shared.borrow_mut().new_window(target_url, user_gesture);
            1
        }
    }
}

wrap_focus_handler! {
    struct OsrFocusHandler;

    impl FocusHandler {
        // Every `load_url` asks for the focus, which another widget can have.
        fn on_set_focus(&self, _browser: Option<&mut Browser>, source: FocusSource) -> c_int {
            c_int::from(source == FocusSource::NAVIGATION)
        }
    }
}

wrap_client! {
    struct OsrClient {
        render_handler: RenderHandler,
        display_handler: DisplayHandler,
        life_span_handler: LifeSpanHandler,
        load_handler: LoadHandler,
        focus_handler: FocusHandler,
        request_handler: RequestHandler,
    }

    impl Client {
        fn render_handler(&self) -> Option<RenderHandler> {
            Some(self.render_handler.clone())
        }

        fn display_handler(&self) -> Option<DisplayHandler> {
            Some(self.display_handler.clone())
        }

        fn life_span_handler(&self) -> Option<LifeSpanHandler> {
            Some(self.life_span_handler.clone())
        }

        fn load_handler(&self) -> Option<LoadHandler> {
            Some(self.load_handler.clone())
        }

        fn focus_handler(&self) -> Option<FocusHandler> {
            Some(self.focus_handler.clone())
        }

        fn request_handler(&self) -> Option<RequestHandler> {
            Some(self.request_handler.clone())
        }
    }
}

struct CefView {
    browser: Browser,
    shared: Rc<RefCell<SharedState>>,
    url: String,
    title: String,
    cursor: Interaction,
    page: ImageInfo,
    /// The page with an open popup on top.
    last_frame: ImageInfo,
    needs_render: bool,
    size: Size<u32>,
    /// Where the cursor was last, in logical pixels.
    cursor_position: Point,
    /// Event flags of the pressed mouse buttons.
    buttons: u32,
    clicks: Clicks,
}

/// The last click of each mouse button.
#[derive(Default)]
struct Clicks(HashMap<mouse::Button, Click>);

impl Clicks {
    fn press(&mut self, button: mouse::Button, point: Point) {
        let click = Click::new(point, button, self.0.get(&button).copied());
        self.0.insert(button, click);
    }

    fn count(&self, button: mouse::Button) -> c_int {
        match self.0.get(&button).map(Click::kind) {
            None | Some(click::Kind::Single) => 1,
            Some(click::Kind::Double) => 2,
            Some(click::Kind::Triple) => 3,
        }
    }
}

impl CefView {
    fn mouse_event(&self, modifiers: u32) -> MouseEvent {
        MouseEvent {
            x: self.cursor_position.x as c_int,
            y: self.cursor_position.y as c_int,
            modifiers: modifiers | self.buttons,
        }
    }
}

/// Full browser engine backed by [CEF/Chromium](https://github.com/tauri-apps/cef-rs)
/// (HTML5, CSS3, JS).
///
/// CEF handles its own networking, scrolling, and JavaScript execution.
/// Rendering is off-screen (windowless), producing BGRA pixel buffers that
/// are uploaded to a texture. It needs iced's `wgpu` renderer.
///
/// Only Linux is supported. `set_remote_content` returns `false` and has no
/// effect. Chromium copies and pastes through the system clipboard on its own,
/// so `on_copy` isn't called.
///
/// ## Links to a new window
///
/// Links with `target=_blank`, links clicked with the middle button, Ctrl or
/// Shift, and `window.open()` with a URL arrive in `on_action` as `GoToUrl`.
/// Without `on_action` they open in the same view.
///
/// - It takes a click or Enter in the page within the last two seconds that
///   Chromium counts as a user gesture. A script can use any click for that,
///   and gets one link per click.
/// - The link has to be http(s). A form that uses POST arrives as a plain URL,
///   without its data.
/// - `window.open()` returns `null`, so a script can't set the URL later.
/// - The app gets the link before the page is requested, but Chromium looks up
///   the host when the cursor is over a link, and connects to it when the mouse
///   button goes down.
///
/// ## Sandbox
///
/// On Linux the Chromium sandbox is on. It needs unprivileged user namespaces.
/// Where they are restricted, as on recent Ubuntu, Chromium ends the process
/// instead of returning an error. [`Cef::try_new_without_sandbox`] starts
/// without the sandbox, and a page that exploits a bug in Chromium then has
/// the rights of the app.
///
/// ## Lifecycle
///
/// CEF allows exactly one initialize/shutdown cycle per process, so at most
/// one `Cef` may ever be constructed. `Default::default()` panics on a
/// second construction (or any construction after a `Cef` was dropped);
/// use [`Cef::try_new`] to handle this as an error instead.
///
/// ## Subprocess requirement
///
/// CEF uses multi-process mode: helper sub-processes (renderer, GPU,
/// utility) are spawned from the same binary. Call [`cef_subprocess_check`]
/// at the very top of `main()`. If it returns `true`, the process is a
/// CEF subprocess and should exit immediately.
///
/// The app needs `libcef.so` on the loader's search path, and the other files
/// of CEF in the directory it was built with, or in `CEF_PATH`.
///
/// On non-FHS systems (Guix, Nix), run inside an FHS-emulated container
/// so subprocesses can discover `.pak` resources, `icudtl.dat`, and shared
/// libraries at standard paths.
///
/// ```rust,ignore
/// fn main() -> iced::Result {
///     if iced_webview::cef_subprocess_check() {
///         return Ok(());
///     }
///     // ... iced application setup ...
/// }
/// ```
pub struct Cef {
    views: ViewManager<CefView>,
    scale_factor: f32,
    initialized: bool,
    /// Event flags of the held modifier keys.
    modifiers: u32,
    root_cache_path: PathBuf,
}

// One-per-process CEF lifecycle state, guarding initialize/shutdown.
const CEF_NEVER: u8 = 0;
const CEF_ALIVE: u8 = 1;
const CEF_SHUT_DOWN: u8 = 2;
static CEF_STATE: AtomicU8 = AtomicU8::new(CEF_NEVER);

impl Default for Cef {
    /// Panics if CEF initialization fails or a `Cef` was already constructed
    /// in this process — see [`Cef::try_new`].
    fn default() -> Self {
        Self::try_new().expect("failed to initialize CEF engine")
    }
}

impl Cef {
    /// Create the CEF engine, initializing CEF for this process.
    ///
    /// CEF allows exactly one initialize/shutdown cycle per process:
    /// constructing a second `Cef` while one is alive, or after any `Cef`
    /// has been dropped, returns an error.
    ///
    /// Where user namespaces are restricted, as on recent Ubuntu, Chromium ends
    /// the process instead of returning an error. Use
    /// [`Cef::try_new_without_sandbox`] there.
    pub fn try_new() -> Result<Self, String> {
        Self::start(cfg!(target_os = "linux"))
    }

    /// Like [`Cef::try_new`], but without the Chromium sandbox. A page that
    /// exploits a bug in Chromium has the rights of the app.
    pub fn try_new_without_sandbox() -> Result<Self, String> {
        Self::start(false)
    }

    fn start(sandbox: bool) -> Result<Self, String> {
        match CEF_STATE.compare_exchange(CEF_NEVER, CEF_ALIVE, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => {}
            Err(CEF_ALIVE) => {
                return Err(
                    "a Cef engine already exists; CEF supports only one initialize per process"
                        .to_string(),
                );
            }
            Err(_) => {
                return Err(
                    "CEF was already shut down; it cannot be re-initialized in this process"
                        .to_string(),
                );
            }
        }

        let _ = api_hash(cef::sys::CEF_API_VERSION_LAST, 0);
        let args = Args::new();

        // Point CEF to its distribution directory so subprocesses can find
        // libEGL.so, libGLESv2.so, .pak resources, etc. Without this, the
        // GPU process fails to initialize and crashes.
        let Some(cef_dir) = cef::sys::get_cef_dir() else {
            CEF_STATE.store(CEF_NEVER, Ordering::Release);
            return Err("CEF distribution directory not found".to_string());
        };
        let cef_dir_str = cef_dir.to_string_lossy();
        let root_cache_path = create_root_cache().map_err(|e| {
            CEF_STATE.store(CEF_NEVER, Ordering::Release);
            format!("failed to create a directory for CEF: {e}")
        })?;

        let locales_dir = cef_dir.join("locales");
        let locales_str = locales_dir.to_string_lossy();

        let settings = Settings {
            windowless_rendering_enabled: 1,
            external_message_pump: 1,
            no_sandbox: c_int::from(!sandbox),
            // The app's arguments can come from a link, and `--no-sandbox` is one.
            command_line_args_disabled: 1,
            root_cache_path: CefString::from(root_cache_path.to_string_lossy().as_ref()),
            framework_dir_path: CefString::from(cef_dir_str.as_ref()),
            resources_dir_path: CefString::from(cef_dir_str.as_ref()),
            locales_dir_path: CefString::from(locales_str.as_ref()),
            ..Default::default()
        };

        let mut app = OsrApp::new();

        let result = initialize(
            Some(args.as_main_args()),
            Some(&settings),
            Some(&mut app),
            std::ptr::null_mut(),
        );

        if result != 1 {
            // A failed cef_initialize cannot be safely retried in-process.
            CEF_STATE.store(CEF_SHUT_DOWN, Ordering::Release);
            let _ = std::fs::remove_dir_all(&root_cache_path);
            return Err(format!(
                "CEF initialization failed (cef_initialize returned {result}); \
                 CEF resources (.pak files, icudtl.dat, locales) may be missing from {cef_dir_str}"
            ));
        }

        Ok(Self {
            views: ViewManager::default(),
            scale_factor: 1.0,
            initialized: result == 1,
            modifiers: 0,
            root_cache_path,
        })
    }
}

/// Ensure the CEF distribution directory is on `LD_LIBRARY_PATH` so that
/// subprocesses (GPU, renderer, utility) can find `libEGL.so`,
/// `libGLESv2.so`, and other CEF shared libraries at runtime.
fn ensure_cef_lib_path() {
    if let Some(cef_dir) = cef::sys::get_cef_dir() {
        let cef_dir_str = cef_dir.to_string_lossy().to_string();
        let ld_path = std::env::var("LD_LIBRARY_PATH").unwrap_or_default();
        if !ld_path.contains(&cef_dir_str) {
            let new_path = if ld_path.is_empty() {
                cef_dir_str
            } else {
                format!("{cef_dir_str}:{ld_path}")
            };
            // SAFETY: mutating the environment is only sound before any
            // other thread exists. Callers are documented to invoke
            // `cef_subprocess_check` (which calls this) at the very top
            // of `main()`, while the process is still single-threaded.
            unsafe { std::env::set_var("LD_LIBRARY_PATH", new_path) };
        }
    }
}

/// Check if the current process is a CEF subprocess.
///
/// Must be called at the very top of `main()`. Returns `true` if this
/// process is a CEF helper (renderer, GPU, utility) — in that case,
/// exit immediately without starting the iced application.
pub fn cef_subprocess_check() -> bool {
    ensure_cef_lib_path();
    let _ = api_hash(cef::sys::CEF_API_VERSION_LAST, 0);
    let args = Args::new();

    let cmd_line = args.as_cmd_line();
    let is_browser = if let Some(cmd) = &cmd_line {
        let switch = CefString::from("type");
        cmd.has_switch(Some(&switch)) != 1
    } else {
        true
    };

    let mut app = OsrApp::new();
    let ret = execute_process(
        Some(args.as_main_args()),
        Some(&mut app),
        std::ptr::null_mut(),
    );

    if is_browser {
        false
    } else {
        ret >= 0
    }
}

impl Drop for Cef {
    fn drop(&mut self) {
        for view in self.views.values() {
            if let Some(host) = view.browser.host() {
                host.close_browser(1);
            }
        }
        // Drop all views before calling shutdown so CEF releases its resources.
        self.views = ViewManager::default();
        if self.initialized {
            shutdown();
            // Without a `cache_path` nothing in it is of use to the next start.
            let _ = std::fs::remove_dir_all(&self.root_cache_path);
        }
        CEF_STATE.store(CEF_SHUT_DOWN, Ordering::Release);
    }
}

/// `None` for an empty image and one that can't exist.
fn byte_len(width: u32, height: u32) -> Option<usize> {
    let pixels = (width as usize).checked_mul(height as usize)?;
    pixels.checked_mul(4).filter(|&len| len > 0)
}

/// Draw `top` over `base` with its corner at `x` and `y`, cut at the edges of `base`.
fn overlay(base: &ImageInfo, top: &ImageInfo, x: i32, y: i32) -> ImageInfo {
    let (x, y) = (i64::from(x), i64::from(y));
    let (width, height) = (i64::from(base.width), i64::from(base.height));
    let (left, right) = (x.max(0), (x + i64::from(top.width)).min(width));
    let (upper, lower) = (y.max(0), (y + i64::from(top.height)).min(height));
    if left >= right || upper >= lower {
        return base.clone();
    }
    let mut pixels = base.pixels().data().to_vec();
    let source = top.pixels();
    let len = (right - left) as usize * 4;
    for row in upper..lower {
        let to = (row * width + left) as usize * 4;
        let from = ((row - y) * i64::from(top.width) + left - x) as usize * 4;
        pixels[to..to + len].copy_from_slice(&source.data()[from..from + len]);
    }
    ImageInfo::new(pixels, PixelFormat::Rgba, base.width, base.height)
}

fn cursor_type_to_interaction(cursor: CursorType) -> Interaction {
    match cursor {
        CursorType::IBEAM => Interaction::Text,
        CursorType::CROSS => Interaction::Crosshair,
        CursorType::HAND => Interaction::Pointer,
        CursorType::GRAB => Interaction::Grab,
        CursorType::GRABBING => Interaction::Grabbing,
        CursorType::NOTALLOWED => Interaction::NotAllowed,
        CursorType::EASTWESTRESIZE
        | CursorType::EASTRESIZE
        | CursorType::WESTRESIZE
        | CursorType::COLUMNRESIZE => Interaction::ResizingHorizontally,
        CursorType::NORTHSOUTHRESIZE
        | CursorType::NORTHRESIZE
        | CursorType::SOUTHRESIZE
        | CursorType::ROWRESIZE => Interaction::ResizingVertically,
        CursorType::ZOOMIN => Interaction::ZoomIn,
        CursorType::ZOOMOUT => Interaction::ZoomOut,
        _ => Interaction::Idle,
    }
}

/// Create a new directory. Chromium locks it, and a second process would open its page in the
/// first one. The process id alone isn't unique, containers can share the parent directory.
fn create_root_cache() -> std::io::Result<PathBuf> {
    let parent = std::path::absolute(std::env::temp_dir())?;
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    loop {
        let time = std::time::UNIX_EPOCH.elapsed().unwrap_or_default();
        let name = format!(
            "iced_webview_cef_{}_{}",
            std::process::id(),
            time.as_nanos()
        );
        let path = parent.join(name);
        match builder.create(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            result => return result.map(|()| path),
        }
    }
}

/// A `data:` URL is the whole page, and the app only knows it as HTML without a URL.
fn reported_url(url: String) -> String {
    if url.starts_with("data:") {
        "about:blank".to_string()
    } else {
        url
    }
}

impl Engine for Cef {
    fn handles_urls(&self) -> bool {
        true
    }

    fn update(&mut self) {
        if !self.initialized {
            return;
        }

        do_message_loop_work();

        for view in self.views.values_mut() {
            let mut shared = view.shared.borrow_mut();

            let mut changed = std::mem::take(&mut shared.popup_changed);
            if let Some((pixels, w, h)) = shared.frame_buffer.take() {
                view.page = ImageInfo::new(pixels, PixelFormat::Bgra, w, h);
                view.needs_render = false;
                changed = true;
            }
            if changed {
                view.last_frame = shared.compose(&view.page);
            }
            if let Some(url) = shared.url.take() {
                view.url = url;
            }
            if let Some(title) = shared.title.take() {
                view.title = title;
            }
            view.cursor = cursor_type_to_interaction(shared.cursor_type);
        }
    }

    fn render(&mut self) {
        // CEF renders asynchronously via on_paint — nothing to do here.
    }

    fn request_render(&mut self, _id: ViewId) {
        // CEF renders asynchronously via on_paint — nothing to do here.
    }

    fn new_view(&mut self, size: Size<u32>, content: Option<PageType>) -> ViewId {
        let w = size.width.max(1);
        let h = size.height.max(1);
        let size = Size::new(w, h);

        let shared = Rc::new(RefCell::new(SharedState::new(size, self.scale_factor)));

        let render_handler = OsrRenderHandler::new(Rc::clone(&shared));
        let display_handler = OsrDisplayHandler::new(Rc::clone(&shared));
        let life_span_handler = OsrLifeSpanHandler::new(Rc::clone(&shared));
        let load_handler = OsrLoadHandler::new(Rc::clone(&shared));
        let mut client = OsrClient::new(
            render_handler,
            display_handler,
            life_span_handler,
            load_handler,
            OsrFocusHandler::new(),
            OsrRequestHandler::new(Rc::clone(&shared)),
        );

        let window_info = WindowInfo::default().set_as_windowless(0);

        let browser_settings = BrowserSettings {
            windowless_frame_rate: 60,
            ..Default::default()
        };

        let initial_url: CefString = match &content {
            Some(PageType::Url(u)) => CefString::from(u.as_str()),
            Some(PageType::Html(html)) => {
                let data_url =
                    format!("data:text/html;charset=utf-8,{}", urlencoding::encode(html));
                CefString::from(data_url.as_str())
            }
            None => CefString::from("about:blank"),
        };

        let browser = browser_host_create_browser_sync(
            Some(&window_info),
            Some(&mut client),
            Some(&initial_url),
            Some(&browser_settings),
            None,
            None,
        )
        .expect("CEF browser creation failed");

        let page = ImageInfo::blank(w, h);
        let view = CefView {
            browser,
            shared,
            url: "about:blank".to_string(),
            title: String::new(),
            cursor: Interaction::Idle,
            last_frame: page.clone(),
            page,
            needs_render: true,
            size,
            cursor_position: Point::ORIGIN,
            buttons: 0,
            clicks: Clicks::default(),
        };
        self.views.insert(view)
    }

    fn remove_view(&mut self, id: ViewId) {
        if let Some(view) = self.views.get(id) {
            if let Some(host) = view.browser.host() {
                host.close_browser(1);
            }
        }
        self.views.remove(id);
    }

    fn has_view(&self, id: ViewId) -> bool {
        self.views.contains(id)
    }

    fn view_ids(&self) -> Vec<ViewId> {
        self.views.keys()
    }

    fn resize(&mut self, size: Size<u32>) {
        let w = size.width.max(1);
        let h = size.height.max(1);
        let new_size = Size::new(w, h);
        for view in self.views.values_mut() {
            view.size = new_size;
            view.shared.borrow_mut().size = new_size;
            if let Some(host) = view.browser.host() {
                host.was_resized();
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
            view.shared.borrow_mut().scale_factor = scale;
            if let Some(host) = view.browser.host() {
                host.notify_screen_info_changed();
                host.was_resized();
            }
            view.needs_render = true;
        }
    }

    fn handle_keyboard_event(&mut self, id: ViewId, event: keyboard::Event) {
        let (keyboard::Event::KeyPressed { modifiers, .. }
        | keyboard::Event::KeyReleased { modifiers, .. }
        | keyboard::Event::ModifiersChanged(modifiers)) = &event;
        self.modifiers = modifier_flags(*modifiers);
        let Some(view) = self.views.get_mut(id) else {
            return;
        };
        let enter = keyboard::Key::Named(Named::Enter);
        if matches!(&event, keyboard::Event::KeyPressed { key, repeat: false, .. } if *key == enter)
        {
            view.shared.borrow_mut().clicked = Some(Instant::now());
        }
        if let Some(host) = view.browser.host() {
            for event in key_events(&event) {
                host.send_key_event(Some(&event));
            }
        }
    }

    fn set_focus(&mut self, id: ViewId, focused: bool) {
        if let Some(host) = self.views.get(id).and_then(|view| view.browser.host()) {
            host.set_focus(c_int::from(focused));
        }
    }

    fn handle_mouse_event(&mut self, id: ViewId, point: Point, event: mouse::Event) {
        let Some(view) = self.views.get_mut(id) else {
            return;
        };
        let Some(host) = view.browser.host() else {
            return;
        };
        view.cursor_position = point;

        match event {
            mouse::Event::ButtonPressed(button) => {
                if let Some((cef_button, flag)) = iced_button_to_cef(button) {
                    view.buttons |= flag;
                    view.clicks.press(button, point);
                    host.send_mouse_click_event(
                        Some(&view.mouse_event(self.modifiers)),
                        cef_button,
                        0,
                        view.clicks.count(button),
                    );
                }
            }
            mouse::Event::ButtonReleased(button) => {
                if let Some((cef_button, flag)) = iced_button_to_cef(button) {
                    // Something above the view can have taken the press.
                    if view.buttons & flag != 0 {
                        view.shared.borrow_mut().clicked = Some(Instant::now());
                    }
                    view.buttons &= !flag;
                    host.send_mouse_click_event(
                        Some(&view.mouse_event(self.modifiers)),
                        cef_button,
                        1,
                        view.clicks.count(button),
                    );
                }
            }
            mouse::Event::CursorMoved { .. } => {
                host.send_mouse_move_event(Some(&view.mouse_event(self.modifiers)), 0);
            }
            mouse::Event::WheelScrolled { delta } => {
                drop(host);
                self.scroll(id, delta);
            }
            mouse::Event::CursorLeft => {
                host.send_mouse_move_event(Some(&view.mouse_event(self.modifiers)), 1);
            }
            _ => {}
        }
    }

    fn scroll(&mut self, id: ViewId, delta: mouse::ScrollDelta) {
        let Some(view) = self.views.get(id) else {
            return;
        };
        let Some(host) = view.browser.host() else {
            return;
        };

        let (dx, dy) = match delta {
            mouse::ScrollDelta::Lines { x, y } => ((x * 40.0) as c_int, (y * 40.0) as c_int),
            mouse::ScrollDelta::Pixels { x, y } => (x as c_int, y as c_int),
        };

        host.send_mouse_wheel_event(Some(&view.mouse_event(self.modifiers)), dx, dy);
    }

    fn goto(&mut self, id: ViewId, page_type: PageType) {
        let Some(view) = self.views.get_mut(id) else {
            return;
        };
        let Some(frame) = view.browser.main_frame() else {
            return;
        };
        view.shared.borrow_mut().forget_click();

        match page_type {
            PageType::Url(url) => {
                let cef_url = CefString::from(url.as_str());
                frame.load_url(Some(&cef_url));
            }
            PageType::Html(html) => {
                let data_url = format!(
                    "data:text/html;charset=utf-8,{}",
                    urlencoding::encode(&html)
                );
                let cef_url = CefString::from(data_url.as_str());
                frame.load_url(Some(&cef_url));
            }
        }
    }

    fn refresh(&mut self, id: ViewId) {
        if let Some(view) = self.views.get(id) {
            view.shared.borrow_mut().forget_click();
            view.browser.reload();
        }
    }

    fn go_forward(&mut self, id: ViewId) {
        if let Some(view) = self.views.get(id) {
            view.shared.borrow_mut().forget_click();
            view.browser.go_forward();
        }
    }

    fn go_back(&mut self, id: ViewId) {
        if let Some(view) = self.views.get(id) {
            view.shared.borrow_mut().forget_click();
            view.browser.go_back();
        }
    }

    fn get_url(&self, id: ViewId) -> String {
        self.views
            .get(id)
            .map_or_else(|| "about:blank".to_string(), |view| view.url.clone())
    }

    fn get_title(&self, id: ViewId) -> String {
        self.views
            .get(id)
            .map(|v| v.title.clone())
            .unwrap_or_default()
    }

    fn take_anchor_click(&mut self, id: ViewId) -> Option<String> {
        self.views.get(id)?.shared.borrow_mut().link.take()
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

// Values of `cef_event_flags_t`.
const SHIFT_DOWN: u32 = 1 << 1;
const CONTROL_DOWN: u32 = 1 << 2;
const ALT_DOWN: u32 = 1 << 3;
const LEFT_MOUSE_BUTTON: u32 = 1 << 4;
const MIDDLE_MOUSE_BUTTON: u32 = 1 << 5;
const RIGHT_MOUSE_BUTTON: u32 = 1 << 6;
const COMMAND_DOWN: u32 = 1 << 7;
const IS_KEY_PAD: u32 = 1 << 9;
const ALTGR_DOWN: u32 = 1 << 12;
const IS_REPEAT: u32 = 1 << 13;

fn modifier_flags(modifiers: keyboard::Modifiers) -> u32 {
    [
        (modifiers.shift(), SHIFT_DOWN),
        (modifiers.control(), CONTROL_DOWN),
        (modifiers.alt(), ALT_DOWN),
        (modifiers.logo(), COMMAND_DOWN),
    ]
    .into_iter()
    .filter(|(held, _)| *held)
    .fold(0, |flags, (_, flag)| flags | flag)
}

fn iced_button_to_cef(button: mouse::Button) -> Option<(MouseButtonType, u32)> {
    match button {
        mouse::Button::Left => Some((MouseButtonType::LEFT, LEFT_MOUSE_BUTTON)),
        mouse::Button::Middle => Some((MouseButtonType::MIDDLE, MIDDLE_MOUSE_BUTTON)),
        mouse::Button::Right => Some((MouseButtonType::RIGHT, RIGHT_MOUSE_BUTTON)),
        _ => None,
    }
}

/// The key itself, followed by one event per UTF-16 unit of the text it types.
fn key_events(event: &keyboard::Event) -> Vec<KeyEvent> {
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
    }) = event
    else {
        return Vec::new();
    };
    // On the keypad, `key` is End for a 1, also with Num Lock on.
    let key = match location {
        keyboard::Location::Numpad => modified_key,
        _ => key,
    };
    let (type_, text, repeat) = match event {
        keyboard::Event::KeyPressed { text, repeat, .. } => (
            KeyEventType::RAWKEYDOWN,
            typed_text(key, text.as_deref(), *modifiers),
            *repeat,
        ),
        _ => (KeyEventType::KEYUP, "", false),
    };
    let key_code = match modified_key {
        keyboard::Key::Character(c) => us_key_code(c, *location, modifiers.shift()),
        _ => None,
    }
    .or_else(|| windows_key_code(key, *physical_key));
    if key_code.is_none() && text.is_empty() {
        return Vec::new();
    }

    let mut flags = modifier_flags(*modifiers);
    if !text.is_empty() && modifiers.control() {
        flags = flags & !(CONTROL_DOWN | ALT_DOWN) | ALTGR_DOWN;
    }
    if *location == keyboard::Location::Numpad {
        flags |= IS_KEY_PAD;
    }
    if repeat {
        flags |= IS_REPEAT;
    }
    let event = |type_, character| KeyEvent {
        size: std::mem::size_of::<KeyEvent>(),
        type_,
        modifiers: flags,
        windows_key_code: key_code.unwrap_or(0),
        native_key_code: 0,
        is_system_key: 0,
        character,
        unmodified_character: character,
        focus_on_editable_field: 0,
    };
    let first = text.encode_utf16().next().unwrap_or(0);
    std::iter::once(event(type_, first))
        .chain(
            text.encode_utf16()
                .map(|unit| event(KeyEventType::CHAR, unit)),
        )
        .collect()
}

/// Empty for shortcuts and for control characters other than Enter.
fn typed_text<'a>(
    key: &keyboard::Key,
    text: Option<&'a str>,
    modifiers: keyboard::Modifiers,
) -> &'a str {
    // Windows reports AltGr as Ctrl+Alt. It types something else than the key alone.
    let alt_gr =
        modifiers.alt() && matches!(key, keyboard::Key::Character(c) if Some(c.as_str()) != text);
    if (modifiers.control() || modifiers.logo()) && !alt_gr {
        return "";
    }
    match text {
        _ if *key == keyboard::Key::Named(Named::Enter) => "\r",
        Some(text) if !text.contains(char::is_control) => text,
        _ => "",
    }
}

/// Chromium derives `event.key` from this code and Shift, as on a US keyboard.
fn us_key_code(character: &str, location: keyboard::Location, shift: bool) -> Option<c_int> {
    if location == keyboard::Location::Numpad {
        match character {
            "*" => return Some(0x6A),
            "+" => return Some(0x6B),
            "-" => return Some(0x6D),
            "." => return Some(0x6E),
            "/" => return Some(0x6F),
            _ => {}
        }
    }
    let (code, shifted) = match character {
        ";" => (0xBA, false),
        ":" => (0xBA, true),
        "=" => (0xBB, false),
        "+" => (0xBB, true),
        "," => (0xBC, false),
        "<" => (0xBC, true),
        "-" => (0xBD, false),
        "_" => (0xBD, true),
        "." => (0xBE, false),
        ">" => (0xBE, true),
        "/" => (0xBF, false),
        "?" => (0xBF, true),
        "`" => (0xC0, false),
        "~" => (0xC0, true),
        "[" => (0xDB, false),
        "{" => (0xDB, true),
        "\\" => (0xDC, false),
        "|" => (0xDC, true),
        "]" => (0xDD, false),
        "}" => (0xDD, true),
        "'" => (0xDE, false),
        "\"" => (0xDE, true),
        ")" => (0x30, true),
        "!" => (0x31, true),
        "@" => (0x32, true),
        "#" => (0x33, true),
        "$" => (0x34, true),
        "%" => (0x35, true),
        "^" => (0x36, true),
        "&" => (0x37, true),
        "*" => (0x38, true),
        "(" => (0x39, true),
        _ => return None,
    };
    (shifted == shift).then_some(code)
}

/// `None` for keys that aren't passed on unless they type something.
fn windows_key_code(key: &keyboard::Key, physical_key: keyboard::key::Physical) -> Option<c_int> {
    let code = match key {
        // For other characters the number means something else: `.` would be Delete.
        keyboard::Key::Character(_) => key
            .to_latin(physical_key)
            .filter(char::is_ascii_alphanumeric)
            .map_or(0, |c| c.to_ascii_uppercase() as c_int),
        keyboard::Key::Named(named) => match named {
            Named::Enter => 0x0D,
            Named::Tab => 0x09,
            Named::Space => 0x20,
            Named::Backspace => 0x08,
            Named::Delete => 0x2E,
            Named::Escape => 0x1B,
            Named::Insert => 0x2D,
            Named::Home => 0x24,
            Named::End => 0x23,
            Named::PageUp => 0x21,
            Named::PageDown => 0x22,
            Named::ArrowUp => 0x26,
            Named::ArrowDown => 0x28,
            Named::ArrowLeft => 0x25,
            Named::ArrowRight => 0x27,
            Named::F1 => 0x70,
            Named::F2 => 0x71,
            Named::F3 => 0x72,
            Named::F4 => 0x73,
            Named::F5 => 0x74,
            Named::F6 => 0x75,
            Named::F7 => 0x76,
            Named::F8 => 0x77,
            Named::F9 => 0x78,
            Named::F10 => 0x79,
            Named::F11 => 0x7A,
            Named::F12 => 0x7B,
            _ => return None,
        },
        keyboard::Key::Unidentified => return None,
    };
    Some(code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use iced::keyboard::key::{Code, NativeCode, Physical};
    use iced::keyboard::Modifiers;

    #[test]
    fn one_link_per_click() {
        let mut state = SharedState::new(Size::new(1, 1), 1.0);
        let mut open = |clicked, url: &str, gesture| {
            if clicked {
                state.clicked = Some(Instant::now());
            }
            state.new_window(Some(&CefString::from(url)), gesture);
            state.link.take()
        };
        let link = "https://a.example/";
        assert_eq!(open(false, link, 1), None);
        assert_eq!(open(true, link, 0), None);
        assert_eq!(open(false, "", 1), None);
        assert_eq!(open(false, link, 1).as_deref(), Some(link));
        assert_eq!(open(false, link, 1), None);
        state.clicked = Instant::now().checked_sub(CLICK_TIMEOUT);
        state.new_window(Some(&CefString::from(link)), 1);
        assert_eq!(state.link, None);
    }

    #[test]
    fn click_count() {
        let (left, right) = (mouse::Button::Left, mouse::Button::Right);
        let mut clicks = Clicks::default();
        assert_eq!(clicks.count(left), 1);
        let mut press = |button, x| {
            clicks.press(button, Point::new(x, 0.0));
            (clicks.count(left), clicks.count(right))
        };
        assert_eq!(press(left, 0.0), (1, 1));
        assert_eq!(press(left, 1.0), (2, 1));
        assert_eq!(press(right, 1.0), (2, 1));
        assert_eq!(press(left, 1.0), (3, 1));
        assert_eq!(press(right, 1.0), (3, 2));
        assert_eq!(press(left, 50.0), (1, 2));
        std::thread::sleep(std::time::Duration::from_millis(350));
        assert_eq!(press(left, 50.0), (1, 2));
        assert_eq!(press(left, 50.0), (2, 2));
    }

    /// An opaque image of one color, and the red of each pixel of an image.
    fn plain(red: u8, width: u32, height: u32) -> ImageInfo {
        let pixels = [red, 0, 0, 255].repeat((width * height) as usize);
        ImageInfo::new(pixels, PixelFormat::Rgba, width, height)
    }

    fn reds(image: &ImageInfo) -> Vec<u8> {
        let pixels = image.pixels();
        pixels.data().chunks(4).map(|pixel| pixel[0]).collect()
    }

    #[test]
    fn overlay_is_cut_at_the_edges() {
        let page = plain(0, 4, 3);
        let list = (1..=4).flat_map(|red| [red, 0, 0, 255]).collect();
        let list = ImageInfo::new(list, PixelFormat::Rgba, 2, 2);
        for (x, y, expected) in [
            (1, 1, [0, 0, 0, 0, 0, 1, 2, 0, 0, 3, 4, 0]),
            (-1, 0, [2, 0, 0, 0, 4, 0, 0, 0, 0, 0, 0, 0]),
            (3, 0, [0, 0, 0, 1, 0, 0, 0, 3, 0, 0, 0, 0]),
            (0, -1, [3, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
            (0, 2, [0, 0, 0, 0, 0, 0, 0, 0, 1, 2, 0, 0]),
            (4, 0, [0; 12]),
            (0, -2, [0; 12]),
            (i32::MAX, i32::MIN, [0; 12]),
        ] {
            assert_eq!(reds(&overlay(&page, &list, x, y)), expected, "{x} {y}");
        }
        let covered = overlay(&page, &plain(9, 8, 8), -2, -2);
        assert_eq!(reds(&covered), [9; 12]);
        assert_eq!((covered.width, covered.height), (4, 3));
    }

    #[test]
    fn popup() {
        let shown = |state: &SharedState, page: &ImageInfo| {
            let reds = reds(&state.compose(page));
            let first = reds.iter().position(|&red| red != 0);
            (first, reds.iter().filter(|&&red| red != 0).count())
        };
        let bgra = |pixels: usize| [0, 0, 5, 255].repeat(pixels);
        let page = plain(0, 15, 15);
        let mut state = SharedState::new(Size::new(10, 10), 1.5);

        state.paint_popup(&bgra(9), 3, 3);
        assert!(!state.popup_changed);
        state.show_popup(true);
        state.move_popup((2, 1));
        assert_eq!(shown(&state, &page), (None, 0));
        state.paint_popup(&bgra(9), 3, 3);
        // 1 * 1.5 is rounded down to 1 row of 15 pixels.
        assert_eq!(shown(&state, &page), (Some(18), 9));

        state.popup_changed = false;
        state.move_popup((2, 1));
        state.paint_popup(&bgra(9), 3, 4);
        state.paint_popup(&[], 0, 4);
        state.paint_popup(&bgra(1), u32::MAX, u32::MAX);
        assert!(!state.popup_changed);

        for position in [(c_int::MIN, 0), (0, c_int::MAX), (c_int::MAX, c_int::MIN)] {
            state.move_popup(position);
            assert!(std::mem::take(&mut state.popup_changed));
            assert_eq!(shown(&state, &page), (None, 0));
        }

        state.move_popup((0, 0));
        state.paint_popup(&bgra(100 * 50), 100, 50);
        let image = state.popup.as_ref().unwrap().image.as_ref().unwrap();
        assert_eq!((image.width, image.height), (15, 15));
        assert_eq!(shown(&state, &page), (Some(0), 225));

        state.show_popup(false);
        state.paint_popup(&bgra(9), 3, 3);
        assert_eq!(shown(&state, &page), (None, 0));
        assert_eq!(state.compose(&page).generation, page.generation);
    }

    fn character(c: &str) -> keyboard::Key {
        keyboard::Key::Character(c.into())
    }

    fn press(key: keyboard::Key, text: &str, modifiers: Modifiers) -> Vec<(u32, i32, u16)> {
        press_at(
            key.clone(),
            key,
            Physical::Unidentified(NativeCode::Unidentified),
            text,
            modifiers,
        )
    }

    /// Type, key code and character of each event.
    fn press_at(
        key: keyboard::Key,
        modified_key: keyboard::Key,
        physical_key: Physical,
        text: &str,
        modifiers: Modifiers,
    ) -> Vec<(u32, i32, u16)> {
        key_events(&keyboard::Event::KeyPressed {
            key,
            modified_key,
            physical_key,
            location: keyboard::Location::Standard,
            modifiers,
            text: Some(text.into()),
            repeat: false,
        })
        .iter()
        .map(|event| {
            (
                event.type_.get_raw(),
                event.windows_key_code,
                event.character,
            )
        })
        .collect()
    }

    const DOWN: u32 = 0;
    const CHAR: u32 = 3;

    #[test]
    fn typed_characters() {
        let none = Modifiers::empty();
        for (key, text, modifiers, code) in [
            ("a", "a", none, 0x41),
            ("a", "A", Modifiers::SHIFT, 0x41),
            ("2", "@", Modifiers::SHIFT, 0x32),
            (".", ".", none, 0xBE),
            ("'", "'", none, 0xDE),
            (".", ":", Modifiers::SHIFT, 0xBA),
            ("8", "(", Modifiers::SHIFT, 0x39),
            ("8", "[", none, 0xDB),
            // On a US keyboard, `/` needs no Shift and `+` does.
            ("7", "/", Modifiers::SHIFT, 0x37),
            ("+", "+", none, 0),
            ("\u{df}", "\u{df}", none, 0),
            // AltGr on a German layout, as Windows and as X11 report it.
            ("q", "@", Modifiers::CTRL | Modifiers::ALT, 0x51),
            ("q", "@", none, 0x51),
        ] {
            let unit = text.encode_utf16().next().unwrap();
            let physical = Physical::Unidentified(NativeCode::Unidentified);
            assert_eq!(
                press_at(character(key), character(text), physical, text, modifiers),
                [(DOWN, code, unit), (CHAR, code, unit)],
                "{key} {text}"
            );
        }
    }

    #[test]
    fn one_event_per_utf16_unit() {
        let units = |text| {
            let events = press(character("x"), text, Modifiers::empty());
            events[1..].iter().map(|event| event.2).collect::<Vec<_>>()
        };
        assert_eq!(units("\u{1F600}"), [0xD83D, 0xDE00]);
        assert_eq!(units("\u{b4}x"), [0xB4, 0x78]);
    }

    #[test]
    fn dead_keys() {
        let space = keyboard::Key::Named(Named::Space);
        assert_eq!(
            press(space, "'", Modifiers::empty()),
            [(DOWN, 0x20, 0x27), (CHAR, 0x20, 0x27)]
        );
        let dead = keyboard::Key::Unidentified;
        assert_eq!(press(dead.clone(), "", Modifiers::empty()), []);
        assert_eq!(
            press(dead, "^", Modifiers::empty()),
            [(DOWN, 0, 0x5E), (CHAR, 0, 0x5E)]
        );
    }

    #[test]
    fn only_enter_types_a_control_character() {
        let named = |named, text| press(keyboard::Key::Named(named), text, Modifiers::empty());
        assert_eq!(
            named(Named::Enter, "\r"),
            [(DOWN, 0x0D, 0x0D), (CHAR, 0x0D, 0x0D)]
        );
        assert_eq!(named(Named::Backspace, "\u{8}"), [(DOWN, 0x08, 0)]);
        assert_eq!(named(Named::Tab, "\t"), [(DOWN, 0x09, 0)]);
        assert_eq!(named(Named::Escape, "\u{1b}"), [(DOWN, 0x1B, 0)]);
        assert_eq!(named(Named::Shift, ""), []);
    }

    #[test]
    fn shortcuts_type_nothing() {
        for (key, code) in [("c", Code::KeyC), ("\u{441}", Code::KeyC)] {
            for text in ["\u{3}", key] {
                let (key, code) = (character(key), Physical::Code(code));
                assert_eq!(
                    press_at(key.clone(), key, code, text, Modifiers::CTRL),
                    [(DOWN, 0x43, 0)]
                );
            }
        }
        assert_eq!(
            press(character("c"), "c", Modifiers::LOGO),
            [(DOWN, 0x43, 0)]
        );
        assert_eq!(
            press(character("/"), "/", Modifiers::CTRL),
            [(DOWN, 0xBF, 0)]
        );
        let ctrl_alt = Modifiers::CTRL | Modifiers::ALT;
        assert_eq!(press(character("1"), "1", ctrl_alt), [(DOWN, 0x31, 0)]);
    }

    #[test]
    fn flags() {
        assert_eq!(modifier_flags(Modifiers::empty()), 0);
        assert_eq!(modifier_flags(Modifiers::all()), 2 | 4 | 8 | 128);

        let keypad = |modified_key, text: Option<&str>| {
            key_events(&keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(Named::End),
                modified_key,
                physical_key: Physical::Code(Code::Numpad1),
                location: keyboard::Location::Numpad,
                modifiers: Modifiers::SHIFT,
                text: text.map(Into::into),
                repeat: true,
            })
        };
        let codes = |events: &[KeyEvent]| -> Vec<_> {
            events
                .iter()
                .map(|e| (e.windows_key_code, e.character))
                .collect()
        };
        let digit = keypad(character("1"), Some("1"));
        assert_eq!(codes(&digit), [(0x31, 0x31), (0x31, 0x31)]);
        assert!(digit.iter().all(|event| event.modifiers == 2 | 512 | 8192));
        for (operator, code) in [
            ("*", 0x6A),
            ("+", 0x6B),
            ("-", 0x6D),
            (".", 0x6E),
            ("/", 0x6F),
        ] {
            let events = keypad(character(operator), Some(operator));
            assert_eq!(events[0].windows_key_code, code);
        }
        let end = keypad(keyboard::Key::Named(Named::End), None);
        assert_eq!(codes(&end), [(0x23, 0)]);
    }

    #[test]
    fn root_cache_is_new_and_private() {
        let (a, b) = (create_root_cache().unwrap(), create_root_cache().unwrap());
        assert_ne!(a, b);
        assert!(a.is_absolute());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&a).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
        }
        std::fs::remove_dir(a).unwrap();
        std::fs::remove_dir(b).unwrap();
    }

    #[test]
    fn urls() {
        assert_eq!(
            reported_url("data:text/html;charset=utf-8,a".into()),
            "about:blank"
        );
        let url = "https://example.com/?data:#a";
        assert_eq!(reported_url(url.into()), url);
    }
}
