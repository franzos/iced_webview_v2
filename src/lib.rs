//! Web views for iced applications.
//!
//! A Cargo feature adds an engine, and a type parameter chooses it:
//!
//! - `litehtml`, the default: [litehtml](https://github.com/franzos/litehtml-rs), HTML and CSS for
//!   mail and documents, drawn on the CPU.
//! - `blitz`: [Blitz](https://github.com/DioxusLabs/blitz), modern CSS drawn on the GPU, without
//!   JavaScript.
//! - `servo`: [Servo](https://servo.org/), a full browser engine in the app's process.
//! - `cef`: [CEF](https://github.com/tauri-apps/cef-rs), Chromium in processes of its own, on Linux.
//!
//! [`basic::WebView`] shows one view at a time and refers to views by index. [`advanced::WebView`]
//! refers to them by [`ViewId`] and can show several at once.
//!
//! # Basic usage
//!
//! ```rust,ignore
//! enum Message {
//!     WebView(iced_webview::Action),
//! }
//!
//! struct State {
//!     webview: iced_webview::WebView<iced_webview::Litehtml, Message>,
//! }
//!
//! fn update(state: &mut State, message: Message) -> Task<Message> {
//!     match message {
//!         Message::WebView(action) => state.webview.update(action),
//!     }
//! }
//!
//! fn view(state: &State) -> Element<'_, Message> {
//!     state.webview.view().map(Message::WebView).boxed()
//! }
//!
//! fn subscription(state: &State) -> Subscription<Message> {
//!     state.webview.subscription().map(Message::WebView)
//! }
//! ```
//!
//! [`Action::CreateView`] creates a view, [`Action::ChangeView`] shows it. The
//! [examples](https://github.com/franzos/iced_webview_v2/tree/next/examples) are complete apps.
//!
//! # Updates
//!
//! Pages load, scroll and animate while the webview gets [`Action::Update`]. `subscription()` sends
//! it while there's something to do. It exists for litehtml, Blitz and Servo. With CEF, send
//! [`Action::Update`] or [`advanced::Action::UpdateAll`] from a timer, for example every 16 ms.
//!
//! Without updates, [`basic::WebView`] still shows [`PageType::Html`] with litehtml and Blitz, but:
//!
//! - litehtml loads no remote images.
//! - Blitz doesn't redraw when it's scrolled or a resource arrives. A page with a linked stylesheet
//!   stays white, and a CSS fade-in stops half way.
//!
//! # Untrusted HTML
//!
//! For apps that show mail or pages of others:
//!
//! - Turn remote content off with [`WebView::set_remote_content`] until the user asks for it. An
//!   image in a mail tells its sender when and from where the mail was opened. CEF doesn't support
//!   it.
//! - Limit the size of [`PageType::Html`], for example to 1 or 2 MB. The library only limits pages
//!   it fetches. Layout runs on the app's thread, and a page made to be slow can block it for
//!   seconds even below that. With Blitz it can be hours, because the cost of CSS selectors isn't
//!   limited.
//! - Pages can make the app request any http(s) address, `localhost` and private networks included
//!   (SSRF), and redirects are followed. Turning remote content off stops this for everything but
//!   the page itself and the links a user follows.
//! - With litehtml and Blitz, a clicked link arrives in [`WebView::on_action`] as
//!   [`Action::GoToUrl`], before anything is requested. Check or refuse it there. Servo and CEF
//!   only do this for links to a new window. CEF looks up the host and connects to it before that.
//!   Both follow other links on their own, and [`WebView::on_url_change`] reports them afterwards.
//! - Servo and CEF run scripts. Servo has no sandbox.
//!
//! litehtml and Blitz refuse pages over 2 MB (`set_max_page_size` changes that), stylesheets over
//! 1 MB and images over 10 MB, and give up after 30 seconds.
use std::sync::atomic::{AtomicU64, Ordering};

use iced::widget::image;

/// Engine Trait and Engine implementations
pub mod engines;
pub use engines::{Engine, PageType, PixelFormat, ViewId};

mod webview;
pub use basic::{Action, WebView};
pub use webview::{advanced, basic};

#[cfg(feature = "blitz")]
pub use engines::blitz::Blitz;

#[cfg(feature = "litehtml")]
pub use engines::litehtml::Litehtml;

#[cfg(feature = "servo")]
pub use engines::servo::Servo;

#[cfg(feature = "cef")]
pub use engines::cef_engine::{cef_subprocess_check, Cef};

pub(crate) mod util;

#[cfg(any(feature = "litehtml", feature = "blitz"))]
pub(crate) mod fetch;

// Monotonic frame counter; lets the shader pipeline skip re-uploading unchanged pixels.
static FRAME_GENERATION: AtomicU64 = AtomicU64::new(0);

fn next_generation() -> u64 {
    FRAME_GENERATION.fetch_add(1, Ordering::Relaxed)
}

/// A frame's pixels tagged with their generation, for the shader widget path.
#[cfg_attr(
    not(any(feature = "servo", feature = "cef", feature = "blitz")),
    allow(dead_code)
)]
#[derive(Clone, Debug)]
pub struct FramePixels {
    handle: image::Handle,
    pub(crate) generation: u64,
}

impl FramePixels {
    #[cfg_attr(
        not(any(feature = "servo", feature = "cef", feature = "blitz")),
        allow(dead_code)
    )]
    pub(crate) fn data(&self) -> &[u8] {
        match &self.handle {
            image::Handle::Rgba { pixels, .. } => pixels,
            _ => &[],
        }
    }
}

/// Image details for passing the view around
#[derive(Clone, Debug)]
pub struct ImageInfo {
    width: u32,
    height: u32,
    handle: image::Handle,
    generation: u64,
}

impl Default for ImageInfo {
    fn default() -> Self {
        Self::blank(Self::WIDTH, Self::HEIGHT)
    }
}

impl ImageInfo {
    // The default dimensions
    const WIDTH: u32 = 800;
    const HEIGHT: u32 = 800;

    #[allow(dead_code)]
    fn new(mut pixels: Vec<u8>, format: PixelFormat, width: u32, height: u32) -> Self {
        // R, G, B, A: drop any trailing partial pixel from engine data.
        pixels.truncate(pixels.len() / 4 * 4);

        if let PixelFormat::Bgra = format {
            pixels
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .for_each(|chunk| chunk.swap(0, 2));
        }

        Self {
            width,
            height,
            handle: image::Handle::from_rgba(width, height, pixels),
            generation: next_generation(),
        }
    }

    /// Get the image handle for direct rendering. It shares the pixels.
    pub fn as_handle(&self) -> image::Handle {
        self.handle.clone()
    }

    /// Image width.
    pub fn image_width(&self) -> u32 {
        self.width
    }

    /// Image height.
    pub fn image_height(&self) -> u32 {
        self.height
    }

    /// Raw RGBA pixel data for direct GPU upload (shader widget path).
    pub fn pixels(&self) -> FramePixels {
        FramePixels {
            handle: self.handle.clone(),
            generation: self.generation,
        }
    }

    fn blank(width: u32, height: u32) -> Self {
        // Fall back to 1x1 if the buffer size would overflow usize.
        let (w, h) = (width as usize)
            .checked_mul(height as usize)
            .and_then(|n| n.checked_mul(4))
            .map_or((1u32, 1u32), |_| (width, height));

        Self {
            width: w,
            height: h,
            handle: image::Handle::from_rgba(w, h, vec![255; w as usize * h as usize * 4]),
            generation: next_generation(),
        }
    }
}
