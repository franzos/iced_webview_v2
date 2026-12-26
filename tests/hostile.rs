//! Hostile and expensive inputs, one child process per case.
//!
//! Run a subset by name: `cargo test --test hostile -- nest`.
//! `HOSTILE_CASE=<name> <test binary>` runs one case in the current process, fixed or not.
#![cfg_attr(not(feature = "litehtml"), allow(dead_code))]

use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use std::{env, fs, process, thread};

use iced::Size;
use iced_webview::{Engine, PageType, ViewId};

const PARALLEL: usize = 4;
const TIMEOUT: Duration = Duration::from_secs(60);

static PEAK_KB: AtomicU64 = AtomicU64::new(0);

struct Case {
    name: &'static str,
    /// Cases that are not fixed are skipped.
    fixed: bool,
    /// Passes if it returns without panicking.
    run: fn(),
}

const CASES: &[Case] = &[
    #[cfg(feature = "litehtml")]
    Case {
        name: "litehtml plain",
        fixed: true,
        run: || assert_height(litehtml("<p>hello", 1.0), 1.0, 1080.0),
    },
    // One viewport plus the margins of html, body and p.
    #[cfg(feature = "litehtml")]
    Case {
        name: "litehtml fullheight",
        fixed: true,
        run: || {
            let html = "<style>html,body{height:100%}</style><p>x";
            assert_height(litehtml(html, 1.0), 1080.0, 1150.0);
            assert_peak(60);
        },
    },
    #[cfg(feature = "litehtml")]
    Case {
        name: "litehtml nul",
        fixed: true,
        run: || assert_height(litehtml("<p>a\0b", 1.0), 1.0, 1080.0),
    },
    #[cfg(feature = "litehtml")]
    Case {
        name: "litehtml nest 100000",
        fixed: true,
        run: || {
            let html = format!("<p>x</p>{}", "<div>".repeat(100_000));
            assert_height(litehtml(&html, 1.0), 1.0, 1080.0);
        },
    },
    // litehtml asks for a background once per element.
    #[cfg(feature = "litehtml")]
    Case {
        name: "litehtml broken data image",
        fixed: true,
        run: || {
            // A 4096x4096 PNG that is cut off just before its end.
            let head =
                "iVBORw0KGgoAAAANSUhEUgAAEAAAABAAAQAAAADa2Bm6AAAH40lEQVR42u3BMQEAAADCoPVPbQo/o";
            let png = format!("{head}{}BZeRY7", "A".repeat(2669));
            let style =
                format!("<style>p{{background:url('data:image/png;base64,{png}')}}</style>");
            assert_height(
                litehtml(&(style + &"<p>x".repeat(10_000)), 1.0),
                1080.0,
                1e6,
            );
        },
    },
    // Two copies of a 256 MiB frame exist while it is captured.
    #[cfg(feature = "litehtml")]
    Case {
        name: "litehtml height 9999999 2.0",
        fixed: true,
        run: || {
            let html = "<div style=\"height:9999999px;background:#eee\">x</div>";
            let (mut engine, id) = render::<iced_webview::Litehtml>(html, 2.0);
            engine.get_view(id).as_handle();
            engine.refresh(id);
            engine.render();
            engine.get_view(id).as_handle();
            assert_height(engine.get_content_height(id), 8000.0, 9000.0);
            assert_peak(600);
            let after = anon_kb() / 1024;
            assert!(after <= 320, "{after} MB after rendering");
        },
    },
    // 220 MB for the document and up to 480 MB for two copies of the frame. How much of the
    // empty parts is resident depends on transparent huge pages.
    #[cfg(feature = "litehtml")]
    Case {
        name: "litehtml p 50000",
        fixed: true,
        run: || {
            assert_height(litehtml(&"<p>x".repeat(50_000), 1.0), 1080.0, 32_768.0);
            assert_peak(750);
        },
    },
    // The page is as large as in the case above. Every move restyles and paints the whole view.
    #[cfg(feature = "litehtml")]
    Case {
        name: "litehtml hover 2.0",
        fixed: true,
        run: || {
            let html = "<style>*:hover{background:#eee;color:red}</style><div>".to_string();
            let html = html + &"<p>x".repeat(20_000) + "<div style='height:9999999px'>";
            let (mut engine, id) = render::<iced_webview::Litehtml>(&html, 2.0);
            engine.scroll(id, iced::mouse::ScrollDelta::Pixels { x: 0.0, y: -500.0 });
            for step in 0..100 {
                move_mouse(&mut engine, id, 10.0 * step as f32);
                let rows = engine.get_patch(id).iter().map(|(_, rows)| {
                    assert!(rows.image_width() * rows.image_height() * 4 < 2 << 20);
                    rows.image_height()
                });
                assert!((1..=2 * 1082).contains(&rows.sum::<u32>()));
            }
            assert_peak(600);
        },
    },
    #[cfg(feature = "litehtml")]
    Case {
        name: "litehtml selectors",
        fixed: true,
        run: || assert_hovers(&"x,".repeat(250_000)),
    },
    #[cfg(feature = "litehtml")]
    Case {
        name: "litehtml nth-child",
        fixed: true,
        run: || assert_hovers("p:nth-child(2n+1),"),
    },
    #[cfg(feature = "litehtml")]
    Case {
        name: "litehtml 256 links to one stylesheet",
        fixed: true,
        run: || {
            let mut engine = iced_webview::Litehtml::default();
            let id = engine.new_view(Size::new(1920, 1080), None);
            let sheet = "a,".repeat(512 * 1024 - 10) + "a{color:red}";
            let url = "https://a.example/a.css".to_string();
            engine.set_css_cache(id, [(url.clone(), sheet)].into());
            let links = format!("<link rel=stylesheet href='{url}'>").repeat(256);
            engine.goto(id, PageType::Html(links + "<p>x"));
            engine.render();
            assert_height(engine.get_content_height(id), 1.0, 1080.0);
            assert_peak(800);
        },
    },
    // The full address of every image has the base.
    #[cfg(feature = "litehtml")]
    Case {
        name: "litehtml 140000 images",
        fixed: true,
        run: || {
            let images: String = (0..140_000).map(|i| format!("<img src={i}>")).collect();
            let base = "x".repeat(2000);
            let html = format!("<base href='https://a.example/{base}/'>{images}");
            assert_height(litehtml(&html, 1.0), 1.0, 1080.0);
            assert_peak(600);
        },
    },
    #[cfg(feature = "litehtml")]
    Case {
        name: "litehtml 100000 panes",
        fixed: true,
        run: || {
            let pane = "<div style='overflow:auto;height:9px'><p>x</div>";
            assert_wheels(&pane.repeat(100_000));
        },
    },
    #[cfg(feature = "litehtml")]
    Case {
        name: "litehtml nested panes",
        fixed: true,
        run: || {
            let pane = "<div style='overflow:auto;height:1000px;width:3000px'>";
            assert_wheels(&(pane.repeat(500) + &"<p>x".repeat(10_000)));
        },
    },
    #[cfg(feature = "litehtml")]
    Case {
        name: "litehtml long pane",
        fixed: true,
        run: || {
            let pane =
                "<div style='overflow:auto;height:100vh'><p style='width:9e9px;height:9e9px'>";
            assert_wheels(&(pane.to_string() + &"<p>x".repeat(100_000)));
        },
    },
    #[cfg(feature = "litehtml")]
    Case {
        name: "litehtml placed panes",
        fixed: true,
        run: || {
            let style =
                "<style>div{overflow:auto;height:90px;width:500px} b{position:fixed;overflow:auto;\
                         height:50px;width:50px;top:20px} i{float:left;height:500px}</style>";
            let row = "<tr><td><div><i>x</i><b><p>x<p>x<p>x</b>".to_string() + &"<p>x".repeat(20);
            assert_wheels(&format!("{style}<table>{}", row.repeat(2000)));
        },
    },
    // Without a base URL, neither resource has an address.
    #[cfg(feature = "blitz")]
    Case {
        name: "blitz rel",
        fixed: true,
        run: || assert_paints("<img src=\"logo.png\"><p>x"),
    },
    #[cfg(feature = "blitz")]
    Case {
        name: "blitz link",
        fixed: true,
        run: || assert_paints("<link rel=stylesheet href=\"a.css\"><p>x"),
    },
    #[cfg(feature = "blitz")]
    Case {
        name: "blitz badurl",
        fixed: true,
        run: || assert_paints("<img src=\"http://[\"><p>x"),
    },
    // The patterns b and c refer to each other.
    #[cfg(feature = "blitz")]
    Case {
        name: "blitz svgloop",
        fixed: true,
        run: || {
            let pattern = |id, href| {
                format!("<pattern id='{id}' width='5' height='5' xlink:href='#{href}'/>")
            };
            assert_paints(&format!(
                "<svg xmlns='http://www.w3.org/2000/svg' \
                 xmlns:xlink='http://www.w3.org/1999/xlink' width='50' height='50'>\
                 <defs>{}{}{}</defs>\
                 <rect width='50' height='50' fill='url(#a)'/></svg><p>x",
                pattern("a", "b"),
                pattern("b", "c"),
                pattern("c", "b"),
            ));
        },
    },
    #[cfg(all(feature = "blitz", target_os = "linux"))]
    Case {
        name: "blitz src file",
        fixed: true,
        run: || {
            assert_unread(|file| {
                format!(
                    "<link rel=stylesheet href='{file}'><link rel=icon href='{file}'>\
                     <style>@import '{file}'; @font-face{{font-family:f;src:url('{file}')}}\
                     p{{font-family:f;background:url('{file}')}}</style>\
                     <img src='{file}'><img srcset='{file} 1x'><video poster='{file}'></video>\
                     <object data='{file}'></object><embed src='{file}'>\
                     <input type=image src='{file}'><p>x"
                )
            });
        },
    },
    #[cfg(all(feature = "blitz", target_os = "linux"))]
    Case {
        name: "blitz iframe file",
        fixed: true,
        run: || assert_unread(|file| format!("<iframe src='{file}'></iframe><p>x")),
    },
    // usvg can open files by itself, by URL or path.
    #[cfg(all(feature = "blitz", target_os = "linux"))]
    Case {
        name: "blitz svg image file",
        fixed: true,
        run: || {
            assert_unread(|file| {
                let path = file.trim_start_matches("file://");
                let svg = format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='9' height='9'>\
                     <image href='{file}' width='9' height='9'/>\
                     <image href='{path}' width='9' height='9'/><use href='{file}'/></svg>"
                );
                format!("{svg}<img src=\"data:image/svg+xml,{svg}\"><p>x")
            });
        },
    },
    // Worker threads read the style data of the page while others arrive and are added to it.
    #[cfg(feature = "blitz")]
    Case {
        name: "blitz many imports",
        fixed: true,
        run: || {
            let font = "@font-face{font-family:f;src:url(data:,x)}";
            let sheet = |i| format!("@import url('data:text/css,/*{i}*/{}');", font.repeat(400));
            let imports: String = (0..40).map(sheet).collect();
            let styles = "<style media=print>p{}</style>".repeat(200);
            let html = format!("<style>{imports}</style>{styles}<p>x");
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let _guard = runtime.enter();
            for _ in 0..3 {
                let (mut engine, _) = render::<iced_webview::Blitz>(&html, 1.0);
                while runtime.metrics().num_alive_tasks() > 0 {
                    engine.update();
                    engine.render();
                }
            }
        },
    },
    // PNGs of 12000x12000 pixels, 110 KB each.
    #[cfg(feature = "blitz")]
    Case {
        name: "blitz large images",
        fixed: true,
        run: || {
            const SIDE: u32 = 12_000;
            let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
            let mut chunk = |name: &[u8], data: &[u8]| {
                let content = [name, data].concat();
                png.extend((data.len() as u32).to_be_bytes());
                png.extend(&content);
                png.extend(crc32(&content).to_be_bytes());
            };
            let side = SIDE.to_be_bytes();
            chunk(b"IHDR", &[&side[..], &side, &[1, 0, 0, 0, 0]].concat());
            chunk(b"IDAT", &compressed_zeros(SIDE * (1 + SIDE / 8)));
            chunk(b"IEND", b"");
            let image = |i| format!("<img width=9 src='{}#{i}'>", data_url("image/png", &png));
            settles(&((0..4).map(image).collect::<String>() + "<p>x"));
            assert_peak(300);
        },
    },
    // 60 tables of 20 MB in the same 130 KB.
    #[cfg(feature = "blitz")]
    Case {
        name: "blitz large font",
        fixed: true,
        run: || {
            const TABLES: u16 = 60;
            const SIZE: u32 = 20 << 20;
            let zeros = compressed_zeros(SIZE);
            let start = 44 + 20 * u32::from(TABLES);
            let mut font = b"wOFF\0\x01\0\0".to_vec();
            font.extend((start + zeros.len() as u32).to_be_bytes());
            font.extend(TABLES.to_be_bytes());
            font.resize(44, 0);
            for table in 0..TABLES {
                font.extend([b'T', b'a', (table >> 8) as u8, table as u8]);
                for number in [start, zeros.len() as u32, SIZE, 0] {
                    font.extend(number.to_be_bytes());
                }
            }
            font.extend(zeros);
            settles(&format!(
                "<style>@font-face{{font-family:f;src:url({})}}</style>\
                 <p style='font-family:f'>x",
                data_url("font/woff", &font)
            ));
            assert_peak(300);
        },
    },
    #[cfg(feature = "blitz")]
    Case {
        name: "blitz nested svg",
        fixed: true,
        run: || {
            let (open, close) = ("<g opacity='.9'>".repeat(400), "</g>".repeat(400));
            let mut svg = "<svg xmlns='http://www.w3.org/2000/svg'/>".to_string();
            for _ in 0..6 {
                svg = format!(
                    "<svg xmlns='http://www.w3.org/2000/svg' width='9' height='9'>{open}\
                     <image width='9' height='9' href='{}'/>{close}</svg>",
                    data_url("image/svg+xml", svg.as_bytes())
                );
            }
            let url = data_url("image/svg+xml", svg.as_bytes());
            settles(&format!("<img src='{url}'><p>x"));
            // Without the groups, which would be too deep for a page.
            let inline = svg.replacen(&open, "", 1).replacen(&close, "", 1);
            settles(&format!("{inline}<p>x"));
        },
    },
    #[cfg(feature = "blitz")]
    Case {
        name: "blitz many elements",
        fixed: true,
        run: || {
            assert_too_deep(&"<p>x".repeat(600_000));
            let bold: String = (0..240).map(|i| format!("<b title={i}>")).collect();
            assert_too_deep(&format!("<p>{bold}x{}", "<p>x</p>".repeat(100_000)));
        },
    },
    // In everything whose layout recurses in its own way.
    #[cfg(feature = "blitz")]
    Case {
        name: "blitz nest at the limit",
        fixed: true,
        run: || {
            let divs = "<div>".repeat(BLITZ_DEPTH - 2);
            for style in ["", "display:inline-block", "display:flex", "display:grid"] {
                let style = format!("<style>body{{margin:0}} div{{{style}}}</style>");
                assert_usable(&format!("{style}{divs}deep text"));
            }
            // With the `tbody` that the parser adds.
            let tables =
                "<table cellspacing=0 cellpadding=0><tr><td>".repeat((BLITZ_DEPTH - 2) / 4);
            assert_usable(&format!("<body style='margin:0'>{tables}deep text"));
        },
    },
    #[cfg(feature = "blitz")]
    Case {
        name: "blitz nest 4000",
        fixed: true,
        run: || assert_too_deep(&"<div>".repeat(4000)),
    },
    #[cfg(feature = "blitz")]
    Case {
        name: "blitz nest 100000",
        fixed: true,
        run: || assert_too_deep(&"<div>".repeat(100_000)),
    },
    #[cfg(feature = "blitz")]
    Case {
        name: "blitz nest 2 MB",
        fixed: true,
        run: || assert_too_deep(&"<div>".repeat(400_000)),
    },
    #[cfg(feature = "blitz")]
    Case {
        name: "blitz nest xhtml",
        fixed: true,
        run: || {
            let doctype = "<!DOCTYPE html PUBLIC '-//W3C//DTD XHTML 1.0 Strict//EN'>";
            let divs = "<div>".repeat(200_000);
            assert_too_deep(&format!("{doctype}{divs}"));
            // Text for the HTML parser, elements for an XML one.
            let html = format!("{doctype}<title>{divs}</title><p>x");
            assert_paints(&html);
        },
    },
    // The end tag of a formatting element makes the parser move everything inside.
    #[cfg(feature = "blitz")]
    Case {
        name: "blitz nest in b",
        fixed: true,
        run: || {
            for depth in [700, 1000, 10_000, 20_000] {
                assert_too_deep(&format!("<b>{}x</b>", "<div>".repeat(depth)));
            }
        },
    },
    #[cfg(all(feature = "servo", target_os = "linux"))]
    Case {
        name: "servo requests",
        fixed: true,
        run: servo_requests,
    },
    #[cfg(all(feature = "servo", target_os = "linux"))]
    Case {
        name: "servo focus",
        fixed: true,
        run: servo_focus,
    },
    #[cfg(all(feature = "servo", target_os = "linux"))]
    Case {
        name: "servo links",
        fixed: true,
        run: servo_links,
    },
    #[cfg(all(feature = "servo", target_os = "linux"))]
    Case {
        name: "servo goto",
        fixed: true,
        run: servo_goto,
    },
    #[cfg(all(feature = "servo", target_os = "linux"))]
    Case {
        name: "servo retry",
        fixed: true,
        run: servo_retry,
    },
    #[cfg(all(feature = "servo", target_os = "linux"))]
    Case {
        name: "servo refresh",
        fixed: true,
        run: servo_refresh,
    },
    #[cfg(all(feature = "servo", target_os = "linux"))]
    Case {
        name: "servo twice",
        fixed: true,
        run: servo_twice,
    },
    #[cfg(all(feature = "servo", target_os = "linux"))]
    Case {
        name: "servo twin",
        fixed: true,
        run: servo_twin,
    },
    #[cfg(all(feature = "servo", target_os = "linux"))]
    Case {
        name: "servo history",
        fixed: true,
        run: servo_history,
    },
    #[cfg(all(feature = "servo", target_os = "linux"))]
    Case {
        name: "servo once",
        fixed: true,
        run: servo_once,
    },
    #[cfg(all(feature = "servo", target_os = "linux"))]
    Case {
        name: "servo claims",
        fixed: true,
        run: servo_claims,
    },
    #[cfg(all(feature = "servo", target_os = "linux"))]
    Case {
        name: "servo frames",
        fixed: true,
        run: servo_frames,
    },
    #[cfg(all(feature = "servo", target_os = "linux"))]
    Case {
        name: "servo credentials",
        fixed: true,
        run: servo_credentials,
    },
    #[cfg(all(feature = "servo", target_os = "linux"))]
    Case {
        name: "servo sockets",
        fixed: true,
        run: servo_sockets,
    },
];

/// Reads neither the network, while remote content is off, nor local files.
#[cfg(all(feature = "servo", target_os = "linux"))]
fn servo_requests() {
    use std::io::{BufRead, BufReader, Write};
    use std::sync::{Arc, Mutex};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let server = format!("http://{}", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&requests);
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut line = String::new();
            let _ = BufReader::new(&stream).read_line(&mut line);
            let request: Vec<_> = line.split(' ').take(2).collect();
            log.lock().unwrap().push(request.join(" "));
            let _ = (&stream).write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n");
        }
    });
    let count = |request: &str| {
        let requests = requests.lock().unwrap();
        requests.iter().filter(|r| *r == request).count()
    };

    let file = concat!(
        "file://",
        env!("CARGO_MANIFEST_DIR"),
        "/assets/webview_blitz.png"
    );
    let mail = format!(
        "<meta http-equiv=refresh content='1;url={server}/refresh'>\
         <iframe src='{server}/frame'></iframe>\
         <img src='{server}/image'><img id=local src='{file}'>\
         <script>navigator.sendBeacon('{server}/beacon'); fetch('{server}/fetch');\
         new WebSocket('{server}/socket'.replace('http', 'ws'));\
         setTimeout(() => location = '{file}', 500);\
         setInterval(() => fetch('{server}/later'), 100);\
         setTimeout(() => document.title = 'local ' + local.naturalWidth, 1500)</script>"
    );
    let mut engine = iced_webview::Servo::default();
    assert!(engine.set_remote_content(false));
    let id = engine.new_view(Size::new(400, 300), Some(PageType::Html(mail.clone())));
    let wait = |engine: &mut iced_webview::Servo, done: &dyn Fn(&iced_webview::Servo) -> bool| {
        while !done(engine) {
            thread::sleep(Duration::from_millis(10));
            engine.update();
            engine.render();
        }
    };
    let shows = |engine: &iced_webview::Servo, title| engine.get_title(id) == title;
    wait(&mut engine, &|engine| shows(engine, "local 0"));
    // The page gets no permission to navigate out of a refresh.
    engine.refresh(id);
    wait(&mut engine, &|engine| !shows(engine, "local 0"));
    wait(&mut engine, &|engine| shows(engine, "local 0"));
    assert_eq!(*requests.lock().unwrap(), [""; 0]);
    assert_eq!(engine.get_url(id), "about:blank");

    // Servo forgets pages more than 20 entries back with the next step, and requests them again.
    let first = PageType::Url(format!("{server}/first"));
    engine.goto(id, first);
    wait(&mut engine, &|engine| {
        engine.get_url(id).ends_with("/first")
    });
    let back = "<title>back</title><script>onload = () => { const n = history.length; let i = 0;\
                const timer = setInterval(() => { if (++i <= 25) location.hash = i;\
                else { clearInterval(timer); history.back();\
                setTimeout(() => history.go(n - history.length), 300); } }, 10) }</script>";
    engine.goto(id, PageType::Html(back.to_string()));
    wait(&mut engine, &|engine| shows(engine, "back"));
    let after = Instant::now() + Duration::from_millis(1500);
    wait(&mut engine, &|_| Instant::now() > after);
    assert_eq!(*requests.lock().unwrap(), ["GET /first"]);

    // A click may navigate. The form keeps its method, although remote content is on by then.
    let form = format!(
        "<title>form</title><form method=post action='{server}/form'><button name=a value=b \
         style='position:fixed;left:0;top:0;width:100%;height:100%'>x</button></form>"
    );
    engine.goto(id, PageType::Html(form));
    wait(&mut engine, &|engine| shows(engine, "form"));
    let after = Instant::now() + Duration::from_millis(300);
    wait(&mut engine, &|_| Instant::now() > after);
    engine.set_remote_content(true);
    click(&mut engine, id);
    wait(&mut engine, &|_| count("POST /form") == 1);
    assert_eq!(requests.lock().unwrap().len(), 2);

    engine.goto(id, PageType::Html(mail));
    wait(&mut engine, &|_| {
        ["/frame", "/image", "/fetch", "/socket", "/refresh"]
            .into_iter()
            .all(|path| count(&format!("GET {path}")) > 0)
    });
    wait(&mut engine, &|engine| {
        engine.get_url(id).ends_with("/refresh")
    });
    assert_eq!(count("POST /beacon"), 0);
}

#[cfg(all(feature = "servo", target_os = "linux"))]
fn click(engine: &mut iced_webview::Servo, id: ViewId) {
    let press = iced::mouse::Event::ButtonPressed(iced::mouse::Button::Left);
    engine.handle_mouse_event(id, iced::Point::new(50.0, 50.0), press);
    release(engine, id);
}

#[cfg(all(feature = "servo", target_os = "linux"))]
fn release(engine: &mut iced_webview::Servo, id: ViewId) {
    let release = iced::mouse::Event::ButtonReleased(iced::mouse::Button::Left);
    engine.handle_mouse_event(id, iced::Point::new(50.0, 50.0), release);
}

/// A click opens at most one link in a new window, a script on its own none. Nothing is requested.
#[cfg(all(feature = "servo", target_os = "linux"))]
fn servo_links() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let server = format!("http://{}", listener.local_addr().unwrap());
    let full = "style='position:fixed;left:0;top:0;width:100%;height:100%'";
    let on_click = |script: &str| format!("<div onclick=\"{script}\" {full}>x</div>");
    let link = |href: &str| format!("<a target=_blank href='{href}' {full}>x</a>");
    let expected = format!("{server}/link");
    let opens = [
        link(&expected),
        format!("<a target=_blank rel=opener href='{expected}' {full}>x</a>"),
        format!(
            "<form target=_blank method=post action='{expected}'><button {full}>x</button></form>"
        ),
        on_click(&format!(
            "for (let i = 0; i < 9; i++) window.open('{expected}')"
        )),
        on_click(&format!(
            "const w = window.open(''); w.document.write(`<link rel=stylesheet href='{server}/css'>\
             <img src='{server}/image'><iframe src='{server}/frame'></iframe><script>\
             fetch('{server}/fetch'); navigator.sendBeacon('{server}/beacon');\
             window.open('{server}/second')<\\/script>`);\
             setTimeout(() => w.location = '{expected}', 300)"
        )),
    ];
    let stays = [
        link("data:text/html,x"),
        link("file:///etc/hostname"),
        link("javascript:document.title"),
        on_click(&format!(
            "setTimeout(() => window.open('{server}/late'), 2500)"
        )),
        // The window opens in time, its link comes too late.
        on_click(&format!(
            "setTimeout(() => w = window.open(''), 1500);\
             setTimeout(() => w.location = '{server}/late', 2500)"
        )),
    ];
    let timer = format!(
        "<script>window.open('{server}/load');\
         setInterval(() => window.open('{server}/timer'), 100)</script>"
    );

    let mut engine = iced_webview::Servo::default();
    assert!(engine.set_remote_content(false));
    let id = engine.new_view(Size::new(400, 300), None);
    let run = |engine: &mut iced_webview::Servo, time| {
        let end = Instant::now() + Duration::from_millis(time);
        let mut links = Vec::new();
        while Instant::now() < end {
            thread::sleep(Duration::from_millis(10));
            engine.update();
            engine.render();
            links.extend(engine.take_anchor_click(id));
        }
        links
    };
    let mut pages = 0;
    let mut show = |engine: &mut iced_webview::Servo, page: &str| {
        pages += 1;
        let title = format!("page {pages}");
        let html = format!("<title>{title}</title>{page}");
        engine.goto(id, PageType::Html(html));
        while engine.get_title(id) != title {
            assert_eq!(run(engine, 10), [""; 0]);
        }
        assert_eq!(run(engine, 300), [""; 0], "{page}");
    };
    for page in &opens {
        show(&mut engine, page);
        click(&mut engine, id);
        let mut links = Vec::new();
        while links.is_empty() {
            links = run(&mut engine, 10);
        }
        links.extend(run(&mut engine, 700));
        assert_eq!(links, [expected.as_str()], "{page}");
    }
    for page in &stays {
        show(&mut engine, page);
        click(&mut engine, id);
        let time = if page.contains("/late") { 3000 } else { 1000 };
        assert_eq!(run(&mut engine, time), [""; 0], "{page}");
    }
    // The same without updates in between.
    show(
        &mut engine,
        &on_click(&format!(
            "const w = window.open(''); setTimeout(() => w.location = '{server}/late', 1000)"
        )),
    );
    click(&mut engine, id);
    assert_eq!(run(&mut engine, 500), [""; 0]);
    thread::sleep(Duration::from_secs(2));
    assert_eq!(run(&mut engine, 500), [""; 0], "late update");

    let navigates = format!("<script>setInterval(() => location = '{server}/go', 100)</script>");
    for page in [&timer, &navigates, &timer] {
        show(&mut engine, page);
        assert_eq!(run(&mut engine, 500), [""; 0], "{page}");
        // The press went to something above the view.
        release(&mut engine, id);
        assert_eq!(run(&mut engine, 500), [""; 0], "release, {page}");
    }
    // The last page is still shown, and is loaded again.
    click(&mut engine, id);
    engine.refresh(id);
    assert_eq!(run(&mut engine, 700), [""; 0], "a click before a refresh");
    let actions = [Engine::refresh, Engine::go_back, Engine::go_forward];
    for (index, leave) in actions.into_iter().enumerate() {
        show(&mut engine, &opens[0]);
        if index == 2 {
            // To the same page, shown for the first action.
            engine.go_back(id);
            assert_eq!(run(&mut engine, 300), [""; 0]);
        }
        click(&mut engine, id);
        for _ in 0..50 {
            thread::sleep(Duration::from_millis(10));
            engine.update();
        }
        leave(&mut engine, id);
        assert_eq!(engine.take_anchor_click(id), None, "a link found before");
    }
    assert_eq!(engine.get_url(id), "about:blank");
    assert!(listener.accept().is_err(), "something was requested");
}

/// Answers with the path as the title. `/hang` never gets an answer, `/slow` one after 900 ms, and
/// `/moved` redirects to `/to/moved` after 300 ms. `/user` needs credentials. A page runs the script
/// in `run`.
///
/// A page navigates to `go` again and again. With `post` it sends a form there after a click, or
/// again and again with `busy`, which is how long its scripts then keep running. With `frames` three
/// frames send forms to the page, which keeps its scripts running as well.
#[cfg(all(feature = "servo", target_os = "linux"))]
struct Site {
    address: String,
    requests: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    /// The `Referer` and `Authorization` headers of all requests.
    headers: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

#[cfg(all(feature = "servo", target_os = "linux"))]
impl Site {
    fn new() -> Self {
        use std::io::{BufRead, BufReader, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let headers = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let logs = (requests.clone(), headers.clone());
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (log, headers) = logs.clone();
                thread::spawn(move || {
                    let mut lines = BufReader::new(&stream).lines().map_while(Result::ok);
                    let line = lines.next().unwrap_or_default();
                    let sent: Vec<_> = lines
                        .take_while(|line| !line.is_empty())
                        .filter(|line| {
                            let line = line.to_lowercase();
                            line.starts_with("referer:") || line.starts_with("authorization:")
                        })
                        .collect();
                    let is_anonymous = sent.is_empty();
                    headers.lock().unwrap().extend(sent);
                    let path = line.split(' ').nth(1).unwrap_or_default().to_string();
                    let prefix = if line.starts_with("POST") {
                        "POST "
                    } else {
                        ""
                    };
                    log.lock().unwrap().push(format!("{prefix}{path}"));
                    if path.starts_with("/hang") {
                        thread::sleep(TIMEOUT);
                    }
                    let delay = match path.as_str() {
                        "/nothing" => 50,
                        path if path.starts_with("/slow") => 900,
                        path if path.starts_with("/moved") => 300,
                        _ => 0,
                    };
                    thread::sleep(Duration::from_millis(delay));
                    let (status, mime) = match path.as_str() {
                        "/nothing" => ("204 No Content", "text/html"),
                        "/download" => ("200 OK", "application/octet-stream"),
                        path if path.starts_with("/moved") => ("302 Found", "text/html"),
                        path if path.starts_with("/user") && is_anonymous => {
                            ("401 Unauthorized", "text/html")
                        }
                        _ => ("200 OK", "text/html"),
                    };
                    let page = "<title>/</title><img src=/image><a href=/slow-link \
                                style='position:fixed;left:0;top:0;width:100%;height:100px'>x</a>\
                                <form method=post><input name=secret value=x></form>\
                                <script>const query = new URLSearchParams(location.search);\
                                const go = query.get('go'); eval(query.get('run'));\
                                if (go) setInterval(() => location = go, 50);\
                                const form = document.forms[0], busy = query.get('busy');\
                                form.setAttribute('action', query.get('post'));\
                                if (busy) setInterval(() => { form.submit(); setTimeout(() => {\
                                const end = Date.now() + +busy; while (Date.now() < end); }, 2) }, 9);\
                                else if (query.has('post')) onclick = event => {\
                                event.preventDefault(); form.submit() };\
                                const wait = time => { const end = Date.now() + time;\
                                while (Date.now() < end); };\
                                if (query.has('frames')) { for (let i = 0; i < 3; i++) {\
                                const frame = document.body.appendChild(document.createElement('iframe'));\
                                frame.src = 'data:text/html,' + encodeURIComponent('<form method=post action=\"'\
                                + location.href + '\"><input name=a value=b></form><script>\
                                setInterval(() => document.forms[0].submit(), 5)<\\/script>') }\
                                setTimeout(() => setInterval(() => { wait(600);\
                                history.replaceState(null, '', location.href); wait(50) }, 9), 500) }\
                                document.title = location.pathname + ' ' + \
                                [innerWidth, devicePixelRatio, document.hasFocus()]</script>";
                    let _ = write!(
                        &stream,
                        "HTTP/1.1 {status}\r\nContent-Type: {mime}\r\nLocation: /to{path}\r\n\
                         WWW-Authenticate: Basic realm=x\r\n\
                         Connection: close\r\n\r\n"
                    );
                    if status == "200 OK" {
                        let _ = (&stream).write_all(page.as_bytes());
                    }
                });
            }
        });
        Self {
            address,
            requests,
            headers,
        }
    }

    fn page(&self, path: &str) -> PageType {
        PageType::Url(format!("{}{path}", self.address))
    }

    /// Waits until a view shows a page, which has to be its only request.
    fn shows(&self, engine: &mut iced_webview::Servo, id: ViewId, path: &str) {
        self.arrives(engine, id, path);
        assert_eq!(self.count(path), 1, "{path}");
    }

    fn arrives(&self, engine: &mut iced_webview::Servo, id: ViewId, path: &str) {
        let end = Instant::now() + Duration::from_secs(20);
        let title = path.split('?').next().unwrap();
        while !engine.get_title(id).starts_with(&format!("{title} ")) {
            assert!(Instant::now() < end, "{path}: {}", engine.get_title(id));
            run(engine, 10);
        }
        assert!(
            engine.get_url(id).ends_with(path),
            "{path}: {}",
            engine.get_url(id)
        );
    }

    fn count(&self, path: &str) -> usize {
        let requests = self.requests.lock().unwrap();
        requests.iter().filter(|request| *request == path).count()
    }
}

#[cfg(all(feature = "servo", target_os = "linux"))]
const SIZE: Size<u32> = Size::new(400, 300);

#[cfg(all(feature = "servo", target_os = "linux"))]
fn run(engine: &mut iced_webview::Servo, time: u64) {
    let end = Instant::now() + Duration::from_millis(time);
    while Instant::now() < end {
        thread::sleep(Duration::from_millis(10));
        engine.update();
        engine.render();
    }
}

/// The last page the app asks for is shown, and every page is requested once.
#[cfg(all(feature = "servo", target_os = "linux"))]
fn servo_goto() {
    let site = Site::new();
    let mut engine = iced_webview::Servo::default();
    for on in [true, false] {
        engine.set_remote_content(on);
        let name = |path: &str| format!("{path}-{on}");

        // The first page never arrives.
        let id = engine.new_view(SIZE, Some(site.page(&name("/hang"))));
        run(&mut engine, 300);
        engine.goto(id, site.page(&name("/after-hang")));
        // There is nowhere to go.
        engine.go_back(id);
        engine.go_forward(id);
        site.shows(&mut engine, id, &name("/after-hang"));
        assert_eq!(site.count(&name("/hang")), 1);

        // It arrives later.
        let id = engine.new_view(SIZE, Some(site.page(&name("/slow"))));
        run(&mut engine, 100);
        engine.goto(id, site.page(&name("/after-slow")));
        site.shows(&mut engine, id, &name("/after-slow"));
        run(&mut engine, 800);
        engine.go_back(id);
        site.shows(&mut engine, id, &name("/slow"));
        engine.go_forward(id);
        site.shows(&mut engine, id, &name("/after-slow"));

        // Before the first page is requested.
        let id = engine.new_view(SIZE, Some(site.page(&name("/first"))));
        engine.goto(id, site.page(&name("/second")));
        site.shows(&mut engine, id, &name("/second"));
        engine.go_back(id);
        site.shows(&mut engine, id, &name("/first"));
        let id = engine.new_view(SIZE, None);
        engine.goto(id, site.page(&name("/after-none")));
        site.shows(&mut engine, id, &name("/after-none"));
        engine.refresh(id);
        run(&mut engine, 500);
        assert_eq!(site.count(&name("/after-none")), 2);

        // One entry in the history.
        let id = engine.new_view(SIZE, Some(site.page(&name("/slow-blank"))));
        run(&mut engine, 100);
        engine.goto(id, PageType::Url(" About:Blank".into()));
        run(&mut engine, 1500);
        assert_eq!(engine.get_url(id), "about:blank");
        engine.go_back(id);
        site.shows(&mut engine, id, &name("/slow-blank"));

        // Without updates for a while, and refreshed before it's requested.
        let id = engine.new_view(SIZE, Some(site.page(&name("/before-refresh"))));
        site.shows(&mut engine, id, &name("/before-refresh"));
        engine.goto(id, site.page(&name("/slow-refresh")));
        run(&mut engine, 100);
        engine.goto(id, site.page(&name("/after-refresh")));
        engine.refresh(id);
        thread::sleep(Duration::from_millis(1000));
        site.shows(&mut engine, id, &name("/after-refresh"));
        run(&mut engine, 500);
        for path in ["/before-refresh", "/after-refresh"] {
            assert_eq!(site.count(&name(path)), 1);
        }

        // Left with the history before it's requested.
        let id = engine.new_view(SIZE, Some(site.page(&name("/one"))));
        site.shows(&mut engine, id, &name("/one"));
        engine.goto(id, site.page(&name("/two")));
        site.shows(&mut engine, id, &name("/two"));
        engine.goto(id, site.page(&name("/hang-back")));
        run(&mut engine, 100);
        engine.goto(id, site.page(&name("/after-back")));
        engine.go_back(id);
        run(&mut engine, 2500);
        site.shows(&mut engine, id, &name("/one"));
        assert_eq!(site.count(&name("/after-back")), 0);

        // A frame that loads the same page isn't the page. Only one, and early: Servo hangs if the
        // page around a frame goes away while the frame loads.
        let wanted = name("/framed");
        let frames = format!(
            "<title>frames</title><body><script>setTimeout(() => {{\
             const frame = document.body.appendChild(document.createElement('iframe'));\
             frame.contentWindow.location = '{}{wanted}' }}, 400)</script>",
            site.address
        );
        let id = engine.new_view(SIZE, Some(PageType::Html(frames)));
        while engine.get_title(id) != "frames" {
            run(&mut engine, 10);
        }
        engine.goto(id, site.page(&name("/slow-framed")));
        run(&mut engine, 100);
        engine.goto(id, site.page(&wanted));
        let end = Instant::now() + Duration::from_secs(10);
        while !engine.get_url(id).ends_with(&wanted) {
            assert!(Instant::now() < end, "a frame took the page's place");
            run(&mut engine, 10);
        }
        assert_eq!(site.count(&wanted), 1);

        // A view that was closed requests nothing anymore.
        let id = engine.new_view(SIZE, Some(site.page(&name("/closed"))));
        thread::sleep(Duration::from_millis(300));
        engine.remove_view(id);
        run(&mut engine, 500);
        assert_eq!(site.count(&name("/closed")), 0);
    }
}

/// A page that Servo dropped is only asked for until it's requested or something else comes up.
#[cfg(all(feature = "servo", target_os = "linux"))]
fn servo_retry() {
    let site = Site::new();
    let mut engine = iced_webview::Servo::default();
    engine.set_remote_content(false);

    // Loads that fail aren't repeated, and keep the history.
    let refused = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", listener.local_addr().unwrap())
    };
    let pages = [&refused, "mailto:a@b.example", "x-unknown:x"].map(|url| url.to_string());
    let pages = pages.map(PageType::Url).into_iter();
    let pages = pages.chain([site.page("/nothing"), site.page("/download")]);
    let views: Vec<_> = pages
        .enumerate()
        .map(|(index, page)| {
            let path = format!("/before-{index}");
            let id = engine.new_view(SIZE, Some(site.page(&path)));
            site.shows(&mut engine, id, &path);
            engine.goto(id, page);
            (id, path)
        })
        .collect();
    run(&mut engine, 3000);
    for (id, path) in views {
        if !engine.get_url(id).ends_with(&path) {
            engine.go_back(id);
        }
        site.shows(&mut engine, id, &path);
    }
    assert_eq!(site.count("/nothing"), 1);
    assert_eq!(site.count("/download"), 1);

    // The app's page is no permission for the page before it.
    let id = engine.new_view(SIZE, Some(site.page("/left")));
    site.shows(&mut engine, id, "/left");
    engine.goto(id, site.page("/right"));
    site.shows(&mut engine, id, "/right");
    engine.goto(id, site.page("/slow-thief?go=/stolen"));
    run(&mut engine, 100);
    engine.goto(id, site.page("/stolen"));
    engine.go_back(id);
    run(&mut engine, 2000);
    assert_eq!(site.count("/stolen"), 0);

    // Turned on during the retry. The page was asked for without remote content.
    let images = site.count("/image");
    engine.set_scale_factor(2.0);
    let id = engine.new_view(SIZE, Some(site.page("/hang-switch")));
    run(&mut engine, 300);
    engine.set_focus(id, false);
    engine.goto(id, site.page("/after-switch"));
    engine.set_remote_content(true);
    site.shows(&mut engine, id, "/after-switch");
    assert_eq!(engine.get_title(id), "/after-switch 400,2,false");
    while engine.get_cursor(id) != iced::mouse::Interaction::Pointer {
        // Servo doesn't report a cursor that was a pointer from the start.
        for y in [290.0, 50.0] {
            let position = iced::Point::new(50.0, y);
            let moved = iced::mouse::Event::CursorMoved { position };
            engine.handle_mouse_event(id, position, moved);
            run(&mut engine, 200);
        }
    }
    assert_eq!(site.count("/image"), images);

    // A link the user follows meanwhile wins. The app's page is tried again after 250 ms, so the
    // click has to come first.
    let followed = (0..5).any(|index| {
        let (before, after) = (format!("/before-click-{index}"), format!("/after-{index}"));
        let id = engine.new_view(SIZE, Some(site.page(&before)));
        site.shows(&mut engine, id, &before);
        run(&mut engine, 300);
        let start = site.requests.lock().unwrap().len();
        engine.goto(id, site.page("/nothing"));
        while site.requests.lock().unwrap().len() == start {
            run(&mut engine, 1);
        }
        engine.goto(id, site.page(&after));
        run(&mut engine, 100);
        click(&mut engine, id);
        run(&mut engine, 2700);
        let requests = site.requests.lock().unwrap()[start..].to_vec();
        let position = |path: &str| requests.iter().position(|request| request == path);
        match (position("/slow-link"), position(&after)) {
            (Some(link), Some(page)) => assert!(page < link, "the link was replaced"),
            (link, _) => return link.is_some(),
        }
        false
    });
    assert!(followed);
}

/// A refresh requests the page, and gives it no permission to send a form.
#[cfg(all(feature = "servo", target_os = "linux"))]
fn servo_refresh() {
    let site = Site::new();
    let mut engine = iced_webview::Servo::default();
    engine.set_remote_content(false);
    let wait = |engine: &mut iced_webview::Servo, path: &str, count| {
        let end = Instant::now() + Duration::from_secs(10);
        while site.count(path) < count {
            let requests = site.requests.lock().unwrap();
            assert!(Instant::now() < end, "{path}: {requests:?}");
            drop(requests);
            run(engine, 10);
        }
    };
    for (index, busy) in [1, 1, 1, 100, 300, 300].into_iter().enumerate() {
        let path = format!("/own-{index}?post=&busy={busy}");
        let id = engine.new_view(SIZE, Some(site.page(&path)));
        wait(&mut engine, &path, 1);
        run(&mut engine, 700);
        // A form is already waiting for its permission.
        thread::sleep(Duration::from_millis(30));
        engine.refresh(id);
        if index % 2 == 0 {
            wait(&mut engine, &path, 2);
            run(&mut engine, 700);
            assert!(engine.get_title(id).starts_with(&format!("/own-{index} ")));
            assert_eq!(site.count(&path), 2);
        } else {
            // Its request may be on the way.
            run(&mut engine, busy);
            let other = format!("/other-{index}");
            engine.goto(id, site.page(&other));
            site.shows(&mut engine, id, &other);
        }
        assert_eq!(site.count(&format!("POST {path}")), 0, "{path}");
        engine.remove_view(id);
    }

    // Forms of several frames that wait for the page, which tells its own URL again meanwhile.
    for (index, refreshes) in [1, 2, 3, 3].into_iter().enumerate() {
        let (start, path) = (format!("/start-{index}"), format!("/framed-{index}?frames"));
        let id = engine.new_view(SIZE, Some(site.page(&start)));
        site.shows(&mut engine, id, &start);
        engine.goto(id, site.page(&path));
        wait(&mut engine, &path, 1);
        run(&mut engine, 1500);
        for _ in 0..refreshes {
            thread::sleep(Duration::from_millis(30));
            engine.refresh(id);
            run(&mut engine, 50);
        }
        if index == 3 {
            engine.goto(id, site.page(&path));
        }
        wait(&mut engine, &path, 2);
        run(&mut engine, 1500);
        assert_eq!(site.count(&format!("POST {path}")), 0, "{path}");
        // The view has kept its history.
        let end = Instant::now() + Duration::from_secs(5);
        while !engine.get_url(id).ends_with(&start) {
            assert!(Instant::now() < end, "{path} started a new history");
            engine.go_back(id);
            run(&mut engine, 300);
        }
        engine.remove_view(id);
    }

    // A page that the user reached with a form is requested without the form.
    let id = engine.new_view(SIZE, Some(site.page("/form?post=/result")));
    while !engine.get_title(id).starts_with("/form ") {
        run(&mut engine, 10);
    }
    run(&mut engine, 300);
    click(&mut engine, id);
    wait(&mut engine, "POST /result", 1);
    while !engine.get_title(id).starts_with("/result ") {
        run(&mut engine, 10);
    }
    engine.refresh(id);
    wait(&mut engine, "/result", 1);
    run(&mut engine, 500);
    assert!(engine.get_title(id).starts_with("/result "));
    assert_eq!(site.count("/result"), 1);
    assert_eq!(site.count("POST /result"), 1);
}

/// A page at a `data:` URL can't use the app's refresh for the http URL that looks the same.
#[cfg(all(feature = "servo", target_os = "linux"))]
fn servo_twin() {
    let proxy = Site::new();
    env::set_var("http_proxy", &proxy.address);
    let mut engine = iced_webview::Servo::default();
    engine.set_remote_content(false);
    // Waits for the refresh with its script busy, so that its own request comes first.
    let mail = "<script>location = 'data:evil.example/x+xml,' + encodeURIComponent(\
                `<html xmlns=\"http://www.w3.org/1999/xhtml\"><head><title>loads</title></head>\
                <body><script>setInterval(function() { document.title = 'twin';\
                location = location.href.replace('data:', 'http://');\
                const end = Date.now() + 100; while (Math.sign(end - Date.now()) === 1); }, 1)<\\/script></body>\
                </html>`)</script>";
    let id = engine.new_view(SIZE, Some(PageType::Html(mail.to_string())));
    while engine.get_title(id) != "twin" {
        run(&mut engine, 10);
    }
    for _ in 0..10 {
        thread::sleep(Duration::from_millis(150));
        engine.refresh(id);
        run(&mut engine, 300);
    }
    assert_eq!(*proxy.requests.lock().unwrap(), [""; 0]);
}

/// Servo forgets pages more than 20 entries away. Going there requests them once, with GET.
#[cfg(all(feature = "servo", target_os = "linux"))]
fn servo_history() {
    let site = Site::new();
    let mut engine = iced_webview::Servo::default();
    for on in [true, false] {
        engine.set_remote_content(on);
        let name = |index: usize| format!("/{index}-{on}");
        let id = engine.new_view(SIZE, Some(site.page(&name(0))));
        site.shows(&mut engine, id, &name(0));
        for index in 1..25 {
            engine.goto(id, site.page(&name(index)));
            site.shows(&mut engine, id, &name(index));
        }
        let total = || (0..25).map(|index| site.count(&name(index))).sum::<usize>();
        for index in (0..24).rev() {
            let before = total();
            engine.go_back(id);
            site.arrives(&mut engine, id, &name(index));
            assert!(total() <= before + 1);
        }
        assert_eq!(site.count(&name(0)), 2, "still in memory");
        for index in 1..25 {
            let before = total();
            engine.go_forward(id);
            site.arrives(&mut engine, id, &name(index));
            assert!(total() <= before + 1);
        }
        assert_eq!(site.count(&name(24)), 2, "still in memory");
        // All the way at once.
        for _ in 0..24 {
            engine.go_back(id);
        }
        site.arrives(&mut engine, id, &name(0));
        run(&mut engine, 300);
        let highest = (0..25).map(|index| site.count(&name(index))).max();
        assert!(highest <= Some(4), "{highest:?}");
        engine.remove_view(id);
    }

    // A page that a form led to.
    let id = engine.new_view(SIZE, Some(site.page("/form?post=/result")));
    site.arrives(&mut engine, id, "/form?post=/result");
    run(&mut engine, 300);
    click(&mut engine, id);
    site.arrives(&mut engine, id, "/result");
    for index in 0..22 {
        engine.goto(id, site.page(&format!("/later-{index}")));
        site.shows(&mut engine, id, &format!("/later-{index}"));
    }
    for index in (0..21).rev() {
        engine.go_back(id);
        site.arrives(&mut engine, id, &format!("/later-{index}"));
    }
    engine.go_back(id);
    run(&mut engine, 700);
    assert!(engine.get_url(id).ends_with("/result"));
    assert_eq!(site.count("/result"), 0);
    engine.refresh(id);
    site.arrives(&mut engine, id, "/result");
    assert_eq!(site.count("/result"), 1);
    assert_eq!(site.count("POST /result"), 1);
}

/// Each time the app asks for a page, it's requested once, and not again while it's on its way.
#[cfg(all(feature = "servo", target_os = "linux"))]
fn servo_once() {
    let site = Site::new();
    let mut engine = iced_webview::Servo::default();
    for on in [true, false] {
        engine.set_remote_content(on);
        let name = |path: &str| format!("{path}-{on}");

        // Asked for again before it arrives.
        for path in [name("/slow-once"), name("/moved-once")] {
            let id = engine.new_view(SIZE, Some(site.page(&name("/start"))));
            site.arrives(&mut engine, id, &name("/start"));
            for _ in 0..4 {
                engine.goto(id, site.page(&path));
                run(&mut engine, 50);
            }
            if !on {
                engine.refresh(id);
            }
            run(&mut engine, 2000);
            assert!(engine.get_url(id).ends_with(&path));
            assert_eq!(site.count(&path), 1, "{path}");
            engine.go_back(id);
            site.arrives(&mut engine, id, &name("/start"));
            engine.remove_view(id);
        }

        // A page without content ends the load, so it can be asked for again.
        let before = site.count("/nothing");
        let start = name("/before-nothing");
        let id = engine.new_view(SIZE, Some(site.page(&start)));
        site.shows(&mut engine, id, &start);
        for _ in 0..2 {
            engine.goto(id, site.page("/nothing"));
            run(&mut engine, 500);
        }
        assert_eq!(site.count("/nothing"), before + 2);
        // A refresh is for the page that is shown.
        engine.set_remote_content(true);
        engine.refresh(id);
        run(&mut engine, 700);
        assert_eq!(site.count("/nothing"), before + 2);
        assert_eq!(site.count(&start), 2);
        engine.set_remote_content(on);

        // One refresh each.
        let path = name("/refreshed");
        let id = engine.new_view(SIZE, Some(site.page(&path)));
        site.shows(&mut engine, id, &path);
        for count in 2..5 {
            engine.refresh(id);
            run(&mut engine, 500);
            assert_eq!(site.count(&path), count);
        }
    }

    // Loaded with the switch off, and turned on while a slow page is on its way.
    let id = engine.new_view(SIZE, Some(site.page("/before-switch")));
    site.shows(&mut engine, id, "/before-switch");
    engine.goto(id, site.page("/slow-switch"));
    run(&mut engine, 200);
    engine.set_remote_content(true);
    engine.refresh(id);
    site.arrives(&mut engine, id, "/slow-switch");
    assert_eq!(site.count("/before-switch"), 1);
}

/// A page can't keep the app from leaving it by claiming to be the page the app asked for.
#[cfg(all(feature = "servo", target_os = "linux"))]
fn servo_claims() {
    let site = Site::new();
    let mut engine = iced_webview::Servo::default();
    for on in [true, false] {
        engine.set_remote_content(on);
        let name = |path: &str| format!("{path}-{on}");
        let wanted = name("/wanted");
        let script = format!(
            "setInterval(()=>{{for(const+path+of['{wanted}','/x'])\
             history.replaceState(null,'',path)}},5)"
        );
        let id = engine.new_view(SIZE, Some(site.page(&format!("/claims?run={script}"))));
        while !engine.get_title(id).starts_with("/claims ") {
            run(&mut engine, 10);
        }
        engine.goto(id, site.page(&name("/hang-claims")));
        run(&mut engine, 100);
        engine.goto(id, site.page(&wanted));
        site.shows(&mut engine, id, &wanted);
    }
}

/// Frames neither cost the view its history nor take the place of the page the app asked for.
#[cfg(all(feature = "servo", target_os = "linux"))]
fn servo_frames() {
    let site = Site::new();
    let mut engine = iced_webview::Servo::default();
    for on in [false, true] {
        engine.set_remote_content(on);
        let name = |path: &str| format!("{path}-{on}");
        let frames = "<title>frames</title><body><script>for (let i = 0; i < 5; i++)\
                      setTimeout(() => {\
                      const frame = document.body.appendChild(document.createElement('iframe'));\
                      setTimeout(() => frame.contentWindow.location = 'data:text/html,' + i, 50) },\
                      200 + 60 * i)</script>";
        let id = engine.new_view(SIZE, Some(PageType::Html(frames.to_string())));
        while engine.get_title(id) != "frames" {
            run(&mut engine, 10);
        }
        engine.goto(id, site.page(&name("/slow-frames")));
        run(&mut engine, 50);
        engine.goto(id, site.page(&name("/after-frames")));
        site.shows(&mut engine, id, &name("/after-frames"));
        engine.go_back(id);
        site.shows(&mut engine, id, &name("/slow-frames"));
    }

    // A frame got the page first, over a redirect that ends while the app waits for it.
    let frame = format!(
        "<title>frame</title><body><script>setTimeout(() => {{\
         const frame = document.body.appendChild(document.createElement('iframe'));\
         frame.contentWindow.location = '{}/moved-frame' }}, 300)</script>",
        site.address
    );
    let id = engine.new_view(SIZE, Some(PageType::Html(frame)));
    while engine.get_title(id) != "frame" {
        run(&mut engine, 10);
    }
    engine.goto(id, site.page("/slow-frame"));
    while site.count("/moved-frame") == 0 {
        run(&mut engine, 1);
    }
    engine.goto(id, site.page("/moved-frame"));
    site.arrives(&mut engine, id, "/to/moved-frame");
    assert_eq!(site.count("/moved-frame"), 2);
}

/// Only the credentials of the app's URL are sent, and no referrer.
#[cfg(all(feature = "servo", target_os = "linux"))]
fn servo_credentials() {
    let site = Site::new();
    let mut engine = iced_webview::Servo::default();
    engine.set_remote_content(false);
    let address = site.address.replace("//", "//me:secret@");
    let script = "document.head.innerHTML='%3Cmeta+name=referrer+content=unsafe-url%3E';\
                  const+other=`http://data:data@${location.host}/user${location.search}`;\
                  setInterval(function(){location=other},5)";
    let id = engine.new_view(SIZE, Some(site.page("/slow-user")));
    run(&mut engine, 100);
    engine.goto(id, PageType::Url(format!("{address}/user?run={script}")));
    for _ in 0..4 {
        run(&mut engine, 1500);
        engine.refresh(id);
    }
    run(&mut engine, 700);
    assert!(engine.get_title(id).starts_with("/user "));
    let headers = site.headers.lock().unwrap().clone();
    assert_eq!(headers.len(), 5, "{headers:?}");
    for header in headers {
        assert!(
            header.to_lowercase().ends_with("basic bwu6c2vjcmv0"),
            "{header}"
        );
    }
}

/// Once remote content is off, the next page or refresh of a view ends the WebSockets of its frames
/// and workers. A view that never loaded remote content keeps its history.
#[cfg(all(feature = "servo", target_os = "linux"))]
fn servo_sockets() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::sync::{Arc, Mutex};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let server = format!("ws://{}", listener.local_addr().unwrap());
    let received = Arc::new(Mutex::new(std::collections::HashMap::<String, usize>::new()));
    let log = received.clone();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let log = log.clone();
            thread::spawn(move || {
                let mut reader = BufReader::new(&stream);
                let mut head = Vec::new();
                while let Some(Ok(line)) = reader.by_ref().lines().next() {
                    if line.is_empty() {
                        break;
                    }
                    head.push(line);
                }
                let path = head[0].split(' ').nth(1).unwrap().to_string();
                let key = head.iter().find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    let is_key = name.eq_ignore_ascii_case("sec-websocket-key");
                    is_key.then(|| value.trim().to_string())
                });
                let _ = write!(
                    &stream,
                    "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\
                     Connection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
                    accept_key(&key.unwrap())
                );
                let mut bytes = [0; 1024];
                while let Ok(len @ 1..) = reader.read(&mut bytes) {
                    *log.lock().unwrap().entry(path.clone()).or_default() += len;
                }
            });
        }
    });
    let count = |path: &str| received.lock().unwrap().get(path).copied().unwrap_or(0);

    let page = |name: &str| {
        let socket = |path: &str| {
            format!(
                "const socket = new WebSocket(`{server}/{name}-{path}`);\
                 socket.onopen = () => setInterval(() => socket.send(1), 20)"
            )
        };
        PageType::Html(format!(
            "<title>{name}</title><iframe srcdoc=\"<script>{}</script>\"></iframe><script>\
             window.SharedWorker && new SharedWorker(URL.createObjectURL(new Blob([{:?}])));\
             new Worker(URL.createObjectURL(new Blob([{:?}])))</script>",
            socket("frame"),
            socket("shared"),
            socket("worker")
        ))
    };
    let mut engine = iced_webview::Servo::default();
    let names = ["refresh", "goto"];
    let views = names.map(|name| engine.new_view(SIZE, Some(page(name))));
    let sent = |name: &str| ["frame", "worker"].map(|path| count(&format!("/{name}-{path}")));
    let sends = |engine: &mut iced_webview::Servo, name: &str| {
        let before = sent(name);
        run(engine, 1000);
        let after = sent(name);
        [after[0] > before[0], after[1] > before[1]]
    };
    for name in names {
        while sent(name).contains(&0) {
            run(&mut engine, 10);
        }
    }
    // They would outlive their page.
    assert_eq!(count("/refresh-shared"), 0);
    engine.set_remote_content(false);
    run(&mut engine, 200);
    assert_eq!(sends(&mut engine, "refresh"), [true; 2]);
    engine.refresh(views[0]);
    run(&mut engine, 500);
    assert_eq!(sends(&mut engine, "refresh"), [false; 2]);
    assert_eq!(engine.get_title(views[0]), "refresh");
    // The other view hasn't loaded anything yet.
    assert_eq!(sends(&mut engine, "goto"), [true; 2]);
    engine.goto(views[1], PageType::Html("<title>next</title>".to_string()));
    run(&mut engine, 500);
    assert_eq!(sends(&mut engine, "goto"), [false; 2]);
    assert_eq!(engine.get_title(views[1]), "next");

    let site = Site::new();
    let id = engine.new_view(SIZE, Some(site.page("/opened-off")));
    site.shows(&mut engine, id, "/opened-off");
    engine.set_remote_content(true);
    engine.set_remote_content(false);
    engine.goto(id, site.page("/still-off"));
    site.shows(&mut engine, id, "/still-off");
    engine.go_back(id);
    site.shows(&mut engine, id, "/opened-off");
}

/// The answer to a `Sec-WebSocket-Key`: SHA-1 in Base64.
#[cfg(all(feature = "servo", target_os = "linux"))]
fn accept_key(key: &str) -> String {
    let mut data = format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").into_bytes();
    let bits = 8 * data.len() as u64;
    data.push(0x80);
    data.resize(data.len().next_multiple_of(64), 0);
    if bits % 512 >= 448 {
        data.resize(data.len() + 64, 0);
    }
    let end = data.len() - 8;
    data[end..].copy_from_slice(&bits.to_be_bytes());

    let mut hash: [u32; 5] = [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476, 0xc3d2e1f0];
    for block in data.chunks(64) {
        let mut words: Vec<_> = block
            .chunks(4)
            .map(|word| u32::from_be_bytes(word.try_into().unwrap()))
            .collect();
        for i in 16..80 {
            let word = words[i - 3] ^ words[i - 8] ^ words[i - 14] ^ words[i - 16];
            words.push(word.rotate_left(1));
        }
        let [mut a, mut b, mut c, mut d, mut e] = hash;
        for (i, word) in words.into_iter().enumerate() {
            let (f, k) = match i / 20 {
                0 => (b & c | !b & d, 0x5a827999),
                1 => (b ^ c ^ d, 0x6ed9eba1),
                2 => (b & c | b & d | c & d, 0x8f1bbcdc),
                _ => (b ^ c ^ d, 0xca62c1d6_u32),
            };
            let next = [a.rotate_left(5), f, e, k, word];
            let next = next.into_iter().fold(0, u32::wrapping_add);
            (a, b, c, d, e) = (next, a, b.rotate_left(30), c, d);
        }
        for (hash, value) in hash.iter_mut().zip([a, b, c, d, e]) {
            *hash = hash.wrapping_add(value);
        }
    }

    let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let bytes: Vec<_> = hash.iter().flat_map(|word| word.to_be_bytes()).collect();
    let mut key: String = bytes
        .chunks(3)
        .flat_map(|chunk| {
            let bits = (0..3).fold(0, |bits, i| {
                bits << 8 | *chunk.get(i).unwrap_or(&0) as usize
            });
            [18, 12, 6, 0].map(|shift| char::from(alphabet[bits >> shift & 63]))
        })
        .collect();
    // 20 bytes leave one character of padding.
    key.replace_range(27.., "=");
    key
}

#[cfg(all(feature = "servo", target_os = "linux"))]
fn servo_twice() {
    use iced_webview::Servo;

    let first = Servo::try_new().unwrap();
    assert!(Servo::try_new().is_err());
    let webview = iced_webview::advanced::WebView::<Servo, ()>::with_engine(first);
    assert_eq!(webview.subscription().units(), 2);
    drop(webview);
    assert!(Servo::try_new().is_err());
}

/// The page learns about the focus, which gives it no permission to navigate.
#[cfg(all(feature = "servo", target_os = "linux"))]
fn servo_focus() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let server = format!("http://{}", listener.local_addr().unwrap());
    let page = format!(
        "<input id=field style='position:fixed;left:0;top:0;width:100%;height:100%'><script>\
         let log = '';\
         const show = event => {{ log += event;\
         document.title = log + ' ' + document.hasFocus() + ' ' + field.value }};\
         onfocus = () => {{ show('+'); location = '{server}/' }};\
         onblur = () => {{ show('-'); location = '{server}/' }};\
         field.oninput = () => show(''); onload = () => setTimeout(show, 100, '')</script>"
    );
    let mut engine = iced_webview::Servo::default();
    assert!(engine.set_remote_content(false));
    let id = engine.new_view(Size::new(400, 300), Some(PageType::Html(page.clone())));
    engine.set_focus(id, false);
    let wait = |engine: &mut iced_webview::Servo, title: &str| {
        while engine.get_title(id) != title {
            thread::sleep(Duration::from_millis(10));
            engine.update();
            engine.render();
        }
    };
    let settle = |engine: &mut iced_webview::Servo| {
        for _ in 0..50 {
            thread::sleep(Duration::from_millis(10));
            engine.update();
        }
    };
    wait(&mut engine, "false");
    engine.set_focus(id, true);
    wait(&mut engine, "+ true");
    engine.set_focus(id, false);
    wait(&mut engine, "+- false");
    settle(&mut engine);
    assert!(listener.accept().is_err(), "the page navigated");

    // The view gets a new `WebView`, which keeps the focus.
    engine.set_remote_content(true);
    for focused in [false, true] {
        engine.set_remote_content(false);
        engine.goto(id, PageType::Html("<title>next</title>".to_string()));
        wait(&mut engine, "next");
        engine.set_focus(id, focused);
        engine.set_remote_content(true);
        engine.goto(id, PageType::Html(page.clone()));
        wait(&mut engine, if focused { "true" } else { "false" });
    }
}

/// The deepest page Blitz shows, with `html` and `body`.
#[cfg(feature = "blitz")]
const BLITZ_DEPTH: usize = 256;

/// Renders a page that gets the URL of a pipe, which is empty afterwards if anything read it.
#[cfg(all(feature = "blitz", target_os = "linux"))]
fn assert_unread(html: fn(&str) -> String) {
    use std::io::{Read, Write};
    use std::os::fd::AsRawFd;

    let (mut reader, mut writer) = std::io::pipe().unwrap();
    writer.write_all(b"content").unwrap();
    drop(writer);

    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _guard = runtime.enter();
    let file = format!("file:///proc/self/fd/{}", reader.as_raw_fd());
    let (mut engine, _) = render::<iced_webview::Blitz>(&html(&file), 1.0);
    for _ in 0..20 {
        thread::sleep(Duration::from_millis(50));
        engine.update();
        engine.render();
    }
    let mut left = String::new();
    reader.read_to_string(&mut left).unwrap();
    assert_eq!(left, "content", "the page read a local file");
}

#[cfg(feature = "blitz")]
fn data_url(mime: &str, bytes: &[u8]) -> String {
    let mut url = format!("data:{mime},");
    for &byte in bytes {
        if byte.is_ascii_alphanumeric() {
            url.push(char::from(byte));
        } else {
            url.push_str(&format!("%{byte:02x}"));
        }
    }
    url
}

/// `len` zeros in zlib format, 13 bits for every 258 of them.
#[cfg(feature = "blitz")]
fn compressed_zeros(len: u32) -> Vec<u8> {
    let (mut bytes, mut current, mut used) = (vec![0x78, 0x01], 0u8, 0);
    let mut push = |bits: &str| {
        for bit in bits.bytes() {
            current |= (bit - b'0') << used;
            used += 1;
            if used == 8 {
                bytes.push(current);
                (current, used) = (0, 0);
            }
        }
    };
    // The last block, with the fixed codes, starts with one zero.
    push("11000110000");
    for _ in 0..(len - 1) / 258 {
        push("1100010100000");
    }
    for _ in 0..(len - 1) % 258 {
        push("00110000");
    }
    // The end, filled up to a byte.
    push("00000000000000");
    bytes.extend(((len % 65521) << 16 | 1).to_be_bytes());
    bytes
}

#[cfg(feature = "blitz")]
fn crc32(bytes: &[u8]) -> u32 {
    !bytes.iter().fold(!0, |crc, byte| {
        (0..8).fold(crc ^ u32::from(*byte), |crc, _| {
            (crc >> 1) ^ (0xedb8_8320 & (crc & 1).wrapping_neg())
        })
    })
}

/// Updates a page until its requests have ended.
#[cfg(feature = "blitz")]
fn settles(html: &str) {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _guard = runtime.enter();
    let (mut engine, id) = render::<iced_webview::Blitz>(html, 1.0);
    while runtime.metrics().num_alive_tasks() > 0 {
        thread::sleep(Duration::from_millis(5));
    }
    engine.update();
    engine.render();
    assert_eq!(engine.get_title(id), "");
}

/// Blitz has no content height, so this looks for the text that every case ends with.
#[cfg(feature = "blitz")]
fn assert_paints(html: &str) {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _guard = runtime.enter();
    let (engine, id) = render::<iced_webview::Blitz>(html, 1.0);
    let handle = engine.gpu_frame(id).unwrap();
    let frame = handle.lock().unwrap();
    assert!(
        !frame
            .as_ref()
            .unwrap()
            .scene
            .encoding()
            .resources
            .glyphs
            .is_empty(),
        "no text painted"
    );
}

/// Paints, resizes, selects and drops a page whose text is on the first line.
#[cfg(feature = "blitz")]
fn assert_usable(html: &str) {
    use iced::mouse::{Button, Event};
    use iced::Point;

    assert_paints(html);
    let (mut engine, id) = render::<iced_webview::Blitz>(html, 1.0);
    assert_eq!(engine.get_title(id), "");
    engine.resize(Size::new(800, 600));
    engine.render();
    let moved = Event::CursorMoved {
        position: Point::ORIGIN,
    };
    engine.handle_mouse_event(id, Point::new(0.0, 10.0), moved);
    engine.handle_mouse_event(
        id,
        Point::new(0.0, 10.0),
        Event::ButtonPressed(Button::Left),
    );
    engine.handle_mouse_event(id, Point::new(30.0, 10.0), moved);
    engine.render();
    let selected = engine.get_selected_text(id);
    assert!(
        selected.is_some_and(|text| "deep text".starts_with(&text)),
        "{html}"
    );
}

#[cfg(feature = "blitz")]
fn assert_too_deep(html: &str) {
    let (engine, id) = render::<iced_webview::Blitz>(html, 1.0);
    assert_eq!(engine.get_title(id), "Failed to load");
}

#[cfg(feature = "litehtml")]
fn litehtml(html: &str, scale: f32) -> f32 {
    content_height::<iced_webview::Litehtml>(html, scale)
}

fn content_height<E: Engine + Default>(html: &str, scale: f32) -> f32 {
    let (engine, id) = render::<E>(html, scale);
    engine.get_content_height(id)
}

fn render<E: Engine + Default>(html: &str, scale: f32) -> (E, ViewId) {
    let mut engine = E::default();
    engine.set_scale_factor(scale);
    let id = engine.new_view(Size::new(1920, 1080), Some(PageType::Html(html.into())));
    engine.update();
    engine.render();
    (engine, id)
}

/// Loads 500 KB of `<p>` with these selectors, each followed by a comma, and moves the mouse.
#[cfg(feature = "litehtml")]
fn assert_hovers(selectors: &str) {
    let rule = format!("<style>{selectors}p:hover{{color:red}}</style>");
    let html = rule + &"<p>".repeat(166_000) + "x";
    let (mut engine, id) = render::<iced_webview::Litehtml>(&html, 1.0);
    assert_height(engine.get_content_height(id), 10.0, 32_768.0);
    for y in [25.0, 500.0, 25.0] {
        move_mouse(&mut engine, id, y);
    }
}

#[cfg(feature = "litehtml")]
fn move_mouse(engine: &mut iced_webview::Litehtml, id: ViewId, y: f32) {
    let position = iced::Point::new(9.0, y);
    let moved = iced::mouse::Event::CursorMoved { position };
    engine.handle_mouse_event(id, position, moved);
}

/// Turns the wheel all over a page with 8 images, one of which arrives now and then.
#[cfg(feature = "litehtml")]
fn assert_wheels(html: &str) {
    use iced::mouse::{Event, ScrollDelta};
    // 1x1 pixel.
    let gif =
        b"GIF89a\x01\0\x01\0\x80\0\0\0\0\0\xff\xff\xff\x2c\0\0\0\0\x01\0\x01\0\0\x02\x02D\x01\0;";
    let images: String = (0..8).map(|i| format!("<img src='{i}'>")).collect();
    let (mut engine, id) = render::<iced_webview::Litehtml>(&(images + html), 2.0);
    let images = engine.take_pending_images();
    let mut painted = false;
    for step in 0..48u8 {
        let (x, y) = (f32::from(step % 5) * 90.0 + 9.0, f32::from(step) * 11.0);
        move_mouse(&mut engine, id, y);
        let delta = match step % 6 {
            0 => ScrollDelta::Lines {
                x: f32::NAN,
                y: f32::INFINITY,
            },
            1 => ScrollDelta::Pixels { x: -50.0, y: 0.0 },
            2 => ScrollDelta::Pixels { x: 9.0, y: 30.0 },
            _ => ScrollDelta::Lines { x: 0.0, y: -1.0 },
        };
        engine.handle_mouse_event(id, iced::Point::new(x, y), Event::WheelScrolled { delta });
        if let Some((_, src, ..)) = images.get(usize::from(step) / 6).filter(|_| step % 6 == 5) {
            engine.load_image_from_bytes(id, src, gif, false);
            engine.flush_staged_images(id, Size::new(1920, 1080));
        }
        assert!(engine.get_scroll_y(id).is_finite());
        let rows = engine.get_patch(id).iter().map(|(_, rows)| {
            assert!(rows.image_width() * rows.image_height() * 4 < 2 << 20);
            rows.image_height()
        });
        let rows = rows.sum::<u32>();
        assert!(rows <= 2 * 1082, "{rows} rows");
        painted |= rows > 0;
    }
    assert!(painted);
    assert_peak(1000);
}

fn assert_height(height: f32, min: f32, max: f32) {
    assert!(
        (min..=max).contains(&height),
        "height {height}, expected {min} to {max}"
    );
}

/// Without file mappings, because litehtml maps every installed font. Only checked on Linux.
fn assert_peak(max_mb: u64) {
    let now = anon_kb();
    let peak = PEAK_KB.load(Ordering::Relaxed).max(now) / 1024;
    assert!(
        peak <= max_mb,
        "peak {peak} MB, expected at most {max_mb} MB"
    );
}

fn anon_kb() -> u64 {
    let status = fs::read_to_string("/proc/self/status").unwrap_or_default();
    let anon = status.lines().find_map(|l| l.strip_prefix("RssAnon:"));
    anon.and_then(|v| v.trim().strip_suffix(" kB")?.parse().ok())
        .unwrap_or(0)
}

/// Samples memory until the case ends or the time is up.
fn watch() {
    let start = Instant::now();
    while start.elapsed() < TIMEOUT {
        PEAK_KB.fetch_max(anon_kb(), Ordering::Relaxed);
        thread::sleep(Duration::from_millis(1));
    }
    eprintln!("timeout after {TIMEOUT:?}");
    process::exit(124);
}

fn main() -> ExitCode {
    if let Ok(name) = env::var("HOSTILE_CASE") {
        let case = CASES.iter().find(|c| c.name == name).expect("unknown case");
        thread::spawn(watch);
        // A spawned thread has a 2 MiB stack, the smallest an app is likely to use.
        return match thread::spawn(case.run).join() {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => ExitCode::from(101),
        };
    }

    let filter = env::args().nth(1).filter(|a| !a.starts_with('-'));
    let cases: Vec<&Case> = CASES
        .iter()
        .filter(|c| filter.as_ref().is_none_or(|f| c.name.contains(f.as_str())))
        .collect();
    let next = AtomicUsize::new(0);
    let failed = AtomicUsize::new(0);
    thread::scope(|s| {
        for _ in 0..PARALLEL {
            s.spawn(|| {
                while let Some(case) = cases.get(next.fetch_add(1, Ordering::Relaxed)) {
                    if !case.fixed {
                        println!("hostile {} ... skipped, not fixed", case.name);
                        continue;
                    }
                    match run_child(case.name) {
                        Ok(()) => println!("hostile {} ... ok", case.name),
                        Err(reason) => {
                            failed.fetch_add(1, Ordering::Relaxed);
                            println!("hostile {} ... FAILED: {reason}", case.name);
                        }
                    }
                }
            });
        }
    });
    ExitCode::from(u8::from(failed.into_inner() > 0))
}

fn run_child(name: &str) -> Result<(), String> {
    // SpiderMonkey reserves far more address space than it uses.
    let memory = if name.starts_with("servo") {
        "unlimited"
    } else {
        "4000000"
    };
    let output = Command::new("sh")
        .arg("-c")
        .arg(format!("ulimit -v {memory}; ulimit -c 0; exec \"$0\""))
        .arg(env::current_exe().unwrap())
        .env("HOSTILE_CASE", name)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    Err(format!("{}\n{stderr}", output.status))
}
