//! The `lists` fixture (`tests/electron/apps/lists`) drawn by the `electron` binary, against the
//! picture Chromium made of it (`expected-chromium.png`, written by Electron 39.8.10 on Windows
//! with `capturePage()` at a device scale factor of 1). It opens a real window, so it is
//! `#[ignore]`d; run it with `--ignored`.
//!
//! The picture `--screenshot` writes is the display list drawn by the software painter, and the
//! software painter has no fonts: **no text is drawn in it at all** (see `forms.rs` and
//! `screenshot.rs`). So only what the layout draws as shapes can be compared here, and two things
//! are:
//!
//! - Each drawn bullet on its own (disc, circle, square, the nested `ul`, the inside bullet, the
//!   red `::marker` color): the box of its ink must be Chromium's within a pixel.
//! - The whole picture, within a share of pixels, with the right-to-left lists left out
//!   (Chromium's `ul` has its indent as `padding-inline-start`, which the engine's user agent
//!   sheet writes as `padding-left`: those lists' boxes are on the other side; logical properties
//!   are P39). Measured: 5.20%, nearly all of it the text Chromium drew and the painter does not
//!   (the plan build, without markers, measured 5.25%). So this share cannot tell P37 from what
//!   went before it: it only guards against a page that draws nothing or draws garbage.
//!
//! Not here, and why:
//!
//! - **Text markers** (numbers, letters, strings, `content`): they have no ink in this picture.
//!   Their geometry is `verve-layout/tests/markers.rs`'s job, and the real window (GPU, with
//!   DirectWrite text) was compared with Chromium's picture by hand: see the status of
//!   `docs/electron/packages/P37-list-markers.md`.
//! - **The `.list-bullet` cells** of the Obsidian section: the floated `.list-bullet`'s `::after`
//!   is an inline-block pseudo-element, which gets no box yet. They wait for P38 (generated-content
//!   boxes).
#![allow(clippy::unwrap_used)]

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use tiny_skia::Pixmap;

mod support;
use support::kill_by_pid;

const EXPECTED: &[u8] = include_bytes!("../../../tests/electron/apps/lists/expected-chromium.png");

/// The size of the window the picture was taken of, in CSS pixels.
const SIZE: (u32, u32) = (560, 800);

/// The right-to-left lists: left, top, width, height. Not compared as a whole.
const RTL: (u32, u32, u32, u32) = (370, 550, 170, 170);

/// The share of the picture that may differ by more than `EDGE` in a channel: the text of every
/// label and item is in Chromium's and not in ours. Measured 5.20%.
const SHARE: f64 = 0.06;
const EDGE: i16 = 48;

/// How dark a pixel has to be to be ink: it is this far from white in some channel.
const INK: i16 = 80;

fn pixel(picture: &Pixmap, x: u32, y: u32) -> [i16; 4] {
    let pixel = picture.pixel(x, y).expect("a pixel in the picture");
    [pixel.red(), pixel.green(), pixel.blue(), pixel.alpha()].map(i16::from)
}

/// How many pixels of `got` differ from those of `want` by more than `tolerance` in a channel,
/// outside the right-to-left lists.
fn differences(got: &Pixmap, want: &Pixmap, tolerance: i16) -> usize {
    assert_eq!(
        (got.width(), got.height()),
        (want.width(), want.height()),
        "the pictures are the same size"
    );
    let mut count = 0;
    for y in 0..got.height() {
        for x in 0..got.width() {
            let (left, top, width, height) = RTL;
            if (left..left + width).contains(&x) && (top..top + height).contains(&y) {
                continue;
            }
            let (a, b) = (pixel(got, x, y), pixel(want, x, y));
            count += usize::from((0..3).any(|i| (a[i] - b[i]).abs() > tolerance));
        }
    }
    count
}

/// The box (left, top, right, bottom, inclusive) of the ink in `area` (left, top, width, height),
/// `None` when there is none.
fn ink(picture: &Pixmap, (left, top, width, height): (u32, u32, u32, u32)) -> Option<[u32; 4]> {
    let mut found: Option<[u32; 4]> = None;
    for y in top..top + height {
        for x in left..left + width {
            let p = pixel(picture, x, y);
            if (0..3).all(|i| 255 - p[i] <= INK) {
                continue;
            }
            found = Some(match found {
                None => [x, y, x, y],
                Some([a, b, c, d]) => [a.min(x), b.min(y), c.max(x), d.max(y)],
            });
        }
    }
    found
}

/// One bullet's cell: the area (left, top, width, height) the ink is looked for in, and how far
/// the ink's box may be off by.
struct Cell {
    name: &'static str,
    area: (u32, u32, u32, u32),
    tolerance: u32,
}

/// The cell of a bullet outside its item: the thirty pixels left of where the content starts, over
/// the line's 20 pixels. Nothing else is there.
const fn outside(name: &'static str, content: u32, top: u32) -> Cell {
    Cell {
        name,
        area: (content - 30, top, 29, 20),
        tolerance: 1,
    }
}

/// The bullets, by where the fixture puts them.
fn cells() -> Vec<Cell> {
    vec![
        outside("disc 1", 38, 22),
        outside("disc 2", 38, 42),
        outside("circle 1", 38, 82),
        outside("circle 2", 38, 102),
        outside("square 1", 38, 142),
        outside("square 2", 38, 162),
        // Outside, with a long item that wraps: the bullet is on the first line.
        outside("outside, wrapped", 398, 22),
        // Inside: the bullet is the first thing on the first line, and the text follows it at 417.
        Cell {
            name: "inside, wrapped",
            area: (398, 102, 16, 20),
            tolerance: 1,
        },
        // Nested bullets: disc, circle, square, square.
        outside("nested ul A", 398, 242),
        outside("nested ul B", 426, 262),
        outside("nested ul C", 454, 282),
        outside("nested ul D", 482, 302),
        // `::marker { color: #d22 }`.
        outside("marker color 1", 218, 466),
        outside("marker color 2", 218, 486),
    ]
}

/// Waits for `child` for `seconds`, then kills it (by its process id).
fn wait_or_kill(child: &mut std::process::Child, seconds: u64) -> Option<i32> {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    loop {
        match child.try_wait().expect("the child can be asked") {
            Some(status) => return status.code(),
            None if Instant::now() >= deadline => {
                kill_by_pid(child.id());
                let _ = child.wait();
                return None;
            }
            None => std::thread::sleep(Duration::from_millis(100)),
        }
    }
}

#[test]
#[ignore = "opens real windows"]
fn the_picture_the_electron_binary_writes_of_the_lists_page_is_close_to_chromiums() {
    let dir: PathBuf =
        std::env::temp_dir().join(format!("verve-gpui-lists-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a directory for the picture");
    let picture = dir.join("lists.png");
    let app = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/electron/apps/lists");
    let mut child = Command::new(env!("CARGO_BIN_EXE_electron"))
        .arg("--screenshot")
        .arg(&picture)
        .arg(&app)
        .arg(format!("--user-data-dir={}", dir.join("profile").display()))
        .env("VERVE_NO_SYSTEM_DIALOGS", "1")
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("the electron binary starts");
    let code = wait_or_kill(&mut child, 90);
    assert_eq!(
        code,
        Some(0),
        "the binary ends once it has taken the picture"
    );
    let bytes = std::fs::read(&picture).expect("the picture was written");
    let got = Pixmap::decode_png(&bytes).expect("a PNG");
    let want = Pixmap::decode_png(EXPECTED).expect("expected-chromium.png is a PNG");
    assert_eq!(
        (got.width(), got.height()),
        SIZE,
        "the picture is the size of the window"
    );
    // Each marker's ink, its box, as Chromium has it.
    let wrong: Vec<String> = cells()
        .iter()
        .filter_map(|cell| {
            let area = cell.area;
            let (a, b) = (ink(&got, area), ink(&want, area));
            let close = match (a, b) {
                (None, None) => true,
                (Some(a), Some(b)) => (0..4).all(|i| a[i].abs_diff(b[i]) <= cell.tolerance),
                _ => false,
            };
            (!close).then(|| format!("{}: ink {a:?}, Chromium's {b:?}", cell.name))
        })
        .collect();
    let count = differences(&got, &want, EDGE);
    let share = count as f64 / f64::from(SIZE.0 * SIZE.1);
    // Kept where a person can look at it when it fails.
    if share >= SHARE || !wrong.is_empty() {
        let _ = std::fs::copy(&picture, std::env::temp_dir().join("verve-lists-got.png"));
    } else {
        let _ = std::fs::remove_dir_all(&dir);
    }
    assert!(
        wrong.is_empty(),
        "markers whose ink is not Chromium's (see verve-lists-got.png in the temp folder):\n{}",
        wrong.join("\n")
    );
    assert!(
        share < SHARE,
        "{count} pixels ({:.2}%) differ by more than {EDGE}: see verve-lists-got.png in the temp folder",
        share * 100.
    );
}
