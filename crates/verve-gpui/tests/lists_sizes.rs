//! The `lists-sizes` fixture (`tests/electron/apps/lists-sizes`) drawn by the `electron` binary,
//! against Electron 39.8.10's picture of it (`expected-chromium.png`, `capturePage()` at a device
//! scale factor of 1). It opens a real window, so it is `#[ignore]`d; run it with `--ignored`.
//!
//! The picture `--screenshot` writes is drawn by the software painter, which has no fonts (see
//! `lists.rs`), so only shapes are compared: the bullets are black and the text of the items is
//! red, and a pixel counts as ink when all of its channels are under 160 (as the script that
//! measured Chromium's picture counts it). The picture has 40 geometry cells, a disc outside, a
//! disc inside, a circle and a square at each of Arial's 10, 12, 13, 14, 16, 18, 20, 24 and 32px
//! and Segoe UI's 16px, and the two disclosure triangles of `details` at Arial 13px: the box of
//! the ink of each must be Chromium's within a pixel. That is the rule the bullets' sizes and
//! offsets follow at every font size (`marker.rs`), which the 14px fixture of `lists.rs` cannot
//! tell from the one it replaced.
//!
//! The numbering of this page (`decimal-leading-zero` from -1 and -12, the item that clips its
//! marker, the author's `counter-reset` of `list-item`, the summary that is a list item) is text,
//! which this picture cannot hold: `verve-dom/tests/css_marker.rs` has Electron's numbers.
#![allow(clippy::unwrap_used)]

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use tiny_skia::Pixmap;

mod support;
use support::kill_by_pid;

const EXPECTED: &[u8] =
    include_bytes!("../../../tests/electron/apps/lists-sizes/expected-chromium.png");

/// The size of the window the picture was taken of, in CSS pixels.
const SIZE: (u32, u32) = (560, 800);

/// A pixel is ink when it is under this in every channel.
const INK: i16 = 160;

fn pixel(picture: &Pixmap, x: u32, y: u32) -> [i16; 4] {
    let pixel = picture.pixel(x, y).expect("a pixel in the picture");
    [pixel.red(), pixel.green(), pixel.blue(), pixel.alpha()].map(i16::from)
}

/// The box (left, top, right, bottom, inclusive) of the black ink in `area` (left, top, width,
/// height), `None` when there is none.
fn ink(picture: &Pixmap, (left, top, width, height): (u32, u32, u32, u32)) -> Option<[u32; 4]> {
    let mut found: Option<[u32; 4]> = None;
    for y in top..(top + height).min(picture.height()) {
        for x in left..(left + width).min(picture.width()) {
            let p = pixel(picture, x, y);
            // Premultiplied: a transparent pixel is not ink, a black one is.
            if p[3] < 128 || !(0..3).all(|i| p[i] < INK) {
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

struct Cell {
    name: String,
    area: (u32, u32, u32, u32),
}

/// The 40 cells of bullets: four columns (disc outside, disc inside, circle, square) of 138
/// pixels from x = 4, and the rows' heights `2 * size + 8` from y = 4. Then the two triangles.
fn cells() -> Vec<Cell> {
    let rows: [(u32, &str); 10] = [
        (10, "Arial"),
        (12, "Arial"),
        (13, "Arial"),
        (14, "Arial"),
        (16, "Arial"),
        (18, "Arial"),
        (20, "Arial"),
        (24, "Arial"),
        (32, "Arial"),
        (16, "Segoe UI"),
    ];
    let kinds = ["disc outside", "disc inside", "circle", "square"];
    let mut cells = Vec::new();
    let mut y = 4;
    for (size, font) in rows {
        let height = 2 * size + 8;
        for (column, kind) in kinds.iter().enumerate() {
            cells.push(Cell {
                name: format!("{kind} at {font} {size}px"),
                area: (4 + column as u32 * 138, y, 138, height),
            });
        }
        y += height;
    }
    // `details` closed and open (13px Arial): the triangle is left of the text, which starts at 18.
    cells.push(Cell {
        name: "summary closed".to_owned(),
        area: (0, 526, 16, 15),
    });
    cells.push(Cell {
        name: "summary open".to_owned(),
        area: (0, 541, 16, 15),
    });
    cells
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
fn every_bullet_and_triangle_has_the_ink_box_chromium_gives_it_at_every_size() {
    let dir: PathBuf =
        std::env::temp_dir().join(format!("verve-gpui-lists-sizes-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a directory for the picture");
    let picture = dir.join("lists-sizes.png");
    let app =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/electron/apps/lists-sizes");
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
    let wrong: Vec<String> = cells()
        .iter()
        .filter_map(|cell| {
            let (a, b) = (ink(&got, cell.area), ink(&want, cell.area));
            let close = match (a, b) {
                (Some(a), Some(b)) => (0..4).all(|i| a[i].abs_diff(b[i]) <= 1),
                _ => false,
            };
            (!close).then(|| format!("{}: ink {a:?}, Chromium's {b:?}", cell.name))
        })
        .collect();
    if !wrong.is_empty() {
        let _ = std::fs::copy(
            &picture,
            std::env::temp_dir().join("verve-lists-sizes-got.png"),
        );
    } else {
        let _ = std::fs::remove_dir_all(&dir);
    }
    assert!(
        wrong.is_empty(),
        "marks whose ink is not Chromium's (see verve-lists-sizes-got.png in the temp folder):\n{}",
        wrong.join("\n")
    );
}
