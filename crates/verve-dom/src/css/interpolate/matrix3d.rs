//! W3C CSS Transforms Level 2 §11 4×4 matrix evaluation, 3D matrix decomposition, unit quaternion
//! SLERP (with extrapolation), and matrix recomposition.
//!
//! Matrices are stored in column-major order matching CSS `matrix3d(m0, m1, ..., m15)`:
//! column `c` row `r` lives at `m[c * 4 + r]`, translation is `(m[12], m[13], m[14])`, and
//! `perspective(d)` places `-1 / d` at `m[11]`.

use super::super::calc::{Metrics, length_calc_with_metrics};
use super::super::media::Environment;
use super::super::syntax::{css_words, function_parts, split_outside};
use super::super::transform::parse_angle_rad;
use super::measured;

pub(crate) type Mat4 = [f64; 16];
/// Unit quaternion `[x, y, z, w]`.
pub(crate) type Quat = [f64; 4];

pub(crate) const IDENTITY: Mat4 = [
    1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1.,
];

/// Decomposed components of a 4×4 CSS transform matrix (CSS Transforms 2 §11.1).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Decomposed3D {
    pub translate: [f64; 3],
    pub scale: [f64; 3],
    /// `[xy, xz, yz]` shear factors.
    pub skew: [f64; 3],
    pub perspective: [f64; 4],
    pub quat: Quat,
}

pub(crate) fn mul_mat4(a: Mat4, b: Mat4) -> Mat4 {
    let mut out = [0.; 16];
    for col in 0..4 {
        for row in 0..4 {
            out[col * 4 + row] = (0..4).map(|k| a[k * 4 + row] * b[col * 4 + k]).sum();
        }
    }
    out
}

pub(crate) fn quat_from_axis_angle(axis: [f64; 3], rad: f64) -> Quat {
    let len = (axis[0] * axis[0] + axis[1] * axis[1] + axis[2] * axis[2]).sqrt();
    if len <= 1e-12 || rad.abs() <= 1e-12 {
        return [0., 0., 0., 1.];
    }
    let (s, c) = (rad * 0.5).sin_cos();
    [axis[0] / len * s, axis[1] / len * s, axis[2] / len * s, c]
}

pub(crate) fn quat_mul(a: Quat, b: Quat) -> Quat {
    [
        a[3] * b[0] + a[0] * b[3] + a[1] * b[2] - a[2] * b[1],
        a[3] * b[1] - a[0] * b[2] + a[1] * b[3] + a[2] * b[0],
        a[3] * b[2] + a[0] * b[1] - a[1] * b[0] + a[2] * b[3],
        a[3] * b[3] - a[0] * b[0] - a[1] * b[1] - a[2] * b[2],
    ]
}

pub(crate) fn quat_to_axis_angle(q: Quat) -> ([f64; 3], f64) {
    let norm = (q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3]).sqrt();
    if norm <= 1e-12 {
        return ([0., 0., 1.], 0.);
    }
    let (mut x, mut y, mut z, mut w) = (q[0] / norm, q[1] / norm, q[2] / norm, q[3] / norm);
    if w < 0. {
        (x, y, z, w) = (-x, -y, -z, -w);
    }
    let sin_half = (x * x + y * y + z * z).sqrt();
    if sin_half <= 1e-9 {
        return ([0., 0., 1.], 0.);
    }
    let angle = 2. * sin_half.atan2(w);
    ([x / sin_half, y / sin_half, z / sin_half], angle)
}

/// Spherical linear interpolation between two unit quaternions, supporting extrapolation (`t < 0`
/// or `t > 1`) per CSS Transforms 2 §11.
pub(crate) fn quat_slerp(qa: Quat, mut qb: Quat, t: f64) -> Quat {
    let mut dot = qa[0] * qb[0] + qa[1] * qb[1] + qa[2] * qb[2] + qa[3] * qb[3];
    if dot < 0. {
        dot = -dot;
        qb = [-qb[0], -qb[1], -qb[2], -qb[3]];
    }
    let dot = dot.clamp(-1., 1.);
    let (wa, wb) = if 1. - dot < 1e-7 {
        (1. - t, t)
    } else {
        let theta = dot.acos();
        let sin_t = theta.sin();
        (((1. - t) * theta).sin() / sin_t, (t * theta).sin() / sin_t)
    };
    let out = [
        qa[0] * wa + qb[0] * wb,
        qa[1] * wa + qb[1] * wb,
        qa[2] * wa + qb[2] * wb,
        qa[3] * wa + qb[3] * wb,
    ];
    let len = (out[0] * out[0] + out[1] * out[1] + out[2] * out[2] + out[3] * out[3]).sqrt();
    if len > 1e-12 {
        [out[0] / len, out[1] / len, out[2] / len, out[3] / len]
    } else {
        [0., 0., 0., 1.]
    }
}

pub(crate) fn quat_to_mat4(q: Quat) -> Mat4 {
    let [x, y, z, w] = q;
    let mut m = IDENTITY;
    m[0] = 1. - 2. * (y * y + z * z);
    m[1] = 2. * (x * y + z * w);
    m[2] = 2. * (x * z - y * w);
    m[4] = 2. * (x * y - z * w);
    m[5] = 1. - 2. * (x * x + z * z);
    m[6] = 2. * (y * z + x * w);
    m[8] = 2. * (x * z + y * w);
    m[9] = 2. * (y * z - x * w);
    m[10] = 1. - 2. * (x * x + y * y);
    m
}

fn mat4_inverse(m: Mat4) -> Option<Mat4> {
    let mut a = [[0.0f64; 8]; 4];
    for col in 0..4 {
        for row in 0..4 {
            a[row][col] = m[col * 4 + row];
        }
        a[col][col + 4] = 1.;
    }
    for col in 0..4 {
        let mut pivot = col;
        let mut best = a[col][col].abs();
        for (r, row) in a.iter().enumerate().skip(col + 1) {
            if row[col].abs() > best {
                best = row[col].abs();
                pivot = r;
            }
        }
        if best < 1e-12 {
            return None;
        }
        a.swap(col, pivot);
        let div = a[col][col];
        for entry in &mut a[col] {
            *entry /= div;
        }
        let pivot_row = a[col];
        for (r, row) in a.iter_mut().enumerate() {
            if r == col {
                continue;
            }
            let factor = row[col];
            for (dst, &src) in row.iter_mut().zip(&pivot_row) {
                *dst -= factor * src;
            }
        }
    }
    let mut inv = [0.; 16];
    for col in 0..4 {
        for row in 0..4 {
            inv[col * 4 + row] = a[row][col + 4];
        }
    }
    Some(inv)
}

fn dot3(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross3(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn len3(v: [f64; 3]) -> f64 {
    dot3(v, v).sqrt()
}

fn rotation_quaternion(row: [[f64; 3]; 3]) -> [f64; 4] {
    // Extract unit quaternion matching `quat_to_mat4` (`row[col][r] = m[col * 4 + r]`).
    let trace = row[0][0] + row[1][1] + row[2][2];
    let quat = if trace > 0. {
        let s = (trace + 1.).sqrt() * 2.;
        [
            (row[1][2] - row[2][1]) / s,
            (row[2][0] - row[0][2]) / s,
            (row[0][1] - row[1][0]) / s,
            0.25 * s,
        ]
    } else if row[0][0] > row[1][1] && row[0][0] > row[2][2] {
        let s = (1. + row[0][0] - row[1][1] - row[2][2]).max(0.).sqrt() * 2.;
        [
            0.25 * s,
            (row[0][1] + row[1][0]) / s,
            (row[2][0] + row[0][2]) / s,
            (row[1][2] - row[2][1]) / s,
        ]
    } else if row[1][1] > row[2][2] {
        let s = (1. + row[1][1] - row[0][0] - row[2][2]).max(0.).sqrt() * 2.;
        [
            (row[0][1] + row[1][0]) / s,
            0.25 * s,
            (row[1][2] + row[2][1]) / s,
            (row[2][0] - row[0][2]) / s,
        ]
    } else {
        let s = (1. + row[2][2] - row[0][0] - row[1][1]).max(0.).sqrt() * 2.;
        [
            (row[2][0] + row[0][2]) / s,
            (row[1][2] + row[2][1]) / s,
            0.25 * s,
            (row[0][1] - row[1][0]) / s,
        ]
    };
    let qlen =
        (quat[0] * quat[0] + quat[1] * quat[1] + quat[2] * quat[2] + quat[3] * quat[3]).sqrt();
    if qlen > 1e-12 {
        [
            quat[0] / qlen,
            quat[1] / qlen,
            quat[2] / qlen,
            quat[3] / qlen,
        ]
    } else {
        [0., 0., 0., 1.]
    }
}

/// Decomposes a 4×4 column-major CSS transform matrix (CSS Transforms 2 §11.1).
pub(crate) fn decompose_3d(mut m: Mat4) -> Option<Decomposed3D> {
    if m[15].abs() < 1e-12 {
        return None;
    }
    let w = m[15];
    for entry in &mut m {
        *entry /= w;
    }
    let mut persp_mat = m;
    persp_mat[3] = 0.;
    persp_mat[7] = 0.;
    persp_mat[11] = 0.;
    persp_mat[15] = 1.;
    let inv_persp = mat4_inverse(persp_mat)?;
    let perspective = if m[3].abs() > 1e-12 || m[7].abs() > 1e-12 || m[11].abs() > 1e-12 {
        let rhs = [m[3], m[7], m[11], m[15]];
        // Multiply by transpose of inv_persp.
        let mut p = [0.; 4];
        for i in 0..4 {
            p[i] = (0..4).map(|k| inv_persp[i * 4 + k] * rhs[k]).sum();
        }
        p
    } else {
        [0., 0., 0., 1.]
    };
    let translate = [m[12], m[13], m[14]];
    let mut row = [[m[0], m[1], m[2]], [m[4], m[5], m[6]], [m[8], m[9], m[10]]];
    let mut sx = len3(row[0]);
    if sx > 1e-12 {
        row[0] = [row[0][0] / sx, row[0][1] / sx, row[0][2] / sx];
    }
    let mut skew_xy = dot3(row[0], row[1]);
    row[1] = [
        row[1][0] - row[0][0] * skew_xy,
        row[1][1] - row[0][1] * skew_xy,
        row[1][2] - row[0][2] * skew_xy,
    ];
    let mut sy = len3(row[1]);
    if sy > 1e-12 {
        row[1] = [row[1][0] / sy, row[1][1] / sy, row[1][2] / sy];
        skew_xy /= sy;
    }
    let mut skew_xz = dot3(row[0], row[2]);
    row[2] = [
        row[2][0] - row[0][0] * skew_xz,
        row[2][1] - row[0][1] * skew_xz,
        row[2][2] - row[0][2] * skew_xz,
    ];
    let mut skew_yz = dot3(row[1], row[2]);
    row[2] = [
        row[2][0] - row[1][0] * skew_yz,
        row[2][1] - row[1][1] * skew_yz,
        row[2][2] - row[1][2] * skew_yz,
    ];
    let mut sz = len3(row[2]);
    if sz > 1e-12 {
        row[2] = [row[2][0] / sz, row[2][1] / sz, row[2][2] / sz];
        skew_xz /= sz;
        skew_yz /= sz;
    }
    if dot3(row[0], cross3(row[1], row[2])) < 0. {
        sx = -sx;
        sy = -sy;
        sz = -sz;
        for r in &mut row {
            *r = [-r[0], -r[1], -r[2]];
        }
    }
    let quat = rotation_quaternion(row);
    Some(Decomposed3D {
        translate,
        scale: [sx, sy, sz],
        skew: [skew_xy, skew_xz, skew_yz],
        perspective,
        quat,
    })
}

/// Recomposes a 4×4 CSS transform matrix from its decomposed components (CSS Transforms 2 §11.2).
pub(crate) fn recompose_3d(d: Decomposed3D) -> Mat4 {
    let mut m = IDENTITY;
    m[3] = d.perspective[0];
    m[7] = d.perspective[1];
    m[11] = d.perspective[2];
    m[15] = d.perspective[3];

    for row in 0..4 {
        m[12 + row] +=
            m[row] * d.translate[0] + m[4 + row] * d.translate[1] + m[8 + row] * d.translate[2];
    }

    m = mul_mat4(m, quat_to_mat4(d.quat));

    if d.skew[2].abs() > 1e-12 {
        let mut s = IDENTITY;
        s[9] = d.skew[2];
        m = mul_mat4(m, s);
    }
    if d.skew[1].abs() > 1e-12 {
        let mut s = IDENTITY;
        s[8] = d.skew[1];
        m = mul_mat4(m, s);
    }
    if d.skew[0].abs() > 1e-12 {
        let mut s = IDENTITY;
        s[4] = d.skew[0];
        m = mul_mat4(m, s);
    }

    for row in 0..4 {
        m[row] *= d.scale[0];
        m[4 + row] *= d.scale[1];
        m[8 + row] *= d.scale[2];
    }
    m
}

pub(crate) fn is_planar_2d(m: &Mat4) -> bool {
    const EPS: f64 = 1e-6;
    m[2].abs() < EPS
        && m[3].abs() < EPS
        && m[6].abs() < EPS
        && m[7].abs() < EPS
        && m[8].abs() < EPS
        && m[9].abs() < EPS
        && (m[10] - 1.).abs() < EPS
        && m[11].abs() < EPS
        && m[14].abs() < EPS
        && (m[15] - 1.).abs() < EPS
}

pub(crate) fn format_mat4(m: Mat4) -> String {
    let fmt = |v: f64| {
        let clean = if v.abs() < 1e-9 { 0. } else { v };
        let rounded = (clean * 1e6).round() / 1e6;
        let clean = if rounded == 0. { 0. } else { rounded };
        let s = format!("{clean:.6}");
        s.trim_end_matches('0').trim_end_matches('.').to_owned()
    };
    if is_planar_2d(&m) {
        format!(
            "matrix({}, {}, {}, {}, {}, {})",
            fmt(m[0]),
            fmt(m[1]),
            fmt(m[4]),
            fmt(m[5]),
            fmt(m[12]),
            fmt(m[13])
        )
    } else {
        let entries: Vec<String> = m.iter().map(|&v| fmt(v)).collect();
        format!("matrix3d({})", entries.join(", "))
    }
}

fn parse_scale(arg: &str) -> Option<f64> {
    let t = arg.trim();
    if let Some(pct) = t.strip_suffix('%') {
        pct.trim().parse::<f64>().ok().map(|p| p / 100.)
    } else {
        t.parse::<f64>().ok()
    }
}

fn parse_len(arg: &str, basis: Option<f64>, font_size: f32, root_font: f32) -> Option<f64> {
    let t = arg.trim();
    if let Some((v, unit)) = measured(t) {
        return match unit {
            "px" => Some(f64::from(v)),
            "" if v == 0. => Some(0.),
            "%" => basis.map(|b| f64::from(v) / 100. * b),
            _ => {
                let c = length_calc_with_metrics(
                    t,
                    Metrics::from_fonts(font_size, root_font),
                    &Environment::default(),
                )?;
                if c.has_percent {
                    basis.map(|b| f64::from(c.px) + f64::from(c.percent) / 100. * b)
                } else {
                    Some(f64::from(c.px))
                }
            }
        };
    }
    let c = length_calc_with_metrics(
        t,
        Metrics::from_fonts(font_size, root_font),
        &Environment::default(),
    )?;
    if c.has_percent {
        basis.map(|b| f64::from(c.px) + f64::from(c.percent) / 100. * b)
    } else {
        Some(f64::from(c.px))
    }
}

fn parse_angle_rad_f64(text: &str) -> Option<f64> {
    let t = text.trim();
    if t == "0" {
        return Some(0.);
    }
    let lower = t.to_ascii_lowercase();
    if let Some(v) = lower.strip_suffix("deg") {
        v.trim()
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite())
            .map(f64::to_radians)
    } else if let Some(v) = lower.strip_suffix("rad") {
        v.trim().parse::<f64>().ok().filter(|n| n.is_finite())
    } else if let Some(v) = lower.strip_suffix("grad") {
        v.trim()
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite())
            .map(|g| g * std::f64::consts::PI / 200.)
    } else if let Some(v) = lower.strip_suffix("turn") {
        v.trim()
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite())
            .map(|n| n * std::f64::consts::TAU)
    } else {
        parse_angle_rad(t).map(f64::from)
    }
}

fn translation_or_scale_matrix(
    name: &str,
    args: &[String],
    box_size: Option<[f64; 2]>,
    font_size: f32,
    root_font: f32,
) -> Option<Mat4> {
    let lx = |i: usize| parse_len(args.get(i)?, box_size.map(|s| s[0]), font_size, root_font);
    let ly = |i: usize| parse_len(args.get(i)?, box_size.map(|s| s[1]), font_size, root_font);
    let lz = |i: usize| parse_len(args.get(i)?, None, font_size, root_font);
    let sc = |i: usize| parse_scale(args.get(i)?);
    let mut m = IDENTITY;
    match name {
        "translate" => {
            m[12] = lx(0)?;
            m[13] = if args.len() > 1 { ly(1)? } else { 0. };
        }
        "translatex" => m[12] = lx(0)?,
        "translatey" => m[13] = ly(0)?,
        "translatez" => m[14] = lz(0)?,
        "translate3d" => {
            m[12] = lx(0)?;
            m[13] = ly(1)?;
            m[14] = lz(2)?;
        }
        "scale" => {
            let sx = sc(0)?;
            let sy = if args.len() > 1 { sc(1)? } else { sx };
            m[0] = sx;
            m[5] = sy;
        }
        "scalex" => m[0] = sc(0)?,
        "scaley" => m[5] = sc(0)?,
        "scalez" => m[10] = sc(0)?,
        "scale3d" => {
            m[0] = sc(0)?;
            m[5] = sc(1)?;
            m[10] = sc(2)?;
        }
        _ => return None,
    }
    Some(m)
}

fn eval_fn_4x4(
    name: &str,
    args: &[String],
    box_size: Option<[f64; 2]>,
    font_size: f32,
    root_font: f32,
) -> Option<Mat4> {
    let lower = name.to_ascii_lowercase();
    let num = |i: usize| {
        args.get(i)?
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite())
    };
    let ang = |i: usize| parse_angle_rad_f64(args.get(i)?);
    let lz = |i: usize| parse_len(args.get(i)?, None, font_size, root_font);
    let mut m = IDENTITY;
    match lower.as_str() {
        "rotate" | "rotatez" => {
            let (s, c) = ang(0)?.sin_cos();
            m[0] = c;
            m[1] = s;
            m[4] = -s;
            m[5] = c;
        }
        "rotatex" => {
            let (s, c) = ang(0)?.sin_cos();
            m[5] = c;
            m[6] = s;
            m[9] = -s;
            m[10] = c;
        }
        "rotatey" => {
            let (s, c) = ang(0)?.sin_cos();
            m[0] = c;
            m[2] = -s;
            m[8] = s;
            m[10] = c;
        }
        "rotate3d" => {
            let q = quat_from_axis_angle([num(0)?, num(1)?, num(2)?], ang(3)?);
            return Some(quat_to_mat4(q));
        }
        "skewx" => m[4] = ang(0)?.tan(),
        "skewy" => m[1] = ang(0)?.tan(),
        "skew" => {
            m[4] = ang(0)?.tan();
            if args.len() > 1 {
                m[1] = ang(1)?.tan();
            }
        }
        "perspective" => {
            let raw = args.first()?.trim();
            if !raw.eq_ignore_ascii_case("none") {
                let d = lz(0)?;
                // Per CSS Transforms 2 §13, values <= 0 clamp to a tiny positive distance (or 1px
                // if <= 0); perspective(0px) behaves like perspective(1px) in matrix evaluation.
                let eff = d.max(1.);
                m[11] = -1. / eff;
            }
        }
        "matrix" if args.len() == 6 => {
            m[0] = num(0)?;
            m[1] = num(1)?;
            m[4] = num(2)?;
            m[5] = num(3)?;
            m[12] = num(4)?;
            m[13] = num(5)?;
        }
        "matrix3d" if args.len() == 16 => {
            for (i, slot) in m.iter_mut().enumerate() {
                *slot = num(i)?;
            }
        }
        _ => return translation_or_scale_matrix(&lower, args, box_size, font_size, root_font),
    }
    Some(m)
}

/// Evaluates a CSS `transform` list into a column-major 4×4 matrix. When `box_size` is `None`,
/// percentage translations return `None` so callers fall back to percentage-preserving paths.
pub(crate) fn eval_transform_4x4(
    text: &str,
    box_size: Option<[f64; 2]>,
    font_size: f32,
    root_font: f32,
) -> Option<Mat4> {
    let trimmed = text.trim();
    if trimmed.eq_ignore_ascii_case("none") {
        return Some(IDENTITY);
    }
    let words = css_words(trimmed);
    if words.is_empty() {
        return None;
    }
    let mut acc = IDENTITY;
    for word in words {
        let (name, args_str) = function_parts(word)?;
        let args = split_outside(args_str, ',');
        acc = mul_mat4(
            acc,
            eval_fn_4x4(name, &args, box_size, font_size, root_font)?,
        );
    }
    Some(acc)
}

/// Interpolates two 4×4 transform matrices via CSS Transforms 2 §11 decomposition.
pub(crate) fn interpolate_mat4(ma: Mat4, mb: Mat4, t: f64) -> Option<String> {
    let da = decompose_3d(ma)?;
    let db = decompose_3d(mb)?;
    let lerp = |a: f64, b: f64| a + (b - a) * t;
    let out = recompose_3d(Decomposed3D {
        translate: [
            lerp(da.translate[0], db.translate[0]),
            lerp(da.translate[1], db.translate[1]),
            lerp(da.translate[2], db.translate[2]),
        ],
        scale: [
            lerp(da.scale[0], db.scale[0]),
            lerp(da.scale[1], db.scale[1]),
            lerp(da.scale[2], db.scale[2]),
        ],
        skew: [
            lerp(da.skew[0], db.skew[0]),
            lerp(da.skew[1], db.skew[1]),
            lerp(da.skew[2], db.skew[2]),
        ],
        perspective: [
            lerp(da.perspective[0], db.perspective[0]),
            lerp(da.perspective[1], db.perspective[1]),
            lerp(da.perspective[2], db.perspective[2]),
            lerp(da.perspective[3], db.perspective[3]),
        ],
        quat: quat_slerp(da.quat, db.quat, t),
    });
    Some(format_mat4(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decompose_and_recompose_roundtrip_3d_and_perspective() {
        for expr in [
            "matrix(0, 7, -1, 0, 6, 0)",
            "perspective(400px)",
            "translate3d(10px, -20px, 30px) rotateX(45deg) scale3d(2, 0.5, 1.5)",
            "rotate3d(1, 2, 3, 60deg) skewX(20deg)",
        ] {
            let m = eval_transform_4x4(expr, Some([100., 100.]), 16., 16.).expect(expr);
            let d = decompose_3d(m).expect(expr);
            let r = recompose_3d(d);
            for i in 0..16 {
                assert!(
                    (m[i] - r[i]).abs() < 1e-4,
                    "{expr} mismatch at [{i}]: got {} want {}",
                    r[i],
                    m[i]
                );
            }
        }
    }

    #[test]
    fn perspective_interpolation_interpolates_reciprocal() {
        let a = eval_transform_4x4("perspective(400px)", None, 16., 16.).expect("a");
        let b = eval_transform_4x4("perspective(500px)", None, 16., 16.).expect("b");
        let mid = interpolate_mat4(a, b, 0.5).expect("mid");
        assert!(mid.starts_with("matrix3d("), "got {mid}");
        // -1/400 = -0.0025, -1/500 = -0.002, midpoint = -0.00225
        assert!(
            mid.contains("-0.00225") || mid.contains("-0.0023"),
            "got {mid}"
        );
    }
}
