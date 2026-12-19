//! The `forms` fixture (`tests/electron/apps/forms`) drawn by the `electron` binary, against the
//! picture Chromium made of it (`expected-chromium.png`, written by Electron 39.8.10 on Windows
//! with `capturePage()` at a device scale factor of 1: `VERVE_FORMS_OUT=<folder> electron
//! tests/electron/apps/forms`). It opens a real window, so it is `#[ignore]`d; run it with
//! `--ignored`.
//!
//! The picture `--screenshot` writes is the display list drawn by the software painter, not what
//! the window shows, and the software painter has no fonts: **no text is drawn in it at all**
//! (`screenshot.rs`). The look of a control in Verve is also an approximation of Chromium's (a
//! flat style near Windows 11's, with the 2px border of the user-agent sheet where Chromium
//! paints a 1px one). So the comparison asks where each control is and how much of it is inked,
//! not for the same pixels, and it is a guard against regressions from the numbers measured when
//! it was written, not a statement that the two pictures agree:
//!
//! - The whole picture may differ by more than [`EDGE`] in a channel in under [`SHARE`] of its
//!   pixels. Measured: 8.0%, nearly all of it the text Chromium drew and the painter does not.
//! - Each control, in the box Chromium laid it out in (`expected-geometry.json`), is compared at
//!   its best alignment within one pixel (the border of a 13 by 13 box moves half its pixels by
//!   one), and the share of its pixels that differ must stay under the control's `share` in
//!   [`PARTS`]. Its inked pixels, counted against Chromium's, must stay within its `ink` window:
//!   a control that is missing or drawn solid leaves it, and so does one that moved by a third of
//!   its size, since its box then holds another part of the page.
//!
//! Every number in [`PARTS`] is what a run measured plus a margin, so it fails for a change that
//! makes a control clearly worse than it was, and says nothing about one that makes it better.
//! The ink windows of the controls that hold text (select, file, textarea, list box: 22 to 37%)
//! are low because their words are most of Chromium's ink; those of the text fields and the
//! number box (134 to 210%) are high because the 2px border is twice Chromium's. Both are the
//! painter's and the sheet's, not gaps in the layout. A run prints each control's measured values
//! (`--nocapture`), which is where to take new numbers from when a change makes a control better
//! on purpose.
#![allow(clippy::unwrap_used)]

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use tiny_skia::Pixmap;

use crate::support::kill_by_pid;

const EXPECTED: &[u8] =
    include_bytes!("../../../../tests/electron/apps/forms/expected-chromium.png");

/// The size of the window the picture was taken of, in CSS pixels.
const SIZE: (u32, u32) = (480, 270);

/// The share of the picture that may differ by more than `EDGE` in a channel: the 8.0% measured
/// (the missing text) and a margin.
const SHARE: f64 = 0.10;
/// The difference in a channel that counts. 48 of 255 keeps the anti-aliasing of an edge out and a
/// colour that is another one in.
const EDGE: i16 = 48;

/// One control of the page: the box `getBoundingClientRect` gave in Chromium
/// (`expected-geometry.json`) rounded outwards and cut to the window (the file input runs off the
/// window's right edge), then the most of its pixels that may differ (percent, at the best
/// alignment within one pixel) and the window of its ink against Chromium's (percent), each the
/// measured value with a margin: the share's plus 10 points rounded up to 5, the ink's from 75%
/// of it to 130% of it.
struct Part {
    name: &'static str,
    rect: (u32, u32, u32, u32),
    share: u32,
    ink: (u32, u32),
}

const fn part(name: &'static str, rect: (u32, u32, u32, u32), share: u32, ink: (u32, u32)) -> Part {
    Part {
        name,
        rect,
        share,
        ink,
    }
}

/// Measured 2026-11-27 on the first central run (`share`: best alignment; `ink`: at none).
const PARTS: &[Part] = &[
    part("text", (8, 8, 177, 21), 30, (100, 175)), // 15.6%, 134%
    part("password", (188, 8, 178, 21), 25, (125, 225)), // 12.3%, 169%
    part("empty with a placeholder", (369, 8, 111, 21), 30, (90, 160)), // 17.7%, 120%
    part("checkbox", (12, 48, 13, 13), 15, (65, 120)), // 2.4%, 92%
    part("checked", (35, 48, 14, 13), 35, (80, 145)), // 23.1%, 111%
    part("radio", (60, 48, 14, 13), 20, (100, 185)), // 8.2%, 139%
    part("radio on", (85, 48, 14, 13), 60, (75, 140)), // 45.6%, 106%
    part("range", (106, 45, 130, 16), 30, (70, 125)), // 17.7%, 96%
    part("color", (241, 40, 51, 27), 40, (100, 180)), // 28.6%, 136%
    part("button", (8, 72, 34, 21), 40, (80, 145)), // 25.9%, 108%
    part("submit", (45, 72, 59, 21), 45, (60, 115)), // 31.2%, 86%
    part("select", (106, 73, 49, 19), 30, (40, 75)), // 19.2%, 54% (37% before the baseline fix put it at 73)
    part("number", (158, 72, 178, 21), 25, (155, 275)), // 11.3%, 210%
    part("progress", (8, 108, 134, 14), 25, (70, 130)), // 14.3%, 99%
    part("meter", (145, 108, 67, 14), 30, (80, 145)), // 16.6%, 111%
    part("date", (215, 104, 117, 22), 40, (65, 120)), // 28.9%, 90%
    part("file", (335, 104, 145, 22), 35, (20, 40)), // 22.0%, 30%
    part("textarea", (8, 167, 168, 36), 30, (15, 35)), // 17.5%, 26%
    part("list box", (179, 136, 57, 70), 35, (15, 30)), // 23.2%, 22%
];

fn pixel(picture: &Pixmap, x: u32, y: u32) -> [i16; 4] {
    let pixel = picture.pixel(x, y).expect("a pixel in the picture");
    [pixel.red(), pixel.green(), pixel.blue(), pixel.alpha()].map(i16::from)
}

/// How many pixels of `got` and `want` in `area` differ by more than `EDGE` in a channel (`got`
/// read `shift` pixels over), how many of `got` are not near white, how many of `want` are not,
/// and how many pixels were compared.
fn compare(
    got: &Pixmap,
    want: &Pixmap,
    (left, top, width, height): (u32, u32, u32, u32),
    shift: (i32, i32),
) -> (usize, usize, usize, usize) {
    let (mut count, mut inked_got, mut inked_want, mut seen) = (0, 0, 0, 0);
    let inked = |p: [i16; 4]| (0..3).any(|i| 255 - p[i] > EDGE);
    for y in top..(top + height).min(want.height()) {
        for x in left..(left + width).min(want.width()) {
            let (gx, gy) = (x as i32 + shift.0, y as i32 + shift.1);
            if gx < 0 || gy < 0 || gx >= got.width() as i32 || gy >= got.height() as i32 {
                continue;
            }
            let (a, b) = (pixel(got, gx as u32, gy as u32), pixel(want, x, y));
            seen += 1;
            count += usize::from((0..3).any(|i| (a[i] - b[i]).abs() > EDGE));
            inked_got += usize::from(inked(a));
            inked_want += usize::from(inked(b));
        }
    }
    (count, inked_got, inked_want, seen)
}

/// The smallest share of a part's pixels that differ at any shift of up to one pixel.
fn best_share(got: &Pixmap, want: &Pixmap, rect: (u32, u32, u32, u32)) -> f64 {
    let mut best: f64 = 1.;
    for dy in -1..=1 {
        for dx in -1..=1 {
            let (count, _, _, seen) = compare(got, want, rect, (dx, dy));
            best = best.min(count as f64 / seen.max(1) as f64);
        }
    }
    best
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
fn the_expected_picture_is_the_fixtures_size_and_the_parts_are_inside_it() {
    let want = Pixmap::decode_png(EXPECTED).expect("expected-chromium.png is a PNG");
    assert_eq!((want.width(), want.height()), SIZE);
    for Part { name, rect, .. } in PARTS {
        let (left, top, width, height) = *rect;
        assert!(left + width <= SIZE.0 && top + height <= SIZE.1, "{name}");
        // Chromium drew something in every one of them.
        let (_, _, inked, _) = compare(&want, &want, *rect, (0, 0));
        assert!(inked > 0, "{name} is blank in Chromium's picture");
    }
}

#[test]
#[ignore = "opens real windows"]
fn the_picture_the_electron_binary_writes_of_the_forms_page_is_close_to_chromiums() {
    // Under the target folder, not the system's temporary one: a failure leaves the picture there.
    let dir: PathBuf = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("verve-gpui-forms-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a directory for the picture");
    let picture = dir.join("forms.png");
    let app = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/electron/apps/forms");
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
        (want.width(), want.height()),
        "the pictures are the same size"
    );
    let (count, _, _, _) = compare(&got, &want, (0, 0, SIZE.0, SIZE.1), (0, 0));
    let share = count as f64 / f64::from(SIZE.0 * SIZE.1);
    eprintln!(
        "the whole picture: {:.1}% of its pixels differ",
        share * 100.
    );
    let wrong: Vec<String> = PARTS
        .iter()
        .filter_map(|part| {
            let (_, inked_got, inked_want, _) = compare(&got, &want, part.rect, (0, 0));
            let differ = best_share(&got, &want, part.rect) * 100.;
            let ink = inked_got as f64 / inked_want.max(1) as f64 * 100.;
            eprintln!(
                "{}: {differ:.1}% differ (up to {}%), ink {ink:.0}% ({inked_got} of {inked_want}; {}% to {}%)",
                part.name, part.share, part.ink.0, part.ink.1
            );
            let (low, high) = (f64::from(part.ink.0), f64::from(part.ink.1));
            (differ > f64::from(part.share) || !(low..=high).contains(&ink)).then(|| {
                format!(
                    "{}: {differ:.1}% of its pixels differ (up to {}%), {inked_got} drawn of {inked_want} ({ink:.0}%, {low}% to {high}%)",
                    part.name, part.share
                )
            })
        })
        .collect();
    let failed = share >= SHARE || !wrong.is_empty();
    if !failed {
        let _ = std::fs::remove_dir_all(&dir);
    }
    assert!(
        wrong.is_empty(),
        "{}
the picture is {}",
        wrong.join(
            "
"
        ),
        picture.display()
    );
    assert!(
        share < SHARE,
        "{count} pixels ({:.2}%) differ by more than {EDGE}: see {}",
        share * 100.,
        picture.display()
    );
}
