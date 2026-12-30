//! What the painter hands tiny-skia: paints of a colour or a gradient, rounded paths and
//! rings, blend modes, and BGRA pictures as premultiplied pixmaps.

use tiny_skia::{
    BlendMode as SkiaBlendMode, Color, GradientStop, LinearGradient, Paint, Path as SkiaPath,
    PathBuilder, Pixmap, Point, SpreadMode, Transform,
};
use verve_dom::Rect;
use verve_layout::{BlendMode, Rgba, gradient_line};

pub(super) fn solid([r, g, b, a]: Rgba) -> Paint<'static> {
    let mut paint = Paint {
        anti_alias: true,
        ..Paint::default()
    };
    paint.set_color(Color::from_rgba(r, g, b, a).unwrap_or(Color::TRANSPARENT));
    paint
}

/// The shader of a two-stop linear gradient over `bounds`: CSS's gradient line, centred in the
/// box, as long as the box is along it.
pub(super) fn linear(
    bounds: Rect,
    angle: f32,
    (from, at): (Rgba, f32),
    (to, then): (Rgba, f32),
) -> Option<tiny_skia::Shader<'static>> {
    let ([dx, dy], length) = gradient_line(angle, [bounds.width, bounds.height]);
    let (cx, cy) = (bounds.x + bounds.width / 2., bounds.y + bounds.height / 2.);
    let start = Point::from_xy(cx - dx * length / 2., cy - dy * length / 2.);
    let end = Point::from_xy(cx + dx * length / 2., cy + dy * length / 2.);
    let color = |[r, g, b, a]: Rgba| Color::from_rgba(r, g, b, a);
    LinearGradient::new(
        start,
        end,
        vec![
            GradientStop::new(at.clamp(0., 1.), color(from)?),
            GradientStop::new(then.clamp(0., 1.), color(to)?),
        ],
        SpreadMode::Pad,
        Transform::identity(),
    )
}

/// A rectangle with rounded corners (top left, top right, bottom right, bottom left). Radii that
/// would overlap along an edge are scaled down together (CSS Backgrounds 3, "Corner Overlap");
/// one corner may be as big as the box is high or wide, as in `border-start-start-radius: 24px`
/// on a 50 by 30 box.
pub(crate) fn rounded(rect: Rect, radii: [f32; 4]) -> Option<SkiaPath> {
    rounded_elliptical(rect, radii, radii)
}

/// A rectangle with distinct horizontal (`rx`) and vertical (`ry`) corner radii.
pub(super) fn rounded_elliptical(
    rect: Rect,
    radii_x: [f32; 4],
    radii_y: [f32; 4],
) -> Option<SkiaPath> {
    let rx = radii_x.map(|r| r.max(0.));
    let ry = radii_y.map(|r| r.max(0.));
    let scale = [
        rect.width / (rx[0] + rx[1]),
        rect.height / (ry[1] + ry[2]),
        rect.width / (rx[2] + rx[3]),
        rect.height / (ry[3] + ry[0]),
    ]
    .into_iter()
    .filter(|ratio| ratio.is_finite())
    .fold(1_f32, f32::min);
    let [tlx, trx, brx, blx] = rx.map(|r| r * scale);
    let [tly, try_, bry, bly] = ry.map(|r| r * scale);
    let k = 0.552_284_8;
    let (x, y, right, bottom) = (rect.x, rect.y, rect.x + rect.width, rect.y + rect.height);
    let mut path = PathBuilder::new();
    path.move_to(x + tlx, y);
    path.line_to(right - trx, y);
    path.cubic_to(
        right - trx * (1. - k),
        y,
        right,
        y + try_ * (1. - k),
        right,
        y + try_,
    );
    path.line_to(right, bottom - bry);
    path.cubic_to(
        right,
        bottom - bry * (1. - k),
        right - brx * (1. - k),
        bottom,
        right - brx,
        bottom,
    );
    path.line_to(x + blx, bottom);
    path.cubic_to(
        x + blx * (1. - k),
        bottom,
        x,
        bottom - bly * (1. - k),
        x,
        bottom - bly,
    );
    path.line_to(x, y + tly);
    path.cubic_to(x, y + tly * (1. - k), x + tlx * (1. - k), y, x + tlx, y);
    path.close();
    path.finish()
}

pub(super) fn skia_blend(mode: BlendMode) -> SkiaBlendMode {
    match mode {
        BlendMode::Normal => SkiaBlendMode::SourceOver,
        BlendMode::Multiply => SkiaBlendMode::Multiply,
        BlendMode::Screen => SkiaBlendMode::Screen,
        BlendMode::Overlay => SkiaBlendMode::Overlay,
        BlendMode::Darken => SkiaBlendMode::Darken,
        BlendMode::Lighten => SkiaBlendMode::Lighten,
        BlendMode::ColorDodge => SkiaBlendMode::ColorDodge,
        BlendMode::ColorBurn => SkiaBlendMode::ColorBurn,
        BlendMode::HardLight => SkiaBlendMode::HardLight,
        BlendMode::SoftLight => SkiaBlendMode::SoftLight,
        BlendMode::Difference => SkiaBlendMode::Difference,
        BlendMode::Exclusion => SkiaBlendMode::Exclusion,
        BlendMode::Hue => SkiaBlendMode::Hue,
        BlendMode::Saturation => SkiaBlendMode::Saturation,
        BlendMode::Color => SkiaBlendMode::Color,
        BlendMode::Luminosity => SkiaBlendMode::Luminosity,
    }
}

/// The border: the box less its padding box, whose corners are rounded less by the widths.
pub(super) fn ring(
    bounds: Rect,
    radii: [f32; 4],
    [top, right, bottom, left]: [f32; 4],
) -> Option<SkiaPath> {
    let inner = Rect::new(
        bounds.x + left,
        bounds.y + top,
        (bounds.width - left - right).max(0.),
        (bounds.height - top - bottom).max(0.),
    );
    let [tl, tr, br, bl] = radii;
    let inside = [
        (tl - left.max(top)).max(0.),
        (tr - right.max(top)).max(0.),
        (br - right.max(bottom)).max(0.),
        (bl - left.max(bottom)).max(0.),
    ];
    let mut path = PathBuilder::new();
    path.push_path(&rounded(bounds, radii)?);
    path.push_path(&rounded(inner, inside)?);
    path.finish()
}

/// Converts straight-alpha BGRA pixels into a tiny-skia premultiplied RGBA pixmap.
pub(super) fn bgra_to_pixmap(bytes: &[u8], width: u32, height: u32) -> Option<Pixmap> {
    let size = tiny_skia::IntSize::from_wh(width, height)?;
    let (pixels, tail) = bytes.as_chunks::<4>();
    if !tail.is_empty() || pixels.len() != (width as usize).checked_mul(height as usize)? {
        return None;
    }
    // 直接写入目标通道顺序。分块检查透明度，让不透明区域免做预乘。
    let mut rgba = Vec::with_capacity(pixels.len());
    for block in pixels.chunks(1024) {
        let start = rgba.len();
        rgba.extend(block.iter().map(|&[b, g, r, a]| [r, g, b, a]));
        if block.iter().any(|p| p[3] != 255) {
            verve_dom::canvas::premultiply(rgba[start..].as_flattened_mut());
        }
    }
    let rgba = rgba.into_flattened();
    Pixmap::from_vec(rgba, size)
}
