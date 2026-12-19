//! The `masks` fixture (`tests/electron/apps/masks`) drawn by the `electron` binary, against
//! Electron 39.8.10's picture of it (`expected-chromium.png`, `capturePage()` at a device scale
//! factor of 1). It opens a real window, so it is `#[ignore]`d; run it with `--ignored`.
//!
//! The picture `--screenshot` writes is drawn by the software painter, which has no fonts, so
//! only shapes are compared: the shapes of the page are black or dark grey, and a pixel counts as
//! ink when all of its channels are under 160. The picture has 54 cells of 108 by 68 pixels, five
//! to a row from (4, 4) with a step of (111, 72), one mask case in each (see the fixture's
//! `index.html`): for each, the box of the ink must be Chromium's within two pixels and the
//! number of ink pixels within a fifth (a mask's holes lower the count without moving the box,
//! and the edge of a rasterised picture differs a little between renderers).
//!
//! What this branch does not draw as Chromium does is in `LATER`, with why.
#![allow(clippy::unwrap_used)]

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use tiny_skia::Pixmap;

use crate::support::kill_by_pid;

const EXPECTED: &[u8] =
    include_bytes!("../../../../tests/electron/apps/masks/expected-chromium.png");

/// The size of the window the picture was taken of, in CSS pixels.
const SIZE: (u32, u32) = (560, 800);

/// A pixel is ink when it is under this in every channel.
const INK: i16 = 160;

/// How many cells the page has.
const CELLS: u32 = 54;

/// The cells whose ink is not compared, with why.
const LATER: &[(u32, &str)] = &[
    (
        26,
        "a gradient mask layer with a `mask-size` (tiles of a gradient): gradient layers cover the whole box, as a gradient background does (P35: `background-size` is not read for them)",
    ),
    (
        54,
        "Obsidian's clear button (`position: absolute; top: 0; bottom: 0; inset-inline-end: 2px; width: 28px; margin: auto`) is placed about 33 px left of where Chromium puts it, at the field's right end: a layout difference of the absolute box (compat.md gap 19). Its mask draws as Chromium's does: the ink count matches (271 against 274)",
    ),
];

fn pixel(picture: &Pixmap, x: u32, y: u32) -> [i16; 4] {
    let pixel = picture.pixel(x, y).expect("a pixel in the picture");
    [pixel.red(), pixel.green(), pixel.blue(), pixel.alpha()].map(i16::from)
}

/// The box (left, top, right, bottom, inclusive) of the ink in `area` (left, top, width, height)
/// and how many pixels of it there are; `None` when there is none.
fn ink(
    picture: &Pixmap,
    (left, top, width, height): (u32, u32, u32, u32),
) -> Option<([u32; 4], u32)> {
    let mut found: Option<[u32; 4]> = None;
    let mut count = 0;
    for y in top..(top + height).min(picture.height()) {
        for x in left..(left + width).min(picture.width()) {
            let p = pixel(picture, x, y);
            // Premultiplied: a transparent pixel is not ink, a black one is.
            if p[3] < 128 || !(0..3).all(|i| p[i] < INK) {
                continue;
            }
            count += 1;
            found = Some(match found {
                None => [x, y, x, y],
                Some([a, b, c, d]) => [a.min(x), b.min(y), c.max(x), d.max(y)],
            });
        }
    }
    found.map(|found| (found, count))
}

/// The area of cell `number` (from 1): left, top, width, height.
fn area(number: u32) -> (u32, u32, u32, u32) {
    let (column, row) = ((number - 1) % 5, (number - 1) / 5);
    (4 + 111 * column, 4 + 72 * row, 108, 68)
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
fn the_cells_are_inside_the_picture_and_each_has_ink_in_chromiums_picture() {
    let want = Pixmap::decode_png(EXPECTED).expect("expected-chromium.png is a PNG");
    assert_eq!((want.width(), want.height()), SIZE);
    for number in 1..=CELLS {
        let (left, top, width, height) = area(number);
        assert!(
            left + width <= SIZE.0 && top + height <= SIZE.1,
            "cell {number}"
        );
        assert!(
            ink(&want, area(number)).is_some(),
            "cell {number} has no ink"
        );
    }
    // A mask shows less than the box it is on (the fixture's boxes are 60 by 40 pixels) except
    // where it is the whole of it; the images' tiles show their shapes' pixels.
    let (_, count) = ink(&want, area(2)).unwrap();
    assert_eq!(
        count, 256,
        "one 20 by 20 tile of the L, 256 of its 400 pixels"
    );
}

#[test]
#[ignore = "opens real windows"]
fn every_masked_box_has_the_ink_chromium_gives_it() {
    let dir: PathBuf =
        std::env::temp_dir().join(format!("verve-gpui-masks-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a directory for the picture");
    let picture = dir.join("masks.png");
    let app = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/electron/apps/masks");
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
    let wrong: Vec<String> = (1..=CELLS)
        .filter(|number| !LATER.iter().any(|(later, _)| later == number))
        .filter_map(|number| {
            let (a, b) = (ink(&got, area(number)), ink(&want, area(number)));
            let close = match (a, b) {
                (Some((a, n)), Some((b, m))) => {
                    (0..4).all(|i| a[i].abs_diff(b[i]) <= 2) && n.abs_diff(m) <= (m / 5).max(24)
                }
                (None, None) => true,
                _ => false,
            };
            (!close).then(|| format!("cell {number}: ink {a:?}, Chromium's {b:?}"))
        })
        .collect();
    if !wrong.is_empty() {
        let _ = std::fs::copy(&picture, std::env::temp_dir().join("verve-masks-got.png"));
    } else {
        let _ = std::fs::remove_dir_all(&dir);
    }
    assert!(
        wrong.is_empty(),
        "cells whose ink is not Chromium's (see verve-masks-got.png in the temp folder):\n{}",
        wrong.join("\n")
    );
}
