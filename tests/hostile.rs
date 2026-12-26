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
];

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
    let output = Command::new("sh")
        .arg("-c")
        .arg("ulimit -v 4000000; ulimit -c 0; exec \"$0\"")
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
