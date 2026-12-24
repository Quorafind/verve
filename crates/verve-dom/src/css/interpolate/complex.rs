//! Property-specific CSS value interpolators (CSS Transitions / Transforms / Filter Effects):
//! shadows (`box-shadow` / `text-shadow`), individual transform properties (`translate` / `scale` /
//! `rotate`), 2D matrix decomposition fallback for `transform`, and filter list padding.

use super::super::color::{color, srgb_text};
use super::super::syntax::{css_words, decimal, function_parts, split_outside, split_trimmed};
use super::super::transform::parse_angle_rad;
use super::{angle_measure, identity, measure, measured, mixed_px_percent, structure, tint};

/// Dispatches property-specific interpolation before falling back to generic [`super::interpolate`].
pub(super) fn interpolate_special(property: &str, from: &str, to: &str, t: f32) -> Option<String> {
    match property {
        "box-shadow" => interpolate_shadows(from, to, t, true),
        "text-shadow" => interpolate_shadows(from, to, t, false),
        "scale" => interpolate_scale(from, to, t),
        "translate" => interpolate_translate(from, to, t),
        "rotate" => interpolate_rotate(from, to, t),
        "transform" => interpolate_transform(from, to, t),
        "filter" | "backdrop-filter" => interpolate_filters(from, to, t),
        _ => None,
    }
}

/// Whether `property` has a specialized interpolator that handles `(from, to)`.
pub(super) fn can_interpolate_special(property: &str, from: &str, to: &str) -> bool {
    interpolate_special(property, from, to, 0.5).is_some()
}

#[derive(Clone, Debug)]
struct Shadow<'a> {
    inset: bool,
    x: &'a str,
    y: &'a str,
    blur: &'a str,
    spread: &'a str,
    color: [f32; 4],
}

fn parse_shadow(text: &str, allow_inset_spread: bool) -> Option<Shadow<'_>> {
    let mut inset = false;
    let mut col: Option<[f32; 4]> = None;
    let mut lengths: Vec<&str> = Vec::with_capacity(4);
    for word in css_words(text) {
        if allow_inset_spread && word.eq_ignore_ascii_case("inset") {
            if inset {
                return None;
            }
            inset = true;
        } else if let Some(rgba) = color(word) {
            if col.is_some() {
                return None;
            }
            col = Some(rgba);
        } else if measured(word).is_some() {
            lengths.push(word);
        } else {
            return None;
        }
    }
    let max_len = if allow_inset_spread { 4 } else { 3 };
    if lengths.len() < 2 || lengths.len() > max_len {
        return None;
    }
    Some(Shadow {
        inset,
        x: lengths[0],
        y: lengths[1],
        blur: lengths.get(2).copied().unwrap_or("0px"),
        spread: lengths.get(3).copied().unwrap_or("0px"),
        color: col.unwrap_or([0., 0., 0., 1.]),
    })
}

fn parse_shadow_list(text: &str, allow_inset_spread: bool) -> Option<Vec<Shadow<'_>>> {
    let trimmed = text.trim();
    if trimmed.eq_ignore_ascii_case("none") {
        return Some(Vec::new());
    }
    split_trimmed(trimmed, ',')
        .into_iter()
        .map(|part| parse_shadow(part, allow_inset_spread))
        .collect()
}

fn lerp_len(a: &str, b: &str, t: f32) -> Option<String> {
    if a == b {
        return Some(a.to_owned());
    }
    measure(a, b, t).or_else(|| mixed_px_percent(a, b, t))
}

fn lerp_shadow(a: &Shadow<'_>, b: &Shadow<'_>, t: f32, has_spread: bool) -> Option<String> {
    if a.inset != b.inset {
        return None;
    }
    let x = lerp_len(a.x, b.x, t)?;
    let y = lerp_len(a.y, b.y, t)?;
    let blur = lerp_len(a.blur, b.blur, t)?;
    let alpha = a.color[3] + (b.color[3] - a.color[3]) * t;
    let col = if alpha.abs() < 1e-6 {
        srgb_text(0., 0., 0., 0.)
    } else {
        // Premultiplied sRGB interpolation prevents transparent zero-shadows from muddying color.
        let ch = |i: usize| {
            let pa = a.color[i] * a.color[3];
            let pb = b.color[i] * b.color[3];
            ((pa + (pb - pa) * t) / alpha).clamp(0., 1.)
        };
        srgb_text(ch(0), ch(1), ch(2), alpha.clamp(0., 1.))
    };
    if has_spread {
        let spread = lerp_len(a.spread, b.spread, t)?;
        let suffix = if a.inset { " inset" } else { "" };
        Some(format!("{col} {x} {y} {blur} {spread}{suffix}"))
    } else {
        Some(format!("{col} {x} {y} {blur}"))
    }
}

fn interpolate_shadows(from: &str, to: &str, t: f32, has_spread: bool) -> Option<String> {
    let a = parse_shadow_list(from, has_spread)?;
    let b = parse_shadow_list(to, has_spread)?;
    let count = a.len().max(b.len());
    if count == 0 {
        return Some("none".to_owned());
    }
    let zero = |inset: bool| Shadow {
        inset,
        x: "0px",
        y: "0px",
        blur: "0px",
        spread: "0px",
        color: [0., 0., 0., 0.],
    };
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let out_layer = match (a.get(i), b.get(i)) {
            (Some(sa), Some(sb)) => lerp_shadow(sa, sb, t, has_spread)?,
            (Some(sa), None) => lerp_shadow(sa, &zero(sa.inset), t, has_spread)?,
            (None, Some(sb)) => lerp_shadow(&zero(sb.inset), sb, t, has_spread)?,
            (None, None) => unreachable!(),
        };
        out.push(out_layer);
    }
    Some(out.join(", "))
}

fn parse_scale_factor(word: &str) -> Option<f32> {
    if let Some(pct) = word.strip_suffix('%') {
        pct.parse::<f32>().ok().map(|p| p / 100.)
    } else {
        word.parse::<f32>().ok()
    }
}

fn parse_scale_triple(text: &str) -> Option<[f32; 3]> {
    let trimmed = text.trim();
    if trimmed.eq_ignore_ascii_case("none") {
        return Some([1., 1., 1.]);
    }
    let words = css_words(trimmed);
    match words.as_slice() {
        [x] => {
            let v = parse_scale_factor(x)?;
            Some([v, v, 1.])
        }
        [x, y] => Some([parse_scale_factor(x)?, parse_scale_factor(y)?, 1.]),
        [x, y, z] => Some([
            parse_scale_factor(x)?,
            parse_scale_factor(y)?,
            parse_scale_factor(z)?,
        ]),
        _ => None,
    }
}

fn interpolate_scale(from: &str, to: &str, t: f32) -> Option<String> {
    if from.trim().eq_ignore_ascii_case("none") && to.trim().eq_ignore_ascii_case("none") {
        return Some("none".to_owned());
    }
    let a = parse_scale_triple(from)?;
    let b = parse_scale_triple(to)?;
    let sx = a[0] + (b[0] - a[0]) * t;
    let sy = a[1] + (b[1] - a[1]) * t;
    let sz = a[2] + (b[2] - a[2]) * t;
    if (sz - 1.).abs() > 1e-5 {
        Some(format!("{} {} {}", decimal(sx), decimal(sy), decimal(sz)))
    } else if (sx - sy).abs() < 1e-5 {
        Some(decimal(sx))
    } else {
        Some(format!("{} {}", decimal(sx), decimal(sy)))
    }
}

fn parse_translate_triple(text: &str) -> Option<[&str; 3]> {
    let trimmed = text.trim();
    if trimmed.eq_ignore_ascii_case("none") {
        return Some(["0px", "0px", "0px"]);
    }
    let words = css_words(trimmed);
    match words.as_slice() {
        [x] => Some([x, "0px", "0px"]),
        [x, y] => Some([x, y, "0px"]),
        [x, y, z] => Some([x, y, z]),
        _ => None,
    }
}

fn is_zero_px(s: &str) -> bool {
    matches!(s.trim(), "0" | "0px" | "-0px")
}

fn interpolate_translate(from: &str, to: &str, t: f32) -> Option<String> {
    if from.trim().eq_ignore_ascii_case("none") && to.trim().eq_ignore_ascii_case("none") {
        return Some("none".to_owned());
    }
    let a = parse_translate_triple(from)?;
    let b = parse_translate_triple(to)?;
    let x = lerp_len(a[0], b[0], t)?;
    let y = lerp_len(a[1], b[1], t)?;
    let z = lerp_len(a[2], b[2], t)?;
    if !is_zero_px(&z) {
        Some(format!("{x} {y} {z}"))
    } else if is_zero_px(&y) {
        Some(x)
    } else {
        Some(format!("{x} {y}"))
    }
}

fn parse_rotate_axis_angle(text: &str) -> Option<([f32; 3], f32)> {
    let trimmed = text.trim();
    if trimmed.eq_ignore_ascii_case("none") {
        return Some(([0., 0., 1.], 0.));
    }
    let words = css_words(trimmed);
    match words.as_slice() {
        [ang] => Some(([0., 0., 1.], parse_angle_rad(ang)?.to_degrees())),
        [axis, ang] => {
            let deg = parse_angle_rad(ang)?.to_degrees();
            match axis.to_ascii_lowercase().as_str() {
                "x" => Some(([1., 0., 0.], deg)),
                "y" => Some(([0., 1., 0.], deg)),
                "z" => Some(([0., 0., 1.], deg)),
                _ => None,
            }
        }
        [x, y, z, ang] => {
            let vx = x.parse::<f32>().ok()?;
            let vy = y.parse::<f32>().ok()?;
            let vz = z.parse::<f32>().ok()?;
            let len = (vx * vx + vy * vy + vz * vz).sqrt();
            let axis = if len > 1e-6 {
                [vx / len, vy / len, vz / len]
            } else {
                [0., 0., 1.]
            };
            Some((axis, parse_angle_rad(ang)?.to_degrees()))
        }
        _ => None,
    }
}

fn interpolate_rotate(from: &str, to: &str, t: f32) -> Option<String> {
    if from.trim().eq_ignore_ascii_case("none") && to.trim().eq_ignore_ascii_case("none") {
        return Some("none".to_owned());
    }
    let (ax_a, deg_a) = parse_rotate_axis_angle(from)?;
    let (ax_b, deg_b) = parse_rotate_axis_angle(to)?;
    let is_z = |ax: [f32; 3]| ax[0].abs() < 1e-5 && ax[1].abs() < 1e-5 && (ax[2] - 1.).abs() < 1e-5;
    if is_z(ax_a) && is_z(ax_b) {
        let deg = deg_a + (deg_b - deg_a) * t;
        return Some(format!("{}deg", decimal(deg)));
    }
    let same_axis = (ax_a[0] - ax_b[0]).abs() < 1e-4
        && (ax_a[1] - ax_b[1]).abs() < 1e-4
        && (ax_a[2] - ax_b[2]).abs() < 1e-4;
    if same_axis || deg_a.abs() < 1e-5 || deg_b.abs() < 1e-5 {
        let axis = if deg_a.abs() < 1e-5 { ax_b } else { ax_a };
        let deg = deg_a + (deg_b - deg_a) * t;
        if is_z(axis) {
            return Some(format!("{}deg", decimal(deg)));
        }
        return Some(format!(
            "{} {} {} {}deg",
            decimal(axis[0]),
            decimal(axis[1]),
            decimal(axis[2]),
            decimal(deg)
        ));
    }
    None
}

fn interpolate_transform(from: &str, to: &str, t: f32) -> Option<String> {
    // Fast path: preserve percentage-bearing transforms when the function lists align.
    if let Some(aligned) = structure(from, to, t) {
        return Some(aligned);
    }
    let ma = eval_transform_2d(from)?;
    let mb = eval_transform_2d(to)?;
    let da = decompose_2d(ma);
    let db = decompose_2d(mb);
    let mut delta_angle = db.angle - da.angle;
    if delta_angle > std::f32::consts::PI {
        delta_angle -= std::f32::consts::TAU;
    } else if delta_angle < -std::f32::consts::PI {
        delta_angle += std::f32::consts::TAU;
    }
    let out = recompose_2d(Decomposed2D {
        tx: da.tx + (db.tx - da.tx) * t,
        ty: da.ty + (db.ty - da.ty) * t,
        sx: da.sx + (db.sx - da.sx) * t,
        sy: da.sy + (db.sy - da.sy) * t,
        skew_x: da.skew_x + (db.skew_x - da.skew_x) * t,
        angle: da.angle + delta_angle * t,
    });
    Some(format!(
        "matrix({}, {}, {}, {}, {}, {})",
        decimal(out[0]),
        decimal(out[1]),
        decimal(out[2]),
        decimal(out[3]),
        decimal(out[4]),
        decimal(out[5]),
    ))
}

#[derive(Clone, Copy)]
struct Decomposed2D {
    tx: f32,
    ty: f32,
    sx: f32,
    sy: f32,
    skew_x: f32,
    angle: f32,
}

fn mul_2d(a: [f32; 6], b: [f32; 6]) -> [f32; 6] {
    [
        a[0] * b[0] + a[2] * b[1],
        a[1] * b[0] + a[3] * b[1],
        a[0] * b[2] + a[2] * b[3],
        a[1] * b[2] + a[3] * b[3],
        a[0] * b[4] + a[2] * b[5] + a[4],
        a[1] * b[4] + a[3] * b[5] + a[5],
    ]
}

fn parse_px(arg: &str) -> Option<f32> {
    let (v, unit) = measured(arg.trim())?;
    match unit {
        "px" => Some(v),
        "" if v == 0. => Some(0.),
        _ => None,
    }
}

fn eval_transform_fn(name: &str, args: &[String]) -> Option<[f32; 6]> {
    let lower = name.to_ascii_lowercase();
    let num = |i: usize| args.get(i)?.trim().parse::<f32>().ok();
    let px = |i: usize| parse_px(args.get(i)?);
    let ang = |i: usize| parse_angle_rad(args.get(i)?);
    let scale_val = |i: usize| parse_scale_factor(args.get(i)?.trim());
    Some(match lower.as_str() {
        "translate" => [
            1.,
            0.,
            0.,
            1.,
            px(0)?,
            args.get(1).map_or(Some(0.), |s| parse_px(s))?,
        ],
        "translatex" => [1., 0., 0., 1., px(0)?, 0.],
        "translatey" => [1., 0., 0., 1., 0., px(0)?],
        "translate3d" => {
            if px(2)?.abs() > 1e-4 {
                return None;
            }
            [1., 0., 0., 1., px(0)?, px(1)?]
        }
        "scale" => {
            let sx = scale_val(0)?;
            let sy = args
                .get(1)
                .map_or(Some(sx), |s| parse_scale_factor(s.trim()))?;
            [sx, 0., 0., sy, 0., 0.]
        }
        "scalex" => [scale_val(0)?, 0., 0., 1., 0., 0.],
        "scaley" => [1., 0., 0., scale_val(0)?, 0., 0.],
        "scale3d" => {
            if (scale_val(2)? - 1.).abs() > 1e-4 {
                return None;
            }
            [scale_val(0)?, 0., 0., scale_val(1)?, 0., 0.]
        }
        "rotate" | "rotatez" => {
            let (s, c) = ang(0)?.sin_cos();
            [c, s, -s, c, 0., 0.]
        }
        "skewx" => [1., 0., ang(0)?.tan(), 1., 0., 0.],
        "skewy" => [1., ang(0)?.tan(), 0., 1., 0., 0.],
        "skew" => [
            1.,
            args.get(1).map_or(Some(0.), |s| parse_angle_rad(s))?.tan(),
            ang(0)?.tan(),
            1.,
            0.,
            0.,
        ],
        "matrix" if args.len() == 6 => [num(0)?, num(1)?, num(2)?, num(3)?, num(4)?, num(5)?],
        "matrix3d" if args.len() == 16 => {
            // Accept planar 2D matrix3d entries only.
            let m: Vec<f32> = (0..16).map(num).collect::<Option<_>>()?;
            let planar = m[2].abs() < 1e-5
                && m[3].abs() < 1e-5
                && m[6].abs() < 1e-5
                && m[7].abs() < 1e-5
                && (m[10] - 1.).abs() < 1e-5
                && m[14].abs() < 1e-5
                && (m[15] - 1.).abs() < 1e-5;
            if !planar {
                return None;
            }
            [m[0], m[1], m[4], m[5], m[12], m[13]]
        }
        _ => return None,
    })
}

fn eval_transform_2d(text: &str) -> Option<[f32; 6]> {
    let trimmed = text.trim();
    if trimmed.eq_ignore_ascii_case("none") {
        return Some([1., 0., 0., 1., 0., 0.]);
    }
    let mut acc = [1., 0., 0., 1., 0., 0.];
    let words = css_words(trimmed);
    if words.is_empty() {
        return None;
    }
    for word in words {
        let (name, args_str) = function_parts(word)?;
        let args = split_outside(args_str, ',');
        acc = mul_2d(acc, eval_transform_fn(name, &args)?);
    }
    Some(acc)
}

/// CSS Transforms 1 §20 2D matrix decomposition.
fn decompose_2d(m: [f32; 6]) -> Decomposed2D {
    let (mut row0, mut row1) = ([m[0], m[1]], [m[2], m[3]]);
    let mut sx = (row0[0] * row0[0] + row0[1] * row0[1]).sqrt();
    if sx > 1e-6 {
        row0[0] /= sx;
        row0[1] /= sx;
    }
    let mut skew_x = row0[0] * row1[0] + row0[1] * row1[1];
    row1[0] -= row0[0] * skew_x;
    row1[1] -= row0[1] * skew_x;
    let mut sy = (row1[0] * row1[0] + row1[1] * row1[1]).sqrt();
    if sy > 1e-6 {
        row1[0] /= sy;
        row1[1] /= sy;
        skew_x /= sy;
    }
    if row0[0] * row1[1] - row0[1] * row1[0] < 0. {
        if row0[0] < row1[1] {
            sx = -sx;
            row0 = [-row0[0], -row0[1]];
        } else {
            sy = -sy;
            row1 = [-row1[0], -row1[1]];
        }
    }
    let _ = row1;
    let angle = row0[1].atan2(row0[0]);
    Decomposed2D {
        tx: m[4],
        ty: m[5],
        sx,
        sy,
        skew_x,
        angle,
    }
}

fn recompose_2d(d: Decomposed2D) -> [f32; 6] {
    let (s, c) = d.angle.sin_cos();
    let rot = [c, s, -s, c, d.tx, d.ty];
    let skew = [1., 0., d.skew_x, 1., 0., 0.];
    let scale = [d.sx, 0., 0., d.sy, 0., 0.];
    mul_2d(mul_2d(rot, skew), scale)
}

fn lerp_filter_fn(a: &str, b: &str, t: f32) -> Option<String> {
    let ((na, ia), (nb, ib)) = (function_parts(a)?, function_parts(b)?);
    if !na.eq_ignore_ascii_case(nb) {
        return None;
    }
    if na.eq_ignore_ascii_case("drop-shadow") {
        let sa = parse_shadow(ia, false)?;
        let sb = parse_shadow(ib, false)?;
        return Some(format!("drop-shadow({})", lerp_shadow(&sa, &sb, t, false)?));
    }
    let inner = structure(ia, ib, t)
        .or_else(|| angle_measure(ia, ib, t))
        .or_else(|| measure(ia, ib, t))
        .or_else(|| tint(ia, ib, t))?;
    Some(format!("{na}({inner})"))
}

fn filter_words(s: &str) -> Vec<&str> {
    let trimmed = s.trim();
    if trimmed.eq_ignore_ascii_case("none") {
        Vec::new()
    } else {
        css_words(trimmed)
    }
}

fn interpolate_filters(from: &str, to: &str, t: f32) -> Option<String> {
    let (a, b) = (filter_words(from), filter_words(to));
    let count = a.len().max(b.len());
    if count == 0 {
        return Some("none".to_owned());
    }
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let step = match (a.get(i), b.get(i)) {
            (Some(fa), Some(fb)) => lerp_filter_fn(fa, fb, t)?,
            (Some(fa), None) => lerp_filter_fn(fa, &identity(fa)?, t)?,
            (None, Some(fb)) => lerp_filter_fn(&identity(fb)?, fb, t)?,
            (None, None) => unreachable!(),
        };
        out.push(step);
    }
    Some(out.join(" "))
}
