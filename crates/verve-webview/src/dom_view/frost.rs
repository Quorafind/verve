//! GPUI 宿主浮层的局部模糊。复用网页已画出的命令和 CSS 滤镜缓存，不读取窗口像素。

use std::rc::Rc;
use std::sync::Arc;

use gpui::{Bounds, IntoElement, Pixels, Styled, TextSystem, canvas, px, size};
use verve_dom::Rect;
use verve_layout::FilterOp;

use super::{DomState, DomView};
use crate::pictures::Baked;
use crate::plan::{Paint, Shape, backdrop_slice};

const SCALE: f32 = 1. / 8.;
const BLUR: f32 = 16.;

#[cfg(test)]
mod tests;

impl DomView {
    /// 置于不透明的宿主底色上方。仅绘制此 WebView 和浮层相交的区域，无法采样时留空。
    pub fn frosted_backdrop(&self) -> impl IntoElement + use<> {
        let state = Rc::downgrade(&self.state);
        let document = self.state.borrow().document;
        canvas(
            |_, _, _| (),
            move |bounds, _, window, cx| {
                let Some(state) = state.upgrade() else { return };
                let mut state = state.borrow_mut();
                let Some((clip, baked)) = state.frost(document, bounds, Some(cx.text_system()))
                else {
                    return;
                };
                let _ = window.paint_image(clip, clip, Default::default(), baked.image, 0, false);
            },
        )
        .absolute()
        .left_0()
        .top_0()
        .size_full()
    }
}

impl DomState {
    fn frost(
        &mut self,
        document: u64,
        bounds: Bounds<Pixels>,
        fonts: Option<&Arc<TextSystem>>,
    ) -> Option<(Bounds<Pixels>, Baked)> {
        if self.document != document || self.waiting_for_list || self.waiting_for_snapshot {
            return None;
        }
        let (w, h) = self.viewport;
        let page = Bounds::new(self.input.origin, size(px(w), px(h)));
        let clip = bounds.intersect(&page);
        let offset = clip.origin - page.origin;
        let area = Rect::new(
            offset.x.into(),
            offset.y.into(),
            clip.size.width.into(),
            clip.size.height.into(),
        );
        // 只用已发布的绘制计划。避免悬停触发布局、滚动预测或深层效果树的重复遍历。
        let (list, _, plan) = self.plan.as_ref()?;
        if clip.is_empty()
            || !Arc::ptr_eq(list, self.list.as_ref()?)
            || (area.width * SCALE).ceil() * (area.height * SCALE).ceil() > 16_384.
            || plan.commands.len() > 1024
            || plan.commands.iter().any(|cmd| {
                matches!(
                    cmd.shape,
                    Shape::Video { .. }
                        | Shape::TransformBegin(_)
                        | Shape::BlendBegin(_)
                        | Shape::OpacityBegin(_)
                        | Shape::FilterBegin { .. }
                )
            })
        {
            return None;
        }
        let under = backdrop_slice(&plan.commands, area);
        if under.is_empty() || under.len() > 192 {
            return None;
        }
        // 小画布不限制源图解码、字形或阴影分配。只放行有界的基础图元和已解码小图。
        let mut glyphs_left: usize = 1024;
        let mut bytes_left: usize = 64 * 1024;
        for command in &under {
            match &command.shape {
                Shape::Fill {
                    paint: Paint::Solid(_) | Paint::Linear { .. },
                    ..
                }
                | Shape::Border { .. }
                | Shape::Decoration { .. }
                | Shape::Caret { .. }
                | Shape::RoundedClipBegin { .. }
                | Shape::RoundedClipEnd => {}
                Shape::Glyphs { glyphs, size, .. } if *size <= 256. => {
                    glyphs_left = glyphs_left.checked_sub(glyphs.len())?;
                }
                Shape::Picture {
                    image, frame: 0, ..
                } => {
                    let picture = self.images.get(*image)?;
                    let [(data, _)] = picture.frames.as_slice() else {
                        return None;
                    };
                    bytes_left = bytes_left.checked_sub(data.len())?;
                }
                _ => return None,
            }
        }
        let baked = self.pictures.backdrop_filtered(
            list,
            (&under, area, [0.; 4], &[FilterOp::Blur(BLUR)]),
            Rect::new(0., 0., w, h),
            SCALE,
            fonts,
            Some(document),
        )?;
        Some((clip, baked))
    }
}
