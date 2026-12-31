//! Mask groups drawn into pictures (P45).
//!
//! GPUI has no offscreen layers, so a group the plan marks with [`Shape::MaskBegin`] and
//! [`Shape::MaskEnd`] is drawn by the software painter into a picture of the masked box: the
//! group's shapes, then each mask layer on a picture of its own, turned into coverage (alpha, or
//! luminance for `mask-mode: luminance`), combined with `mask-composite`, and multiplied into the
//! group. The window draws that picture (and the text of the group over it, unmasked: the
//! software painter has no fonts); a screenshot lays it on its own picture.

use std::sync::Arc;

use tiny_skia::{Color, FillRule, Paint, PathBuilder, Pixmap, Transform};
use verve_dom::Rect;
use verve_layout::{ClipPathShape, Composite, DisplayList, FilterOp, ImageTable};
use verve_page::VideoFrameTable;

use crate::plan::{Command, MaskPlan, MaskPlanLayer, Shape, TextClipPlan};
use crate::screenshot::{GlyphCtx, GlyphRaster, Painter};

/// The most pixels a side of a masked picture has.
const MOST_SIDE: u32 = 4096;

/// A masked group as pixels: premultiplied, with its top left at `(x, y)` in device pixels.
pub(crate) struct Baked {
    pub pixmap: Pixmap,
    pub x: i32,
    pub y: i32,
}

/// Shared scene tables and device scale factor passed to software offscreen bakers.
#[derive(Clone, Copy)]
pub(crate) struct BakeSurface<'a> {
    pub list: &'a DisplayList,
    pub images: &'a ImageTable,
    pub videos: &'a VideoFrameTable,
    pub scale: f32,
}

/// The device pixels `bounds` covers at `scale`: left, top, width and height.
pub(crate) fn device_rect(bounds: Rect, scale: f32) -> Option<(i32, i32, u32, u32)> {
    layer_rect(bounds, scale, MOST_SIDE)
}

/// 将逻辑包围盒向外取整到物理像素边界，避免裁掉亚像素边缘。
pub fn layer_rect(bounds: Rect, scale: f32, max_side: u32) -> Option<(i32, i32, u32, u32)> {
    let left = (bounds.x * scale).floor();
    let top = (bounds.y * scale).floor();
    let right = ((bounds.x + bounds.width) * scale).ceil();
    let bottom = ((bounds.y + bounds.height) * scale).ceil();
    let (width, height) = (right - left, bottom - top);
    (width >= 1. && height >= 1. && width <= max_side as f32 && height <= max_side as f32)
        .then_some((left as i32, top as i32, width as u32, height as u32))
}

/// The group's shapes, cut to the mask. `None` when nothing of it shows (a mask with no layers,
/// or a box of no size).
pub(crate) fn bake(
    surface: BakeSurface<'_>,
    group: &[Command],
    mask: &MaskPlan,
    glyph_ctx: Option<GlyphCtx<'_>>,
    glyphs: Option<(&dyn GlyphRaster, f32)>,
) -> Option<Baked> {
    let BakeSurface {
        list,
        images,
        videos,
        scale,
    } = surface;
    let (x, y, width, height) = device_rect(mask.bounds, scale)?;
    if mask.layers.is_empty() && mask.clip_shape.is_none() {
        return None;
    }
    let mut covered =
        Painter::over_with_glyphs(Pixmap::new(width, height)?, list, images, videos, glyph_ctx);
    covered.glyphs = glyphs;
    covered.run(&moved_all(group, (x, y), scale));
    // Bottom layer first: each layer above combines with what is under it.
    let mut under: Option<Vec<f32>> = None;
    for layer in mask.layers.iter().rev() {
        let mut painter = Painter::over(Pixmap::new(width, height)?, list, images, videos);
        painter.run(&moved_all(&layer.commands, (x, y), scale));
        let values = coverage(&painter.picture, layer.luminance);
        // 单层遮罩直接逐像素应用。只有后续还要合成时才保留浮点覆盖值。
        if mask.layers.len() == 1 && mask.clip_shape.is_none() {
            apply_coverage(&mut covered.picture, values);
        } else if let Some(below) = &mut under {
            for (dst, above) in below.iter_mut().zip(values) {
                *dst = combine(layer.composite, above, *dst);
            }
        } else {
            under = Some(values.collect());
        }
    }
    if let Some(shape) = &mask.clip_shape {
        let mut shape_cov = rasterize_clip_shape(shape, mask.bounds, (x, y, width, height), scale)?;
        if let Some(below) = under {
            for (dst, value) in shape_cov.iter_mut().zip(below) {
                *dst *= value;
            }
        }
        under = Some(shape_cov);
    }
    if let Some(values) = under {
        apply_coverage(&mut covered.picture, values);
    }
    Some(Baked {
        pixmap: covered.picture,
        x,
        y,
    })
}

fn apply_coverage(picture: &mut Pixmap, values: impl IntoIterator<Item = f32>) {
    for (pixel, shown) in picture
        .data_mut()
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(values)
    {
        if shown == 0. {
            *pixel = [0; 4];
        } else if shown != 1. {
            for byte in pixel {
                *byte = (f32::from(*byte) * shown).round() as u8;
            }
        }
    }
}

/// How much of each pixel a layer's picture lets through.
fn coverage(picture: &Pixmap, luminance: bool) -> impl Iterator<Item = f32> + '_ {
    picture.data().as_chunks::<4>().0.iter().map(move |pixel| {
        let [r, g, b, a] = [0, 1, 2, 3].map(|at| f32::from(pixel[at]) / 255.);
        // The colour is premultiplied, which is what the alpha scales a luminance by.
        if luminance {
            0.2125 * r + 0.7154 * g + 0.0721 * b
        } else {
            a
        }
    })
}

/// A layer's coverage `above` over what the layers `below` come to.
fn combine(how: Composite, above: f32, below: f32) -> f32 {
    match how {
        Composite::Add => above + below * (1. - above),
        Composite::Subtract => above * (1. - below),
        Composite::Intersect => above * below,
        Composite::Exclude => above * (1. - below) + below * (1. - above),
        Composite::DestinationOut => below * (1. - above),
    }
}

/// `commands` with their places moved to a picture whose top left is `(x, y)` device pixels at
/// `scale`. 字形笔位由绘制时使用的栅格器按设备比例处理。
pub(crate) fn moved_all(commands: &[Command], origin: (i32, i32), scale: f32) -> Vec<Command> {
    let mut out = Vec::with_capacity(commands.len());
    out.extend(
        commands
            .iter()
            .filter_map(|command| moved(command, origin, scale)),
    );
    out
}

pub(crate) fn moved(command: &Command, (x, y): (i32, i32), k: f32) -> Option<Command> {
    let to = Move {
        x: x as f32,
        y: y as f32,
        k,
    };
    let mut shape = command.shape.clone();
    if !to.move_shape(&mut shape) {
        return None;
    }
    Some(Command {
        clip: command.clip.as_ref().map(|clip| to.rect(clip)),
        shape,
    })
}

fn move_transform(m: &mut [f32; 6], tx: f32, ty: f32, k: f32) {
    // p' = k*p - (tx, ty) => M' = T(-tx,-ty) * S(k) * M * S(1/k) * T(tx,ty)
    let [a, b, c, d, e, f] = *m;
    let new_e = a * tx + c * ty + e * k - tx;
    let new_f = b * tx + d * ty + f * k - ty;
    *m = [a, b, c, d, new_e, new_f];
}

/// A move to a picture's top left, then a scale.
struct Move {
    x: f32,
    y: f32,
    k: f32,
}

impl Move {
    fn move_shape(&self, shape: &mut Shape) -> bool {
        let k = self.k;
        match shape {
            Shape::Glyphs {
                origin,
                size,
                bounds,
                ..
            } => {
                origin[0] = origin[0] * k - self.x;
                origin[1] = origin[1] * k - self.y;
                *size *= k;
                *bounds = self.rect(bounds);
            }
            Shape::Shadow { .. }
            | Shape::Fill { .. }
            | Shape::Border { .. }
            | Shape::StyledBorder { .. }
            | Shape::EllipticalFill { .. }
            | Shape::BorderImage { .. } => self.move_box_shape(shape),
            Shape::BackdropFilter {
                bounds,
                radii,
                filters,
            } => {
                self.place(bounds, Some(radii));
                scale_filters(filters, k);
            }
            Shape::TransformBegin(m) => move_transform(m, self.x, self.y, k),
            Shape::FilterBegin { bounds, filters } => {
                self.place(bounds, None);
                scale_filters(filters, k);
            }
            Shape::Picture {
                bounds,
                visible,
                radii,
                ..
            }
            | Shape::Video {
                bounds,
                visible,
                radii,
                ..
            } => {
                self.place(visible, Some(radii));
                self.place(bounds, None);
            }
            Shape::Decoration { bounds, .. } | Shape::Caret { bounds, .. } => {
                self.place(bounds, None);
            }
            Shape::MaskBegin(plan) => *plan = Arc::new(self.mask(plan)),
            Shape::TextClipBegin(plan) => *plan = Arc::new(self.text_clip(plan)),
            Shape::RoundedClipBegin { bounds, radii } => self.place(bounds, Some(radii)),
            Shape::TransformEnd
            | Shape::BlendBegin(_)
            | Shape::BlendEnd
            | Shape::FilterEnd
            | Shape::MaskEnd
            | Shape::TextClipEnd
            | Shape::RoundedClipEnd
            | Shape::OpacityBegin(_)
            | Shape::OpacityEnd => {}
        }
        true
    }

    fn move_box_shape(&self, shape: &mut Shape) {
        let k = self.k;
        match shape {
            Shape::Shadow {
                bounds,
                radii,
                offset,
                blur,
                spread,
                ..
            } => {
                *offset = offset.map(|v| v * k);
                (*blur, *spread) = (*blur * k, *spread * k);
                self.place(bounds, Some(radii));
            }
            Shape::Fill { bounds, radii, .. } => self.place(bounds, Some(radii)),
            Shape::Border {
                bounds,
                radii,
                widths,
                ..
            }
            | Shape::StyledBorder {
                bounds,
                radii,
                widths,
                ..
            } => {
                self.place(bounds, Some(radii));
                *widths = widths.map(|w| w * k);
            }
            Shape::EllipticalFill {
                bounds,
                radii_x,
                radii_y,
                ..
            } => {
                self.place(bounds, Some(radii_x));
                *radii_y = radii_y.map(|r| r * k);
            }
            Shape::BorderImage { bounds, widths, .. } => {
                self.place(bounds, None);
                *widths = widths.map(|w| w * k);
            }
            _ => {}
        }
    }

    fn rect(&self, r: &Rect) -> Rect {
        Rect::new(
            r.x * self.k - self.x,
            r.y * self.k - self.y,
            r.width * self.k,
            r.height * self.k,
        )
    }

    /// Moves `bounds`, and scales the `radii` of its corners.
    fn place(&self, bounds: &mut Rect, radii: Option<&mut [f32; 4]>) {
        *bounds = self.rect(bounds);
        if let Some(radii) = radii {
            *radii = radii.map(|radius| radius * self.k);
        }
    }

    fn mask(&self, plan: &MaskPlan) -> MaskPlan {
        let origin = (self.x as i32, self.y as i32);
        MaskPlan {
            bounds: self.rect(&plan.bounds),
            layers: (plan.layers.iter())
                .map(|layer| MaskPlanLayer {
                    commands: moved_all(&layer.commands, origin, self.k),
                    composite: layer.composite,
                    luminance: layer.luminance,
                })
                .collect(),
            clip_shape: plan
                .clip_shape
                .as_ref()
                .map(|s| scale_clip_shape(s, self.k)),
        }
    }

    fn text_clip(&self, plan: &TextClipPlan) -> TextClipPlan {
        let origin = (self.x as i32, self.y as i32);
        TextClipPlan {
            bounds: self.rect(&plan.bounds),
            fills: moved_all(&plan.fills, origin, self.k),
        }
    }
}

pub(crate) fn scale_filters(filters: &mut [FilterOp], k: f32) {
    for op in filters {
        match op {
            FilterOp::Blur(r) => *r *= k,
            FilterOp::DropShadow { offset, blur, .. } => {
                offset[0] *= k;
                offset[1] *= k;
                *blur *= k;
            }
            FilterOp::SvgFilter { margin, scale, .. } => {
                *margin *= k;
                *scale *= k;
            }
            _ => {}
        }
    }
}

fn scale_clip_shape(shape: &ClipPathShape, k: f32) -> ClipPathShape {
    match shape {
        ClipPathShape::Polygon { even_odd, points } => ClipPathShape::Polygon {
            even_odd: *even_odd,
            points: points.iter().map(|[x, y]| [x * k, y * k]).collect(),
        },
        ClipPathShape::Circle { cx, cy, r } => ClipPathShape::Circle {
            cx: cx * k,
            cy: cy * k,
            r: r * k,
        },
        ClipPathShape::Ellipse { cx, cy, rx, ry } => ClipPathShape::Ellipse {
            cx: cx * k,
            cy: cy * k,
            rx: rx * k,
            ry: ry * k,
        },
        ClipPathShape::Path { even_odd, d } => ClipPathShape::Path {
            even_odd: *even_odd,
            d: d.clone(),
        },
        ClipPathShape::SvgClip { svg } => ClipPathShape::SvgClip {
            svg: Arc::clone(svg),
        },
    }
}

fn rasterize_clip_shape(
    shape: &ClipPathShape,
    bounds: Rect,
    (x, y, width, height): (i32, i32, u32, u32),
    scale: f32,
) -> Option<Vec<f32>> {
    #[cfg(feature = "svg")]
    if let ClipPathShape::SvgClip { svg } = shape {
        return verve_layout::rasterize_svg_alpha(svg.as_bytes(), width, height);
    }
    let mut pixmap = Pixmap::new(width, height)?;
    let (path, rule) = match shape {
        ClipPathShape::Polygon { even_odd, points } => {
            let mut pb = PathBuilder::new();
            let Some((first, rest)) = points.split_first() else {
                return Some(vec![0.; (width * height) as usize]);
            };
            pb.move_to(first[0], first[1]);
            for pt in rest {
                pb.line_to(pt[0], pt[1]);
            }
            pb.close();
            (
                pb.finish()?,
                if *even_odd {
                    FillRule::EvenOdd
                } else {
                    FillRule::Winding
                },
            )
        }
        ClipPathShape::Circle { cx, cy, r } => {
            if *r <= 0. {
                return Some(vec![0.; (width * height) as usize]);
            }
            (PathBuilder::from_circle(*cx, *cy, *r)?, FillRule::Winding)
        }
        ClipPathShape::Ellipse { cx, cy, rx, ry } => {
            if *rx <= 0. || *ry <= 0. {
                return Some(vec![0.; (width * height) as usize]);
            }
            let oval = tiny_skia::Rect::from_xywh(cx - rx, cy - ry, rx * 2., ry * 2.)?;
            (PathBuilder::from_oval(oval)?, FillRule::Winding)
        }
        ClipPathShape::Path { even_odd, d } => (
            parse_svg_path(d)?,
            if *even_odd {
                FillRule::EvenOdd
            } else {
                FillRule::Winding
            },
        ),
        ClipPathShape::SvgClip { .. } => return None,
    };
    let mut paint = Paint {
        anti_alias: true,
        ..Paint::default()
    };
    paint.set_color(Color::WHITE);
    let transform = Transform::from_scale(scale, scale)
        .post_translate(bounds.x * scale - x as f32, bounds.y * scale - y as f32);
    pixmap.fill_path(&path, &paint, rule, transform, None);
    Some(coverage(&pixmap, false).collect())
}

fn skip_svg_sep(bytes: &[u8], idx: &mut usize) {
    while *idx < bytes.len() && (bytes[*idx].is_ascii_whitespace() || bytes[*idx] == b',') {
        *idx += 1;
    }
}

fn read_svg_num(d: &str, idx: &mut usize) -> Option<f32> {
    let bytes = d.as_bytes();
    skip_svg_sep(bytes, idx);
    let start = *idx;
    if *idx < bytes.len() && matches!(bytes[*idx], b'+' | b'-') {
        *idx += 1;
    }
    let mut dot = false;
    while *idx < bytes.len() {
        match bytes[*idx] {
            b'0'..=b'9' => *idx += 1,
            b'.' if !dot => {
                dot = true;
                *idx += 1;
            }
            b'e' | b'E' => {
                *idx += 1;
                if *idx < bytes.len() && matches!(bytes[*idx], b'+' | b'-') {
                    *idx += 1;
                }
            }
            _ => break,
        }
    }
    (*idx > start)
        .then(|| d[start..*idx].parse::<f32>().ok())
        .flatten()
}

fn apply_svg_curve(
    pb: &mut PathBuilder,
    cmd: u8,
    d: &str,
    i: &mut usize,
    cur: &mut (f32, f32),
) -> bool {
    let rel = cmd.is_ascii_lowercase();
    let (ox, oy) = if rel { *cur } else { (0., 0.) };
    if matches!(cmd, b'C' | b'c') {
        let Some(v) = (0..6)
            .map(|_| read_svg_num(d, i))
            .collect::<Option<Vec<_>>>()
        else {
            return false;
        };
        pb.cubic_to(
            ox + v[0],
            oy + v[1],
            ox + v[2],
            oy + v[3],
            ox + v[4],
            oy + v[5],
        );
        *cur = (ox + v[4], oy + v[5]);
        return true;
    }
    let Some(v) = (0..4)
        .map(|_| read_svg_num(d, i))
        .collect::<Option<Vec<_>>>()
    else {
        return false;
    };
    pb.quad_to(ox + v[0], oy + v[1], ox + v[2], oy + v[3]);
    *cur = (ox + v[2], oy + v[3]);
    true
}

/// Parses basic SVG path commands (`M/m/L/l/H/h/V/v/C/c/Q/q/Z/z`) into a `tiny_skia::Path`.
fn parse_svg_path(d: &str) -> Option<tiny_skia::Path> {
    let mut pb = PathBuilder::new();
    let bytes = d.as_bytes();
    let (mut i, mut cmd) = (0usize, b'M');
    let (mut cur, mut start) = ((0.0_f32, 0.0_f32), (0.0_f32, 0.0_f32));
    while i < bytes.len() {
        skip_svg_sep(bytes, &mut i);
        if i >= bytes.len() {
            break;
        }
        if bytes[i].is_ascii_alphabetic() {
            cmd = bytes[i];
            i += 1;
        }
        match cmd {
            b'M' | b'm' => {
                let (Some(x), Some(y)) = (read_svg_num(d, &mut i), read_svg_num(d, &mut i)) else {
                    break;
                };
                cur = if cmd == b'm' {
                    (cur.0 + x, cur.1 + y)
                } else {
                    (x, y)
                };
                start = cur;
                pb.move_to(cur.0, cur.1);
                cmd = if cmd == b'm' { b'l' } else { b'L' };
            }
            b'L' | b'l' => {
                let (Some(x), Some(y)) = (read_svg_num(d, &mut i), read_svg_num(d, &mut i)) else {
                    break;
                };
                cur = if cmd == b'l' {
                    (cur.0 + x, cur.1 + y)
                } else {
                    (x, y)
                };
                pb.line_to(cur.0, cur.1);
            }
            b'H' | b'h' => {
                let Some(x) = read_svg_num(d, &mut i) else {
                    break;
                };
                cur.0 = if cmd == b'h' { cur.0 + x } else { x };
                pb.line_to(cur.0, cur.1);
            }
            b'V' | b'v' => {
                let Some(y) = read_svg_num(d, &mut i) else {
                    break;
                };
                cur.1 = if cmd == b'v' { cur.1 + y } else { y };
                pb.line_to(cur.0, cur.1);
            }
            b'C' | b'c' | b'Q' | b'q' => {
                if !apply_svg_curve(&mut pb, cmd, d, &mut i, &mut cur) {
                    break;
                }
            }
            b'Z' | b'z' => {
                pb.close();
                cur = start;
            }
            _ => break,
        }
    }
    pb.finish()
}

/// Index of the matching close command for an open command at `commands[0]`.
pub(crate) fn paired_len(
    commands: &[Command],
    is_open: impl Fn(&Shape) -> bool,
    is_close: impl Fn(&Shape) -> bool,
) -> usize {
    let mut depth = 0_usize;
    for (at, command) in commands.iter().enumerate() {
        if is_open(&command.shape) {
            depth += 1;
        } else if is_close(&command.shape) {
            depth -= 1;
            if depth == 0 {
                return at;
            }
        }
    }
    commands.len()
}

/// The commands of the group that begins at `commands[0]` (a [`Shape::MaskBegin`]): how many there
/// are before its end, which is the next [`Shape::MaskEnd`] at the same depth.
pub(crate) fn group_len(commands: &[Command]) -> usize {
    paired_len(
        commands,
        |s| matches!(s, Shape::MaskBegin(_)),
        |s| matches!(s, Shape::MaskEnd),
    )
}

pub(crate) fn transform_group_len(commands: &[Command]) -> usize {
    paired_len(
        commands,
        |s| matches!(s, Shape::TransformBegin(_)),
        |s| matches!(s, Shape::TransformEnd),
    )
}

pub(crate) fn blend_group_len(commands: &[Command]) -> usize {
    paired_len(
        commands,
        |s| matches!(s, Shape::BlendBegin(_)),
        |s| matches!(s, Shape::BlendEnd),
    )
}

pub(crate) fn text_clip_group_len(commands: &[Command]) -> usize {
    paired_len(
        commands,
        |s| matches!(s, Shape::TextClipBegin(_)),
        |s| matches!(s, Shape::TextClipEnd),
    )
}

pub(crate) fn rounded_clip_group_len(commands: &[Command]) -> usize {
    paired_len(
        commands,
        |s| matches!(s, Shape::RoundedClipBegin { .. }),
        |s| matches!(s, Shape::RoundedClipEnd),
    )
}

pub(crate) fn opacity_group_len(commands: &[Command]) -> usize {
    paired_len(
        commands,
        |s| matches!(s, Shape::OpacityBegin(_)),
        |s| matches!(s, Shape::OpacityEnd),
    )
}
