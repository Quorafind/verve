//! `transform`, `translate`, `rotate`, `scale`, `transform-origin`: full 2D affine transforms.
//!
//! Pure translations are folded directly into box positions (fast path). Non-translation 2D
//! transforms (`scale`, `rotate`, `skew`, `matrix`) resolve to a 2D affine matrix around
//! `transform-origin`, update viewport bounding boxes (`placed.rect`), emit `PushTransform` /
//! `PopTransform` in the display list, and participate in inverse-transformed hit testing.

use verve_dom::Rect;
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

/// One resolved CSS transform operation (percentages resolve against box dimensions).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum TransformOp {
    Translate(LengthCalc, LengthCalc),
    Scale(f32, f32),
    Rotate(f32),
    Skew(f32, f32),
    Matrix([f32; 6]),
}

impl TransformOp {
    fn to_affine(self, width: f32, height: f32) -> Affine2D {
        match self {
            TransformOp::Translate(x, y) => Affine2D::translate(
                x.px + x.percent / 100. * width,
                y.px + y.percent / 100. * height,
            ),
            TransformOp::Scale(sx, sy) => Affine2D::scale(sx, sy),
            TransformOp::Rotate(rad) => Affine2D::rotate(rad),
            TransformOp::Skew(ax, ay) => Affine2D::skew(ax, ay),
            TransformOp::Matrix(m) => Affine2D { m },
        }
    }
}

/// Full 2D transform specification on a box (`translate`, `rotate`, `scale`, `transform`, and
/// `transform-origin`).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct BoxTransform {
    pub ops: Vec<TransformOp>,
    pub origin: [LengthCalc; 2],
    /// Whether the list contained an unsupported 3D/unrecognized function.
    pub lossy: bool,
}

impl Default for BoxTransform {
    fn default() -> Self {
        Self {
            ops: Vec::new(),
            origin: default_origin(),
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
    /// Resolves the box's full 2D affine matrix in its local `(0..width, 0..height)` space.
    pub(crate) fn resolve_affine(&self, width: f32, height: f32) -> Affine2D {
        let mut mat = Affine2D::IDENTITY;
        for op in &self.ops {
            mat = mat * op.to_affine(width, height);
        }
        if mat.is_pure_translation() {
            return mat;
        }
        let ox = self.origin[0].px + self.origin[0].percent / 100. * width;
        let oy = self.origin[1].px + self.origin[1].percent / 100. * height;
        mat.around(ox, oy)
    }

    /// Resolves the translation component for a box of `width` by `height`.
    pub(crate) fn resolve(&self, width: f32, height: f32) -> [f32; 2] {
        let aff = self.resolve_affine(width, height);
        [aff.m[4], aff.m[5]]
    }
}

/// Parses `transform-origin` into `(x, y)` `LengthCalc` (defaults to `50% 50%`).
pub(crate) fn parse_transform_origin(text: &str, units: &Units) -> [LengthCalc; 2] {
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
    match parts.as_slice() {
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
    }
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
                    None if is_ignored(&func.name) => {}
                    None => lossy = true,
                }
            }
        }
    }

    if !any {
        return None;
    }
    let origin = origin
        .map(|o| parse_transform_origin(o, units))
        .unwrap_or_else(default_origin);
    Some(BoxTransform { ops, origin, lossy })
}

/// Resolves only the `transform` property (without `transform-origin` or standalone
/// `translate`/`rotate`/`scale`) into its 2D affine matrix `[a, b, c, d, tx, ty]` for CSSOM
/// `getComputedStyle(el).transform`.
pub(crate) fn resolve_transform_property(
    text: &str,
    width: f32,
    height: f32,
    units: &Units,
) -> Option<[f32; 6]> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
        return None;
    }
    let funcs = transform_list(trimmed, units.font_size, units.root_font_size, &units.env);
    if funcs.is_empty() {
        return None;
    }
    let mut mat = Affine2D::IDENTITY;
    for entry in &funcs {
        let func = entry.as_ref()?;
        match op_of(func) {
            Some((op, _)) => mat = mat * op.to_affine(width, height),
            None if is_ignored(&func.name) => {}
            None => return None,
        }
    }
    Some(mat.m)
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
    Some(TransformOp::Translate(amount(0)?, amount(1)?))
}

fn parse_rotate_prop(text: &str) -> Option<(Option<TransformOp>, bool)> {
    let text = text.trim();
    if text.is_empty() || text.eq_ignore_ascii_case("none") {
        return None;
    }
    let parts = words(text);
    match parts.as_slice() {
        [angle] => Some((Some(TransformOp::Rotate(parse_angle_rad(angle)?)), false)),
        [axis, angle] if axis.eq_ignore_ascii_case("z") => {
            Some((Some(TransformOp::Rotate(parse_angle_rad(angle)?)), false))
        }
        [axis, _angle] if axis.eq_ignore_ascii_case("x") || axis.eq_ignore_ascii_case("y") => {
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
    Some(TransformOp::Scale(sx, sy))
}

/// A function that leaves the 2D plane unchanged without being lossy.
fn is_ignored(name: &str) -> bool {
    matches!(name, "perspective" | "translatez")
}

fn op_of(function: &TransformFunction) -> Option<(TransformOp, bool)> {
    let args = &function.arguments;
    let length = |at: usize| args.get(at)?.length;
    let factor = |at: usize| args.get(at).and_then(|a| a.number.or(a.percent));
    let angle = |at: usize| args.get(at)?.angle;
    let zero = LengthCalc::default();
    match function.name.as_str() {
        "translate" | "translate3d" => {
            let y = args.get(1).map_or(Some(zero), |part| part.length)?;
            Some((TransformOp::Translate(length(0)?, y), true))
        }
        "translatex" => Some((TransformOp::Translate(length(0)?, zero), true)),
        "translatey" => Some((TransformOp::Translate(zero, length(0)?), true)),
        "scale" | "scale3d" => {
            let sx = factor(0)?;
            let sy = factor(1).unwrap_or(sx);
            Some((TransformOp::Scale(sx, sy), true))
        }
        "scalex" => Some((TransformOp::Scale(factor(0)?, 1.), true)),
        "scaley" => Some((TransformOp::Scale(1., factor(0)?), true)),
        "scalez" => Some((TransformOp::Scale(1., 1.), true)),
        "rotate" | "rotatez" => Some((TransformOp::Rotate(angle(0)?), true)),
        "skew" => {
            let ax = angle(0)?;
            let ay = angle(1).unwrap_or(0.);
            Some((TransformOp::Skew(ax, ay), true))
        }
        "skewx" => Some((TransformOp::Skew(angle(0)?, 0.), true)),
        "skewy" => Some((TransformOp::Skew(0., angle(0)?), true)),
        "matrix" => {
            let numbers: Vec<f32> = args.iter().filter_map(|p| p.number).collect();
            let [a, b, c, d, e, f] = numbers.as_slice() else {
                return None;
            };
            Some((TransformOp::Matrix([*a, *b, *c, *d, *e, *f]), true))
        }
        "matrix3d" => {
            let n: Vec<f32> = args.iter().filter_map(|p| p.number).collect();
            if n.len() != 16 {
                return None;
            }
            let exact = n[2] == 0.
                && n[3] == 0.
                && n[6] == 0.
                && n[7] == 0.
                && n[8] == 0.
                && n[9] == 0.
                && n[11] == 0.
                && n[15] == 1.;
            Some((
                TransformOp::Matrix([n[0], n[1], n[4], n[5], n[12], n[13]]),
                exact,
            ))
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
}
