use std::collections::HashMap;
use std::fmt;
#[cfg(feature = "blitz")]
use std::sync::{Arc, Mutex};

use crate::webview::common::without_credentials;
use crate::ImageInfo;
use iced::keyboard;
use iced::mouse::{self, Interaction};
use iced::Point;
use iced::Size;

/// A scene painted by Blitz, which the shader widget draws on iced's wgpu device.
#[cfg(feature = "blitz")]
pub struct GpuFrame {
    pub scene: vello::Scene,
    pub width: u32,
    pub height: u32,
}

/// Shared slot used by blitz to publish a freshly painted scene and by the
/// shader pipeline to read it. A scene stays until the next one replaces it.
#[cfg(feature = "blitz")]
pub type GpuFrameHandle = Arc<Mutex<Option<GpuFrame>>>;

#[cfg(any(feature = "blitz", feature = "servo"))]
mod keys;

mod view_manager;
pub use view_manager::ViewManager;

/// A Blitz implementation of Engine (Stylo + Taffy + Vello)
#[cfg(feature = "blitz")]
pub mod blitz;
#[cfg(feature = "blitz")]
mod blitz_net;

/// A litehtml implementation of Engine for HTML rendering
#[cfg(feature = "litehtml")]
pub mod litehtml;

/// A Servo implementation of Engine (full browser: HTML5, CSS3, JS)
#[cfg(feature = "servo")]
pub mod servo;

/// A CEF/Chromium implementation of Engine (full browser via cef-rs)
#[cfg(feature = "cef")]
pub mod cef_engine;

/// Creation of new pages to be of a html type or a url
#[derive(Clone, Eq, PartialEq, PartialOrd, Ord)]
pub enum PageType {
    /// The page at a URL. litehtml and Blitz load http(s) only, and need `on_action`.
    Url(String),
    /// HTML from the app. Its size isn't limited, see the crate documentation. litehtml loads its
    /// images, but not the stylesheets it links to or imports.
    Html(String),
}

impl fmt::Debug for PageType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Url(url) => {
                let url = without_credentials(url.clone());
                f.debug_tuple("Url").field(&url).finish()
            }
            Self::Html(html) => f.debug_tuple("Html").field(&html.len()).finish(),
        }
    }
}

/// Enables browser engines to display their images in different formats
pub enum PixelFormat {
    /// RGBA
    Rgba,
    /// BGRA
    Bgra,
}

/// Alias of usize used for controlling specific views
/// Only used by advanced to get views, basic simply uses u32
pub type ViewId = usize;

/// How often `subscription()` updates a view that has something to draw.
#[cfg(any(feature = "litehtml", feature = "blitz"))]
const FRAME_TIME: std::time::Duration = std::time::Duration::from_millis(16);

/// How long after a click or Enter a page may open a link in a new window. In Servo also how long
/// the window may take to navigate, and how long a page may navigate while remote content is off.
#[cfg(any(feature = "servo", feature = "cef"))]
const CLICK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// What a key press wants from the clipboard. It has no `Debug`, because it holds the user's text.
#[doc(hidden)]
pub enum ClipboardRequest {
    Copy(String),
    /// The text is gone from this field.
    Cut(u64, String),
    /// Text for this field, see [`Engine::paste`].
    Paste(u64),
}

/// Trait to handle multiple browser engines
/// Passing a View id that does not exist is handled gracefully (no-op / defaults)
pub trait Engine {
    /// Used to do work in the actual browser engine
    fn update(&mut self);
    /// Request a new render pass from the engine
    fn render(&mut self);
    /// Flush a pending render for a specific view, if one is needed.
    ///
    /// This does **not** force an unconditional render. It only performs the
    /// (potentially expensive) render work when the view has been marked dirty
    /// by a prior state change (`goto`, `resize`, `refresh`, `update`, etc.).
    /// Callers should treat this as a "render-if-dirty" flush point, not a
    /// "render right now regardless" command.
    fn request_render(&mut self, id: ViewId);
    /// Creates new a new (possibly blank) view and returns the ViewId to interact with it
    fn new_view(&mut self, size: Size<u32>, content: Option<PageType>) -> ViewId;
    /// Removes desired view
    fn remove_view(&mut self, id: ViewId);
    /// Whether a view with this id currently exists.
    fn has_view(&self, _id: ViewId) -> bool {
        false
    }

    /// Resizes webview
    fn resize(&mut self, size: Size<u32>);
    /// Set the display scale factor for HiDPI rendering. Default is no-op.
    fn set_scale_factor(&mut self, _scale: f32) {}

    /// Whether this engine can fetch and render URLs natively.
    /// Engines that return `false` rely on the webview layer to fetch HTML.
    fn handles_urls(&self) -> bool {
        true
    }

    /// lets the engine handle keyboard events
    fn handle_keyboard_event(&mut self, id: ViewId, event: keyboard::Event);
    /// lets the engine handle mouse events
    fn handle_mouse_event(&mut self, id: ViewId, point: Point, event: mouse::Event);
    /// Scrolls a view. litehtml first tries the element at the last cursor position.
    fn scroll(&mut self, id: ViewId, delta: mouse::ScrollDelta);

    /// Tell a view that it gained or lost the keyboard focus.
    #[doc(hidden)]
    fn set_focus(&mut self, _id: ViewId, _focused: bool) {}
    /// Whether Tab moves the focus inside a page. If not, the app gets the key.
    #[doc(hidden)]
    fn takes_tab(&self) -> bool {
        true
    }

    /// What the last keyboard event wants from the clipboard. Nothing but a key press may cause it.
    #[doc(hidden)]
    fn take_clipboard_request(&mut self, _id: ViewId) -> Option<ClipboardRequest> {
        None
    }
    /// Insert text into this field, if it still has the focus.
    #[doc(hidden)]
    fn paste(&mut self, _id: ViewId, _field: u64, _text: &str) {}
    /// Put text that was cut back into its field, wherever the focus is.
    #[doc(hidden)]
    fn restore_cut(&mut self, _id: ViewId, _field: u64, _text: &str) {}

    /// Go to a specific page type
    fn goto(&mut self, id: ViewId, page_type: PageType);
    /// Refresh specific view
    fn refresh(&mut self, id: ViewId);
    /// Moves forward on view
    fn go_forward(&mut self, id: ViewId);
    /// Moves back on view
    fn go_back(&mut self, id: ViewId);

    /// Gets current url from view
    fn get_url(&self, id: ViewId) -> String;
    /// Gets current title from view
    fn get_title(&self, id: ViewId) -> String;
    /// Gets current cursor status from view
    fn get_cursor(&self, id: ViewId) -> Interaction;
    /// Gets the frame drawn on the CPU. Blitz draws on the GPU and returns a 1x1 image. In litehtml
    /// it's the whole page without its `:hover` and `:active` styles, and without what scrolled in it
    /// since it was drawn.
    fn get_view(&self, id: ViewId) -> &ImageInfo;

    /// Rows that cover the ones of `get_view()`, each image with its first row. It has the width of
    /// the frame.
    #[doc(hidden)]
    fn get_patch(&self, _id: ViewId) -> &[(u32, ImageInfo)] {
        &[]
    }

    /// Whether a view has to hear that the cursor left, or it keeps its hover styles.
    #[doc(hidden)]
    fn has_cursor(&self, _id: ViewId) -> bool {
        false
    }

    /// Current vertical scroll offset (logical pixels).
    fn get_scroll_y(&self, _id: ViewId) -> f32 {
        0.0
    }

    /// Total content height (logical pixels). Zero means the engine manages scrolling.
    fn get_content_height(&self, _id: ViewId) -> f32 {
        0.0
    }

    /// Gets the currently selected text from a view, if any.
    fn get_selected_text(&self, _id: ViewId) -> Option<String> {
        None
    }

    /// Selection highlight rectangles for overlay rendering.
    /// Returns `[x, y, width, height]` in logical coordinates of the document.
    fn get_selection_rects(&self, _id: ViewId) -> &[[f32; 4]] {
        &[]
    }

    /// Take the last anchor click URL from a view, if any.
    /// Called after `update` and after mouse and keyboard events to detect link navigation.
    /// Engines that handle URLs only report links to a new window, with their full URL.
    fn take_anchor_click(&mut self, _id: ViewId) -> Option<String> {
        None
    }

    /// Scroll to a named fragment (e.g. `"section2"` for `#section2`).
    /// Returns `true` if the fragment was found and the view scrolled.
    fn scroll_to_fragment(&mut self, _id: ViewId, _fragment: &str) -> bool {
        false
    }

    /// Return image URLs discovered during layout that still need fetching.
    /// Each entry is `(view_id, src, baseurl, redraw_on_ready)` — the
    /// consumer resolves URLs against baseurl and threads `redraw_on_ready`
    /// back through `load_image_from_bytes`.
    fn take_pending_images(&mut self) -> Vec<(ViewId, String, String, bool)> {
        Vec::new()
    }

    /// Pre-load a CSS cache into a view's container so `import_css` can
    /// resolve stylesheets without network access during parsing.
    fn set_css_cache(&mut self, _id: ViewId, _cache: HashMap<String, String>) {}

    /// Turn loading of remote images, stylesheets and other resources of a page on or off.
    /// Returns whether the engine enforces it.
    ///
    /// Once it's off, `take_pending_images` returns nothing.
    fn set_remote_content(&mut self, _enabled: bool) -> bool {
        false
    }

    /// Whether the webview layer fetches a page's stylesheets and images. `false` for engines
    /// that fetch them on their own, and while remote content is off.
    #[doc(hidden)]
    fn prefetches_css(&self) -> bool {
        true
    }

    /// The webview layer starts fetching a page for this view, to show it with `goto` later.
    #[doc(hidden)]
    fn page_requested(&mut self, _id: ViewId) {}

    /// Inject fetched image bytes into a view's container, keyed by the
    /// `src` that `take_pending_images` returned. When `redraw_on_ready` is true, the
    /// image doesn't affect layout (CSS background or `<img>` with explicit
    /// dimensions) so `doc.render()` can be skipped — only a redraw is needed.
    fn load_image_from_bytes(
        &mut self,
        _id: ViewId,
        _url: &str,
        _bytes: &[u8],
        _redraw_on_ready: bool,
    ) {
    }

    /// Flush all staged images into the document and redraw.
    /// Called when a view's last image fetch has completed, or a second
    /// after its first image arrived, so a batch needs a single redraw. If
    /// the last call was slow, it takes longer.
    fn flush_staged_images(&mut self, _id: ViewId, _size: Size<u32>) {}

    /// Return all active view IDs.
    fn view_ids(&self) -> Vec<ViewId> {
        Vec::new()
    }

    /// GPU-direct paint hook for blitz. When `Some`, the widget renders the
    /// scene with iced's wgpu device and ignores the pixels of `get_view()`.
    /// Every new scene needs a new [`ImageInfo`] there, or it isn't rendered.
    #[cfg(feature = "blitz")]
    fn gpu_frame(&self, _id: ViewId) -> Option<GpuFrameHandle> {
        None
    }
}
