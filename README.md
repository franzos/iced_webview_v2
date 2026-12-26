# Iced_webview

[![Rust](https://github.com/franzos/iced_webview_v2/actions/workflows/rust.yml/badge.svg)](https://github.com/franzos/iced_webview_v2/actions/workflows/rust.yml)
[![crates.io](https://img.shields.io/crates/v/iced_webview_v2.svg)](https://crates.io/crates/iced_webview_v2)
[![OpenSSF Scorecard](https://api.scorecard.dev/projects/github.com/franzos/iced_webview_v2/badge)](https://scorecard.dev/viewer/?uri=github.com/franzos/iced_webview_v2)

A library to embed web views in iced applications, with a choice of four engines:

- [litehtml] - lightweight HTML and CSS, drawn on the CPU. No JavaScript. Good for static content like emails
- [Blitz] - HTML and modern CSS in Rust (Stylo, Taffy, Vello), drawn on iced's GPU device. No JavaScript
- [Servo] - full browser engine with JavaScript (SpiderMonkey), in the app's process
- [CEF] - Chromium through cef-rs, in processes of its own. Linux only

| Blitz | litehtml | Servo | CEF |
|-------|----------|-------|-----|
| ![Blitz](assets/webview_blitz.png) | ![litehtml](assets/webview_litehtml.png) | ![Servo](assets/webview_servo.png) | ![CEF](assets/webview_cef.png) |

## Compatibility

| iced                             | iced_webview             |
|----------------------------------|--------------------------|
| `master` at `1778a67` (wgpu 30)  | branch `next`            |
| 0.14                             | `main`, 0.0.9 to 0.1.x   |
| 0.13                             | 0.0.5                    |

The `next` branch uses litehtml 0.2.9, Blitz `0.3.0-beta.7`, Servo 0.9 and CEF 156. All four build together. It isn't on crates.io, because iced `master` is a git dependency.

## Usage

Add both crates to your `Cargo.toml`. The `rev` of iced has to be the one this library uses:

```toml
[dependencies]
iced_webview_v2 = { git = "https://github.com/franzos/iced_webview_v2", branch = "next" }
iced = { git = "https://github.com/iced-rs/iced", rev = "1778a675d3183f40c2e7cc2ab3234fe03cdba734", features = ["advanced", "image", "tokio", "wgpu"] }
```

The default engine is `litehtml`. To use a different one, disable the defaults and pick `blitz`, `servo` or `cef`:

```toml
iced_webview_v2 = { git = "https://github.com/franzos/iced_webview_v2", branch = "next", default-features = false, features = ["blitz"] }
```

An app that enables both `blitz` and `servo` also needs these lines, or Cargo finds no ICU version that suits both:

```toml
[patch.crates-io]
icu_capi = { git = "https://github.com/franzos/iced_webview_v2", branch = "next" }
mozjs_icu_collator = { git = "https://github.com/franzos/iced_webview_v2", branch = "next" }
```

### Minimal example

```rust
use iced::{Element, Subscription, Task, Widget};
use iced_webview::{Action, PageType, WebView};

type Engine = iced_webview::Litehtml; // or Blitz, Servo; for Cef, see "Updates" and "Setting up CEF"

#[derive(Debug, Clone)]
enum Message {
    WebView(Action),
    ViewCreated,
}

struct App {
    webview: WebView<Engine, Message>,
    ready: bool,
}

impl App {
    fn new() -> (Self, Task<Message>) {
        let webview = WebView::new()
            .on_create_view(Message::ViewCreated)
            .on_action(Message::WebView);
        (
            Self {
                webview,
                ready: false,
            },
            Task::done(Message::WebView(Action::CreateView(PageType::Url(
                "https://example.com".to_string(),
            )))),
        )
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::WebView(action) => self.webview.update(action),
            Message::ViewCreated => {
                self.ready = true;
                self.webview.update(Action::ChangeView(0))
            }
        }
    }

    fn view(&self) -> Element<'_, Message> {
        if self.ready {
            self.webview.view().map(Message::WebView).boxed()
        } else {
            iced::widget::text("Loading...").boxed()
        }
    }

    fn subscription(&self) -> Subscription<Message> {
        self.webview.subscription().map(Message::WebView)
    }
}

fn main() -> iced::Result {
    iced::application(App::new, App::update, App::view)
        .title("Webview")
        .subscription(App::subscription)
        .run()
}
```

Use `PageType::Url` to load a URL, or `PageType::Html` to render an HTML string. `on_action` is required with litehtml and Blitz. `on_url_change` and `on_title_change` report what the view shows.

### Updates

Pages load, scroll and animate while the webview gets `Action::Update`. `subscription()` sends it while there's something to do, and an idle page causes no redraws in litehtml and Blitz. It exists for litehtml, Blitz and Servo. For CEF, use a timer:

```rust
iced::time::every(Duration::from_millis(16)).map(|_| Message::WebView(Action::Update)) // UpdateAll in advanced
```

Without updates, Servo and CEF show nothing. The basic `WebView` still renders `PageType::Html` with litehtml and Blitz, but litehtml loads no remote images, and Blitz doesn't redraw when it's scrolled or a stylesheet arrives, and stops a CSS fade-in half way.

### Basic and advanced

`iced_webview::WebView` shows one view at a time and numbers its views: create one with `Action::CreateView`, show it with `Action::ChangeView(index)`, render it with `webview.view()`. Closing a view shifts the index of every later one.

`iced_webview::advanced::WebView` refers to views by `ViewId`: `on_create_view` hands you the id, and `webview.view(id)` renders that view. Use it for tabs, or for several views at once. They all have the same size.

### Input

- **Focus** - a click or tap in the view gives it the keyboard. One elsewhere takes it away, and so does `operation::focus` for another widget. The view has no id, but `focus_next` and `focus_previous` reach it. In Blitz, Servo and CEF, Tab then stays inside the page. litehtml only knows Ctrl+C / Cmd+C, which copies, and Tab leaves the view.
- **Links** - with litehtml and Blitz, a clicked http(s) link arrives in `on_action` as `Action::GoToUrl`. Pass it to `update` to follow it, or handle it yourself. Servo and CEF follow links on their own, except for links to a new window (`target=_blank`, a middle click, `window.open()`), which arrive in `on_action` too. Without `on_action`, those open in the same view.
- **Copying** - with litehtml and Blitz, `on_copy` gets the selected text and the app puts it on the clipboard. In Blitz it also gets what is copied or cut in text fields, and without it, Blitz writes to the clipboard directly. Servo and CEF use the system clipboard on their own.
- **Pasting** - Blitz pastes into text fields if `on_action` is set. Servo and CEF paste on their own.

### Untrusted HTML

- `set_remote_content(false)` keeps a page from loading images, stylesheets, fonts and frames, so a mail can't report that it was opened. It returns whether the engine enforces it: litehtml, Blitz and Servo do, CEF doesn't. The page itself and links the user follows still load.
- Pages can make the app request any http(s) address, including `localhost` and private networks (SSRF).
- `PageType::Html` has no size limit. Set your own, for example 1 or 2 MB. With litehtml, a page made of many elements and many CSS selectors can still block the app for 10 seconds at that size.
- Blitz doesn't limit the cost of CSS selectors. 6,000 elements and a single `a ~ b` rule, 100 KB of HTML, block the app for 10 seconds, and ten times as many elements for hours. litehtml has a limit for it.
- litehtml and Blitz limit what they load and draw. Servo and CEF don't:

| | litehtml | Blitz |
|---|---|---|
| Page from a URL, `set_max_page_size` changes it | 2 MB | 2 MB |
| Stylesheet | 1 MB, 4 MB per page | 1 MB |
| Image or other resource | 10 MB | 10 MB |
| Together, per page | 128 images, 64 MB | 512 requests, 64 MB |
| Time | 30 s for a page with its stylesheets, 30 s per image | 30 s for a page, 30 s per request |
| Unpacked images and fonts, per page | 512 MB of images | 512 MB |
| Page | cut at 32,768 px, or at 256 MiB of pixels | 256 levels of nesting, 100,000 elements |

### Rendering

- **litehtml** draws the whole page on the CPU and shows it as an iced image, with hover styles and scrolled elements in a second one on top. It also works with iced's software renderer.
- **Blitz** draws the visible part with Vello on iced's own `wgpu` device, straight into a texture.
- **Servo** and **CEF** draw on the CPU, and new frames are uploaded to a texture.

Blitz, Servo and CEF need iced's `wgpu` renderer and show nothing with the software one. Pages without a background are shown on white. Colors are right on the `Unorm` surface that iced picks by default. If you turn off iced's `web-colors` feature, the surface is sRGB, and in a build with `blitz` those three come out too light.

## Requirements

- Rust 1.93, or 1.96 with Blitz
- litehtml: a C and a C++ compiler. The bindings are pre-generated, so it needs no `libclang`
- Blitz: a C compiler, `pkg-config` and `fontconfig`
- Servo: a C++ compiler, `clang` with `libclang`, `make`, `cmake`, `python`, `nasm`, `pkg-config` and `fontconfig`
- CEF: Linux. The build downloads the CEF binaries (about 320 MB, 1.5 GB unpacked), into `CEF_PATH` if it's set, which the app then needs at run time too

### Setting up CEF

Call this at the top of `main()`, because Chromium starts its processes from the app's binary:

```rust
if iced_webview::cef_subprocess_check() {
    return Ok(());
}
```

`cargo run` finds `libcef.so`. If you start the app without it, the library has to be on the loader's search path.

On Guix, use `manifest-cef.scm` with FHS emulation:

```sh
guix shell --container --emulate-fhs --network \
  --share=$HOME/.cargo --share=$HOME/.cache \
  --expose=$XDG_RUNTIME_DIR --expose=/var/run/dbus \
  -m manifest-cef.scm -- sh -c \
  "XDG_RUNTIME_DIR=$XDG_RUNTIME_DIR WAYLAND_DISPLAY=$WAYLAND_DISPLAY \
   DBUS_SESSION_BUS_ADDRESS=$DBUS_SESSION_BUS_ADDRESS \
   CARGO_TARGET_DIR=target-cef LD_LIBRARY_PATH=/lib:/lib/nss CC=gcc \
   cargo run --example webview --no-default-features --features cef"
```

## Examples

- `webview` - just the web view, nothing else
- `embedded_webview` - a web view inside an app, with several views to switch between
- `email` - a table-based marketing email

```sh
cargo run --example webview
# or with another engine: blitz, servo, cef
cargo run --example webview --no-default-features --features blitz
```

## Known issues

### Blitz

- **No JavaScript, no history, no iframes** - and it's still in beta.
- **No floats** - `float: left` and `float: right` are ignored.
- **Clipboard** - copy, cut and paste work in text fields, but there is no undo. Passwords can't be copied or cut. A paste is limited to 64 KB, and dropped if the field loses the focus before the clipboard answers.
- **Keyboard** - typing and Tab work, but keys don't scroll the page.
- **Forms** - a form with `method=get` is followed like a link. Others do nothing.
- **SVG** - an SVG with images in `data:` URLs isn't shown, nor is a compressed one.
- **Stack** - pages nested deeper than 256 levels show a notice. An app that builds its dependencies without optimization can overflow 8 MB of stack below that, so add this to its `Cargo.toml`:
  ```toml
  [profile.dev.package."*"]
  opt-level = "s"
  ```
  With it, 2 MB are enough. The main thread on Windows has 1 MB, which nested grids can still overflow.
- **Dark mode** - follows the environment variables `ICED_WEBVIEW_COLOR_SCHEME` (`dark` or `light`) and `GTK_THEME`, not iced's theme.

### litehtml

- **No JavaScript, no history, no text input** - static rendering only.
- **Limited CSS** - flexbox, but no grid and no `calc()`. Works well for table-based layouts and simple pages.
- **Stylesheets** - `<link>` works for `PageType::Url`, and so does `@import` in those files. `PageType::Html` only gets its own `<style>`.
- **Hover styles** - `:hover` and `:active` change colors, backgrounds and borders, but not the layout: larger or bold text can be cut off, and an element with `display: none` doesn't appear, so menus stay closed. Scrolling the page removes them until the mouse moves.
- **Scrolling** - the wheel scrolls elements with `overflow: auto` or `overflow: scroll`, and the page once they are at their end. `overflow-x` and `overflow-y` on their own have no effect, and there are no scrollbars. A refresh, a new size and a new scale factor put the elements back to their start. A link to a `#fragment` only scrolls the page.

### Servo

- **No sandbox** - a page that exploits a bug in Servo or SpiderMonkey has the rights of the app.
- **One per process** - `Servo::try_new()` returns an error for a second engine, `WebView::new()` panics.
- **Slow pages** - a page asked for while another one is loading shows after that one. If that takes more than two seconds, it replaces the first page and starts a new history for the view.
- **Popups** - `window.open()` and links with `target=_blank` open no window, `on_action` gets their URL. That takes a click or Enter in the last two seconds, which a script can use too, and one click gives one link at most. A form that uses POST arrives as a plain URL.
- **Local files** - pages can't load or navigate to `file:` URLs, unless the app opened a `file:` URL itself.
- **Remote content off** - nothing is loaded over the network but the page itself, and a page can only request another one after a click or Enter in it. A refresh, back and forward never send a form again. A refresh adds an entry to the history and drops the ones to go forward to, and requests the address the page has given itself with `history.replaceState`. The first page or refresh after turning it off or on starts a new history for the view, and nothing of its earlier pages is left, except for one whose script never ends. A WebSocket that is open when it's turned off stays open until then, so refresh or load a page afterwards. `navigator.sendBeacon` stays blocked after it's turned back on.
- **Text selection** - `get_selected_text()` returns `None`, because Servo has no API for it.

### CEF

- **Sandbox** - Chromium's sandbox is on. It needs unprivileged user namespaces, which also work in the Guix container. Where they are restricted, as on recent Ubuntu, Chromium ends the process instead of returning an error. Pass `Cef::try_new_without_sandbox()` to `WebView::with_engine` there. Without the sandbox, a page that exploits a bug in Chromium has the rights of the app.
- **One per process** - `Cef::try_new()` returns an error for a second engine.
- **Popups** - `window.open()` and links with `target=_blank` open no window, `on_action` gets their URL. That takes a click or Enter in the last two seconds that Chromium counts as a user gesture, and one click gives one link at most. A form that uses POST arrives as a plain URL, and `window.open()` without a URL does nothing. Chromium looks up a link's host when the cursor is over it and connects to it when the mouse button goes down, before the app gets the link.
- **Forms** - the suggestions of a `<datalist>` aren't shown. The list of a `<select>` is, and so are the pickers for dates, times and colors. In a frame of another site, a list can close at once if the same click gives the view the focus. The next click opens it.
- **Keys** - typed text is right on every layout, but `event.key` assumes a US keyboard. It's right for `a` to `z`, and for digits and punctuation that take Shift on both keyboards or on neither. For `ü`, or a `+` typed without Shift, it isn't. `event.code` is empty.
- **Non-FHS systems** - on Guix and Nix, run it in an FHS container, so that Chromium's processes find their resources and libraries.
- **Text selection** - `get_selected_text()` returns `None`.

## TODO

- **sRGB surfaces** - correct colors with Blitz in the build and iced's `web-colors` off.
- **Async rendering** - layout and painting run on the UI thread, in litehtml and Blitz.
- **Servo and CEF text selection** - return the selected text from `get_selected_text()`.

## Engine comparison

| | Blitz | litehtml | Servo | CEF |
|---|---|---|---|---|
| **JavaScript** | No | No | Yes (SpiderMonkey) | Yes (V8) |
| **Flexbox / grid** | Yes / yes | Yes / no | Yes / yes | Yes / yes |
| **Floats** | No | Yes | Yes | Yes |
| **CSS variables** | Yes | Yes | Yes | Yes |
| **Tables** | Yes | Yes | Yes | Yes |
| **`:hover` styles** | Yes | Yes, without layout | Yes | Yes |
| **Text input** | Yes | No | Yes | Yes |
| **Copy** | `on_copy` or system clipboard | `on_copy` | System clipboard | System clipboard |
| **Paste** | Yes, with `on_action` | No | Yes | Yes |
| **Link clicks** | `on_action` | `on_action` | Followed by the engine, `_blank` in `on_action` | Followed by the engine, `_blank` in `on_action` |
| **History** | No | No | Yes | Yes |
| **Remote content switch** | Yes | Yes | Yes | No |
| **`subscription()`** | Yes | Yes | Yes | No |
| **Drawn on** | GPU | CPU | CPU | CPU |
| **iced renderer** | `wgpu` | Any | `wgpu` | `wgpu` |
| **Process** | The app's | The app's | The app's | Own, sandboxed |
| **Size of the `email` example**, stripped | 39 MB | 25 MB | 137 MB | Needs `libcef.so`, 280 MB stripped |
| **License** | MIT/Apache-2.0, MPL-2.0 (Stylo) | MIT, BSD-3-Clause, Apache-2.0 | MPL-2.0 | MIT/Apache-2.0 (cef-rs), BSD (CEF) |

[Blitz]: https://github.com/DioxusLabs/blitz
[litehtml]: https://github.com/franzos/litehtml-rs
[Servo]: https://servo.org/
[CEF]: https://github.com/tauri-apps/cef-rs

Original developer: [LegitCamper/iced_webview](https://github.com/LegitCamper/iced_webview) (Sawyer Bristol and others)
