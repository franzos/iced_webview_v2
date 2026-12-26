//! Resource fetching for the litehtml/blitz engines.
//!
//! SSRF note: fetched URLs come from page content and may target localhost
//! or private address ranges; redirects are followed. Embedders rendering
//! untrusted content from privileged network positions should be aware.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use encoding_rs::{Encoding, UTF_16BE, UTF_16LE, UTF_8, WINDOWS_1252};
use iced::futures::stream::{FuturesUnordered, StreamExt};
use reqwest::header::{HeaderMap, CONTENT_TYPE};
use reqwest::StatusCode;
use url::Url;

pub(crate) const MAX_CSS_SIZE: usize = 1024 * 1024;
/// Max size of all stylesheets of a page together. GitHub has 2.6 MB. litehtml takes 80 MB of
/// memory for 1 MB of selectors.
pub(crate) const MAX_CSS_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const MAX_IMAGE_SIZE: usize = 10 * 1024 * 1024;
/// Time for a page and its stylesheets together, or for one image.
pub(crate) const LOAD_TIME: Duration = Duration::from_secs(30);
/// Max number of stylesheets to request per page, imports included.
const MAX_STYLESHEETS: usize = 50;
/// Max number of stylesheets to request at the same time.
const MAX_PARALLEL: usize = 8;
/// Max depth for @import chains to prevent infinite loops.
const MAX_IMPORT_DEPTH: usize = 3;
/// How far to look for the end of a URL or quoted attribute, in bytes.
const MAX_VALUE_LEN: usize = 2048;
/// How far to look for `<meta charset>`, in bytes.
const META_PRESCAN_LEN: usize = 1024;

static HTTP_CLIENT: LazyLock<Result<reqwest::Client, String>> = LazyLock::new(|| {
    reqwest::Client::builder()
        .user_agent(concat!("iced_webview/", env!("CARGO_PKG_VERSION")))
        .referer(false)
        .build()
        .map_err(|e| format!("failed to build HTTP client: {e:?}"))
});

/// Take an amount from what is left. `false`, and nothing is taken, if it isn't enough.
pub(crate) fn take(left: &AtomicUsize, amount: usize) -> bool {
    // The new name, `try_update`, needs a newer Rust than this crate.
    #[allow(deprecated)]
    left.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
        left.checked_sub(amount)
    })
    .is_ok()
}

pub(crate) struct Body {
    /// The URL after redirects, with the fragment of the requested one, and its credentials
    /// if the origin is the same.
    pub url: Url,
    pub status: StatusCode,
    pub content_type: Option<String>,
    pub bytes: Vec<u8>,
}

/// Fetch a URL. `budget` holds the bytes left for a group of requests; what a failed
/// request received stays taken.
pub(crate) async fn fetch(
    url: Url,
    headers: HeaderMap,
    limit: usize,
    budget: Option<&AtomicUsize>,
    deadline: Instant,
) -> Result<Body, String> {
    let describe = |e: reqwest::Error| {
        if e.is_timeout() {
            "timed out".to_string()
        } else {
            // A redirect can bring credentials along.
            e.without_url().to_string()
        }
    };
    let too_large = || format!("too large: exceeds {limit} byte limit");

    let time_left = deadline.saturating_duration_since(Instant::now());
    if time_left.is_zero() {
        return Err("timed out".to_string());
    }

    let mut response = HTTP_CLIENT
        .as_ref()?
        .get(url.clone())
        .headers(headers)
        .timeout(time_left)
        .send()
        .await
        .map_err(describe)?;

    if response
        .content_length()
        .is_some_and(|len| len > limit as u64)
    {
        return Err(too_large());
    }

    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(describe)? {
        if let Some(budget) = budget {
            if !take(budget, chunk.len()) {
                return Err("download budget used up".to_string());
            }
        }
        if bytes.len() + chunk.len() > limit {
            return Err(too_large());
        }
        bytes.extend_from_slice(&chunk);
    }

    // reqwest drops the fragment and the credentials, but keeps the ones a redirect brings.
    let mut final_url = response.url().clone();
    final_url.set_fragment(url.fragment());
    let (username, password) = match final_url.origin() == url.origin() {
        true => (url.username(), url.password()),
        false => ("", None),
    };
    let _ = final_url.set_username(username);
    let _ = final_url.set_password(password);
    Ok(Body {
        url: final_url,
        status: response.status(),
        content_type: response
            .headers()
            .get(CONTENT_TYPE)
            .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned()),
        bytes,
    })
}

/// Whether a page would send credentials to another origin, such as a router with a known
/// password.
pub(crate) fn has_foreign_credentials(url: &Url, page: Option<&Url>) -> bool {
    let has_credentials = !url.username().is_empty() || url.password().is_some();
    has_credentials && page.is_none_or(|page| page.origin() != url.origin())
}

/// Fetch a page. Returns its URL after redirects, or the requested one on error, with the
/// HTML and a cache of its stylesheets by URL for the engine's `import_css` callback. The
/// cache stays empty unless `css` is set.
pub(crate) async fn fetch_html(
    page_url: String,
    css: bool,
    max_size: usize,
) -> (String, Result<(String, HashMap<String, String>), String>) {
    match load_page(&page_url, css, max_size, Instant::now() + LOAD_TIME).await {
        Ok((url, html, css_cache)) => (url.into(), Ok((html, css_cache))),
        Err(e) => (page_url, Err(e)),
    }
}

async fn load_page(
    page_url: &str,
    css: bool,
    max_size: usize,
    deadline: Instant,
) -> Result<(Url, String, HashMap<String, String>), String> {
    let requested = Url::parse(page_url).map_err(|e| e.to_string())?;
    let body = fetch(requested, HeaderMap::new(), max_size, None, deadline).await?;

    let content_type = body.content_type.as_deref().unwrap_or_default();
    let mime = content_type.split(';').next().unwrap_or_default().trim();
    let html = match mime.to_ascii_lowercase().as_str() {
        "" | "text/html" | "application/xhtml+xml" => {
            decode(&body.bytes, content_type, meta_charset(&body.bytes))
        }
        "text/plain" => {
            let text = decode(&body.bytes, content_type, None);
            let html = format!("<pre>{}</pre>", crate::util::html_escape(&text));
            return Ok((body.url, html, HashMap::new()));
        }
        _ => return Err(format!("unsupported content type: {mime}")),
    };

    if !css {
        return Ok((body.url, html, HashMap::new()));
    }
    let links = extract_stylesheet_links(&html, &base_url(&html, &body.url));
    let css_cache = fetch_stylesheets(links, &body.url, deadline).await;
    Ok((body.url, html, css_cache))
}

/// Fetch stylesheets and the ones they import. Keys are the requested URLs, which is what
/// `import_css` looks up.
async fn fetch_stylesheets(
    links: Vec<Url>,
    page: &Url,
    deadline: Instant,
) -> HashMap<String, String> {
    let mut cache = HashMap::new();
    let mut attempted = HashSet::new();
    let mut waiting: VecDeque<(Url, usize)> = links.into_iter().map(|url| (url, 0)).collect();
    let budget = AtomicUsize::new(MAX_CSS_BYTES);
    let mut running = FuturesUnordered::new();

    loop {
        while running.len() < MAX_PARALLEL {
            let Some((url, depth)) = waiting.pop_front() else {
                break;
            };
            let budget = &budget;
            if attempted.len() < MAX_STYLESHEETS
                && !has_foreign_credentials(&url, Some(page))
                && attempted.insert(url.clone())
            {
                running.push(async move { (fetch_css(&url, budget, deadline).await, url, depth) });
            }
        }
        let Some((css, url, depth)) = running.next().await else {
            return cache;
        };
        if let Some(css) = css {
            if depth < MAX_IMPORT_DEPTH {
                let imports = extract_css_imports(&css, &url);
                waiting.extend(imports.into_iter().map(|url| (url, depth + 1)));
            }
            cache.insert(url.to_string(), css);
        }
    }
}

/// Fetch a single stylesheet. `budget` holds the bytes left for all of its page. Returns None on
/// failure.
async fn fetch_css(url: &Url, budget: &AtomicUsize, deadline: Instant) -> Option<String> {
    let (headers, budget) = (HeaderMap::new(), Some(budget));
    let body = fetch(url.clone(), headers, MAX_CSS_SIZE, budget, deadline)
        .await
        .ok()?;
    let content_type = body.content_type.as_deref().unwrap_or_default();
    body.status
        .is_success()
        .then(|| decode(&body.bytes, content_type, Some(UTF_8)))
}

/// Fetch an image. `budget` holds the bytes left for all images of its page.
pub(crate) async fn fetch_image(url: Url, budget: Arc<AtomicUsize>) -> Result<Vec<u8>, String> {
    let deadline = Instant::now() + LOAD_TIME;
    let headers = HeaderMap::new();
    let body = fetch(url, headers, MAX_IMAGE_SIZE, Some(&budget), deadline).await?;
    if !body.status.is_success() {
        return Err(format!("HTTP status {}", body.status));
    }
    Ok(body.bytes)
}

/// Decode by byte order mark, then `Content-Type`, then `declared`. Without any of them it's
/// UTF-8 if valid, otherwise windows-1252.
fn decode(bytes: &[u8], content_type: &str, declared: Option<&'static Encoding>) -> String {
    let encoding = charset_param(content_type).or(declared).unwrap_or_else(|| {
        match std::str::from_utf8(bytes) {
            Ok(_) => UTF_8,
            Err(_) => WINDOWS_1252,
        }
    });
    // A byte order mark overrides the encoding passed here.
    encoding.decode(bytes).0.into_owned()
}

/// The encoding named by the `charset` parameter of a `Content-Type` value.
fn charset_param(content_type: &str) -> Option<&'static Encoding> {
    content_type.split(';').skip(1).find_map(|param| {
        let (name, value) = param.split_once('=')?;
        if !name.trim().eq_ignore_ascii_case("charset") {
            return None;
        }
        Encoding::for_label(value.trim().trim_matches(['"', '\'']).as_bytes())
    })
}

/// The encoding declared by a `<meta>` tag at the start of the page.
fn meta_charset(bytes: &[u8]) -> Option<&'static Encoding> {
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(META_PRESCAN_LEN)]);
    let encoding = tags(&head, "<meta").find_map(|tag| match extract_attr(tag, "http-equiv") {
        Some(v) if v.eq_ignore_ascii_case("content-type") => {
            charset_param(&extract_attr(tag, "content")?)
        }
        _ => Encoding::for_label(extract_attr(tag, "charset")?.as_bytes()),
    })?;
    // A tag that was readable as ASCII can't be in UTF-16.
    if encoding == UTF_16LE || encoding == UTF_16BE {
        return Some(UTF_8);
    }
    Some(encoding)
}

/// Scan CSS text for `@import url(...)` or `@import "..."` directives.
/// Returns resolved URLs.
fn extract_css_imports(css: &str, base: &Url) -> Vec<Url> {
    let mut hrefs = Vec::new();
    let lower = css.to_ascii_lowercase();
    let mut pos = 0;

    while let Some(offset) = lower[pos..].find("@import") {
        let trimmed = css[pos + offset + "@import".len()..].trim_start();
        pos = css.len() - trimmed.len();

        let href = if let Some(inner) = trimmed.strip_prefix("url(") {
            extract_url_value(inner)
        } else {
            extract_quoted(trimmed)
        };

        hrefs.extend(href);
        if hrefs.len() == MAX_STYLESHEETS {
            break;
        }
    }

    hrefs
        .into_iter()
        .filter_map(|href| base.join(href).ok())
        .collect()
}

/// Extract a URL value from inside `url(...)`.
fn extract_url_value(s: &str) -> Option<&str> {
    let trimmed = s.trim_start();
    if trimmed.starts_with(['"', '\'']) {
        extract_quoted(trimmed)
    } else {
        until(trimmed, b')').map(str::trim)
    }
}

/// The text between the quote `s` starts with and the next one.
fn extract_quoted(s: &str) -> Option<&str> {
    let quote = *s.as_bytes().first()?;
    if quote != b'"' && quote != b'\'' {
        return None;
    }
    until(&s[1..], quote)
}

/// The text before the first `end`, an ASCII character within `MAX_VALUE_LEN` bytes.
fn until(s: &str, end: u8) -> Option<&str> {
    let len = s.bytes().take(MAX_VALUE_LEN).position(|b| b == end)?;
    Some(&s[..len])
}

/// The tags in `html` that start with `name`, given in lowercase with its `<`. Skips comments.
fn tags<'a>(html: &'a str, name: &'static str) -> impl Iterator<Item = &'a str> {
    let lower = html.to_ascii_lowercase();
    let mut pos = 0;
    std::iter::from_fn(move || loop {
        let start = pos + lower[pos..].find('<')?;
        let rest = &lower[start..];
        if rest.starts_with("<!--") {
            // `<!-->` is a complete comment.
            pos = start + 2 + rest[2..].find("-->")? + 3;
        } else if rest.starts_with(name) {
            pos = start + rest.find('>')? + 1;
            return Some(&html[start..pos]);
        } else {
            pos = start + 1;
        }
    })
}

/// The URL that relative links resolve against: the first `<base href>`, or the page itself.
fn base_url(html: &str, page_url: &Url) -> Url {
    tags(html, "<base")
        .find_map(|tag| extract_attr(tag, "href"))
        .and_then(|href| page_url.join(&href).ok())
        .unwrap_or_else(|| page_url.clone())
}

/// Scan HTML for `<link rel="stylesheet" href="...">` tags.
/// Returns resolved URLs.
fn extract_stylesheet_links(html: &str, base: &Url) -> Vec<Url> {
    tags(html, "<link")
        .filter(|tag| tag.to_ascii_lowercase().contains("stylesheet"))
        .filter_map(|tag| extract_attr(tag, "href"))
        .take(MAX_STYLESHEETS)
        .filter_map(|href| base.join(&href).ok())
        .collect()
}

/// Pull the value of a named attribute out of a single HTML tag string.
fn extract_attr(tag: &str, name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let needle = format!("{name}=");
    let (idx, _) = lower
        .match_indices(&needle)
        .find(|&(idx, _)| lower[..idx].ends_with(|c: char| c.is_ascii_whitespace()))?;
    let after = &tag[idx + needle.len()..];

    let value = if after.starts_with(['"', '\'']) {
        extract_quoted(after)?
    } else {
        let end = after
            .bytes()
            .take(MAX_VALUE_LEN)
            .position(|b| b.is_ascii_whitespace() || b == b'>')?;
        &after[..end]
    };
    Some(value.replace("&amp;", "&"))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::webview::common::MAX_PAGE_SIZE;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::thread;

    fn page() -> Url {
        Url::parse("https://example.com/dir/page.html").unwrap()
    }

    fn strings(urls: &[Url]) -> Vec<&str> {
        urls.iter().map(Url::as_str).collect()
    }

    fn links(html: &str) -> Vec<String> {
        let urls = extract_stylesheet_links(html, &base_url(html, &page()));
        urls.into_iter().map(String::from).collect()
    }

    #[test]
    fn css_imports_trailing_import_does_not_panic() {
        assert!(extract_css_imports("@import", &page()).is_empty());
        assert!(extract_css_imports("@import ", &page()).is_empty());
    }

    #[test]
    fn css_imports_resolves_urls() {
        let imports = extract_css_imports("@import url(\"a.css\");\n@import 'b.css';", &page());
        assert_eq!(
            strings(&imports),
            [
                "https://example.com/dir/a.css",
                "https://example.com/dir/b.css"
            ]
        );
    }

    #[test]
    fn css_imports_non_ascii_after_import() {
        for css in ["@importé", "@import é", "@import\u{3000}é", "@import url(é"] {
            assert!(extract_css_imports(css, &page()).is_empty(), "{css}");
        }
    }

    #[test]
    fn css_imports_directly_after_each_other() {
        let imports = extract_css_imports("@import@import 'a.css'@import'b.css'", &page());
        assert_eq!(imports.len(), 2);
    }

    #[test]
    fn css_imports_repeated_url_stays_small() {
        let css = format!("{})", "@import url(".repeat(85_000));
        let imports = extract_css_imports(&css, &page());
        assert_eq!(imports.len(), MAX_STYLESHEETS);
        // Percent-encoding can triple a value.
        assert!(imports
            .iter()
            .all(|url| url.as_str().len() < 4 * MAX_VALUE_LEN));
    }

    #[test]
    fn values_end_within_the_window() {
        let fits = "a".repeat(MAX_VALUE_LEN - 1);
        let too_long = "a".repeat(MAX_VALUE_LEN);
        for (value, found) in [(&fits, 1), (&too_long, 0)] {
            for css in [
                format!("@import '{value}'"),
                format!("@import url({value})"),
                format!("@import url('{value}')"),
            ] {
                assert_eq!(extract_css_imports(&css, &page()).len(), found);
            }
            for html in [
                format!("<link rel=stylesheet href='{value}'>"),
                format!("<link rel=stylesheet href={value}>"),
            ] {
                assert_eq!(links(&html).len(), found);
            }
        }
    }

    #[test]
    fn window_ends_inside_a_character() {
        let value = format!("a{}", "é".repeat(MAX_VALUE_LEN));
        assert!(extract_css_imports(&format!("@import '{value}'"), &page()).is_empty());
        assert!(extract_css_imports(&format!("@import url({value})"), &page()).is_empty());
        assert!(links(&format!("<link rel=stylesheet href='{value}'>")).is_empty());
    }

    #[test]
    fn links_stop_at_the_limit() {
        let html = "<link rel=stylesheet href=a.css>".repeat(60_000);
        assert_eq!(links(&html).len(), MAX_STYLESHEETS);
        assert!(links(&"<link".repeat(400_000)).is_empty());
    }

    #[test]
    fn link_unquoted_href_keeps_slashes() {
        assert_eq!(
            links("<link rel=stylesheet href=/css/a.css><link rel=stylesheet href=b/c.css >"),
            [
                "https://example.com/css/a.css",
                "https://example.com/dir/b/c.css"
            ]
        );
    }

    #[test]
    fn link_attribute_name_follows_whitespace() {
        assert_eq!(
            links("<link rel=stylesheet data-href='no.css' href='yes.css'>"),
            ["https://example.com/dir/yes.css"]
        );
        assert!(links("<link rel=stylesheet data-href='no.css'>").is_empty());
    }

    #[test]
    fn link_href_decodes_ampersands() {
        assert_eq!(
            links("<link rel=stylesheet href='a.css?b=1&amp;c=2'>"),
            ["https://example.com/dir/a.css?b=1&c=2"]
        );
    }

    #[test]
    fn base_href_applies_to_links() {
        let link = "<link rel=stylesheet href=a.css>";
        for (base, expected) in [
            ("<base href='/x/'>", "https://example.com/x/a.css"),
            (
                "<base href=https://cdn.example/y/>",
                "https://cdn.example/y/a.css",
            ),
            (
                "<base target=_blank><base href=/1/><base href=/2/>",
                "https://example.com/1/a.css",
            ),
            ("<base href='http://['>", "https://example.com/dir/a.css"),
            (
                "<!-- <base href=/1/> --><!--><base href=/2/>",
                "https://example.com/2/a.css",
            ),
        ] {
            assert_eq!(links(&format!("{base}{link}")), [expected], "{base}");
        }
    }

    fn decode_page(bytes: &[u8], content_type: &str) -> String {
        decode(bytes, content_type, meta_charset(bytes))
    }

    #[test]
    fn decode_bom_wins() {
        let content_type = "text/html; charset=windows-1252";
        assert_eq!(decode_page(b"\xef\xbb\xbf\xc3\xa9", content_type), "é");
        assert_eq!(decode_page(b"\xff\xfe\xe9\x00", content_type), "é");
    }

    #[test]
    fn decode_header_before_meta() {
        let html = b"<meta charset=utf-8>\xe4";
        for content_type in [
            "text/html; charset=iso-8859-7",
            "text/html;boundary=x; Charset=\"ISO-8859-7\"",
        ] {
            assert!(
                decode_page(html, content_type).ends_with('δ'),
                "{content_type}"
            );
        }
        assert!(
            decode_page(b"<meta charset=iso-8859-7>\xe4", "text/html; charset=x").ends_with('δ')
        );
    }

    #[test]
    fn decode_meta() {
        for meta in [
            "<meta charset=iso-8859-7>",
            "<META CHARSET='ISO-8859-7'/>",
            "<meta name=a content='charset=utf-8'><meta charset=\"iso-8859-7\">",
            "<meta charset=unknown><meta charset=iso-8859-7>",
            "<meta charset=iso-8859-7 http-equiv=x>",
            "<meta http-equiv=Content-Type content=\"text/html; charset=iso-8859-7\">",
        ] {
            let html = [meta.as_bytes(), b"\xe4"].concat();
            assert!(decode_page(&html, "text/html").ends_with('δ'), "{meta}");
        }
    }

    #[test]
    fn decode_meta_utf16_means_utf8() {
        let html = "<meta charset=utf-16>é";
        assert_eq!(decode_page(html.as_bytes(), ""), html);
    }

    #[test]
    fn decode_meta_only_at_the_start() {
        let meta = "<meta charset=iso-8859-7>";
        let inside = format!("{}{meta}", " ".repeat(META_PRESCAN_LEN - meta.len()));
        assert!(meta_charset(inside.as_bytes()).is_some());
        assert!(meta_charset(format!(" {inside}").as_bytes()).is_none());

        let cut = format!("{meta}{}", "é".repeat(META_PRESCAN_LEN));
        assert_eq!(cut.len() % 2, 1);
        assert!(meta_charset(cut.as_bytes()).is_some());
    }

    #[test]
    fn decode_without_declaration() {
        assert_eq!(decode_page("é".as_bytes(), ""), "é");
        assert_eq!(decode_page(b"\xe9\x80", ""), "é€");
    }

    #[test]
    fn decode_stylesheet() {
        assert_eq!(decode(b"\xe9", "text/css", Some(UTF_8)), "\u{fffd}");
        let content_type = "text/css; charset=windows-1252";
        assert_eq!(decode(b"\xe9", content_type, Some(UTF_8)), "é");
        assert_eq!(
            decode(b"\xef\xbb\xbf\xc3\xa9", content_type, Some(UTF_8)),
            "é"
        );
    }

    /// Calls `respond` with the path and head of each request, then closes the connection.
    pub(crate) fn serve(
        respond: impl Fn(&str, &str, &mut TcpStream) + Send + Sync + 'static,
    ) -> Url {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let respond = Arc::new(respond);
        thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let respond = Arc::clone(&respond);
                thread::spawn(move || {
                    let head: String = BufReader::new(&stream)
                        .lines()
                        .map_while(Result::ok)
                        .take_while(|line| !line.is_empty())
                        .map(|line| line + "\n")
                        .collect();
                    if let Some(path) = head.split(' ').nth(1) {
                        respond(path, &head, &mut stream);
                    }
                });
            }
        });
        Url::parse(&url).unwrap()
    }

    /// Writes a response. Errors are ignored, because the client may hang up early.
    pub(crate) fn send(stream: &mut TcpStream, status: &str, headers: &str, body: &str) {
        let len = body.len();
        let _ = write!(
            stream,
            "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {len}\r\n{headers}\r\n{body}"
        );
    }

    /// Keeps the connection open until the client hangs up.
    pub(crate) fn stay_silent(stream: &mut TcpStream) {
        let _ = stream.read(&mut [0]);
    }

    pub(crate) fn send_endless(stream: &mut TcpStream) {
        let mut result = stream.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n");
        while result.is_ok() {
            result = stream.write_all(&[b'a'; 16 * 1024]);
        }
    }

    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }

    fn soon() -> Instant {
        Instant::now() + LOAD_TIME
    }

    fn get(url: &Url, limit: usize, deadline: Instant) -> Result<Body, String> {
        block_on(fetch(url.clone(), HeaderMap::new(), limit, None, deadline))
    }

    fn load(
        url: &Url,
        deadline: Instant,
    ) -> Result<(Url, String, HashMap<String, String>), String> {
        block_on(load_page(url.as_str(), true, MAX_PAGE_SIZE, deadline))
    }

    #[test]
    fn redirect_changes_url_and_keeps_fragment() {
        let server = serve(|path, _, stream| match path {
            "/old" => send(stream, "302 Found", "Location: /new/page\r\n", ""),
            "/new/page" => send(stream, "200 OK", "", "<link rel=stylesheet href=a.css>"),
            "/new/a.css" => send(stream, "200 OK", "", "p{}"),
            _ => send(stream, "404 Not Found", "", ""),
        });
        for (requested, expected) in [("old", "new/page"), ("old#part", "new/page#part")] {
            let requested = server.join(requested).unwrap();
            let (url, result) = block_on(fetch_html(requested.into(), true, MAX_PAGE_SIZE));
            assert_eq!(url, server.join(expected).unwrap().as_str());
            let css = result.unwrap().1;
            assert_eq!(css[server.join("new/a.css").unwrap().as_str()], "p{}");
        }
    }

    #[cfg(feature = "litehtml")]
    #[test]
    fn litehtml_finds_stylesheets_below_a_base_href() {
        use crate::{Engine, PageType};

        let server = serve(|path, head, stream| {
            let host = head.lines().find_map(|line| line.strip_prefix("host: "));
            let base = match path {
                "/dir/relative" => "../x/".to_string(),
                "/dir/absolute" => format!("http://{}/x/", host.unwrap()),
                "/x/a.css" => return send(stream, "200 OK", "", "@import 'sub/b.css';"),
                "/x/sub/b.css" => return send(stream, "200 OK", "", "p{height:700px}"),
                _ => return send(stream, "404 Not Found", "", ""),
            };
            let html = format!("<base href='{base}'><link rel=stylesheet href=a.css><p>");
            send(stream, "200 OK", "", &html);
        });
        for path in ["dir/relative", "dir/absolute"] {
            let (url, html, css) = load(&server.join(path).unwrap(), soon()).unwrap();
            assert_eq!(css.len(), 2, "{path}");
            let mut engine = crate::Litehtml::default();
            let id = engine.new_view(iced::Size::new(800, 600), None);
            engine.goto(id, PageType::Url(url.into()));
            engine.set_css_cache(id, css);
            engine.goto(id, PageType::Html(html));
            engine.request_render(id);
            assert!(engine.get_content_height(id) >= 700.0, "{path}");
        }
    }

    #[test]
    fn credentials_stay_on_the_same_origin() {
        let other = serve(|_, _, stream| send(stream, "200 OK", "", "<p>x"));
        let elsewhere = format!("Location: {other}\r\n");
        let login = elsewhere.replace("http://", "http://admin:admin@");
        let server = serve(move |path, _, stream| match path {
            "/away" => send(stream, "302 Found", &elsewhere, ""),
            "/login" => send(stream, "302 Found", &login, ""),
            _ => send(stream, "200 OK", "", "<p>x"),
        });
        let mut url = server.join("page").unwrap();
        url.set_username("me").unwrap();
        url.set_password(Some("p%20w")).unwrap();
        assert_eq!(get(&url, 1000, soon()).ok().unwrap().url, url);
        for path in ["away", "login"] {
            url.set_path(path);
            assert_eq!(get(&url, 1000, soon()).ok().unwrap().url, other);
        }
    }

    #[test]
    fn credentials_for_another_origin() {
        let url = |url| Url::parse(url).unwrap();
        let page = url("https://me:pw@a.example/x");
        let foreign = |other| has_foreign_credentials(&url(other), Some(&page));
        assert!(!foreign("https://me:pw@a.example/y"));
        assert!(!foreign("http://192.168.1.1/"));
        assert!(foreign("http://admin:admin@192.168.1.1/"));
        assert!(foreign("http://admin@192.168.1.1/"));
        assert!(has_foreign_credentials(&page, None));
    }

    #[test]
    fn errors_have_no_credentials() {
        let server = serve(|_, head, stream| {
            let host = head.lines().find_map(|line| line.strip_prefix("host: "));
            let location = format!("Location: http://admin:hunter2@{}/\r\n", host.unwrap());
            send(stream, "302 Found", &location, "");
        });
        let error = get(&server, 1000, soon()).err().unwrap();
        assert_eq!(error, "error following redirect");
    }

    #[test]
    fn stylesheets_share_a_limit() {
        let server = serve(|path, _, stream| match path {
            "/" => {
                let link = |i| format!("<link rel=stylesheet href={i}.css>");
                send(stream, "200 OK", "", &(0..20).map(link).collect::<String>());
            }
            _ => send(stream, "200 OK", "", &"a".repeat(MAX_CSS_SIZE / 2)),
        });
        let (_, _, css) = load(&server, soon()).unwrap();
        let total: usize = css.values().map(String::len).sum();
        assert!((1..=MAX_CSS_BYTES).contains(&total), "{total} bytes");
    }

    #[test]
    fn error_keeps_requested_url() {
        let (url, result) = block_on(fetch_html("http://[".into(), true, MAX_PAGE_SIZE));
        assert_eq!(url, "http://[");
        assert!(result.is_err());
    }

    #[test]
    fn endless_body_is_cut_off() {
        let server = serve(|_, _, stream| send_endless(stream));
        assert!(load(&server, soon()).unwrap_err().contains("too large"));
    }

    #[test]
    fn page_up_to_the_given_size() {
        let server = serve(|_, _, stream| send(stream, "200 OK", "", &"x".repeat(3000)));
        for (max_size, fits) in [(2999, false), (3000, true), (usize::MAX, true)] {
            let (_, result) = block_on(fetch_html(server.clone().into(), false, max_size));
            assert_eq!(result.is_ok(), fits, "{max_size}");
        }
    }

    #[test]
    fn content_length_over_the_limit() {
        // The body never arrives, so only the header can end this early.
        let server = serve(|_, _, stream| {
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1001\r\n\r\n");
            stay_silent(stream);
        });
        let error = get(&server, 1000, soon()).err().unwrap();
        assert!(error.contains("too large"), "{error}");
    }

    #[test]
    fn silent_server_times_out() {
        let server = serve(|_, _, stream| stay_silent(stream));
        let deadline = Instant::now() + Duration::from_secs(1);
        assert_eq!(load(&server, deadline).unwrap_err(), "timed out");
    }

    #[test]
    fn page_shows_without_failing_stylesheets() {
        let server = serve(|path, _, stream| match path {
            "/" => {
                let html = ["ok", "missing", "silent", "endless"]
                    .map(|name| format!("<link rel=stylesheet href={name}.css>"))
                    .concat();
                send(stream, "200 OK", "Content-Type: text/html\r\n", &html);
            }
            "/ok.css" => send(stream, "200 OK", "", "@import 'nested.css';"),
            "/nested.css" => send(stream, "200 OK", "", "p{}"),
            "/silent.css" => stay_silent(stream),
            "/endless.css" => send_endless(stream),
            _ => send(stream, "404 Not Found", "", "p{}"),
        });
        let start = Instant::now();
        let (_, html, css) = load(&server, start + Duration::from_secs(3)).unwrap();
        assert!(
            start.elapsed() < LOAD_TIME / 2,
            "stylesheets have their own deadline"
        );
        assert!(html.contains("ok.css"));
        let mut names: Vec<_> = css.keys().map(|url| url.rsplit('/').next()).collect();
        names.sort_unstable();
        assert_eq!(names, [Some("nested.css"), Some("ok.css")]);
    }

    #[test]
    fn failed_imports_count_towards_the_limit() {
        let requests = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&requests);
        let server = serve(move |path, _, stream| match path {
            "/" => send(
                stream,
                "200 OK",
                "",
                "<link rel=stylesheet href=a.css><link rel=stylesheet href=b.css>",
            ),
            "/a.css" | "/b.css" => {
                counter.fetch_add(1, Ordering::Relaxed);
                let css: String = (0..40).map(|i| format!("@import '{path}/{i}';")).collect();
                send(stream, "200 OK", "", &css);
            }
            _ => {
                counter.fetch_add(1, Ordering::Relaxed);
                send(stream, "404 Not Found", "", "");
            }
        });
        let (_, _, css) = load(&server, soon()).unwrap();
        assert_eq!(css.len(), 2);
        assert_eq!(requests.load(Ordering::Relaxed), MAX_STYLESHEETS);
    }

    #[test]
    fn stylesheets_are_optional() {
        let requests = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&requests);
        let server = serve(move |_, _, stream| {
            counter.fetch_add(1, Ordering::Relaxed);
            send(stream, "200 OK", "", "<link rel=stylesheet href=a.css>");
        });
        let (_, result) = block_on(fetch_html(server.into(), false, MAX_PAGE_SIZE));
        assert!(result.unwrap().1.is_empty());
        assert_eq!(requests.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn image_needs_a_success_status_and_budget() {
        let server = serve(|path, _, stream| match path {
            "/ok" => send(stream, "200 OK", "", "12345"),
            _ => send(stream, "404 Not Found", "", "12345"),
        });
        let budget = Arc::new(AtomicUsize::new(12));
        let image = |path| block_on(fetch_image(server.join(path).unwrap(), Arc::clone(&budget)));
        assert_eq!(image("ok").unwrap(), b"12345");
        assert!(image("missing").unwrap_err().contains("404"));
        assert!(image("ok").unwrap_err().contains("budget"));
    }

    #[test]
    fn content_type_decides_how_a_page_shows() {
        let server = serve(|path, _, stream| {
            let content_type = match path {
                "/html" => "Content-Type: Text/HTML ; charset=utf-8\r\n",
                "/xhtml" => "Content-Type: application/xhtml+xml\r\n",
                "/text" => "Content-Type: text/plain\r\n",
                "/pdf" => "Content-Type: application/pdf\r\n",
                _ => "",
            };
            send(stream, "200 OK", content_type, "<b>&</b>");
        });
        for (path, expected) in [
            ("html", "<b>&</b>"),
            ("xhtml", "<b>&</b>"),
            ("none", "<b>&</b>"),
            ("text", "<pre>&lt;b&gt;&amp;&lt;/b&gt;</pre>"),
        ] {
            let html = load(&server.join(path).unwrap(), soon()).unwrap().1;
            assert_eq!(html, expected, "{path}");
        }
        let error = load(&server.join("pdf").unwrap(), soon()).unwrap_err();
        assert!(error.contains("application/pdf"), "{error}");
    }

    #[test]
    fn requests_name_the_client_and_no_referrer() {
        let server = serve(|path, head, stream| match path {
            "/old" => send(stream, "302 Found", "Location: /new\r\n", ""),
            _ => send(stream, "200 OK", "", head),
        });
        let body = get(&server.join("old").unwrap(), 10_000, soon()).unwrap();
        let head = String::from_utf8(body.bytes).unwrap().to_lowercase();
        let agent = concat!("user-agent: iced_webview/", env!("CARGO_PKG_VERSION"), "\n");
        assert!(head.contains(agent), "{head}");
        assert!(!head.contains("referer:"), "{head}");
    }

    #[test]
    fn budget_is_shared_and_not_overdrawn() {
        const SIZE: usize = 100_000;
        const BUDGET: usize = 350_000;
        let server = serve(|_, _, stream| send(stream, "200 OK", "", &"a".repeat(SIZE)));
        let budget = AtomicUsize::new(BUDGET);
        let one = || {
            let headers = HeaderMap::new();
            block_on(fetch(server.clone(), headers, SIZE, Some(&budget), soon()))
        };
        let bodies: Vec<_> = thread::scope(|s| {
            let running: Vec<_> = (0..8).map(|_| s.spawn(one)).collect();
            running.into_iter().map(|t| t.join().unwrap()).collect()
        });
        let received: usize = bodies.iter().flatten().map(|body| body.bytes.len()).sum();
        assert!(bodies.iter().any(Result::is_err));
        assert!(received + budget.load(Ordering::Relaxed) <= BUDGET);
    }

    #[test]
    fn budget_stays_taken_after_a_failure() {
        let server = serve(|_, _, stream| send_endless(stream));
        let budget = AtomicUsize::new(10_000_000);
        let result = block_on(fetch(
            server,
            HeaderMap::new(),
            100_000,
            Some(&budget),
            soon(),
        ));
        assert!(result.err().unwrap().contains("too large"));
        assert!(budget.load(Ordering::Relaxed) < 10_000_000 - 100_000);
    }
}
