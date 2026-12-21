use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use gpui::TextSystem;
use verve_browser::cookies::BrowserCookies;
use verve_browser::page_guest::{TabInit, TabSession};
use verve_webview::GpuiMeasurer;

/// Minimal valid TrueType font covering ASCII `0x20..=0x7E` with fixed glyph advance `advance`
/// (in 1000-unit ems) so DirectWrite, CoreText, and CosmicText all load and shape it identically.
#[allow(clippy::too_many_lines)]
fn minimal_ttf(family: &str, advance: u16) -> Vec<u8> {
    let num_glyphs: u16 = 96;
    let mut head = vec![0u8; 54];
    head[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    head[12..16].copy_from_slice(&0x5F0F_3CF5u32.to_be_bytes());
    head[18..20].copy_from_slice(&1000u16.to_be_bytes());
    head[40..42].copy_from_slice(&(advance as i16).to_be_bytes());
    head[42..44].copy_from_slice(&700i16.to_be_bytes());
    head[46..48].copy_from_slice(&8u16.to_be_bytes());
    head[48..50].copy_from_slice(&2i16.to_be_bytes());

    let mut hhea = vec![0u8; 36];
    hhea[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    hhea[4..6].copy_from_slice(&800i16.to_be_bytes());
    hhea[6..8].copy_from_slice(&(-200i16).to_be_bytes());
    hhea[10..12].copy_from_slice(&advance.to_be_bytes());
    hhea[18..20].copy_from_slice(&(advance as i16).to_be_bytes());
    hhea[20..22].copy_from_slice(&1i16.to_be_bytes());
    hhea[34..36].copy_from_slice(&1u16.to_be_bytes());

    let mut maxp = vec![0u8; 32];
    maxp[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    maxp[4..6].copy_from_slice(&num_glyphs.to_be_bytes());
    maxp[6..8].copy_from_slice(&4u16.to_be_bytes());
    maxp[8..10].copy_from_slice(&1u16.to_be_bytes());

    let mut os2 = vec![0u8; 78];
    os2[0..2].copy_from_slice(&1u16.to_be_bytes());
    os2[2..4].copy_from_slice(&(advance as i16).to_be_bytes());
    os2[4..6].copy_from_slice(&400u16.to_be_bytes());
    os2[6..8].copy_from_slice(&5u16.to_be_bytes());
    os2[62..64].copy_from_slice(&0x0040u16.to_be_bytes());
    os2[64..66].copy_from_slice(&0x0020u16.to_be_bytes());
    os2[66..68].copy_from_slice(&0x007Eu16.to_be_bytes());
    os2[68..70].copy_from_slice(&800i16.to_be_bytes());
    os2[70..72].copy_from_slice(&(-200i16).to_be_bytes());
    os2[74..76].copy_from_slice(&800u16.to_be_bytes());
    os2[76..78].copy_from_slice(&200u16.to_be_bytes());

    let mut hmtx = Vec::with_capacity(4 + (num_glyphs as usize - 1) * 2);
    hmtx.extend_from_slice(&advance.to_be_bytes());
    hmtx.extend_from_slice(&0i16.to_be_bytes());
    for _ in 1..num_glyphs {
        hmtx.extend_from_slice(&0i16.to_be_bytes());
    }

    let mut glyf = Vec::new();
    glyf.extend_from_slice(&1i16.to_be_bytes());
    glyf.extend_from_slice(&0i16.to_be_bytes());
    glyf.extend_from_slice(&0i16.to_be_bytes());
    glyf.extend_from_slice(&(advance as i16).to_be_bytes());
    glyf.extend_from_slice(&700i16.to_be_bytes());
    glyf.extend_from_slice(&3u16.to_be_bytes());
    glyf.extend_from_slice(&0u16.to_be_bytes());
    glyf.extend_from_slice(&[0x01, 0x01, 0x01, 0x01]);
    for dx in [0i16, advance as i16, 0i16, -(advance as i16)] {
        glyf.extend_from_slice(&dx.to_be_bytes());
    }
    for dy in [0i16, 0i16, 700i16, 0i16] {
        glyf.extend_from_slice(&dy.to_be_bytes());
    }
    while glyf.len() % 4 != 0 {
        glyf.push(0);
    }

    let mut loca = Vec::with_capacity((num_glyphs as usize + 1) * 2);
    let glyph_end_half = (glyf.len() / 2) as u16;
    loca.extend_from_slice(&0u16.to_be_bytes());
    for _ in 0..num_glyphs {
        loca.extend_from_slice(&glyph_end_half.to_be_bytes());
    }

    let mut sub = Vec::new();
    sub.extend_from_slice(&4u16.to_be_bytes());
    sub.extend_from_slice(&32u16.to_be_bytes());
    sub.extend_from_slice(&0u16.to_be_bytes());
    sub.extend_from_slice(&4u16.to_be_bytes());
    sub.extend_from_slice(&4u16.to_be_bytes());
    sub.extend_from_slice(&1u16.to_be_bytes());
    sub.extend_from_slice(&0u16.to_be_bytes());
    sub.extend_from_slice(&0x007Eu16.to_be_bytes());
    sub.extend_from_slice(&0xFFFFu16.to_be_bytes());
    sub.extend_from_slice(&0u16.to_be_bytes());
    sub.extend_from_slice(&0x0020u16.to_be_bytes());
    sub.extend_from_slice(&0xFFFFu16.to_be_bytes());
    sub.extend_from_slice(&(-31i16).to_be_bytes());
    sub.extend_from_slice(&1i16.to_be_bytes());
    sub.extend_from_slice(&0u16.to_be_bytes());
    sub.extend_from_slice(&0u16.to_be_bytes());
    let mut cmap = Vec::new();
    cmap.extend_from_slice(&0u16.to_be_bytes());
    cmap.extend_from_slice(&1u16.to_be_bytes());
    cmap.extend_from_slice(&3u16.to_be_bytes());
    cmap.extend_from_slice(&1u16.to_be_bytes());
    cmap.extend_from_slice(&12u32.to_be_bytes());
    cmap.extend_from_slice(&sub);

    let ps_name: String = family
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    let records = [
        (1u16, family),
        (2, "Regular"),
        (4, family),
        (6, ps_name.as_str()),
        (16, family),
    ];
    let mut name_entries = Vec::new();
    let mut name_strings = Vec::new();
    for (id, text) in records {
        let mac = text.as_bytes();
        for v in [1u16, 0, 0, id, mac.len() as u16, name_strings.len() as u16] {
            name_entries.extend_from_slice(&v.to_be_bytes());
        }
        name_strings.extend_from_slice(mac);
        let win: Vec<u8> = text.encode_utf16().flat_map(u16::to_be_bytes).collect();
        for v in [
            3u16,
            1,
            0x0409,
            id,
            win.len() as u16,
            name_strings.len() as u16,
        ] {
            name_entries.extend_from_slice(&v.to_be_bytes());
        }
        name_strings.extend_from_slice(&win);
    }
    let mut name = Vec::new();
    let count = (records.len() * 2) as u16;
    name.extend_from_slice(&0u16.to_be_bytes());
    name.extend_from_slice(&count.to_be_bytes());
    name.extend_from_slice(&(6 + name_entries.len() as u16).to_be_bytes());
    name.extend_from_slice(&name_entries);
    name.extend_from_slice(&name_strings);

    let mut post = vec![0u8; 32];
    post[0..4].copy_from_slice(&0x0003_0000u32.to_be_bytes());

    verve_dom::woff::write_sfnt(
        0x0001_0000,
        vec![
            (*b"OS/2", os2),
            (*b"cmap", cmap),
            (*b"glyf", glyf),
            (*b"head", head),
            (*b"hhea", hhea),
            (*b"hmtx", hmtx),
            (*b"loca", loca),
            (*b"maxp", maxp),
            (*b"name", name),
            (*b"post", post),
        ],
    )
    .expect("valid sfnt")
}

fn spawn_font_server(
    font_bytes: Vec<u8>,
) -> (String, Arc<AtomicBool>, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    listener.set_nonblocking(true).expect("nonblocking");
    let addr = listener.local_addr().expect("addr");
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    let handle = std::thread::spawn(move || {
        while !flag.load(Ordering::Relaxed) {
            let Ok((mut stream, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            };
            let _ = stream.set_nonblocking(false);
            let mut buf = [0u8; 2048];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let path = req
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .unwrap_or("/");
            if path == "/wide.ttf" {
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: font/ttf\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    font_bytes.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&font_bytes);
                continue;
            }
            let body = match path {
                "/page-a" => {
                    "<!doctype html><head><title>Font A</title><style>\
                     @font-face { font-family: 'RemoteWide'; src: url('/wide.ttf') format('truetype'); }\
                     #probe { display: inline-block; font-family: 'RemoteWide', sans-serif; font-size: 20px; }\
                     </style></head><body><span id='probe'>mmmm</span></body>"
                }
                "/page-b" => {
                    "<!doctype html><head><title>Font B</title><style>\
                     @font-face { font-family: 'RemoteWide'; src: url('/wide.ttf') format('truetype'); }\
                     #probe { display: inline-block; font-family: 'RemoteWide', sans-serif; font-size: 20px; }\
                     </style></head><body><span id='probe'>mmmm</span></body>"
                }
                "/isolated" => {
                    "<!doctype html><head><title>Isolated</title><style>\
                     #probe { display: inline-block; font-family: 'RemoteWide', sans-serif; font-size: 20px; }\
                     </style></head><body><span id='probe'>mmmm</span></body>"
                }
                _ => "<!doctype html><head><title>Plain</title></head><body>Plain page</body>",
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });
    (format!("http://127.0.0.1:{}", addr.port()), stop, handle)
}

fn added_fonts(measurer: &GpuiMeasurer) -> u64 {
    measurer
        .memory()
        .into_iter()
        .find_map(|(k, v)| (k == "added_fonts").then_some(v))
        .unwrap_or(0)
}

fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool, msg: &str) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    panic!("timed out: {msg}");
}

fn probe_width(tab: &TabSession) -> f64 {
    let raw = tab
        .eval_blocking(
            "document.getElementById('probe').getBoundingClientRect().width".into(),
            Duration::from_secs(3),
        )
        .expect("eval width");
    raw.trim().parse::<f64>().expect("numeric width")
}

#[test]
#[allow(clippy::too_many_lines)]
fn remote_web_fonts_load_isolate_across_tabs_and_unload_on_close_or_navigation() {
    let font_bytes = minimal_ttf("VerveRemoteWide", 1800);
    let (base, stop, srv) = spawn_font_server(font_bytes);
    let system = Arc::new(TextSystem::new(gpui_platform::current_text_system()));
    let measurer = Arc::new(GpuiMeasurer::new(system));
    let shared_measurer: Arc<dyn verve_layout::TextMeasurer> = measurer.clone();
    assert_eq!(added_fonts(&measurer), 0);

    let mut tab_a = TabSession::new(TabInit {
        id: 901,
        url: format!("{base}/page-a"),
        viewport: (800., 600., 1.),
        dark: false,
        visible: true,
        measurer: Arc::clone(&shared_measurer),
        cookies: BrowserCookies::new(),
        remote_fonts: true,
        wake: Arc::new(|| {}),
    });
    wait_until(
        Duration::from_secs(8),
        || {
            let _ = tab_a.poll();
            !tab_a.is_loading() && tab_a.title() == "Font A" && added_fonts(&measurer) == 1
        },
        "waiting for tab_a to load remote @font-face",
    );

    // 4 glyphs * 1800 / 1000 * 20px = 144px; wait for relayout after font registration.
    wait_until(
        Duration::from_secs(5),
        || {
            let _ = tab_a.poll();
            (probe_width(&tab_a) - 144.0).abs() < 4.0
        },
        "waiting for RemoteWide metrics to take effect in tab_a",
    );

    // Second tab loads the same remote font: refcount increments to 2 without duplicating.
    let mut tab_b = TabSession::new(TabInit {
        id: 902,
        url: format!("{base}/page-b"),
        viewport: (800., 600., 1.),
        dark: false,
        visible: true,
        measurer: Arc::clone(&shared_measurer),
        cookies: BrowserCookies::new(),
        remote_fonts: true,
        wake: Arc::new(|| {}),
    });
    wait_until(
        Duration::from_secs(8),
        || {
            let _ = tab_b.poll();
            !tab_b.is_loading()
                && tab_b.title() == "Font B"
                && (probe_width(&tab_b) - 144.0).abs() < 4.0
        },
        "waiting for tab_b to share RemoteWide",
    );
    assert_eq!(added_fonts(&measurer), 1);

    // Third tab does not declare RemoteWide: cross-page isolation prevents it from seeing tab A/B's face.
    let mut tab_iso = TabSession::new(TabInit {
        id: 903,
        url: format!("{base}/isolated"),
        viewport: (800., 600., 1.),
        dark: false,
        visible: true,
        measurer: Arc::clone(&shared_measurer),
        cookies: BrowserCookies::new(),
        remote_fonts: true,
        wake: Arc::new(|| {}),
    });
    wait_until(
        Duration::from_secs(8),
        || {
            let _ = tab_iso.poll();
            !tab_iso.is_loading() && tab_iso.title() == "Isolated"
        },
        "waiting for isolated tab",
    );
    let iso_width = probe_width(&tab_iso);
    assert!(
        (iso_width - 144.0).abs() > 20.0,
        "isolated page must not see RemoteWide (got width {iso_width})"
    );

    // Closing tab_a drops refcount 2 -> 1; tab_b must keep RemoteWide loaded.
    drop(tab_a);
    std::thread::sleep(Duration::from_millis(150));
    let _ = tab_b.poll();
    assert_eq!(added_fonts(&measurer), 1);
    assert!((probe_width(&tab_b) - 144.0).abs() < 4.0);

    // Navigating tab_b away retires its old page isolate and unloads the font cleanly (refcount 1 -> 0).
    tab_b.navigate(format!("{base}/plain"), false);
    wait_until(
        Duration::from_secs(8),
        || {
            let _ = tab_b.poll();
            !tab_b.is_loading() && tab_b.title() == "Plain" && added_fonts(&measurer) == 0
        },
        "waiting for RemoteWide to unload after navigating tab_b away",
    );

    drop(tab_b);
    drop(tab_iso);
    stop.store(true, Ordering::Relaxed);
    let _ = srv.join();
}
