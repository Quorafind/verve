//! The `logical` fixture (`tests/electron/apps/logical`) drawn by the `electron` binary, against
//! the picture Chromium made of it (`expected-chromium.png`, written by Electron 39.8.10 with
//! `capturePage()` at a device scale factor of 1). It opens a real window, so it is `#[ignore]`d;
//! run it with `--ignored`.
//!
//! The picture `--screenshot` writes is drawn by the software painter, which has no fonts (see
//! `forms.rs`): the cells are boxes with backgrounds and borders, so their edges show where
//! margins, padding, insets, borders, radii and floats went, and each of the 48 cells (24 rows,
//! left to right and right to left) is compared on its own: the share of its pixels that differ
//! from Chromium's by more than `EDGE` in a channel has to be small (curves and dashes are
//! anti-aliased by another hand).
//!
//! Not compared, and why:
//! - rows 10 (inline-blocks), 17 and 23 (text, which this picture does not draw);
//! - `u13-R`, `u19-R`: over-constrained boxes in a right-to-left context, which the layout
//!   engine does not do as Chromium does (see `verve-layout/tests/logical.rs`);
//! - row 20: `float: left; float: bogus` (the unknown value is not dropped at parse time).
#![allow(clippy::unwrap_used)]

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use tiny_skia::Pixmap;

mod support;
use support::kill_by_pid;

const EXPECTED: &[u8] =
    include_bytes!("../../../tests/electron/apps/logical/expected-chromium.png");

/// The size of the window the picture was taken of, in CSS pixels.
const SIZE: (u32, u32) = (560, 800);

/// A pixel differs when it is this far off in some channel.
const EDGE: i16 = 48;

/// The share of a cell's pixels that may differ.
const SHARE: f64 = 0.03;

/// Rows compared by the box of their ink and the colours of their edges, not by pixels. Row 7
/// (the `border-inline/block-*` longhands) has a dashed top border: the software painter draws a
/// dashed border solid (see `screenshot.rs`) and joins the sides square, where Chromium cuts
/// dashes and mitres the corners, so a pixel share says nothing about whether the longhands
/// reached the right sides with the right width, style and colour. The box and the edge colours
/// do.
const INK_ROWS: [u32; 1] = [7];

/// Rows, and cells (row, side: 0 left to right, 1 right to left), that are not compared.
const SKIPPED_ROWS: [u32; 4] = [10, 17, 20, 23];
const SKIPPED_CELLS: [(u32, u32); 2] = [(13, 1), (19, 1)];

fn pixel(picture: &Pixmap, x: u32, y: u32) -> [i16; 4] {
    let pixel = picture.pixel(x, y).expect("a pixel in the picture");
    [pixel.red(), pixel.green(), pixel.blue(), pixel.alpha()].map(i16::from)
}

/// How many pixels of the area (left, top, width, height) differ.
fn differences(
    got: &Pixmap,
    want: &Pixmap,
    (left, top, width, height): (u32, u32, u32, u32),
) -> usize {
    let mut count = 0;
    for y in top..top + height {
        for x in left..left + width {
            let (a, b) = (pixel(got, x, y), pixel(want, x, y));
            count += usize::from((0..3).any(|i| (a[i] - b[i]).abs() > EDGE));
        }
    }
    count
}

/// The box of the pixels in `area` that are not the cell's background (the pixel in its corner),
/// as (left, top, right, bottom), right and bottom inclusive.
fn ink_box(picture: &Pixmap, (left, top, width, height): (u32, u32, u32, u32)) -> Option<[u32; 4]> {
    let background = pixel(picture, left, top);
    let mut found: Option<[u32; 4]> = None;
    for y in top..top + height {
        for x in left..left + width {
            let p = pixel(picture, x, y);
            if (0..3).all(|i| (p[i] - background[i]).abs() <= EDGE) {
                continue;
            }
            let [l, t, r, b] = found.unwrap_or([x, y, x, y]);
            found = Some([l.min(x), t.min(y), r.max(x), b.max(y)]);
        }
    }
    found
}

/// Whether the two pictures agree on a cell by its ink: the box of the ink is the same to a pixel
/// at each edge, and the left, right and bottom edges have the colours Chromium gave them, taken
/// in the middle of each edge. The top edge is not sampled for colour: it is the dashed one, and
/// a dash pattern decides whether the middle falls on a dash or a gap.
fn same_ink(got: &Pixmap, want: &Pixmap, area: (u32, u32, u32, u32)) -> Result<(), String> {
    let (Some(a), Some(b)) = (ink_box(got, area), ink_box(want, area)) else {
        return Err("no ink in one of the pictures".into());
    };
    if a.iter().zip(&b).any(|(x, y)| x.abs_diff(*y) > 1) {
        return Err(format!("ink box {a:?}, Chromium's {b:?}"));
    }
    let middle = ((b[0] + b[2]) / 2, (b[1] + b[3]) / 2);
    for (side, (x, y)) in [
        ("left", (b[0] + 1, middle.1)),
        ("right", (b[2] - 1, middle.1)),
        ("bottom", (middle.0, b[3] - 1)),
    ] {
        let (p, q) = (pixel(got, x, y), pixel(want, x, y));
        if (0..3).any(|i| (p[i] - q[i]).abs() > EDGE) {
            return Err(format!(
                "{side} edge at ({x}, {y}): {p:?}, Chromium's {q:?}"
            ));
        }
    }
    Ok(())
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
fn the_boxes_of_the_logical_page_are_where_chromium_put_them() {
    let dir: PathBuf =
        std::env::temp_dir().join(format!("verve-gpui-logical-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a directory for the picture");
    let picture = dir.join("logical.png");
    let app = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/electron/apps/logical");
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
    let mut wrong = Vec::new();
    for row in 0..24u32 {
        for side in 0..2u32 {
            if SKIPPED_ROWS.contains(&row) || SKIPPED_CELLS.contains(&(row, side)) {
                continue;
            }
            let area = (4 + 280 * side, 4 + 33 * row, 272, 30);
            let name = if side == 0 {
                "left to right"
            } else {
                "right to left"
            };
            if INK_ROWS.contains(&row) {
                if let Err(why) = same_ink(&got, &want, area) {
                    wrong.push(format!("row {row}, {name}: {why}"));
                }
                continue;
            }
            let count = differences(&got, &want, area);
            let share = count as f64 / f64::from(area.2 * area.3);
            if share >= SHARE {
                wrong.push(format!(
                    "row {row}, {name}: {count} pixels ({:.1}%)",
                    share * 100.
                ));
            }
        }
    }
    if wrong.is_empty() {
        let _ = std::fs::remove_dir_all(&dir);
    } else {
        let _ = std::fs::copy(&picture, std::env::temp_dir().join("verve-logical-got.png"));
    }
    assert!(
        wrong.is_empty(),
        "cells that differ from Chromium's (see verve-logical-got.png in the temp folder):\n{}",
        wrong.join("\n")
    );
}
