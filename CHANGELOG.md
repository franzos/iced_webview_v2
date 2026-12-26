# Changelog

## [Unreleased] — `next` branch

### Fixed
- Wrong gamma for CPU-rendered engines on sRGB surfaces (builds without the `blitz` feature)

### Changed
- Blitz rasterizes directly on iced's `wgpu::Device` via a shared Vello renderer
- iced pinned to `master`, blitz to `0.3.0-beta.2`, Servo to `0.5` (stylo 0.20, wgpu 29)
- Widget impls migrated to iced master's `Widget` trait (no `Clipboard` param on `update`)
- Shader texture format switched to linear `Rgba8Unorm`
- litehtml: container accessed through a raw pointer; two mutable references to it still exist while a document is loaded

### Added
- `engines::GpuFrame` / `GpuFrameHandle` types and `Engine::gpu_frame()` trait method

### Removed
- `GpuRasterizer` / `VelloImageRenderer` CPU-buffer path in the blitz engine

## [0.1.14] - 2026-12-26

0.1.13 didn't reach crates.io, so its changes ship here as well.

### Security
- Pages limited to 2 MB by default, down from 10 MB (litehtml, Blitz)
- litehtml: stylesheets limited to 1 MB, down from 5 MB; images to 64 MB per page
- litehtml: stylesheets limited to 4 MB per page, and one that is linked twice counts twice
- A tap outside of a page takes the keyboard from it, so text typed elsewhere no longer reaches it
- Log lines, error pages and `Debug` of the actions show addresses without credentials, and `Debug` no typed keys and no page content
- litehtml 0.2.8: hostile CSS no longer crashes the app or freezes it for minutes
- litehtml: bounded memory for pages with many images and for tall pages; deeply nested and malformed pages no longer hang or crash
- litehtml: credentials in image and stylesheet addresses only go to the page's own origin
- Dependency refresh: `rustls`, `rustls-webpki`, `tokio` and `url` advisories cleared

### Added
- `set_remote_content`: switch for remote images and stylesheets (litehtml only)
- `set_max_page_size`: size limit for pages from a URL (litehtml, Blitz)
- `subscription()` for litehtml; an idle page causes no redraws
- litehtml: `data:` images

### Changed
- Keys reach a page only after a click into it
- Clicked links arrive in `on_action` as `Action::GoToUrl` (litehtml, Blitz)
- `on_url_change` reports a URL once its page has arrived, without credentials
- `view()` sends `SendKeyboardEvent` instead of `CopySelection` for Ctrl+C
- Pages without a background are white
- `Action::Refresh` downloads a URL page again (litehtml, Blitz)
- Plain text shows as text, other files that aren't HTML show an error (litehtml, Blitz)
- litehtml: `vh` units and height media queries use the size of the view
- litehtml: `overflow` other than `visible` cuts content, also of a full-height `overflow: auto` element
- litehtml: `load_image_from_bytes` takes the `src` that `take_pending_images` returns, now a full address
- litehtml: serif as the default font, slightly different text baselines
- litehtml: `<base href>` over 2048 characters is ignored
- HTTPS uses the system's CA certificates
- CEF 156

### Fixed
- Late pages and images no longer show up in a newer page
- Redirects of pages; charsets of pages and stylesheets
- litehtml: images appear within a second instead of after the last one
- Ctrl+C in another widget no longer copies text of the page
- Drags that end outside the view
- litehtml: images that arrive one by one no longer keep a slow page busy
- Ctrl+C in CEF pages
- litehtml: images with the same relative path in different stylesheets
- litehtml: pages drawn pixel for pixel instead of slightly squeezed

## [0.1.13] - 2026-09-05

### Added
- `blitz-vello-cpu` feature: CPU rasterization via `anyrender_vello_cpu`, multithreaded

### Changed
- Blitz: rasterizes a two-viewport band; scrolling inside it skips the repaint
- Shader path: viewport slice selected on the GPU via a UV offset

## [0.1.12] - 2026-09-05

### Security
- Panic on malformed CSS (`@import` at end of stylesheet) from remote content
- Download size limit enforced while streaming, not after buffering
- Max 128 images per page; litehtml render height clamped
- CEF sandbox status and fetch SSRF exposure documented
- Dependency refresh: crossbeam-epoch, h2, quick-xml advisories cleared (remaining ones come from Servo 0.1)

### Fixed
- CEF: one init per process; a second engine instance fails cleanly
- Servo: rendering context resized with the view; empty frames logged
- `on_title_change` for Blitz and litehtml
- Image fetches from a previous page no longer affect the current page
- litehtml: container access via raw-pointer provenance (aliasing soundness hole)

### Changed
- Shader path: unchanged frames skip the texture upload; no per-frame buffer clone
- Logging via `log` instead of stderr
- View IDs from a monotonic counter; `rand` dependency dropped
- URL/title polling on update ticks and navigation only
- Stylesheets fetched concurrently (limit 8)
- `Engine` trait: `focus`/`unfocus` and unused size parameters removed
- `Servo::try_new`, `Cef::try_new`, `WebView::with_engine`
- Shared widget logic moved out of `basic`/`advanced` into one internal module

## [0.1.11] - 2026-05-26

### Fixed
- Automatic HiDPI scale-factor detection — no manual `set_scale_factor` needed

## [0.1.10] - 2026-05-26

### Fixed
- HiDPI text sharpness: webview content now blits 1:1 with the surface (nearest-neighbor sampling + rounded physical sizes) instead of being bilinear-resampled
- Servo HiDPI: content was rendered at 2× size and upscaled (double-applied the display scale); Servo now paints a physical-resolution buffer matching its hidpi factor
- Stale/inaccurate code comments around engine render-path routing and texture color space

## [0.1.9] - 2026-05-25

### Fixed
- litehtml email rendering: nested table content no longer inherits `text-align: center` from a `<td align="center">` wrapper (via litehtml 0.2.5)
- HiDPI rendering: litehtml/blitz content was stretched vertically by the display scale factor

## [0.1.8] - 2026-05-05

### Changed
- Blitz engine switched from CPU rasterization (`anyrender_vello_cpu`) to GPU rasterization (`anyrender_vello`)
- Blitz rendering routed through iced's shader widget instead of `image::Handle` — avoids viewport-sized Handle clones per frame
- Blitz scroll handling delegated to the engine via `viewport_scroll` / `Wheel` events — drops the manual `scroll_y` / `content_height` bookkeeping
- Persistent `GpuRasterizer` shared across views so wgpu/Vello pipeline init happens once, not per frame
- `ImageInfo::from_shader_pixels` skips the `image::Handle` allocation on the shader path

### Added
- Blitz `:hover` CSS rendering — resolve runs before paint so hover styles appear visually
- Blitz drag-selection — `PointerMove` carries live button mask so Blitz can drive text selection
- Blitz event-driven redraw — `ShellProvider::request_redraw` signals from scroll, hover, IME, resource arrival
- `TODO.md` documenting Stylo 0.16 and wgpu version blockers

## [0.1.7] - 2026-04-21

### Added
- Servo engine: event-driven wake subscription via `webview.subscription()` — replaces hardcoded `time::every(...)` polling
- `ServoWaker` signals the embedder only when Servo has work, with a 500ms fallback tick as a safety net
- Examples updated to use the new Servo subscription when the `servo` feature is enabled

### Changed
- `servo` feature now depends on `tokio`; `tokio` dependency gains the `sync` feature for `Notify`

## [0.1.6] - 2026-04-03

### Added
- `.with_initial_size()` builder method for setting viewport size before first resize
- `current_url()` / `current_title()` getters on basic WebView
- `url_for(id)` / `title_for(id)` getters on advanced WebView
- Doc comments on WebView structs noting the required `Action::Update` subscription
- Improved `on_action()` docs — now states it's required for litehtml/blitz engines

### Changed
- Engine view storage refactored to shared `ViewManager<V>` with HashMap for O(1) lookups
- Advanced WebView urls/titles tracking switched from Vec to HashMap for O(1) lookups
- Reduced hot-path allocations — URL/title strings moved instead of cloned, pixel buffer avoids double copy
- `on_action()` error messages now suggest the fix; doc comments name affected engines

### Fixed
- ImageInfo::blank() integer overflow — checked arithmetic with fallback to 1x1
- Widget crash on stale/invalid view index — lookups now return Option with graceful fallback
- CEF pixel buffer integer overflow — checked arithmetic prevents buffer over-read on corrupted dimensions
- Advanced widget HiDPI scaling — scroll offset and content height now scaled correctly

## [0.1.5] - 2026-03-13

### Added
- Blitz keyboard event handling — translates iced key events to blitz, enabling form interaction
- Blitz right-click, middle-click, back/forward mouse button support
- Blitz dark mode detection via `ICED_WEBVIEW_COLOR_SCHEME` env var and `GTK_THEME` fallback
- CEF mouse modifier tracking (Shift, Ctrl, Alt passed to mouse events)

### Fixed
- All engines: invalid ViewId no longer panics — `find_view` returns Option with graceful fallback
- Blitz frame comparison now uses hash instead of full pixel buffer diff
- CEF child processes (zygote, GPU, network service) left running after exit — added proper shutdown
- Litehtml selection rectangles cleared on page navigation
- Litehtml image staging deduplicates by URL (last write wins)

## [0.1.4] - 2026-02-23

### Fixed
- Servo engine view cutting off at ~2/3 screen height — viewport was never initialized after webview creation
- Servo engine not resizing when window size changes — direct rendering context resize was short-circuiting servo's internal viewport/reflow pipeline
- Advanced webview flickering with servo/cef — was using image Handle path instead of shader widget, causing texture cache churn during scrolling

## [0.1.3] - 2026-02-22

### Changed
- Default feature switched from `blitz` to `litehtml` — blitz and servo are git-only and can't be published to crates.io
- Publish workflow uses `publish.sh` to strip git-only deps before publishing

## [0.1.2] - 2026-02-22

### Added
- CEF engine — full Chromium browser via cef-rs (Tauri) behind the `cef` feature flag

## [0.1.1] - 2026-02-22

### Added
- Minimal `webview` example (just the page, no buttons or view switching)
- Shared `resolve_url()` and `is_same_page()` utilities to reduce duplication across engines
- Servo key mappings for Insert, CapsLock, NumLock, ScrollLock, Pause, PrintScreen, ContextMenu

### Fixed
- Blitz hanging on page load — `drain_resources()` was triggering full resolve + render every 10ms tick; replaced with height-change detection, a resource tick budget, and a render height cap (8192px)

### Changed
- Updated README with rendering performance comparison, Blitz known issues, and engine docs

## [0.1.0] - 2026-02-20

### Added
- Servo engine — full browser (HTML5, CSS3, JS via SpiderMonkey) as a third engine option behind the `servo` feature flag

### Changed
- Blitz deps switched from crates.io to git (DioxusLabs/blitz main) — now uses stylo 0.12, same as Servo, so both features coexist
- Updated blitz companion crates: anyrender 0.7, anyrender_vello_cpu 0.9, peniko 0.6
- Minimum Rust version bumped to 1.90

## [0.0.9] - 2026-02-20

### Added
- Blitz engine — Rust-native HTML/CSS renderer (Stylo + Taffy + Vello) with modern CSS support (flexbox, grid)

### Changed
- Default engine switched from Ultralight to Blitz
- Removed Ultralight engine and all related dependencies, build scripts, and resource handling

## [0.0.8] - 2026-02-20

### Added
- CSS `@import` resolution with recursive fetching
- CSS cache pre-loading so litehtml resolves stylesheets without network access during parsing
- Image URL resolution against stylesheet base URLs (not just page URL)

### Changed
- Stylesheet handling switched from HTML inlining to a cache-based approach via `import_css` callback
- `take_pending_images` now includes baseurl context for correct relative URL resolution
- litehtml container wrapped in `WebviewContainer` to handle CSS imports and image baseurls

## [0.0.7] - 2026-02-19

### Added
- litehtml engine with HTTP fetching, image loading, link navigation
- Example and docs for running with litehtml

## [0.0.6] - 2026-02-19

### Added
- Initial litehtml engine support as lightweight alternative to Ultralight

### Changed
- Migrated to iced 0.14

## [0.0.5] - 2025-09-27

### Added
- Generic Theme support on advanced interface

### Changed
- Relaxed trait bounds on Webview widget
- Reduced pixel format conversion overhead
- Avoided unnecessary image scaling

### Fixed
- Crash when closing view

## [0.0.4] - 2024-11-03

### Fixed
- Docs links
- Build manifest

## [0.0.3] - 2024-11-03

### Fixed
- Docs build

## [0.0.2] - 2024-11-02

### Added
- Documentation

## [0.0.1] - 2024-11-02

### Added
- Initial release — webview widget for iced, extracted from icy_browser
- Ultralight (Webkit) engine support
- Basic and advanced (multi-view) interfaces
- Example applications
