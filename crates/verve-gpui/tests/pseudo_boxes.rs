//! The `pseudo-boxes` fixture (`tests/electron/apps/pseudo-boxes`) drawn by the `electron` binary,
//! against Electron 39.8.10's picture of it (`expected-chromium.png`, `capturePage()` at a device
//! scale factor of 1). It opens a real window, so it is `#[ignore]`d; run it with `--ignored`.
//!
//! The picture `--screenshot` writes is drawn by the software painter, which has no fonts (see
//! `lists.rs`), so only shapes are compared: the shapes of the page are black or dark grey and
//! its text is red, and a pixel counts as ink when all of its channels are under 160 (as the
//! script that measured Chromium's picture counts it). The picture has 40 cells of 132 by 68
//! pixels, four to a row from (4, 4) with a step of (140, 72), one `::before`/`::after` case in
//! each (an inline-block dot, a block, a float, flex and grid items, absolute and fixed boxes,
//! Obsidian's `.list-bullet`, gradients, shadows, a transform, z-index, a clip), and the fixed
//! `::after` in the corner of the window: the box of the ink of each must be Chromium's within a
//! pixel. The hover cells (33 and 34) have no ink until the pointer is over them.
//!
//! What this branch does not draw yet is in `LATER`: each is a cell whose case needs something
//! another package brings (P39's logical properties), or that Verve does not do (see the status
//! of `docs/electron/packages/P38-generated-boxes.md`).
#![allow(clippy::unwrap_used)]

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use tiny_skia::Pixmap;

mod support;
use support::kill_by_pid;

const EXPECTED: &[u8] =
    include_bytes!("../../../tests/electron/apps/pseudo-boxes/expected-chromium.png");

/// The size of the window the picture was taken of, in CSS pixels.
const SIZE: (u32, u32) = (560, 800);

/// A pixel is ink when it is under this in every channel.
const INK: i16 = 160;

/// The cells whose ink is not compared, with why. A cell is dropped from here when it is right.
const LATER: &[(u32, &str)] = &[
    (
        16,
        "the reading view's float and margin are `float: inline-start` and `margin-inline-start` (P39)",
    ),
    (17, "the same (P39)"),
    (37, "the guide is placed by `inset-inline-start` (P39)"),
    (
        12,
        "an absolute `::after` with no inset after inline text is at the inline static position (the same line, after the text); the block one (under the text) is taken",
    ),
    (
        27,
        "`transform: translate(10px, 6px) scale(1.5)`: the painter carries out translations only (see `transform.rs`: scaling is P35's, on pictures), so the box is moved but not scaled about its centre",
    ),
    (
        30,
        "a `display: list-item` pseudo-element has no `::marker` of its own (the cascade gives none to a pseudo-element's pseudo-element)",
    ),
    (31, "the same as 30"),
    (
        7,
        "a float after two lines of text is put under the run (it is not before it: the run is more than one line); Chromium puts it at the top of the line it is met on, the last (the anchor's line is not worked out; floats would have to be placed inside the line layout, for elements too)",
    ),
];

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
    number: u32,
    name: String,
    area: (u32, u32, u32, u32),
}

/// The 40 cells, and the corner of the window the fixed `::after` of cell 38 is in (number 0).
fn cells() -> Vec<Cell> {
    let mut cells: Vec<Cell> = (1..=40_u32)
        .map(|number| {
            let (column, row) = ((number - 1) % 4, (number - 1) / 4);
            Cell {
                number,
                name: format!("cell {number}"),
                area: (4 + 140 * column, 4 + 72 * row, 132, 68),
            }
        })
        .collect();
    cells.push(Cell {
        number: 0,
        name: "the fixed ::after of cell 38".to_owned(),
        area: (536, 776, 24, 24),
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
fn the_cells_are_inside_the_picture_and_have_the_ink_the_page_was_written_for() {
    let want = Pixmap::decode_png(EXPECTED).expect("expected-chromium.png is a PNG");
    assert_eq!((want.width(), want.height()), SIZE);
    for cell in cells() {
        let (left, top, width, height) = cell.area;
        assert!(
            left + width <= SIZE.0 && top + height <= SIZE.1,
            "{}",
            cell.name
        );
    }
    // Which cells have none: the two hover cells draw light grey until the pointer is over them,
    // and `content: none` and `normal` make no box.
    let empty: Vec<u32> = cells()
        .iter()
        .filter(|cell| ink(&want, cell.area).is_none())
        .map(|cell| cell.number)
        .collect();
    assert_eq!(
        empty,
        [22, 23, 33, 34, 38],
        "the cells with no ink in Chromium's picture"
    );
}

#[test]
#[ignore = "opens real windows"]
fn every_generated_box_has_the_ink_box_chromium_gives_it() {
    let dir: PathBuf =
        std::env::temp_dir().join(format!("verve-gpui-pseudo-boxes-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a directory for the picture");
    let picture = dir.join("pseudo-boxes.png");
    let app =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/electron/apps/pseudo-boxes");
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
        .filter(|cell| !LATER.iter().any(|(number, _)| *number == cell.number))
        .filter_map(|cell| {
            let (a, b) = (ink(&got, cell.area), ink(&want, cell.area));
            let close = match (a, b) {
                (Some(a), Some(b)) => (0..4).all(|i| a[i].abs_diff(b[i]) <= 1),
                (None, None) => true,
                _ => false,
            };
            (!close).then(|| format!("{}: ink {a:?}, Chromium's {b:?}", cell.name))
        })
        .collect();
    if !wrong.is_empty() {
        let _ = std::fs::copy(
            &picture,
            std::env::temp_dir().join("verve-pseudo-boxes-got.png"),
        );
    } else {
        let _ = std::fs::remove_dir_all(&dir);
    }
    assert!(
        wrong.is_empty(),
        "cells whose ink is not Chromium's (see verve-pseudo-boxes-got.png in the temp folder):\n{}",
        wrong.join("\n")
    );
}
