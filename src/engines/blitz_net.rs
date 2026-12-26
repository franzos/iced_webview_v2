use std::sync::atomic::{fence, AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock, RwLockWriteGuard};
use std::time::{Duration, Instant};

use blitz_traits::net::{Bytes, NetHandler, NetProvider, Request, Url};
use data_url::DataUrl;
use reqwest::header::ACCEPT;
use tokio::runtime::Handle;
use tokio::sync::Semaphore;

use crate::fetch::{fetch, has_foreign_credentials, take, LOAD_TIME, MAX_CSS_SIZE, MAX_IMAGE_SIZE};
use crate::webview::common::without_credentials;

/// Max number of requests to run at the same time, for stylesheets and for the rest.
const MAX_PARALLEL: usize = 8;
/// Max size of all resources of a document together.
const MAX_BYTES: usize = 64 * 1024 * 1024;

/// Max size of all images and fonts of a document once they are unpacked.
const MAX_UNPACKED: usize = 512 * 1024 * 1024;
/// Max number of requests of a document, `data:` URLs not included.
const MAX_REQUESTS: usize = 512;

/// Loads the resources of one document, over http(s) and from `data:` URLs only.
///
/// Every request ends in one call of its handler. Blitz paints nothing while a stylesheet in
/// the head has no answer.
#[derive(Clone)]
pub(super) struct Provider {
    remote: Arc<AtomicBool>,
    slots: Arc<Semaphore>,
    css_slots: Arc<Semaphore>,
    /// Bytes left.
    budget: Arc<AtomicUsize>,
    /// Bytes left for unpacked images and fonts.
    unpacked: Arc<AtomicUsize>,
    /// Requests left.
    requests: Arc<AtomicUsize>,
    /// The style data of the document has a lock that panics instead of waiting. Held for
    /// reading while a worker handles a stylesheet.
    styles: Arc<RwLock<()>>,
    /// Every running request holds a clone.
    busy: Arc<()>,
    started: Instant,
    /// The URL of the document.
    pub(super) page: Option<Url>,
    /// Time for a request. A stylesheet's includes waiting for a slot. All requests together
    /// get four times as much.
    pub(super) load_time: Duration,
}

impl Provider {
    pub(super) fn new(remote: bool) -> Self {
        Self {
            remote: Arc::new(AtomicBool::new(remote)),
            slots: Arc::new(Semaphore::new(MAX_PARALLEL)),
            css_slots: Arc::new(Semaphore::new(MAX_PARALLEL)),
            budget: Arc::new(AtomicUsize::new(MAX_BYTES)),
            unpacked: Arc::new(AtomicUsize::new(MAX_UNPACKED)),
            requests: Arc::new(AtomicUsize::new(MAX_REQUESTS)),
            started: Instant::now(),
            page: None,
            styles: Arc::default(),
            busy: Arc::new(()),
            load_time: LOAD_TIME,
        }
    }

    /// Refuse requests from now on, except for `data:`. Running ones finish.
    pub(super) fn block_remote(&self) {
        self.remote.store(false, Ordering::Relaxed);
    }

    /// Has to be held while parsing or resolving the document, which writes style data.
    pub(super) fn lock_styles(&self) -> RwLockWriteGuard<'_, ()> {
        self.styles.write().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether requests are running. Everything the handler of an ended one did is visible.
    pub(super) fn is_busy(&self) -> bool {
        let busy = Arc::strong_count(&self.busy) > 1;
        // The count alone is read without ordering.
        fence(Ordering::Acquire);
        busy
    }

    fn check_remote(&self) -> Result<(), String> {
        if self.remote.load(Ordering::Relaxed) {
            Ok(())
        } else {
            Err("remote content is off".to_string())
        }
    }

    /// Whether a request may start at all.
    fn check(&self, url: &Url) -> Result<(), String> {
        match url.scheme() {
            "data" => return Ok(()),
            "http" | "https" => {}
            scheme => return Err(format!("unsupported scheme: {scheme}")),
        }
        self.check_remote()?;
        if has_foreign_credentials(url, self.page.as_ref()) {
            return Err("credentials for another origin".to_string());
        }
        if !take(&self.requests, 1) {
            return Err("too many requests".to_string());
        }
        Ok(())
    }

    async fn load(
        &self,
        request: Request,
        is_css: bool,
        css_deadline: Instant,
    ) -> Result<Bytes, String> {
        let Request { url, headers, .. } = request;
        let bytes = if url.scheme() == "data" {
            decode(url.as_str())?
        } else {
            let (slots, limit) = if is_css {
                (&self.css_slots, MAX_CSS_SIZE)
            } else {
                (&self.slots, MAX_IMAGE_SIZE)
            };
            // Needs no timeout: the stylesheets ahead in the queue have earlier deadlines.
            let _slot = slots.acquire().await.map_err(|e| e.to_string())?;
            self.check_remote()?;
            let deadline = if is_css {
                css_deadline
            } else {
                (Instant::now() + self.load_time).min(self.started + 4 * self.load_time)
            };
            let body = fetch(url, headers, limit, Some(&self.budget), deadline).await?;
            if !body.status.is_success() {
                return Err(format!("HTTP status {}", body.status));
            }
            body.bytes
        };
        if !is_css {
            self.check_unpacked(&bytes)?;
        }
        Ok(bytes.into())
    }

    /// Refuse what Blitz would unpack without a limit.
    fn check_unpacked(&self, bytes: &[u8]) -> Result<(), String> {
        // An SVG.
        if bytes.starts_with(&[0x1f, 0x8b]) {
            return Err("compressed with gzip".to_string());
        }
        let size = unpacked_size(bytes);
        if !take(&self.unpacked, size) {
            return Err("too large when unpacked".to_string());
        }
        let svg = std::str::from_utf8(bytes).ok().filter(|_| size == 0);
        if svg.is_some_and(embeds_images) {
            return Err("SVG with embedded images".to_string());
        }
        Ok(())
    }
}

/// An upper limit for the memory an image or a font takes, 0 for anything else.
fn unpacked_size(bytes: &[u8]) -> usize {
    let number = |at| {
        let bytes = bytes.get(at..at + 4).and_then(|b| b.try_into().ok());
        bytes.map_or(0, u32::from_be_bytes) as usize
    };
    match bytes {
        // The sum of what its tables claim.
        [b'w', b'O', b'F', b'F', ..] => {
            let tables = number(12) >> 16;
            let sizes = (0..tables).map(|table| number(44 + 20 * table + 12));
            sizes.fold(0, usize::saturating_add)
        }
        // Blitz refuses higher ratios.
        [b'w', b'O', b'F', b'2', ..] => bytes.len().saturating_mul(100).min(128 << 20),
        _ => image::ImageReader::new(std::io::Cursor::new(bytes))
            .with_guessed_format()
            .ok()
            .and_then(|image| image.into_dimensions().ok())
            .map_or(0, |(width, height)| {
                (width as usize)
                    .saturating_mul(height as usize)
                    .saturating_mul(4)
            }),
    }
}

/// Whether an SVG has images in `data:` URLs. Blitz unpacks them without a limit, and each SVG
/// in another one adds to the stack.
pub(super) fn embeds_images(svg: &str) -> bool {
    // The options of usvg.
    let options = roxmltree::ParsingOptions {
        allow_dtd: true,
        ..Default::default()
    };
    let is_data = |attribute: roxmltree::Attribute| {
        attribute.name() == "href" && attribute.value().to_ascii_lowercase().contains("data:")
    };
    roxmltree::Document::parse_with_options(svg, options).is_ok_and(|doc| {
        doc.descendants().any(|node| {
            matches!(node.tag_name().name(), "image" | "feImage") && node.attributes().any(is_data)
        })
    })
}

fn decode(url: &str) -> Result<Vec<u8>, String> {
    let url = DataUrl::process(url).map_err(|e| format!("bad data URL: {e:?}"))?;
    let (bytes, _) = url
        .decode_to_vec()
        .map_err(|e| format!("bad data URL: {e:?}"))?;
    Ok(bytes)
}

impl NetProvider for Provider {
    fn fetch(&self, _doc_id: usize, request: Request, handler: Box<dyn NetHandler>) {
        // Blitz finds the elements waiting for an image by the URL it requested, so the
        // handler doesn't get the one after redirects.
        let url = request.url.to_string();
        // Refused at once, or a page without a tick would keep waiting for its stylesheet.
        if let Err(e) = self.check(&request.url) {
            let shown = without_credentials(url.clone());
            log::debug!("iced_webview: refused to load '{shown:.200}': {e}");
            return handler.error(url, e);
        }
        let Ok(runtime) = Handle::try_current() else {
            let shown = without_credentials(url.clone());
            log::warn!("iced_webview: no tokio runtime to load '{shown:.200}'");
            return handler.error(url, "no tokio runtime".to_string());
        };
        let accept = request.headers.get(ACCEPT);
        let is_css = accept.is_some_and(|accept| accept.as_bytes().starts_with(b"text/css"));
        let css_deadline = Instant::now() + self.load_time;
        // Holds `busy` until the handler is done.
        let provider = self.clone();
        runtime.spawn(async move {
            match provider.load(request, is_css, css_deadline).await {
                Ok(bytes) => {
                    let _styles = is_css.then(|| provider.styles.read());
                    handler.bytes(url, bytes);
                }
                Err(e) => {
                    let shown = without_credentials(url.clone());
                    log::debug!("iced_webview: failed to load '{shown:.200}': {e}");
                    handler.error(url, e);
                }
            }
        });
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::fetch::tests::{send, send_endless, serve, stay_silent};
    use std::sync::mpsc::{channel, Receiver, Sender};
    use std::sync::{Condvar, Mutex};
    use tokio::runtime::Runtime;

    type Answer = (String, Result<Vec<u8>, String>);

    struct Handler(Sender<Answer>);

    impl NetHandler for Handler {
        fn bytes(self: Box<Self>, url: String, bytes: Bytes) {
            self.0.send((url, Ok(bytes.to_vec()))).unwrap();
        }
        fn error(self: Box<Self>, url: String, error: String) {
            self.0.send((url, Err(error))).unwrap();
        }
    }

    fn start(provider: &Provider, request: Request) -> Receiver<Answer> {
        let (tx, rx) = channel();
        provider.fetch(0, request, Box::new(Handler(tx)));
        rx
    }

    /// The only answer, which names the requested URL.
    fn finish(url: &str, answers: Receiver<Answer>) -> Result<Vec<u8>, String> {
        let answers: Vec<_> = answers.iter().collect();
        assert_eq!(answers.len(), 1, "{url:.200}");
        let (answered, result) = answers.into_iter().next().unwrap();
        assert_eq!(answered, url);
        result
    }

    fn get(provider: &Provider, url: &str) -> Result<Vec<u8>, String> {
        let request = Request::get(Url::parse(url).unwrap());
        finish(request.url.clone().as_str(), start(provider, request))
    }

    fn css(url: &Url) -> Request {
        let mut request = Request::get(url.clone());
        let accept = "text/css,*/*;q=0.1".parse().unwrap();
        request.headers.insert(ACCEPT, accept);
        request
    }

    #[test]
    fn every_failure_is_answered_once() {
        let server = serve(|path, _, stream| match path {
            "/silent" => stay_silent(stream),
            "/endless" => send_endless(stream),
            "/file" => send(
                stream,
                "302 Found",
                "Location: file:///etc/hostname\r\n",
                "",
            ),
            "/data" => send(stream, "302 Found", "Location: data:,x\r\n", ""),
            "/loop" => send(stream, "302 Found", "Location: /loop\r\n", ""),
            _ => send(stream, "404 Not Found", "", "x"),
        });
        let provider = Provider::new(true);
        let result = get(&provider, "data:,x");
        assert_eq!(result.unwrap_err(), "no tokio runtime");

        let runtime = Runtime::new().unwrap();
        let _guard = runtime.enter();
        for url in [
            "file:///etc/hostname",
            "ftp://127.0.0.1/x",
            "about:blank",
            "blob:https://a.test/x",
        ] {
            assert!(get(&provider, url).unwrap_err().contains("scheme"), "{url}");
        }
        for url in ["data:image/png", "data:image/png;base64,x"] {
            let error = get(&provider, url).unwrap_err();
            assert!(error.contains("bad data URL"), "{url}: {error}");
        }

        let at = |path| server.join(path).unwrap();
        for (path, expected) in [
            ("missing", "404"),
            ("loop", "redirect"),
            // reqwest follows redirects to http(s) only.
            ("file", "302"),
            ("data", "builder error"),
        ] {
            let error = get(&provider, at(path).as_str()).unwrap_err();
            assert!(error.contains(expected), "{path}: {error}");
        }
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let refused = format!("http://{}/", listener.local_addr().unwrap());
        drop(listener);
        let error = get(&provider, &refused).unwrap_err();
        assert!(error.contains("error sending request"), "{error}");

        let request = css(&at("endless"));
        let error = finish(at("endless").as_str(), start(&provider, request)).unwrap_err();
        assert!(error.contains(&format!(" {MAX_CSS_SIZE} ")), "{error}");
        let error = get(&provider, at("endless").as_str()).unwrap_err();
        assert!(error.contains(&format!(" {MAX_IMAGE_SIZE} ")), "{error}");
        provider.budget.store(1000, Ordering::Relaxed);
        let error = get(&provider, at("endless").as_str()).unwrap_err();
        assert!(error.contains("budget"), "{error}");

        let mut hurried = Provider::new(true);
        hurried.load_time = Duration::from_millis(300);
        let error = get(&hurried, at("silent").as_str()).unwrap_err();
        assert_eq!(error, "timed out");
    }

    #[test]
    fn hanging_requests_leave_time_for_others() {
        let server = serve(|path, _, stream| match path {
            "/ok" => send(stream, "200 OK", "", "x"),
            _ => stay_silent(stream),
        });
        let runtime = Runtime::new().unwrap();
        let _guard = runtime.enter();
        let mut provider = Provider::new(true);
        provider.load_time = Duration::from_secs(3);
        let ok = server.join("ok").unwrap();
        let hanging: Vec<_> = (0..MAX_PARALLEL)
            .map(|_| start(&provider, Request::get(server.clone())))
            .collect();
        while provider.slots.available_permits() > 0 {
            std::thread::sleep(Duration::from_millis(1));
        }
        let image = start(&provider, Request::get(ok.clone()));
        let sheet = start(&provider, css(&ok));
        assert_eq!(finish(ok.as_str(), sheet).unwrap(), b"x");
        assert!(
            image.try_recv().is_err(),
            "stylesheets don't wait for images"
        );
        assert_eq!(finish(ok.as_str(), image).unwrap(), b"x");
        for answer in hanging {
            assert_eq!(finish(server.as_str(), answer).unwrap_err(), "timed out");
        }
    }

    #[test]
    fn number_of_requests_is_limited() {
        let runtime = Runtime::new().unwrap();
        let _guard = runtime.enter();
        let provider = Provider::new(true);
        let server = serve(|_, _, stream| send(stream, "200 OK", "", "x"));
        provider.requests.store(1, Ordering::Relaxed);
        assert!(get(&provider, server.as_str()).is_ok());
        let error = get(&provider, server.as_str()).unwrap_err();
        assert_eq!(error, "too many requests");
        assert!(get(&provider, "data:,x").is_ok());
    }

    #[test]
    fn refusals_are_answered_at_once() {
        // Without a runtime, so nothing can answer later.
        for (remote, url) in [(true, "file:///etc/hostname"), (false, "http://127.0.0.1/")] {
            let request = Request::get(Url::parse(url).unwrap());
            let answer = start(&Provider::new(remote), request).try_recv().unwrap();
            assert_ne!(answer.1.unwrap_err(), "no tokio runtime");
        }
    }

    #[test]
    fn compressed_svg_is_refused() {
        let runtime = Runtime::new().unwrap();
        let _guard = runtime.enter();
        let error = get(&Provider::new(true), "data:image/svg+xml;base64,H4sI").unwrap_err();
        assert!(error.contains("gzip"), "{error}");
    }

    #[test]
    fn unpacked_sizes() {
        let mut woff = b"wOFF".to_vec();
        woff.resize(44 + 2 * 20, 0);
        woff[13] = 2;
        woff[44 + 12..][..4].copy_from_slice(&[0, 1, 0, 0]);
        woff[64 + 12..][..4].copy_from_slice(&[0xff; 4]);
        assert_eq!(unpacked_size(&woff), 0x1_0000 + 0xffff_ffff);
        assert_eq!(unpacked_size(&woff[..50]), 0);
        assert_eq!(unpacked_size(b"wOF2 and more"), 1300);
        assert_eq!(unpacked_size(b"<svg/>"), 0);

        let provider = Provider::new(true);
        assert!(provider.check_unpacked(&woff).is_err());
        assert_eq!(provider.unpacked.load(Ordering::Relaxed), MAX_UNPACKED);
    }

    #[test]
    fn svg_with_embedded_images() {
        let svg = |body| {
            format!("<svg xmlns='http://www.w3.org/2000/svg' xmlns:x='http://www.w3.org/1999/xlink'>{body}</svg>")
        };
        for body in [
            "<image href='data:image/png,x'/>",
            "<g><image x:href=' DATA:image/svg+xml,x'/></g>",
            "<filter><feImage href='&#100;ata:,x'/></filter>",
        ] {
            assert!(embeds_images(&svg(body)), "{body}");
        }
        for body in [
            "<image href='a.png'/>",
            "<text>data:</text>",
            "<a href='data:,x'/>",
        ] {
            assert!(!embeds_images(&svg(body)), "{body}");
        }
    }

    #[test]
    fn data_urls_load_with_remote_content_off() {
        let runtime = Runtime::new().unwrap();
        let _guard = runtime.enter();
        let provider = Provider::new(false);
        assert_eq!(get(&provider, "data:,a%20b#c").unwrap(), b"a b");
        assert_eq!(get(&provider, "data:x/y;base64,YWI=").unwrap(), b"ab");
        let error = get(&provider, "http://127.0.0.1/").unwrap_err();
        assert_eq!(error, "remote content is off");
    }

    /// Counts the requests, and holds each until `release`.
    pub(in crate::engines) struct Gate(Mutex<(usize, bool)>, Condvar);

    impl Gate {
        pub(in crate::engines) fn serve() -> (Arc<Self>, Url) {
            let gate = Arc::new(Self(Mutex::default(), Condvar::new()));
            let held = Arc::clone(&gate);
            let url = serve(move |_, _, stream| {
                let mut state = held.0.lock().unwrap();
                state.0 += 1;
                held.1.notify_all();
                drop(held.1.wait_while(state, |state| !state.1).unwrap());
                send(stream, "200 OK", "", "x");
            });
            (gate, url)
        }
        pub(in crate::engines) fn wait_for(&self, requests: usize) {
            let state = self.0.lock().unwrap();
            drop(self.1.wait_while(state, |state| state.0 < requests));
        }
        pub(in crate::engines) fn release(&self) {
            self.0.lock().unwrap().1 = true;
            self.1.notify_all();
        }
        pub(in crate::engines) fn requests(&self) -> usize {
            self.0.lock().unwrap().0
        }
    }

    #[test]
    fn provider_is_busy_until_the_answer_is_handled() {
        struct Slow(Arc<AtomicBool>);
        impl Slow {
            fn answer(&self) {
                std::thread::sleep(Duration::from_millis(50));
                self.0.store(true, Ordering::Relaxed);
            }
        }
        impl NetHandler for Slow {
            fn bytes(self: Box<Self>, _: String, _: Bytes) {
                self.answer();
            }
            fn error(self: Box<Self>, _: String, _: String) {
                self.answer();
            }
        }

        let runtime = Runtime::new().unwrap();
        let _guard = runtime.enter();
        for url in ["data:,x", "data:image/png"] {
            let provider = Provider::new(true);
            assert!(!provider.is_busy());
            let answered = Arc::new(AtomicBool::new(false));
            let request = Request::get(Url::parse(url).unwrap());
            provider.fetch(0, request, Box::new(Slow(Arc::clone(&answered))));
            assert!(provider.is_busy() || answered.load(Ordering::Relaxed));
            while provider.is_busy() {
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(answered.load(Ordering::Relaxed), "{url}");
        }
    }

    #[test]
    fn a_ninth_request_waits_for_a_slot() {
        let runtime = Runtime::new().unwrap();
        let _guard = runtime.enter();
        // What happens while the ninth waits, and its answer.
        type Meanwhile = fn(&Provider);
        let cases: [(Meanwhile, Result<Vec<u8>, String>); 2] = [
            (|_| {}, Ok(b"x".to_vec())),
            (Provider::block_remote, Err("remote content is off".into())),
        ];
        for (meanwhile, expected) in cases {
            let (gate, server) = Gate::serve();
            let provider = Provider::new(true);
            let request = || Request::get(server.clone());
            let mut running: Vec<_> = (0..8).map(|_| start(&provider, request())).collect();
            gate.wait_for(8);
            let ninth = start(&provider, request());
            // Time for a request that doesn't wait to arrive.
            std::thread::sleep(Duration::from_millis(100));
            assert_eq!(gate.requests(), 8);

            let later = request();
            meanwhile(&provider);
            if expected.is_err() {
                // Refused without waiting.
                let later = start(&provider, later);
                assert_eq!(finish(server.as_str(), later), expected);
            }
            gate.release();
            assert_eq!(finish(server.as_str(), ninth), expected);
            assert_eq!(gate.requests(), 8 + usize::from(expected.is_ok()));
            for answer in running.drain(..) {
                assert_eq!(finish(server.as_str(), answer).unwrap(), b"x");
            }
        }
    }
}
