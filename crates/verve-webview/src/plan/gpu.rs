//! 共享的 GPU 效果折叠。仅在合成顺序和重叠关系允许时将组效果下放到原语。
use super::{Command, Paint, Shape};
use verve_dom::Rect;
use verve_layout::Rgba;

/// Returns `Some([tx, ty])` when `m` is a pure 2D translation (identity linear part).
pub(crate) fn pure_translation([a, b, c, d, e, f]: [f32; 6]) -> Option<[f32; 2]> {
    const EPS: f32 = 1e-4;
    ((a - 1.).abs() < EPS && b.abs() < EPS && c.abs() < EPS && (d - 1.).abs() < EPS)
        .then_some([e, f])
}

/// 将简单变换和不透明度应用到原语。传入完整命令序列，无法安全折叠时整组回退。
pub fn flatten_gpu_group(group: &[Command]) -> Option<Vec<Command>> {
    // 用同一个输出缓冲区就地处理嵌套组，避免逐层递归和拷贝整个子树。
    let mut out: Vec<Command> = Vec::with_capacity(group.len());
    let mut scopes = Vec::new();
    let mut at = 0;
    while let Some(cmd) = group.get(at) {
        match &cmd.shape {
            Shape::OpacityBegin(alpha) if !alpha.is_finite() => return None,
            Shape::OpacityBegin(alpha) if *alpha <= 0.001 => {
                let len = crate::masked::opacity_group_len(&group[at..]);
                if at + len == group.len() {
                    return None;
                }
                at += len + 1;
                continue;
            }
            Shape::OpacityBegin(_) | Shape::TransformBegin(_) => {
                scopes.push((out.len(), &cmd.shape))
            }
            Shape::OpacityEnd => {
                let (start, Shape::OpacityBegin(alpha)) = scopes.pop()? else {
                    return None;
                };
                let sub = &mut out[start..];
                if *alpha < 0.999 {
                    if sub.len() > 32 || (sub.len() > 1 && !commands_pairwise_disjoint(sub)) {
                        return None;
                    }
                    for child in sub {
                        child.shape = scale_shape_alpha(&child.shape, *alpha);
                    }
                }
            }
            Shape::TransformEnd => {
                let (start, Shape::TransformBegin(matrix)) = scopes.pop()? else {
                    return None;
                };
                fold_transform(&mut out, start, *matrix)?;
            }
            shape if is_simple_opacity_shape(shape) => out.push(cmd.clone()),
            _ => return None,
        }
        at += 1;
    }
    scopes.is_empty().then_some(out)
}

fn fold_transform(out: &mut Vec<Command>, start: usize, matrix: [f32; 6]) -> Option<()> {
    if start == out.len() {
        return Some(());
    }
    if !matrix.iter().all(|v| v.is_finite()) {
        return None;
    }
    if let Some([tx, ty]) = pure_translation(matrix) {
        for child in &mut out[start..] {
            translate_shape(&mut child.shape, tx, ty)?;
        }
        return Some(());
    }
    let [sx, b, c, sy, tx, ty] = matrix;
    if b.abs() >= 1e-4 || c.abs() >= 1e-4 || sx < 0. || sy < 0. {
        return None;
    }
    if sx <= 1e-4 || sy <= 1e-4 {
        out.truncate(start);
    } else {
        for child in &mut out[start..] {
            child.shape = scale_translate_shape(&child.shape, (sx, sy), (tx, ty))?;
        }
    }
    Some(())
}

fn translate_rect(r: Rect, tx: f32, ty: f32) -> Rect {
    Rect::new(r.x + tx, r.y + ty, r.width, r.height)
}

fn translate_shape(shape: &mut Shape, tx: f32, ty: f32) -> Option<()> {
    match shape {
        Shape::Fill { bounds, .. }
        | Shape::Border { bounds, .. }
        | Shape::Decoration { bounds, .. }
        | Shape::Caret { bounds, .. } => *bounds = translate_rect(*bounds, tx, ty),
        Shape::Picture {
            bounds, visible, ..
        }
        | Shape::Video {
            bounds, visible, ..
        } => {
            *bounds = translate_rect(*bounds, tx, ty);
            *visible = translate_rect(*visible, tx, ty);
        }
        Shape::Glyphs { origin, bounds, .. } => {
            origin[0] += tx;
            origin[1] += ty;
            *bounds = translate_rect(*bounds, tx, ty);
        }
        _ => return None,
    }
    Some(())
}

fn scale_translate_rect(r: Rect, (sx, sy): (f32, f32), (tx, ty): (f32, f32)) -> Rect {
    Rect::new(r.x * sx + tx, r.y * sy + ty, r.width * sx, r.height * sy)
}

fn scale_translate_shape(
    shape: &Shape,
    (sx, sy): (f32, f32),
    (tx, ty): (f32, f32),
) -> Option<Shape> {
    let uniform = (sx - sy).abs() <= 1e-3;
    let map_radii = |radii: [f32; 4]| -> Option<[f32; 4]> {
        if radii == [0.; 4] {
            Some([0.; 4])
        } else if uniform {
            Some(radii.map(|r| r * sx))
        } else {
            None
        }
    };
    match shape {
        Shape::Fill {
            bounds,
            radii,
            paint: Paint::Solid(color),
        } => Some(Shape::Fill {
            bounds: scale_translate_rect(*bounds, (sx, sy), (tx, ty)),
            radii: map_radii(*radii)?,
            paint: Paint::Solid(*color),
        }),
        Shape::Picture {
            bounds,
            visible,
            radii,
            image,
            frame,
            alpha,
        } => Some(Shape::Picture {
            bounds: scale_translate_rect(*bounds, (sx, sy), (tx, ty)),
            visible: scale_translate_rect(*visible, (sx, sy), (tx, ty)),
            radii: map_radii(*radii)?,
            image: *image,
            frame: *frame,
            alpha: *alpha,
        }),
        Shape::Video {
            bounds,
            visible,
            radii,
            node,
            alpha,
        } => Some(Shape::Video {
            bounds: scale_translate_rect(*bounds, (sx, sy), (tx, ty)),
            visible: scale_translate_rect(*visible, (sx, sy), (tx, ty)),
            radii: map_radii(*radii)?,
            node: *node,
            alpha: *alpha,
        }),
        _ => None,
    }
}

pub(crate) fn is_simple_opacity_shape(shape: &Shape) -> bool {
    matches!(
        shape,
        Shape::Fill { .. }
            | Shape::Border { .. }
            | Shape::Glyphs { .. }
            | Shape::Decoration { .. }
            | Shape::Picture { .. }
            | Shape::Video { .. }
            | Shape::Caret { .. }
    )
}

pub(crate) fn commands_pairwise_disjoint(group: &[Command]) -> bool {
    let mut boxes: Vec<Rect> = Vec::with_capacity(group.len());
    for cmd in group {
        let Some(mut rect) = cmd.shape.effect_bounds() else {
            return false;
        };
        if let Some(clip) = cmd.clip {
            let Some(inter) = rect.intersection(&clip) else {
                continue;
            };
            rect = inter;
        }
        if boxes.iter().any(|prev| prev.intersection(&rect).is_some()) {
            return false;
        }
        boxes.push(rect);
    }
    true
}

fn scale_rgba(c: Rgba, alpha: f32) -> Rgba {
    [c[0], c[1], c[2], (c[3] * alpha).clamp(0., 1.)]
}

pub(crate) fn scale_shape_alpha(shape: &Shape, alpha: f32) -> Shape {
    let mut out = shape.clone();
    match &mut out {
        Shape::Fill { paint, .. } => match paint {
            Paint::Solid(c) => *c = scale_rgba(*c, alpha),
            Paint::Linear { from, to, .. } => {
                from.0 = scale_rgba(from.0, alpha);
                to.0 = scale_rgba(to.0, alpha);
            }
            Paint::Raster { alpha: a, .. } => *a = (*a * alpha).clamp(0., 1.),
        },
        Shape::Border { color, .. }
        | Shape::Glyphs { color, .. }
        | Shape::Decoration { color, .. }
        | Shape::Caret { color, .. } => *color = scale_rgba(*color, alpha),
        Shape::Picture { alpha: a, .. } | Shape::Video { alpha: a, .. } => {
            *a = (*a * alpha).clamp(0., 1.);
        }
        _ => {}
    }
    out
}
