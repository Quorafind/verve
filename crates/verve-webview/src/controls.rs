//! The shapes of form controls (P32): what [`verve_layout::PaintItem::Control`] comes to in the
//! shell, in the flat look of Chromium's default on Windows 11. The text of a field, a select
//! or a button is not here: layout shapes it as the page's own text.
//!
//! Everything lowers to rectangles with rounded corners, so the window and the software painter
//! (`screenshot`) draw a control the same way. A check or an arrow is a run of small squares.

use verve_dom::{MEDIA_THUMB_RADIUS, MediaBarLayout, Rect, SliderRun};
use verve_layout::{
    ControlKind, ControlLook, DateKind, MediaBarState, PaintItem, Placed, Rgba, SelectOption,
};

use crate::plan::{Command, Paint, Shape, fade as fade_color};

const WHITE: Rgba = [1., 1., 1., 1.];
/// The border of a box that takes input: Chromium's `#767676`.
const EDGE: Rgba = [0.463, 0.463, 0.463, 1.];
const TRACK: Rgba = [0.78, 0.78, 0.78, 1.];
const GROOVE: Rgba = [0.9, 0.9, 0.9, 1.];
/// Dark `color-scheme` native control palette (Chromium dark theme).
const DARK_SURFACE: Rgba = [
    0x3b as f32 / 255.,
    0x3b as f32 / 255.,
    0x3b as f32 / 255.,
    1.,
];
const DARK_EDGE: Rgba = [
    0x85 as f32 / 255.,
    0x85 as f32 / 255.,
    0x85 as f32 / 255.,
    1.,
];
const DARK_TRACK: Rgba = [
    0x55 as f32 / 255.,
    0x55 as f32 / 255.,
    0x55 as f32 / 255.,
    1.,
];
const DARK_GROOVE: Rgba = [
    0x3b as f32 / 255.,
    0x3b as f32 / 255.,
    0x3b as f32 / 255.,
    1.,
];
const DARK_BUTTON: Rgba = [
    0x4a as f32 / 255.,
    0x4a as f32 / 255.,
    0x4a as f32 / 255.,
    1.,
];
const DARK_INK: Rgba = [
    0x12 as f32 / 255.,
    0x12 as f32 / 255.,
    0x12 as f32 / 255.,
    1.,
];
const DARK_ICON: Rgba = [
    0xd8 as f32 / 255.,
    0xd8 as f32 / 255.,
    0xd8 as f32 / 255.,
    1.,
];
const MARK_THICKNESS: f32 = 1.;

// 截图直接绘制光标。只有交互窗口需要安排下一次闪烁重绘。
#[cfg(feature = "gpui")]
pub(crate) use caret::Blink;

#[cfg(feature = "gpui")]
mod caret {
    use std::time::Duration;
    use verve_dom::Rect;
    use web_time::Instant;

    /// How long a caret is shown, and how long it is hidden (Chromium's 530 ms).
    const BLINK: Duration = Duration::from_millis(530);

    /// When the caret last moved, so that it shows solid for a period after a key.
    #[derive(Default)]
    pub(crate) struct Blink {
        moved: Option<(Rect, Instant)>,
        /// A repaint is already waiting to flip the caret.
        pub waiting: bool,
    }

    impl Blink {
        /// Whether the caret at `bounds` is shown at `now`.
        pub(crate) fn visible(&mut self, bounds: Rect, now: Instant) -> bool {
            let since = match self.moved {
                Some((rect, since)) if rect == bounds => since,
                _ => {
                    self.moved = Some((bounds, now));
                    now
                }
            };
            (now.duration_since(since).as_millis() / BLINK.as_millis()).is_multiple_of(2)
        }

        /// How long from `now` until the caret flips: the rest of the period it is in, so that the
        /// blink keeps its rhythm however late a repaint was.
        pub(crate) fn until_flip(&self, now: Instant) -> Duration {
            let elapsed = self
                .moved
                .map_or(Duration::ZERO, |(_, since)| now.duration_since(since));
            BLINK - Duration::from_nanos((elapsed.as_nanos() % BLINK.as_nanos()) as u64)
        }
    }
}

/// The shapes of the control item `placed`, appended to `out`.
pub(crate) fn lower(placed: &Placed, out: &mut Vec<Command>) {
    let PaintItem::Control(ctrl) = placed.item else {
        return;
    };
    let verve_layout::ControlItem {
        bounds, kind, look, ..
    } = &**ctrl;
    let mut shapes = Vec::new();
    let at = placed.in_window(*bounds);
    match kind {
        ControlKind::TextField { marked, caret, .. } => {
            text_field(placed, (marked, *caret), look, &mut shapes);
        }
        ControlKind::Checkbox {
            checked,
            indeterminate,
        } => checkbox(at, (*checked, *indeterminate), look, &mut shapes),
        ControlKind::Radio { checked } => radio(at, *checked, look, &mut shapes),
        ControlKind::Select {
            options,
            list: Some(row),
            ..
        } => list_rows(at, (options, *row), look, &mut shapes),
        ControlKind::Select { .. } => arrow(at, look, &mut shapes),
        ControlKind::Range {
            min,
            max,
            value,
            run,
        } => {
            range(at, (*min, *max, *value), *run, look, &mut shapes);
        }
        ControlKind::Progress { value } => progress(at, *value, look, &mut shapes),
        ControlKind::Meter {
            value,
            min,
            max,
            low,
            high,
            optimum,
        } => meter(
            at,
            [*value, *min, *max, *low, *high, *optimum],
            look,
            &mut shapes,
        ),
        ControlKind::Color { value } => {
            let swatch = Rect::new(
                at.x + 4.,
                at.y + 4.,
                (at.width - 8.).max(0.),
                (at.height - 8.).max(0.),
            );
            shapes.push(fill(swatch, 0., *value));
        }
        ControlKind::Date { kind, .. } => date_icon(at, *kind, look, &mut shapes),
        ControlKind::File { button, inset, .. } => file(at, (*button, *inset), look, &mut shapes),
        ControlKind::MediaBar(bar) => media_bar(at, *bar, look, &mut shapes),
    }
    out.extend(shapes.into_iter().map(|shape| Command {
        clip: placed.clip,
        shape: fade(shape, placed.opacity),
    }));
}

/// The composition's underline and the caret. The selection is a box layout paints under the
/// text, in the highlight colour of the page's own (a constant: `::selection` is not read).
fn text_field(
    placed: &Placed,
    (marked, caret): (&[Rect], Option<Rect>),
    look: &ControlLook,
    out: &mut Vec<Shape>,
) {
    for rect in marked {
        let rect = placed.in_window(*rect);
        let y = rect.y + rect.height - MARK_THICKNESS;
        out.push(fill(
            Rect::new(rect.x, y, rect.width, MARK_THICKNESS),
            0.,
            look.color,
        ));
    }
    if let Some(caret) = caret {
        let caret = placed.in_window(caret);
        out.push(Shape::Caret {
            bounds: Rect::new(caret.x, caret.y, 1., caret.height),
            color: look.caret,
        });
    }
}

fn fade(shape: Shape, opacity: f32) -> Shape {
    let scale = |color| fade_color(color, opacity);
    match shape {
        Shape::Fill {
            bounds,
            radii,
            paint: Paint::Solid(color),
        } => Shape::Fill {
            bounds,
            radii,
            paint: Paint::Solid(scale(color)),
        },
        Shape::Border {
            bounds,
            radii,
            widths,
            color,
            dashed,
        } => Shape::Border {
            bounds,
            radii,
            widths,
            color: scale(color),
            dashed,
        },
        Shape::Caret { bounds, color } => Shape::Caret {
            bounds,
            color: scale(color),
        },
        other => other,
    }
}

fn fill(bounds: Rect, radius: f32, color: Rgba) -> Shape {
    Shape::Fill {
        bounds,
        radii: [radius; 4],
        paint: Paint::Solid(color),
    }
}

fn ring(bounds: Rect, radius: f32, width: f32, color: Rgba) -> Shape {
    Shape::Border {
        bounds,
        radii: [radius; 4],
        widths: [width; 4],
        color,
        dashed: false,
    }
}

/// `rect` with `by` taken off every side.
fn inset(rect: Rect, by: f32) -> Rect {
    Rect::new(
        rect.x + by,
        rect.y + by,
        (rect.width - 2. * by).max(0.),
        (rect.height - 2. * by).max(0.),
    )
}

/// A disabled control is drawn in washed-out colours.
fn dimmed(color: Rgba, look: &ControlLook) -> Rgba {
    if look.disabled {
        [color[0], color[1], color[2], color[3] * 0.4]
    } else {
        color
    }
}

/// Contrasting glyph ink (dark or white) for a checkmark or dash drawn over `accent`.
fn accent_ink(accent: Rgba) -> Rgba {
    let lum = 0.2126 * accent[0] + 0.7152 * accent[1] + 0.0722 * accent[2];
    if lum > 0.55 { DARK_INK } else { WHITE }
}

fn checkbox(
    at: Rect,
    (checked, indeterminate): (bool, bool),
    look: &ControlLook,
    out: &mut Vec<Shape>,
) {
    let radius = 2.;
    let scale = at.width / 13.;
    let mark = accent_ink(look.accent);
    if indeterminate {
        // The accent with a contrasting dash across the middle, whether or not it is checked.
        out.push(fill(at, radius, dimmed(look.accent, look)));
        let dash = Rect::new(
            at.x + 3. * scale,
            at.y + 5.5 * scale,
            7. * scale,
            2. * scale,
        );
        out.push(fill(dash, 0., mark));
    } else if checked {
        out.push(fill(at, radius, dimmed(look.accent, look)));
        // The check: a short stroke down and a long one up, drawn for a box 13px wide.
        let stroke = [[3., 6.5], [5.5, 9.], [10., 4.]].map(|[x, y]| [x * scale, y * scale]);
        out.extend(squares(&stroke, 1.7 * scale, at, mark));
    } else {
        let (surface, edge) = if look.dark {
            (DARK_SURFACE, DARK_EDGE)
        } else {
            (WHITE, EDGE)
        };
        out.push(fill(at, radius, dimmed(surface, look)));
        out.push(ring(at, radius, 1., dimmed(edge, look)));
    }
}

fn radio(at: Rect, checked: bool, look: &ControlLook, out: &mut Vec<Shape>) {
    let round = at.width / 2.;
    let (surface, edge) = if look.dark {
        (DARK_SURFACE, DARK_EDGE)
    } else {
        (WHITE, EDGE)
    };
    if checked {
        let accent = dimmed(look.accent, look);
        out.push(fill(at, round, accent));
        out.push(fill(inset(at, 2.), round, surface));
        out.push(fill(inset(at, 3.5), round, accent));
    } else {
        out.push(fill(at, round, dimmed(surface, look)));
        out.push(ring(at, round, 1., dimmed(edge, look)));
    }
}

/// The rows of a list box that are chosen, shaded over their text. `at` is the content box, in
/// the box's scroll frame, so the shade moves with the text and is cut with it.
fn list_rows(
    at: Rect,
    (options, row): (&[SelectOption], f32),
    look: &ControlLook,
    out: &mut Vec<Shape>,
) {
    let alpha = if look.disabled { 0.12 } else { 0.28 };
    let shade: Rgba = if look.dark {
        [0.4, 0.68, 1., alpha]
    } else {
        [0., 0.46, 1., alpha]
    };
    for (index, _) in options.iter().enumerate().filter(|(_, o)| o.selected) {
        let top = at.y + index as f32 * row;
        out.push(fill(Rect::new(at.x, top, at.width, row), 0., shade));
    }
}

/// The chevron of a drop-down, 8px wide, 18px from the right edge.
fn arrow(at: Rect, look: &ControlLook, out: &mut Vec<Shape>) {
    let origin = Rect::new(at.x + at.width - 18., at.y + at.height / 2., 0., 0.);
    let stroke = [[0., -1.5], [4., 2.], [8., -1.5]];
    out.extend(squares(&stroke, 1.6, origin, dimmed(look.color, look)));
}

/// Little squares along the polyline `points` (relative to the origin of `at`), `size` wide.
fn squares(points: &[[f32; 2]], size: f32, at: Rect, color: Rgba) -> Vec<Shape> {
    let step = size * 0.5;
    let mut out = Vec::new();
    for pair in points.windows(2) {
        let (from, to) = (pair[0], pair[1]);
        let length = ((to[0] - from[0]).powi(2) + (to[1] - from[1]).powi(2)).sqrt();
        let count = (length / step).ceil().max(1.) as usize;
        for index in 0..=count {
            let t = index as f32 / count as f32;
            let x = at.x + from[0] + (to[0] - from[0]) * t - size / 2.;
            let y = at.y + from[1] + (to[1] - from[1]) * t - size / 2.;
            out.push(fill(Rect::new(x, y, size, size), size / 2., color));
        }
    }
    out
}

/// The push button of a file input, under its text: a flat grey with a thin border.
fn file(at: Rect, (button, inset): (f32, [f32; 4]), look: &ControlLook, out: &mut Vec<Shape>) {
    let room = Rect::new(
        at.x + inset[3],
        at.y + inset[0],
        at.width - inset[1] - inset[3],
        at.height - inset[0] - inset[2],
    );
    let button = Rect::new(room.x, room.y, button.min(room.width), room.height);
    let (bg, edge) = if look.dark {
        (DARK_BUTTON, DARK_EDGE)
    } else {
        ([0.937, 0.937, 0.937, 1.], EDGE)
    };
    out.push(fill(button, 2., dimmed(bg, look)));
    out.push(ring(button, 2., 1., dimmed(edge, look)));
}

/// The calendar (a clock for a time) at the right of a date field: 17.33px square, 2px from the
/// top and the right edge (Electron 39.8.10, `p32e/inner-out.json`; a time's is 20px).
fn date_icon(at: Rect, kind: DateKind, look: &ControlLook, out: &mut Vec<Shape>) {
    let side = if kind == DateKind::Time { 20. } else { 17.33 };
    let icon = Rect::new(at.x + at.width - 2. - side, at.y + 2., side, side);
    let ink = dimmed(
        if look.dark {
            DARK_ICON
        } else {
            [0.27, 0.27, 0.27, 1.]
        },
        look,
    );
    let part = icon.width / 20.;
    if kind == DateKind::Time {
        out.push(ring(inset(icon, 3. * part), icon.width / 2., 1.2, ink));
        let centre = [icon.width / 2., icon.height / 2.];
        let hands = [
            [centre[0], centre[1] - 5. * part],
            centre,
            [centre[0] + 3.5 * part, centre[1]],
        ];
        out.extend(squares(&hands, 1.2, icon, ink));
        return;
    }
    let page = Rect::new(
        icon.x + 3. * part,
        icon.y + 4. * part,
        14. * part,
        13. * part,
    );
    out.push(ring(page, 1., 1., ink));
    out.push(fill(
        Rect::new(page.x, page.y, page.width, 3. * part),
        0.,
        ink,
    ));
    for column in 0..3 {
        for row in 0..2 {
            let (x, y) = (
                page.x + (2. + 4. * column as f32) * part,
                page.y + (6. + 3.5 * row as f32) * part,
            );
            out.push(fill(Rect::new(x, y, 2. * part, 2. * part), 0., ink));
        }
    }
}

fn range(
    at: Rect,
    (min, max, value): (f64, f64, f64),
    run: SliderRun,
    look: &ControlLook,
    out: &mut Vec<Shape>,
) {
    // Everything is worked out along the slider and turned to where it is.
    let (start, middle, length, thickness) = if run.is_vertical() {
        (at.y, at.x + at.width / 2., at.height, at.width)
    } else {
        (at.x, at.y + at.height / 2., at.width, at.height)
    };
    let along = |from: f32, to: f32, thick: f32| {
        let (from, to) = if run.is_backwards() {
            (length - to, length - from)
        } else {
            (from, to)
        };
        if run.is_vertical() {
            Rect::new(middle - thick / 2., start + from, thick, to - from)
        } else {
            Rect::new(start + from, middle - thick / 2., to - from, thick)
        }
    };
    let across = if max > min {
        ((value - min) / (max - min)) as f32
    } else {
        0.
    };
    let diameter = 12_f32.min(thickness);
    let before = (length - diameter) * across;
    let track = along(0., length, 4.);
    let track_color = if look.dark { DARK_TRACK } else { TRACK };
    out.push(fill(track, 2., dimmed(track_color, look)));
    let done = along(0., (before + diameter / 2.).max(0.), 4.);
    out.push(fill(done, 2., dimmed(look.accent, look)));
    let thumb = along(before, before + diameter, diameter);
    out.push(fill(thumb, diameter / 2., dimmed(look.accent, look)));
}

fn progress(at: Rect, value: Option<f64>, look: &ControlLook, out: &mut Vec<Shape>) {
    let bar = Rect::new(at.x, at.y + at.height / 2. - 4., at.width, 8.);
    out.push(fill(bar, 4., if look.dark { DARK_GROOVE } else { GROOVE }));
    // A bar whose progress is not known stands at a third.
    let share = value.map_or(1. / 3., |value| value as f32);
    let done = Rect::new(bar.x, bar.y, bar.width * share, bar.height);
    out.push(fill(done, 4., dimmed(look.accent, look)));
}

fn meter(
    at: Rect,
    [value, min, max, low, high, optimum]: [f64; 6],
    look: &ControlLook,
    out: &mut Vec<Shape>,
) {
    let bar = Rect::new(at.x, at.y + at.height / 2. - 4., at.width, 8.);
    out.push(fill(bar, 4., if look.dark { DARK_GROOVE } else { GROOVE }));
    // Which region the value is in against the optimum's: green in it, yellow next to it, red
    // two away (the HTML standard's rules for a meter's colour).
    let region = |at: f64| u8::from(at >= low) + u8::from(at >= high);
    let color = match region(value).abs_diff(region(optimum)) {
        0 => [0.063, 0.627, 0.188, 1.],
        1 => [0.929, 0.69, 0.0, 1.],
        _ => [0.8, 0.114, 0.114, 1.],
    };
    let share = if max > min {
        ((value - min) / (max - min)) as f32
    } else {
        0.
    };
    out.push(fill(
        Rect::new(bar.x, bar.y, bar.width * share, bar.height),
        4.,
        color,
    ));
}

/// Built-in HTML5 `<video controls>` / `<audio controls>` playback bar, sharing exact geometry
/// with `verve_dom::MediaBarLayout` so painting and pointer hit-testing stay pixel-aligned.
fn media_bar(at: Rect, state: MediaBarState, look: &ControlLook, out: &mut Vec<Shape>) {
    let layout = MediaBarLayout::compute(at, state.is_video);
    if layout.bar.width < 24. || layout.bar.height < 12. {
        return;
    }
    let (bg, fg, track_bg, buffered_fg) = if state.is_video {
        (
            [0.07, 0.08, 0.1, 0.82],
            [0.96, 0.97, 0.99, 1.],
            [1., 1., 1., 0.28],
            [1., 1., 1., 0.5],
        )
    } else if look.dark {
        (
            [0.17, 0.18, 0.2, 1.],
            [0.93, 0.94, 0.96, 1.],
            [0.35, 0.37, 0.4, 1.],
            [0.5, 0.52, 0.56, 1.],
        )
    } else {
        (
            [0.945, 0.95, 0.96, 1.],
            [0.16, 0.17, 0.2, 1.],
            [0.76, 0.78, 0.82, 1.],
            [0.62, 0.65, 0.7, 1.],
        )
    };
    let radius = if state.is_video {
        0.
    } else {
        (layout.bar.height * 0.5).min(27.)
    };
    out.push(fill(layout.bar, radius, bg));
    if !state.is_video {
        let ring_color = if look.dark {
            [0.32, 0.34, 0.38, 1.]
        } else {
            [0.82, 0.84, 0.87, 1.]
        };
        out.push(ring(layout.bar, radius, 1., ring_color));
    }
    draw_play_pause_icon(layout.play_btn, state.paused, fg, out);
    let progress = if state.duration > 0. {
        (state.current_time / state.duration).clamp(0., 1.) as f32
    } else {
        0.
    };
    let buffered = if state.duration > 0. {
        (state.buffered_end / state.duration).clamp(0., 1.) as f32
    } else {
        0.
    };
    draw_media_slider(
        layout.seek_track,
        progress,
        Some(buffered),
        (track_bg, buffered_fg, look.accent, fg),
        out,
    );
    draw_mute_icon(layout.mute_btn, state.muted || state.volume <= 0., fg, out);
    if let Some(vol_rect) = layout.volume_track {
        let level = if state.muted { 0. } else { state.volume as f32 };
        draw_media_slider(
            vol_rect,
            level.clamp(0., 1.),
            None,
            (track_bg, buffered_fg, look.accent, fg),
            out,
        );
    }
}

fn draw_play_pause_icon(btn: Rect, paused: bool, color: Rgba, out: &mut Vec<Shape>) {
    let side = (btn.width.min(btn.height) * 0.52).max(8.);
    let cx = btn.x + btn.width * 0.5;
    let cy = btn.y + btn.height * 0.5;
    if !paused {
        let bar_w = (side * 0.28).max(2.2);
        let gap = (side * 0.24).max(2.);
        let top = cy - side * 0.5;
        out.push(fill(
            Rect::new(cx - gap * 0.5 - bar_w, top, bar_w, side),
            1.,
            color,
        ));
        out.push(fill(Rect::new(cx + gap * 0.5, top, bar_w, side), 1., color));
        return;
    }
    // Right-pointing play triangle approximated with horizontal slices (works identically in GPUI
    // and the software screenshot renderer).
    let steps = 7usize;
    let left = cx - side * 0.36;
    let slice_h = side / steps as f32;
    let half = (steps as f32 - 1.) * 0.5;
    for i in 0..steps {
        let dist = (i as f32 - half).abs() / (half + 0.5);
        let w = (side * 0.9 * (1. - dist)).max(1.5);
        let y = cy - side * 0.5 + i as f32 * slice_h;
        out.push(fill(Rect::new(left, y, w, slice_h + 0.4), 0.5, color));
    }
}

fn draw_mute_icon(btn: Rect, muted: bool, color: Rgba, out: &mut Vec<Shape>) {
    let side = (btn.width.min(btn.height) * 0.5).max(8.);
    let cx = btn.x + btn.width * 0.5;
    let cy = btn.y + btn.height * 0.5;
    let body = Rect::new(cx - side * 0.45, cy - side * 0.22, side * 0.3, side * 0.44);
    let cone = Rect::new(cx - side * 0.18, cy - side * 0.4, side * 0.3, side * 0.8);
    out.push(fill(body, 1., color));
    out.push(fill(cone, 1., color));
    if muted {
        let slash = [
            [cx - side * 0.45, cy - side * 0.45],
            [cx + side * 0.5, cy + side * 0.45],
        ];
        out.extend(squares(
            &slash,
            1.8,
            Rect::new(0., 0., 0., 0.),
            [0.92, 0.28, 0.28, 1.],
        ));
    } else {
        out.push(fill(
            Rect::new(cx + side * 0.24, cy - side * 0.24, 1.8, side * 0.48),
            1.,
            color,
        ));
        out.push(fill(
            Rect::new(cx + side * 0.44, cy - side * 0.38, 1.8, side * 0.76),
            1.,
            color,
        ));
    }
}

fn draw_media_slider(
    slot: Rect,
    ratio: f32,
    buffered: Option<f32>,
    (track_bg, buffered_fg, accent, thumb_fg): (Rgba, Rgba, Rgba, Rgba),
    out: &mut Vec<Shape>,
) {
    if slot.width < 12. {
        return;
    }
    let inset = MEDIA_THUMB_RADIUS.min(slot.width * 0.25);
    let track_x = slot.x + inset;
    let track_w = (slot.width - inset * 2.).max(1.);
    let track_h = 4.;
    let track_y = slot.y + (slot.height - track_h) * 0.5;
    out.push(fill(
        Rect::new(track_x, track_y, track_w, track_h),
        2.,
        track_bg,
    ));
    if let Some(buf) = buffered
        && buf > 0.
    {
        out.push(fill(
            Rect::new(track_x, track_y, track_w * buf.clamp(0., 1.), track_h),
            2.,
            buffered_fg,
        ));
    }
    let filled_w = track_w * ratio.clamp(0., 1.);
    if filled_w > 0. {
        out.push(fill(
            Rect::new(track_x, track_y, filled_w, track_h),
            2.,
            accent,
        ));
    }
    let thumb_d = MEDIA_THUMB_RADIUS * 2.;
    let thumb_x = track_x + filled_w - MEDIA_THUMB_RADIUS;
    let thumb_y = slot.y + (slot.height - thumb_d) * 0.5;
    out.push(fill(
        Rect::new(thumb_x, thumb_y, thumb_d, thumb_d),
        MEDIA_THUMB_RADIUS,
        thumb_fg,
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    use verve_layout::DisplayList;

    fn shapes(kind: ControlKind) -> Vec<Shape> {
        let look = ControlLook {
            accent: [0., 0.4, 1., 1.],
            color: [0., 0., 0., 1.],
            caret: [0., 0., 0., 1.],
            disabled: false,
            dark: false,
        };
        shapes_with(kind, look)
    }

    fn shapes_with(kind: ControlKind, look: ControlLook) -> Vec<Shape> {
        let list = DisplayList {
            items: vec![PaintItem::Control(Box::new(verve_layout::ControlItem {
                node: 3,
                bounds: Rect::new(10., 20., 13., 13.),
                kind,
                look,
            }))]
            .into(),
            ..DisplayList::default()
        };
        let plan = crate::plan::plan(&list, &|_| None);
        plan.commands.into_iter().map(|c| c.shape).collect()
    }

    #[test]
    fn a_checked_box_is_the_accent_with_a_check_on_it() {
        let drawn = shapes(ControlKind::Checkbox {
            checked: true,
            indeterminate: false,
        });
        assert!(matches!(
            &drawn[0],
            Shape::Fill { paint: Paint::Solid(c), .. } if *c == [0., 0.4, 1., 1.]
        ));
        assert!(drawn.len() > 5, "the check is drawn: {}", drawn.len());
    }

    #[test]
    fn an_indeterminate_box_is_the_accent_with_one_dash_whatever_it_is_checked() {
        for checked in [false, true] {
            let drawn = shapes(ControlKind::Checkbox {
                checked,
                indeterminate: true,
            });
            assert_eq!(drawn.len(), 2, "a fill and a dash");
            assert!(matches!(
                &drawn[0],
                Shape::Fill { paint: Paint::Solid(c), .. } if *c == [0., 0.4, 1., 1.]
            ));
        }
    }

    #[test]
    fn an_unchecked_box_has_an_edge_and_nothing_inside() {
        let drawn = shapes(ControlKind::Checkbox {
            checked: false,
            indeterminate: false,
        });
        assert_eq!(drawn.len(), 2);
        assert!(matches!(drawn[1], Shape::Border { .. }));
    }

    #[test]
    fn a_caret_is_a_shape_the_shell_can_blink() {
        let drawn = shapes(ControlKind::TextField {
            caret: Some(Rect::new(14., 21., 0., 15.)),
            marked: Vec::new(),
            multiline: false,
            focused: true,
        });
        assert_eq!(
            drawn,
            [Shape::Caret {
                bounds: Rect::new(14., 21., 1., 15.),
                color: [0., 0., 0., 1.]
            }]
        );
    }

    #[test]
    fn the_caret_takes_the_caret_colour_and_the_composition_underline_the_text_colour() {
        let look = ControlLook {
            accent: [0., 0.4, 1., 1.],
            color: [0., 0., 0., 1.],
            caret: [1., 0., 0., 1.],
            disabled: false,
            dark: false,
        };
        let drawn = shapes_with(
            ControlKind::TextField {
                caret: Some(Rect::new(14., 21., 0., 15.)),
                marked: vec![Rect::new(4., 21., 10., 15.)],
                multiline: false,
                focused: true,
            },
            look,
        );
        assert!(matches!(
            &drawn[0],
            Shape::Fill { paint: Paint::Solid(c), .. } if *c == [0., 0., 0., 1.]
        ));
        assert!(matches!(&drawn[1], Shape::Caret { color, .. } if *color == [1., 0., 0., 1.]));
    }

    #[test]
    fn a_meter_is_green_at_its_optimum_and_red_two_regions_away() {
        let look = ControlLook {
            accent: [0., 0.4, 1., 1.],
            color: [0., 0., 0., 1.],
            caret: [0., 0., 0., 1.],
            disabled: false,
            dark: false,
        };
        let color_at = |value: f64| {
            let mut out = Vec::new();
            meter(
                Rect::new(0., 0., 80., 16.),
                [value, 0., 10., 3., 7., 9.],
                &look,
                &mut out,
            );
            match &out[1] {
                Shape::Fill {
                    paint: Paint::Solid(color),
                    ..
                } => *color,
                other => panic!("{other:?}"),
            }
        };
        assert_eq!(color_at(8.)[1], 0.627);
        assert_eq!(color_at(1.)[0], 0.8);
    }

    #[test]
    fn media_bar_lowers_to_pure_geometric_shapes_for_video_and_audio() {
        let state = MediaBarState {
            is_video: true,
            paused: true,
            muted: false,
            current_time: 2.5,
            duration: 10.,
            buffered_end: 5.,
            volume: 0.75,
        };
        let list = DisplayList {
            items: vec![PaintItem::Control(Box::new(verve_layout::ControlItem {
                node: 9,
                bounds: Rect::new(0., 0., 300., 150.),
                kind: ControlKind::MediaBar(state),
                look: ControlLook {
                    accent: [0., 0.46, 1., 1.],
                    color: [0., 0., 0., 1.],
                    caret: [0., 0., 0., 1.],
                    disabled: false,
                    dark: false,
                },
            }))]
            .into(),
            ..DisplayList::default()
        };
        let plan = crate::plan::plan(&list, &|_| None);
        assert!(plan.commands.len() >= 12, "expected full bar shapes");
    }

    #[test]
    fn dark_color_scheme_uses_dark_palettes_for_native_controls() {
        let dark_look = ControlLook {
            accent: [0.6, 0.784, 1., 1.],
            color: [1., 1., 1., 1.],
            caret: [1., 1., 1., 1.],
            disabled: false,
            dark: true,
        };
        // Unchecked checkbox uses dark surface & dark edge (not white).
        let cb = shapes_with(
            ControlKind::Checkbox {
                checked: false,
                indeterminate: false,
            },
            dark_look.clone(),
        );
        assert!(matches!(cb[0], Shape::Fill { paint: Paint::Solid(c), .. } if c == DARK_SURFACE));
        assert!(matches!(cb[1], Shape::Border { color, .. } if color == DARK_EDGE));

        // Checked checkbox on bright dark-mode accent draws dark checkmark ink.
        let cb_checked = shapes_with(
            ControlKind::Checkbox {
                checked: true,
                indeterminate: false,
            },
            dark_look.clone(),
        );
        assert!(matches!(
            cb_checked.last(),
            Some(Shape::Fill { paint: Paint::Solid(c), .. }) if *c == DARK_INK
        ));

        // Unchecked radio uses dark surface & dark edge.
        let rd = shapes_with(ControlKind::Radio { checked: false }, dark_look.clone());
        assert!(matches!(rd[0], Shape::Fill { paint: Paint::Solid(c), .. } if c == DARK_SURFACE));
        assert!(matches!(rd[1], Shape::Border { color, .. } if color == DARK_EDGE));

        // Range slider uses dark track.
        let rg = shapes_with(
            ControlKind::Range {
                min: 0.,
                max: 100.,
                value: 50.,
                run: SliderRun::Right,
            },
            dark_look.clone(),
        );
        assert!(matches!(rg[0], Shape::Fill { paint: Paint::Solid(c), .. } if c == DARK_TRACK));

        // Progress and meter bars use dark groove.
        let pg = shapes_with(
            ControlKind::Progress { value: Some(0.5) },
            dark_look.clone(),
        );
        assert!(matches!(pg[0], Shape::Fill { paint: Paint::Solid(c), .. } if c == DARK_GROOVE));
        let mt = shapes_with(
            ControlKind::Meter {
                value: 0.5,
                min: 0.,
                max: 1.,
                low: 0.2,
                high: 0.8,
                optimum: 0.5,
            },
            dark_look,
        );
        assert!(matches!(mt[0], Shape::Fill { paint: Paint::Solid(c), .. } if c == DARK_GROOVE));
    }
}
