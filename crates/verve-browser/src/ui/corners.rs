//! GPUI 的 content mask 为矩形。网页由多层图元和独立视频纹理组成，容器的
//! rounded 只影响它自身的背景。最后仅在四个角绘制反向圆角，避免整页离屏合成。
use gpui::prelude::*;
use gpui::{
    BorderStyle, Bounds, ContentMask, Pixels, canvas, point, px, quad, rgb, size, transparent_black,
};

pub(crate) use crate::shell::layout::{CONTENT_RADIUS, FRAME_RADIUS};

#[derive(Clone, Copy)]
struct Corner {
    mask: Bounds<Pixels>,
    circle: Bounds<Pixels>,
}

fn corner(bounds: Bounds<Pixels>, r: Pixels, right: bool, bottom: bool) -> Corner {
    let center = point(
        if right {
            bounds.right() - r
        } else {
            bounds.left() + r
        },
        if bottom {
            bounds.bottom() - r
        } else {
            bounds.top() + r
        },
    );
    let origin = point(
        if right { center.x } else { bounds.left() },
        if bottom { center.y } else { bounds.top() },
    );
    // 大圆外半径为 2r，完全覆盖 r × r 的角。粗边框的内圈就是内容边缘。
    Corner {
        mask: Bounds::new(origin, size(r, r)),
        circle: Bounds::new(center - point(r * 2., r * 2.), size(r * 4., r * 4.)),
    }
}

/// 第一次描边挡住直角，第二次描边为外部背景留出 1px 的曲线边框。
/// 只提交四个小区域，无图片读回、路径栅格化或整页透明 overdraw。
pub(crate) fn corner_mask(
    radius: f32,
    background: u32,
    border: Option<u32>,
    bottom_only: bool,
) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let r = px(radius)
                .min(bounds.size.width * 0.5)
                .min(bounds.size.height * 0.5);
            if r < px(1.) {
                return;
            }
            for (right, bottom) in [(false, false), (true, false), (true, true), (false, true)] {
                if bottom_only && !bottom {
                    continue;
                }
                let c = corner(bounds, r, right, bottom);
                window.with_content_mask(Some(ContentMask { bounds: c.mask }), |window| {
                    let ring = |width, color| {
                        quad(
                            c.circle,
                            r * 2.,
                            transparent_black(),
                            width,
                            rgb(color),
                            BorderStyle::Solid,
                        )
                    };
                    if let Some(stroke) = border {
                        window.paint_quad(ring(r, stroke));
                        window.paint_quad(ring(r - px(1.), background));
                    } else {
                        window.paint_quad(ring(r, background));
                    }
                });
            }
        },
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rings_follow_offset_fractional_frames_and_only_cover_their_corner() {
        for scale in [1.0, 1.25, 1.5, 2.0] {
            let bounds = Bounds::new(point(px(253.5), px(37.)), size(px(501.2), px(637.5)));
            let r = px(CONTENT_RADIUS * scale);
            for (right, bottom) in [(false, false), (true, false), (true, true), (false, true)] {
                let c = corner(bounds, r, right, bottom);
                assert_eq!(c.mask.size, size(r, r));
                assert!(!c.mask.contains(&bounds.center()));
                let edge = point(
                    if right { bounds.right() } else { bounds.left() },
                    if bottom {
                        bounds.bottom()
                    } else {
                        bounds.top()
                    },
                );
                let d = edge - c.circle.center();
                let distance = f32::from(d.x).hypot(f32::from(d.y));
                assert!(distance > f32::from(r + px(1.)) && distance < f32::from(r * 2.));
                let delta = c.mask.center() - c.circle.center();
                assert!(f32::from(delta.x).hypot(f32::from(delta.y)) < f32::from(r));
            }
        }
    }
}
