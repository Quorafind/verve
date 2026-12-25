//! `transform`, `translate`, `rotate`, `scale`, `transform-origin`: full 2D affine transforms.
//!
//! Pure translations are folded directly into box positions (fast path). Non-translation 2D
//! transforms (`scale`, `rotate`, `skew`, `matrix`) resolve to a 2D affine matrix around
//! `transform-origin`, update viewport bounding boxes (`placed.rect`), emit `PushTransform` /
//! `PopTransform` in the display list, and participate in inverse-transformed hit testing.

use verve_dom::Rect;
pub use verve_dom::css::Mat4;
use verve_dom::css::{LengthCalc, TransformFunction, length_calc, parse_angle_rad, transform_list};

use crate::value::{Units, words};

/// Standard CSS 2D affine matrix `matrix(a, b, c, d, e, f)`:
/// `x' = a*x + c*y + e`, `y' = b*x + d*y + f`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Affine2D {
    pub m: [f32; 6],
}

impl Default for Affine2D {
    fn default() -> Self {
        Self::IDENTITY
    }
}

impl Affine2D {
    pub const IDENTITY: Self = Self {
        m: [1., 0., 0., 1., 0., 0.],
    };

    pub const fn translate(tx: f32, ty: f32) -> Self {
        Self {
            m: [1., 0., 0., 1., tx, ty],
        }
    }

    pub const fn scale(sx: f32, sy: f32) -> Self {
        Self {
            m: [sx, 0., 0., sy, 0., 0.],
        }
    }

    pub fn rotate(rad: f32) -> Self {
        let (s, c) = rad.sin_cos();
        Self {
            m: [c, s, -s, c, 0., 0.],
        }
    }

    pub fn skew(ax: f32, ay: f32) -> Self {
        Self {
            m: [1., ay.tan(), ax.tan(), 1., 0., 0.],
        }
    }

    pub fn is_identity(self) -> bool {
        const EPS: f32 = 1e-5;
        (self.m[0] - 1.).abs() < EPS
            && self.m[1].abs() < EPS
            && self.m[2].abs() < EPS
            && (self.m[3] - 1.).abs() < EPS
            && self.m[4].abs() < EPS
            && self.m[5].abs() < EPS
    }

    pub fn is_pure_translation(self) -> bool {
        const EPS: f32 = 1e-5;
        (self.m[0] - 1.).abs() < EPS
            && self.m[1].abs() < EPS
            && self.m[2].abs() < EPS
            && (self.m[3] - 1.).abs() < EPS
    }

    pub fn map_point(self, x: f32, y: f32) -> [f32; 2] {
        let [a, b, c, d, e, f] = self.m;
        [a * x + c * y + e, b * x + d * y + f]
    }

    /// Axis-aligned bounding box of `rect` after transforming all four corners.
    pub fn map_rect(self, rect: Rect) -> Rect {
        let corners = [
            self.map_point(rect.x, rect.y),
            self.map_point(rect.x + rect.width, rect.y),
            self.map_point(rect.x + rect.width, rect.y + rect.height),
            self.map_point(rect.x, rect.y + rect.height),
        ];
        let min_x = corners.iter().map(|p| p[0]).fold(f32::INFINITY, f32::min);
        let min_y = corners.iter().map(|p| p[1]).fold(f32::INFINITY, f32::min);
        let max_x = corners
            .iter()
            .map(|p| p[0])
            .fold(f32::NEG_INFINITY, f32::max);
        let max_y = corners
            .iter()
            .map(|p| p[1])
            .fold(f32::NEG_INFINITY, f32::max);
        Rect::new(
            min_x,
            min_y,
            (max_x - min_x).max(0.),
            (max_y - min_y).max(0.),
        )
    }

    pub fn inverse(self) -> Option<Self> {
        let [a, b, c, d, e, f] = self.m;
        let det = a * d - b * c;
        if det.abs() < 1e-8 || !det.is_finite() {
            return None;
        }
        let inv = 1. / det;
        Some(Self {
            m: [
                d * inv,
                -b * inv,
                -c * inv,
                a * inv,
                (c * f - d * e) * inv,
                (b * e - a * f) * inv,
            ],
        })
    }

    /// Conjugates `self` by translation to `(px, py)`: `T(px, py) * self * T(-px, -py)`.
    pub fn around(self, px: f32, py: f32) -> Self {
        Self::translate(px, py) * self * Self::translate(-px, -py)
    }
}

impl std::ops::Mul for Affine2D {
    type Output = Self;

    /// Matrix composition `self * other` (applies `other` first, then `self`).
    fn mul(self, other: Self) -> Self {
        let [a1, b1, c1, d1, e1, f1] = self.m;
        let [a2, b2, c2, d2, e2, f2] = other.m;
        Self {
            m: [
                a1 * a2 + c1 * b2,
                b1 * a2 + d1 * b2,
                a1 * c2 + c1 * d2,
                b1 * c2 + d1 * d2,
                a1 * e2 + c1 * f2 + e1,
                b1 * e2 + d1 * f2 + f1,
            ],
        }
    }
}

/// One resolved CSS 2D/3D transform operation (percentages resolve against box dimensions).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum TransformOp {
    Translate3d(LengthCalc, LengthCalc, f32),
    Scale3d(f32, f32, f32),
    Rotate3d(f32, f32, f32, f32),
    Skew(f32, f32),
    Perspective(f32),
    Matrix([f32; 6]),
    Matrix3d([f32; 16]),
}

impl TransformOp {
    fn to_mat4(self, width: f32, height: f32) -> Mat4 {
        match self {
            TransformOp::Translate3d(x, y, z) => Mat4::translate3d(
                x.px + x.percent / 100. * width,
                y.px + y.percent / 100. * height,
                z,
            ),
            TransformOp::Scale3d(sx, sy, sz) => Mat4::scale3d(sx, sy, sz),
            TransformOp::Rotate3d(x, y, z, rad) => {
                if x == 0. && y == 0. && z == 1. {
                    Mat4::rotate_z(rad)
                } else if x == 1. && y == 0. && z == 0. {
                    Mat4::rotate_x(rad)
                } else if x == 0. && y == 1. && z == 0. {
                    Mat4::rotate_y(rad)
                } else {
                    Mat4::rotate3d(x, y, z, rad)
                }
            }
            TransformOp::Skew(ax, ay) => Mat4::skew(ax, ay),
            TransformOp::Perspective(d) => Mat4::perspective(d),
            TransformOp::Matrix(m) => Mat4::from_2d(m),
            TransformOp::Matrix3d(m) => Mat4::from_3d(m),
        }
    }
}

/// Composes a child's local 3D transform with its parent's accumulated world matrix, respecting
/// `transform-style: preserve-3d` vs `flat` flattening (CSS Transforms Level 2 §7.1).
pub fn compose_3d_child(
    parent_world: Mat4,
    rel_offset: [f32; 2],
    local: Mat4,
    parent_preserve_3d: bool,
) -> Mat4 {
    let base = if parent_preserve_3d {
        parent_world
    } else {
        parent_world.flatten()
    };
    base * Mat4::translate3d(rel_offset[0], rel_offset[1], 0.) * local
}

/// Performs 3D projective hit-testing of screen coordinates `(screen_x, screen_y)` against an
/// element's local `z = 0` plane (`local_rect`) transformed by `world`.
/// Returns `Some([local_x, local_y])` when the ray hits `local_rect` (and passes backface culling).
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn hit_test_3d(
    world: Mat4,
    screen_x: f32,
    screen_y: f32,
    local_rect: Rect,
    backface_visible: bool,
) -> Option<[f32; 2]> {
    let [lx, ly] = world.unproject_point_to_z0(screen_x, screen_y)?;
    if !backface_visible && !world.is_front_facing_at(lx, ly) {
        return None;
    }
    local_rect.contains(lx, ly).then_some([lx, ly])
}

/// Full 2D/3D transform specification on a box (`translate`, `rotate`, `scale`, `transform`, and
/// `transform-origin`).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct BoxTransform {
    pub ops: Vec<TransformOp>,
    pub origin: [LengthCalc; 2],
    pub origin_z: f32,
    /// Whether the list contained an unrecognized or perspective-non-affine function.
    pub lossy: bool,
}

impl Default for BoxTransform {
    fn default() -> Self {
        Self {
            ops: Vec::new(),
            origin: default_origin(),
            origin_z: 0.,
            lossy: false,
        }
    }
}

const fn default_origin() -> [LengthCalc; 2] {
    [
        LengthCalc {
            px: 0.,
            percent: 50.,
            has_percent: true,
        },
        LengthCalc {
            px: 0.,
            percent: 50.,
            has_percent: true,
        },
    ]
}

impl BoxTransform {
    /// Resolves the box's full 4×4 3D transform matrix in its local `(0..width, 0..height, 0)` space.
    pub(crate) fn resolve_mat4(&self, width: f32, height: f32) -> Mat4 {
        let mut mat = Mat4::IDENTITY;
        for op in &self.ops {
            mat = mat * op.to_mat4(width, height);
        }
        if mat.is_pure_translation_2d() {
            return mat;
        }
        let ox = self.origin[0].px + self.origin[0].percent / 100. * width;
        let oy = self.origin[1].px + self.origin[1].percent / 100. * height;
        mat.around(ox, oy, self.origin_z)
    }

    /// Resolves the box's 2D affine matrix in its local `(0..width, 0..height)` space.
    pub(crate) fn resolve_affine(&self, width: f32, height: f32) -> Affine2D {
        let mat = self.resolve_mat4(width, height);
        Affine2D {
            m: mat.to_affine_2d_at(width * 0.5, height * 0.5),
        }
    }

    /// Resolves the translation component for a box of `width` by `height`.
    pub(crate) fn resolve(&self, width: f32, height: f32) -> [f32; 2] {
        let aff = self.resolve_affine(width, height);
        [aff.m[4], aff.m[5]]
    }
}

/// Parses `transform-origin` into `(x, y)` `LengthCalc` (defaults to `50% 50%`).
pub(crate) fn parse_transform_origin(text: &str, units: &Units) -> [LengthCalc; 2] {
    parse_transform_origin_3d(text, units).0
}

fn parse_transform_origin_3d(text: &str, units: &Units) -> ([LengthCalc; 2], f32) {
    let parts = words(text);
    let parse_axis = |tok: &str, vertical: bool| -> Option<LengthCalc> {
        match tok.to_ascii_lowercase().as_str() {
            "left" if !vertical => Some(LengthCalc {
                px: 0.,
                percent: 0.,
                has_percent: true,
            }),
            "right" if !vertical => Some(LengthCalc {
                px: 0.,
                percent: 100.,
                has_percent: true,
            }),
            "top" if vertical => Some(LengthCalc {
                px: 0.,
                percent: 0.,
                has_percent: true,
            }),
            "bottom" if vertical => Some(LengthCalc {
                px: 0.,
                percent: 100.,
                has_percent: true,
            }),
            "center" => Some(LengthCalc {
                px: 0.,
                percent: 50.,
                has_percent: true,
            }),
            _ => length_calc(tok, units.font_size, units.root_font_size, &units.env),
        }
    };
    let def = default_origin();
    let origin_z = parts
        .get(2)
        .and_then(|tok| length_calc(tok, units.font_size, units.root_font_size, &units.env))
        .filter(|len| !len.has_percent)
        .map_or(0., |len| len.px);
    let xy = match parts.as_slice() {
        [] => def,
        [one] => {
            if one.eq_ignore_ascii_case("top") || one.eq_ignore_ascii_case("bottom") {
                [def[0], parse_axis(one, true).unwrap_or(def[1])]
            } else {
                [parse_axis(one, false).unwrap_or(def[0]), def[1]]
            }
        }
        [first, second, ..] => {
            let swapped = first.eq_ignore_ascii_case("top")
                || first.eq_ignore_ascii_case("bottom")
                || second.eq_ignore_ascii_case("left")
                || second.eq_ignore_ascii_case("right");
            let (x_tok, y_tok) = if swapped {
                (*second, *first)
            } else {
                (*first, *second)
            };
            [
                parse_axis(x_tok, false).unwrap_or(def[0]),
                parse_axis(y_tok, true).unwrap_or(def[1]),
            ]
        }
    };
    (xy, origin_z)
}

/// Parses CSS `translate`, `rotate`, `scale`, `transform`, and `transform-origin` together in
/// CSS Transforms Level 2 order (`translate` -> `rotate` -> `scale` -> `transform`).
pub(crate) fn parse_box_transform(
    translate: Option<&str>,
    rotate: Option<&str>,
    scale: Option<&str>,
    transform: Option<&str>,
    origin: Option<&str>,
    units: &Units,
) -> Option<BoxTransform> {
    let mut ops = Vec::new();
    let mut lossy = false;
    let mut any = false;

    if let Some(text) = translate
        && let Some(op) = parse_translate_op(text, units)
    {
        ops.push(op);
        any = true;
    }
    if let Some(text) = rotate
        && let Some((op, is_lossy)) = parse_rotate_prop(text)
    {
        if let Some(op) = op {
            ops.push(op);
        }
        lossy |= is_lossy;
        any = true;
    }
    if let Some(text) = scale
        && let Some(op) = parse_scale_prop(text)
    {
        ops.push(op);
        any = true;
    }
    if let Some(text) = transform {
        let trimmed = text.trim();
        if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("none") {
            any = true;
            for func in transform_list(trimmed, units.font_size, units.root_font_size, &units.env) {
                let Some(func) = func else {
                    lossy = true;
                    continue;
                };
                match op_of(&func) {
                    Some((op, exact)) => {
                        ops.push(op);
                        lossy |= !exact;
                    }
                    None => lossy = true,
                }
            }
        }
    }

    if !any {
        return None;
    }
    let (origin, origin_z) = origin
        .map(|o| parse_transform_origin_3d(o, units))
        .unwrap_or_else(|| (default_origin(), 0.));
    Some(BoxTransform {
        ops,
        origin,
        origin_z,
        lossy,
    })
}

/// Resolves only the `transform` property (without `transform-origin` or standalone
/// `translate`/`rotate`/`scale`) into its 2D affine matrix `[a, b, c, d, tx, ty]` for CSSOM
/// `getComputedStyle(el).transform` when the composed matrix is 2D.
pub(crate) fn resolve_transform_property(
    text: &str,
    width: f32,
    height: f32,
    units: &Units,
) -> Option<[f32; 6]> {
    let mat = resolve_transform_matrix3d(text, width, height, units)?;
    mat.is_2d()
        .then_some([mat.m[0], mat.m[1], mat.m[4], mat.m[5], mat.m[12], mat.m[13]])
}

/// Resolves only the `transform` property into its full 4×4 column-major matrix (`Mat4`).
pub fn resolve_transform_matrix3d(
    text: &str,
    width: f32,
    height: f32,
    units: &Units,
) -> Option<Mat4> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
        return None;
    }
    let funcs = transform_list(trimmed, units.font_size, units.root_font_size, &units.env);
    if funcs.is_empty() {
        return None;
    }
    let mut mat = Mat4::IDENTITY;
    for entry in &funcs {
        let func = entry.as_ref()?;
        let (op, _) = op_of(func)?;
        mat = mat * op.to_mat4(width, height);
    }
    Some(mat)
}

/// Parses a standalone `transform` property (test helper / convenience wrapper).
#[cfg(test)]
pub(crate) fn parse_transform(text: &str, units: &Units) -> Option<BoxTransform> {
    parse_box_transform(None, None, None, Some(text), None, units)
}

#[cfg(test)]
pub(crate) fn parse_translate(text: &str, units: &Units) -> Option<BoxTransform> {
    parse_box_transform(Some(text), None, None, None, None, units)
}

fn parse_translate_op(text: &str, units: &Units) -> Option<TransformOp> {
    let text = text.trim();
    if text.is_empty() || text.eq_ignore_ascii_case("none") {
        return None;
    }
    let parts = words(text);
    let amount = |at: usize| match parts.get(at) {
        Some(part) => length_calc(part, units.font_size, units.root_font_size, &units.env),
        None => Some(LengthCalc::default()),
    };
    let z = parts
        .get(2)
        .and_then(|part| length_calc(part, units.font_size, units.root_font_size, &units.env))
        .filter(|len| !len.has_percent)
        .map_or(0., |len| len.px);
    Some(TransformOp::Translate3d(amount(0)?, amount(1)?, z))
}

fn parse_rotate_prop(text: &str) -> Option<(Option<TransformOp>, bool)> {
    let text = text.trim();
    if text.is_empty() || text.eq_ignore_ascii_case("none") {
        return None;
    }
    let parts = words(text);
    match parts.as_slice() {
        [angle] => Some((
            Some(TransformOp::Rotate3d(0., 0., 1., parse_angle_rad(angle)?)),
            false,
        )),
        [a, b] => {
            let (axis, angle) = if let Some(ang) = parse_angle_rad(b) {
                (*a, ang)
            } else {
                (*b, parse_angle_rad(a)?)
            };
            match axis.to_ascii_lowercase().as_str() {
                "x" => Some((Some(TransformOp::Rotate3d(1., 0., 0., angle)), false)),
                "y" => Some((Some(TransformOp::Rotate3d(0., 1., 0., angle)), false)),
                "z" => Some((Some(TransformOp::Rotate3d(0., 0., 1., angle)), false)),
                _ => Some((None, true)),
            }
        }
        [a, b, c, d] => {
            if let Some(ang) = parse_angle_rad(d)
                && let (Ok(x), Ok(y), Ok(z)) = (a.parse(), b.parse(), c.parse())
            {
                return Some((Some(TransformOp::Rotate3d(x, y, z, ang)), false));
            }
            if let Some(ang) = parse_angle_rad(a)
                && let (Ok(x), Ok(y), Ok(z)) = (b.parse(), c.parse(), d.parse())
            {
                return Some((Some(TransformOp::Rotate3d(x, y, z, ang)), false));
            }
            Some((None, true))
        }
        _ => Some((None, true)),
    }
}

fn parse_scale_factor(tok: &str) -> Option<f32> {
    let trimmed = tok.trim();
    if let Some(pct) = trimmed.strip_suffix('%') {
        pct.trim().parse::<f32>().ok().map(|p| p / 100.)
    } else {
        trimmed.parse::<f32>().ok()
    }
}

fn parse_scale_prop(text: &str) -> Option<TransformOp> {
    let text = text.trim();
    if text.is_empty() || text.eq_ignore_ascii_case("none") {
        return None;
    }
    let parts = words(text);
    let sx = parse_scale_factor(parts.first()?)?;
    let sy = parts
        .get(1)
        .and_then(|s| parse_scale_factor(s))
        .unwrap_or(sx);
    let sz = parts
        .get(2)
        .and_then(|s| parse_scale_factor(s))
        .unwrap_or(1.);
    Some(TransformOp::Scale3d(sx, sy, sz))
}

fn op_of(function: &TransformFunction) -> Option<(TransformOp, bool)> {
    let args = &function.arguments;
    let length = |at: usize| args.get(at)?.length;
    let px_length = |at: usize| {
        args.get(at)?
            .length
            .filter(|len| !len.has_percent)
            .map(|len| len.px)
    };
    let factor = |at: usize| args.get(at).and_then(|a| a.number.or(a.percent));
    let angle = |at: usize| args.get(at)?.angle;
    let zero = LengthCalc::default();
    match function.name.as_str() {
        "translate" => {
            let y = args.get(1).map_or(Some(zero), |part| part.length)?;
            Some((TransformOp::Translate3d(length(0)?, y, 0.), true))
        }
        "translate3d" => {
            let z = px_length(2)?;
            Some((TransformOp::Translate3d(length(0)?, length(1)?, z), true))
        }
        "translatex" => Some((TransformOp::Translate3d(length(0)?, zero, 0.), true)),
        "translatey" => Some((TransformOp::Translate3d(zero, length(0)?, 0.), true)),
        "translatez" => Some((TransformOp::Translate3d(zero, zero, px_length(0)?), true)),
        "scale" => {
            let sx = factor(0)?;
            let sy = factor(1).unwrap_or(sx);
            Some((TransformOp::Scale3d(sx, sy, 1.), true))
        }
        "scale3d" => Some((
            TransformOp::Scale3d(factor(0)?, factor(1)?, factor(2)?),
            true,
        )),
        "scalex" => Some((TransformOp::Scale3d(factor(0)?, 1., 1.), true)),
        "scaley" => Some((TransformOp::Scale3d(1., factor(0)?, 1.), true)),
        "scalez" => Some((TransformOp::Scale3d(1., 1., factor(0)?), true)),
        "rotate" | "rotatez" => Some((TransformOp::Rotate3d(0., 0., 1., angle(0)?), true)),
        "rotatex" => Some((TransformOp::Rotate3d(1., 0., 0., angle(0)?), true)),
        "rotatey" => Some((TransformOp::Rotate3d(0., 1., 0., angle(0)?), true)),
        "rotate3d" => {
            let x = args.first()?.number?;
            let y = args.get(1)?.number?;
            let z = args.get(2)?.number?;
            let a = angle(3)?;
            Some((TransformOp::Rotate3d(x, y, z, a), true))
        }
        "skew" => {
            let ax = angle(0)?;
            let ay = angle(1).unwrap_or(0.);
            Some((TransformOp::Skew(ax, ay), true))
        }
        "skewx" => Some((TransformOp::Skew(angle(0)?, 0.), true)),
        "skewy" => Some((TransformOp::Skew(0., angle(0)?), true)),
        "perspective" => {
            let d = px_length(0)?;
            if d < 0. {
                return None;
            }
            Some((TransformOp::Perspective(d), true))
        }
        "matrix" => {
            let numbers: Vec<f32> = args.iter().filter_map(|p| p.number).collect();
            let [a, b, c, d, e, f] = numbers.as_slice() else {
                return None;
            };
            Some((TransformOp::Matrix([*a, *b, *c, *d, *e, *f]), true))
        }
        "matrix3d" => {
            let n: Vec<f32> = args.iter().filter_map(|p| p.number).collect();
            let arr: [f32; 16] = n.try_into().ok()?;
            Some((TransformOp::Matrix3d(arr), true))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn units() -> Units {
        Units::new(10., 16., (800., 600.))
    }

    #[test]
    fn translations_add_up_across_the_list() {
        let t = parse_transform(
            "translate(30px, 20px) translateX(10px) translateY(2em)",
            &units(),
        )
        .unwrap();
        assert_eq!(t.resolve(100., 50.), [40., 40.]);
        assert!(!t.lossy);
    }

    #[test]
    fn percentages_are_of_the_box_itself() {
        let t = parse_transform("translate(10%, 20%)", &units()).unwrap();
        assert_eq!(t.resolve(100., 50.), [10., 10.]);
    }

    #[test]
    fn matrix_scale_and_rotate_are_carried_out_in_2d() {
        let t = parse_transform("matrix(1, 0, 0, 1, 7, 9)", &units()).unwrap();
        assert_eq!(t.resolve(1., 1.), [7., 9.]);
        assert!(!t.lossy);
        let scaled =
            parse_box_transform(None, None, None, Some("scale(2)"), Some("0 0"), &units()).unwrap();
        assert!(!scaled.lossy);
        let mapped = scaled
            .resolve_affine(100., 40.)
            .map_rect(Rect::new(0., 0., 100., 40.));
        assert!((mapped.width - 200.).abs() < 1e-3);
        assert!((mapped.height - 80.).abs() < 1e-3);
        let rot = parse_transform("rotate(90deg)", &units()).unwrap();
        assert!(!rot.lossy);
        let aff = rot.resolve_affine(100., 40.);
        assert!((aff.m[0]).abs() < 1e-4 && (aff.m[1] - 1.).abs() < 1e-4);
        assert!(parse_transform("none", &units()).is_none());
    }

    #[test]
    fn the_translate_property_takes_one_or_two_lengths() {
        assert_eq!(
            parse_translate("10px 20px", &units())
                .unwrap()
                .resolve(0., 0.),
            [10., 20.]
        );
        assert_eq!(
            parse_translate("5px", &units()).unwrap().resolve(0., 0.),
            [5., 0.]
        );
        assert!(parse_translate("none", &units()).is_none());
    }

    #[test]
    fn three_d_composition_preserve_3d_flattening_and_hit_testing() {
        let u = units();
        // `perspective(500px) translateZ(100px)` scales x/y by 500 / (500 - 100) = 1.25 around origin (0, 0).
        let p = parse_box_transform(
            None,
            None,
            None,
            Some("perspective(500px) translateZ(100px)"),
            Some("0 0"),
            &u,
        )
        .unwrap();
        let mat = p.resolve_mat4(100., 100.);
        let rect = mat.map_rect(Rect::new(0., 0., 100., 100.));
        assert!((rect.width - 125.).abs() < 1e-2, "{rect:?}");
        assert!((rect.height - 125.).abs() < 1e-2, "{rect:?}");

        // `rotate3d(0, 1, 0, 60deg)` foreshortens X by cos(60deg) = 0.5 around origin (0, 0).
        let r3d = parse_box_transform(
            None,
            None,
            None,
            Some("rotate3d(0, 1, 0, 60deg)"),
            Some("0 0"),
            &u,
        )
        .unwrap();
        let rmat = r3d.resolve_mat4(100., 40.);
        let rrect = rmat.map_rect(Rect::new(0., 0., 100., 40.));
        assert!((rrect.width - 50.).abs() < 1e-2, "{rrect:?}");
        assert!((rrect.height - 40.).abs() < 1e-2, "{rrect:?}");

        // 3D hit-testing projection unprojects screen (25, 20) -> local (50, 20) on the 60deg-rotated plane.
        let hit = hit_test_3d(rmat, 25., 20., Rect::new(0., 0., 100., 40.), true).unwrap();
        assert!(
            (hit[0] - 50.).abs() < 1e-2 && (hit[1] - 20.).abs() < 1e-2,
            "{hit:?}"
        );
        assert!(hit_test_3d(rmat, 60., 20., Rect::new(0., 0., 100., 40.), true).is_none());

        // Backface culling rejects hits on a plane rotated 180deg around Y when backface is hidden.
        let flipped = Mat4::rotate_y(std::f32::consts::PI).around(50., 20., 0.);
        assert!(hit_test_3d(flipped, 50., 20., Rect::new(0., 0., 100., 40.), true).is_some());
        assert!(hit_test_3d(flipped, 50., 20., Rect::new(0., 0., 100., 40.), false).is_none());

        // `preserve-3d` keeps parent's 3D Z axis so child `rotateY(-60deg)` cancels parent `rotateY(60deg)`;
        // `flat` flattens parent first so child's width becomes cos(60)*cos(-60) = 0.25x instead of 1.0x!
        let parent_3d = Mat4::rotate_y(60f32.to_radians());
        let child_3d = Mat4::rotate_y(-60f32.to_radians());
        let preserved = compose_3d_child(parent_3d, [0., 0.], child_3d, true);
        let flattened = compose_3d_child(parent_3d, [0., 0.], child_3d, false);
        let p_rect = preserved.map_rect(Rect::new(0., 0., 100., 20.));
        let f_rect = flattened.map_rect(Rect::new(0., 0., 100., 20.));
        assert!(
            (p_rect.width - 100.).abs() < 1e-2,
            "preserve-3d: {p_rect:?}"
        );
        assert!((f_rect.width - 25.).abs() < 1e-2, "flat: {f_rect:?}");

        // `matrix3d` 4×4 composition preserves 3D depth across chained operations.
        let m3d = resolve_transform_matrix3d(
            "matrix3d(1,0,0,0, 0,1,0,0, 0,0,1,0, 10,20,30,1) perspective(300px)",
            100.,
            100.,
            &u,
        )
        .unwrap();
        assert!((m3d.m[12] - 10.).abs() < 1e-4 && (m3d.m[14] - 30.).abs() < 1e-4);
    }
}
