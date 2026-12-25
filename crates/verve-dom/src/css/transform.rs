//! A `transform` list read into its functions and their arguments. The cascade leaves the list
//! as text; layout takes the translations and matrices it carries out from this one reading.
//!
//! Not on it yet: `DOMMatrix(string)` (`bind/platform/dom_geometry.rs`), which composes the list
//! in `f64` and still trims `px` and `deg` by hand, and `interpolate.rs`, which moves the list
//! as text.

use super::calc::{LengthCalc, length_calc};
use super::media::Environment;
use super::syntax::{function_name, function_parts, split_trimmed, words};
use crate::Rect;

/// Column-major 4×4 CSS 3D transform matrix matching `matrix3d(m0, m1, ..., m15)`:
/// column `c`, row `r` is stored at `m[c * 4 + r]`, translation is `(m[12], m[13], m[14])`,
/// and `perspective(d)` places `-1 / d` at `m[11]`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Mat4 {
    pub m: [f32; 16],
}

impl Default for Mat4 {
    fn default() -> Self {
        Self::IDENTITY
    }
}

impl Mat4 {
    pub const IDENTITY: Self = Self {
        m: [
            1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1.,
        ],
    };

    pub const fn from_3d(m: [f32; 16]) -> Self {
        Self { m }
    }

    pub const fn from_2d(m: [f32; 6]) -> Self {
        Self {
            m: [
                m[0], m[1], 0., 0., m[2], m[3], 0., 0., 0., 0., 1., 0., m[4], m[5], 0., 1.,
            ],
        }
    }

    pub const fn translate3d(tx: f32, ty: f32, tz: f32) -> Self {
        Self {
            m: [
                1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1., 0., tx, ty, tz, 1.,
            ],
        }
    }

    pub const fn scale3d(sx: f32, sy: f32, sz: f32) -> Self {
        Self {
            m: [
                sx, 0., 0., 0., 0., sy, 0., 0., 0., 0., sz, 0., 0., 0., 0., 1.,
            ],
        }
    }

    pub fn rotate_x(rad: f32) -> Self {
        let (s, c) = rad.sin_cos();
        Self {
            m: [1., 0., 0., 0., 0., c, s, 0., 0., -s, c, 0., 0., 0., 0., 1.],
        }
    }

    pub fn rotate_y(rad: f32) -> Self {
        let (s, c) = rad.sin_cos();
        Self {
            m: [c, 0., -s, 0., 0., 1., 0., 0., s, 0., c, 0., 0., 0., 0., 1.],
        }
    }

    pub fn rotate_z(rad: f32) -> Self {
        let (s, c) = rad.sin_cos();
        Self {
            m: [c, s, 0., 0., -s, c, 0., 0., 0., 0., 1., 0., 0., 0., 0., 1.],
        }
    }

    /// Rotation around arbitrary 3D axis `(x, y, z)` by `rad` radians (CSS Transforms 2 §13).
    /// A zero-length axis yields the identity matrix.
    pub fn rotate3d(x: f32, y: f32, z: f32, rad: f32) -> Self {
        let len = (x * x + y * y + z * z).sqrt();
        if len <= 1e-8 || !len.is_finite() {
            return Self::IDENTITY;
        }
        let (nx, ny, nz) = (x / len, y / len, z / len);
        let (s, c) = rad.sin_cos();
        let t = 1. - c;
        Self {
            m: [
                t * nx * nx + c,
                t * nx * ny + s * nz,
                t * nx * nz - s * ny,
                0.,
                t * nx * ny - s * nz,
                t * ny * ny + c,
                t * ny * nz + s * nx,
                0.,
                t * nx * nz + s * ny,
                t * ny * nz - s * nx,
                t * nz * nz + c,
                0.,
                0.,
                0.,
                0.,
                1.,
            ],
        }
    }

    pub fn skew(ax: f32, ay: f32) -> Self {
        Self {
            m: [
                1.,
                ay.tan(),
                0.,
                0.,
                ax.tan(),
                1.,
                0.,
                0.,
                0.,
                0.,
                1.,
                0.,
                0.,
                0.,
                0.,
                1.,
            ],
        }
    }

    /// CSS `perspective(d)` matrix (`m[11] = -1 / d` for finite `d > 0`, else identity).
    pub fn perspective(d: f32) -> Self {
        if d > 0. && d.is_finite() {
            let mut m = Self::IDENTITY.m;
            m[11] = -1. / d;
            Self { m }
        } else {
            Self::IDENTITY
        }
    }

    /// Conjugates `self` around 3D origin `(ox, oy, oz)`.
    pub fn around(self, ox: f32, oy: f32, oz: f32) -> Self {
        Self::translate3d(ox, oy, oz) * self * Self::translate3d(-ox, -oy, -oz)
    }

    /// Flattens this 3D matrix onto the `z = 0` plane (`transform-style: flat`, CSS Transforms 2 §7.1).
    pub fn flatten(mut self) -> Self {
        self.m[2] = 0.;
        self.m[6] = 0.;
        self.m[8] = 0.;
        self.m[9] = 0.;
        self.m[10] = 1.;
        self.m[11] = 0.;
        self.m[14] = 0.;
        self
    }

    pub fn is_2d(self) -> bool {
        const EPS: f32 = 1e-5;
        let m = self.m;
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

    pub fn is_pure_translation_2d(self) -> bool {
        const EPS: f32 = 1e-5;
        self.is_2d()
            && (self.m[0] - 1.).abs() < EPS
            && self.m[1].abs() < EPS
            && self.m[4].abs() < EPS
            && (self.m[5] - 1.).abs() < EPS
    }

    pub fn is_affine_2d_exact(self) -> bool {
        const EPS: f32 = 1e-6;
        self.m[3].abs() < EPS && self.m[7].abs() < EPS && self.m[15].abs() > EPS
    }

    /// Projects a 3D point `(x, y, z)` to 2D screen space `[x'/w', y'/w']`.
    /// Returns `None` if the point lies at or behind the camera plane (`w' <= 0`).
    pub fn project_point(self, x: f32, y: f32, z: f32) -> Option<[f32; 2]> {
        let m = self.m;
        let w = m[3] * x + m[7] * y + m[11] * z + m[15];
        if w <= 1e-6 || !w.is_finite() {
            return None;
        }
        let px = (m[0] * x + m[4] * y + m[8] * z + m[12]) / w;
        let py = (m[1] * x + m[5] * y + m[9] * z + m[13]) / w;
        Some([px, py])
    }

    /// Projects `(x, y, z)` to `[x'/w', y'/w', z'/w']` for depth-aware 3D sorting.
    pub fn project_point_with_depth(self, x: f32, y: f32, z: f32) -> Option<[f32; 3]> {
        let m = self.m;
        let w = m[3] * x + m[7] * y + m[11] * z + m[15];
        if w <= 1e-6 || !w.is_finite() {
            return None;
        }
        Some([
            (m[0] * x + m[4] * y + m[8] * z + m[12]) / w,
            (m[1] * x + m[5] * y + m[9] * z + m[13]) / w,
            (m[2] * x + m[6] * y + m[10] * z + m[14]) / w,
        ])
    }

    /// Inverse-projects a 2D screen point `(px, py)` back onto the element's local `z = 0` plane
    /// via the exact 3×3 projective homography induced by columns 0, 1, and 3 of `self`.
    pub fn unproject_point_to_z0(self, px: f32, py: f32) -> Option<[f32; 2]> {
        let m = self.m;
        let (a, b, c) = (m[0], m[4], m[12]);
        let (d, e, f) = (m[1], m[5], m[13]);
        let (g, h, i) = (m[3], m[7], m[15]);
        let c00 = e * i - f * h;
        let c01 = -(d * i - f * g);
        let c02 = d * h - e * g;
        let c10 = -(b * i - c * h);
        let c11 = a * i - c * g;
        let c12 = -(a * h - b * g);
        let c20 = b * f - c * e;
        let c21 = -(a * f - c * d);
        let c22 = a * e - b * d;
        let det = a * c00 + b * c01 + c * c02;
        if det.abs() < 1e-8 || !det.is_finite() {
            return None;
        }
        let inv = 1. / det;
        let u = (c00 * px + c10 * py + c20) * inv;
        let v = (c01 * px + c11 * py + c21) * inv;
        let w = (c02 * px + c12 * py + c22) * inv;
        if w.abs() < 1e-8 || !w.is_finite() {
            return None;
        }
        let lx = u / w;
        let ly = v / w;
        let fwd_w = g * lx + h * ly + i;
        if fwd_w <= 1e-6 || !fwd_w.is_finite() {
            return None;
        }
        Some([lx, ly])
    }

    /// Whether the element's `z = 0` plane is front-facing at local `(x, y)` (for
    /// `backface-visibility: hidden`).
    pub fn is_front_facing_at(self, x: f32, y: f32) -> bool {
        let m = self.m;
        let w = m[3] * x + m[7] * y + m[15];
        if w <= 1e-6 || !w.is_finite() {
            return false;
        }
        let big_x = m[0] * x + m[4] * y + m[12];
        let big_y = m[1] * x + m[5] * y + m[13];
        let j00 = m[0] * w - big_x * m[3];
        let j01 = m[4] * w - big_x * m[7];
        let j10 = m[1] * w - big_y * m[3];
        let j11 = m[5] * w - big_y * m[7];
        (j00 * j11 - j01 * j10) >= 0.
    }

    /// Axis-aligned 2D bounding box of `rect` on `z = 0` after 3D projective transformation.
    pub fn map_rect(self, rect: Rect) -> Rect {
        let corners = [
            self.project_point(rect.x, rect.y, 0.),
            self.project_point(rect.x + rect.width, rect.y, 0.),
            self.project_point(rect.x + rect.width, rect.y + rect.height, 0.),
            self.project_point(rect.x, rect.y + rect.height, 0.),
        ];
        let mut min_x = f32::INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        let mut any = false;
        for pt in corners.into_iter().flatten() {
            any = true;
            min_x = min_x.min(pt[0]);
            min_y = min_y.min(pt[1]);
            max_x = max_x.max(pt[0]);
            max_y = max_y.max(pt[1]);
        }
        if !any {
            return Rect::new(0., 0., 0., 0.);
        }
        Rect::new(
            min_x,
            min_y,
            (max_x - min_x).max(0.),
            (max_y - min_y).max(0.),
        )
    }

    /// Converts this 3D matrix into a 2D affine matrix `[a, b, c, d, e, f]` for `z = 0` rendering
    /// and 2D display-list hit testing. Exact whenever `m[3] == 0 && m[7] == 0` (all affine 3D
    /// transforms including `rotateX`/`rotateY`/`rotate3d`/`perspective(d) translateZ(z)`); uses
    /// the local projective Jacobian at `(cx, cy)` when perspective varies across `(x, y)`.
    pub fn to_affine_2d_at(self, cx: f32, cy: f32) -> [f32; 6] {
        let m = self.m;
        if self.is_affine_2d_exact() {
            let inv = 1. / m[15];
            return [
                m[0] * inv,
                m[1] * inv,
                m[4] * inv,
                m[5] * inv,
                m[12] * inv,
                m[13] * inv,
            ];
        }
        let w = m[3] * cx + m[7] * cy + m[15];
        if w <= 1e-6 || !w.is_finite() {
            return [1., 0., 0., 1., 0., 0.];
        }
        let big_x = m[0] * cx + m[4] * cy + m[12];
        let big_y = m[1] * cx + m[5] * cy + m[13];
        let inv_w2 = 1. / (w * w);
        let a = (m[0] * w - big_x * m[3]) * inv_w2;
        let b = (m[1] * w - big_y * m[3]) * inv_w2;
        let c = (m[4] * w - big_x * m[7]) * inv_w2;
        let d = (m[5] * w - big_y * m[7]) * inv_w2;
        let px = big_x / w;
        let py = big_y / w;
        let e = px - a * cx - c * cy;
        let f = py - b * cx - d * cy;
        [a, b, c, d, e, f]
    }
}

impl std::ops::Mul for Mat4 {
    type Output = Self;

    fn mul(self, other: Self) -> Self {
        let mut out = [0.; 16];
        for col in 0..4 {
            for row in 0..4 {
                out[col * 4 + row] = (0..4)
                    .map(|k| self.m[k * 4 + row] * other.m[col * 4 + k])
                    .sum();
            }
        }
        Self { m: out }
    }
}

/// One argument of a transform function, with every reading its text has.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TransformArgument {
    /// The text as a plain number (`2`, `-0.5`), for the entries of a matrix or `scale()`.
    pub number: Option<f32>,
    /// The text as a length or a percentage, `calc()` included; a bare `0` is one, and so is a
    /// bare number as `length_calc` reads it.
    pub length: Option<LengthCalc>,
    /// The text as an angle in radians (`deg`, `rad`, `grad`, `turn`, or bare `0`).
    pub angle: Option<f32>,
    /// The text as a percentage fraction (`200%` -> `2.0`), for `scale()`.
    pub percent: Option<f32>,
}

/// Parses a CSS `<angle>` token (`deg`, `rad`, `grad`, `turn`, or bare `0`) into radians.
pub fn parse_angle_rad(text: &str) -> Option<f32> {
    let trimmed = text.trim();
    if trimmed == "0" {
        return Some(0.);
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Some(v) = lower.strip_suffix("deg") {
        return v.trim().parse::<f32>().ok().map(f32::to_radians);
    }
    // `grad` before the `rad` it ends in.
    if let Some(v) = lower.strip_suffix("grad") {
        return v
            .trim()
            .parse::<f32>()
            .ok()
            .map(|g| g * std::f32::consts::PI / 200.);
    }
    if let Some(v) = lower.strip_suffix("rad") {
        return v.trim().parse::<f32>().ok();
    }
    if let Some(v) = lower.strip_suffix("turn") {
        return v
            .trim()
            .parse::<f32>()
            .ok()
            .map(|t| t * std::f32::consts::TAU);
    }
    None
}

impl TransformArgument {
    fn read(text: &str, font_size: f32, root_font_size: f32, env: &Environment) -> Self {
        let trimmed = text.trim();
        Self {
            number: trimmed.parse().ok(),
            length: length_calc(trimmed, font_size, root_font_size, env),
            angle: parse_angle_rad(trimmed),
            percent: trimmed
                .strip_suffix('%')
                .and_then(|v| v.trim().parse::<f32>().ok())
                .map(|p| p / 100.),
        }
    }
}

/// A function of a transform list: its lower-cased name and its comma-separated arguments.
#[derive(Clone, Debug, PartialEq)]
pub struct TransformFunction {
    pub name: String,
    pub arguments: Vec<TransformArgument>,
}

/// The words of a transform list as functions; `None` for a word that is not one. Lengths are
/// read against `font_size`, `root_font_size` and `env`.
pub fn transform_list(
    text: &str,
    font_size: f32,
    root_font_size: f32,
    env: &Environment,
) -> Vec<Option<TransformFunction>> {
    words(text)
        .into_iter()
        .map(|call| {
            let name = function_name(call)?;
            let (_, arguments) = function_parts(call)?;
            Some(TransformFunction {
                name,
                arguments: split_trimmed(arguments, ',')
                    .into_iter()
                    .map(|argument| {
                        TransformArgument::read(argument, font_size, root_font_size, env)
                    })
                    .collect(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_list_reads_into_functions_with_their_arguments() {
        let env = Environment::default();
        let list = transform_list("translate(1em, 50%) matrix(1, NaN) 2 none", 10., 16., &env);
        assert_eq!(list.len(), 4);
        let translate = list[0].as_ref().unwrap();
        assert_eq!(translate.name, "translate");
        assert_eq!(
            translate.arguments[0].length,
            Some(LengthCalc {
                px: 10.,
                percent: 0.,
                has_percent: false,
            })
        );
        assert_eq!(translate.arguments[0].number, None);
        assert_eq!(
            translate.arguments[1].length,
            Some(LengthCalc {
                px: 0.,
                percent: 50.,
                has_percent: true,
            })
        );
        let matrix = list[1].as_ref().unwrap();
        assert_eq!(matrix.arguments[0].number, Some(1.));
        assert!(matrix.arguments[1].number.is_some_and(f32::is_nan));
        assert!(list[2].is_none() && list[3].is_none());
        // A number with an exponent is a number to a matrix and no length to a translation.
        let exponent = transform_list("translateX(1e1)", 10., 16., &env);
        assert_eq!(exponent[0].as_ref().unwrap().arguments[0].number, Some(10.));
        assert_eq!(exponent[0].as_ref().unwrap().arguments[0].length, None);
    }

    #[test]
    fn mat4_3d_composition_flattening_and_unprojection() {
        // `rotateY(90deg)` followed by `translateZ(50px)` translates +50 along +X.
        let m = Mat4::rotate_y(std::f32::consts::FRAC_PI_2) * Mat4::translate3d(0., 0., 50.);
        let p = m.project_point(0., 0., 0.).unwrap();
        assert!((p[0] - 50.).abs() < 1e-3 && p[1].abs() < 1e-3, "{p:?}");

        // Perspective projection round-trips cleanly through `unproject_point_to_z0`.
        let persp = Mat4::perspective(400.) * Mat4::rotate_y(30f32.to_radians());
        let screen = persp.project_point(40., 25., 0.).unwrap();
        let local = persp.unproject_point_to_z0(screen[0], screen[1]).unwrap();
        assert!(
            (local[0] - 40.).abs() < 1e-2 && (local[1] - 25.).abs() < 1e-2,
            "screen={screen:?}, local={local:?}"
        );
        assert!(persp.is_front_facing_at(40., 25.));
        assert!(!Mat4::rotate_y(std::f32::consts::PI).is_front_facing_at(0., 0.));

        // `flatten()` zeroes Z rows/columns while keeping 2D projection.
        let flat = Mat4::rotate_y(60f32.to_radians()).flatten();
        assert_eq!(flat.m[2], 0.);
        assert_eq!(flat.m[8], 0.);
        assert!((flat.m[0] - 0.5).abs() < 1e-3);
    }
}
