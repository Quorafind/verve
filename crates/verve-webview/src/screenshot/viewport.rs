//! 同一张绘制清单既能绘制整窗，也能为 GPU 合成生成局部透明纹理。

use super::{Command, DisplayList, GlyphRaster, ImageTable, NodeId, Rect, Rgba, VideoFrameTable};
use super::{Pixmap, masked, plan, render_inner};
use std::borrow::Cow;
use std::hash::{DefaultHasher, Hash, Hasher};

/// 将 CSS 视口换算成物理像素，返回图像宽高与实际光栅比例。
/// 正常尺寸四舍五入，与显示端对齐。超出预算时等比降低采样率，不改变页面布局。
pub fn raster_target(
    (w, h, scale): (f32, f32, f32),
    max_side: u32,
    max_pixels: u64,
) -> Option<(u32, u32, f32)> {
    if ![w, h, scale].into_iter().all(|v| v.is_finite() && v > 0.) {
        return None;
    }
    let fits = |x: u32, y: u32| {
        x <= max_side && y <= max_side && u64::from(x) * u64::from(y) <= max_pixels
    };
    let width = (w * scale).round().max(1.) as u32;
    let height = (h * scale).round().max(1.) as u32;
    if fits(width, height) {
        return Some((width, height, scale));
    }
    let bounded = (max_side as f32 / w.max(h)).min((max_pixels as f32 / (w * h)).sqrt());
    if !bounded.is_finite() || bounded <= 0. {
        return None;
    }
    // 预算边缘向下取整，避免四舍五入使最后一行或列溢出。
    let width = (w * bounded).floor().max(1.) as u32;
    let height = (h * bounded).floor().max(1.) as u32;
    fits(width, height).then_some((width, height, bounded))
}

pub struct LayerRaster<'a> {
    pub list: &'a DisplayList,
    pub images: &'a ImageTable,
    pub videos: &'a VideoFrameTable,
    pub glyphs: &'a dyn GlyphRaster,
    pub scale: f32,
}

impl LayerRaster<'_> {
    /// 与 GPUI 的离屏效果共用缓存身份。平移后局部像素不变时复用同一纹理。
    pub fn cache_key(
        &self,
        commands: &[Command],
        (x, y): (i32, i32),
        size: (u32, u32),
        background: Option<Rgba>,
    ) -> u64 {
        let mut hash = DefaultHasher::new();
        (
            self.scale.to_bits(),
            size,
            background.map(|c| c.map(f32::to_bits)),
        )
            .hash(&mut hash);
        crate::effect_key::hash_commands(
            &mut hash,
            self.list,
            self.images,
            self.videos,
            commands,
            [x as f32 / self.scale, y as f32 / self.scale],
            self.scale,
        );
        hash.finish()
    }

    /// 输入为完整的命令组。原点、尺寸用设备像素，返回预乘 RGBA。
    pub fn render(
        &self,
        commands: &[Command],
        origin: (i32, i32),
        (width, height): (u32, u32),
        background: Option<Rgba>,
    ) -> Option<Pixmap> {
        if width == 0 || height == 0 || !self.scale.is_finite() || self.scale <= 0. {
            return None;
        }
        self.paint(commands, origin, Pixmap::new(width, height)?, background)
    }

    /// 在同一张设备画布继续重放完整的顶层绘制步骤，保留底图预乘通道。
    #[cfg(feature = "renderer-process")]
    pub fn paint_over(&self, commands: &[Command], picture: Pixmap) -> Option<Pixmap> {
        self.paint(commands, (0, 0), picture, None)
    }

    /// 在预乘 RGBA 底图上重放独立合成组。子图层使用全局设备坐标，
    /// 仅最后一次整数贴回减去局部原点，不能用于直接绘制的普通图元。
    #[cfg(feature = "renderer-process")]
    pub fn composite_patch(
        &self,
        groups: &[&[Command]],
        origin: (i32, i32),
        size: (u32, u32),
        background: &[u8],
    ) -> Option<Pixmap> {
        use crate::plan::Shape;
        if self.scale != 1.
            || !groups.iter().all(|group| {
                let mut steps = plan::paint_steps(group);
                steps.next().is_some_and(|s| {
                    matches!(
                        s.commands[0].shape,
                        Shape::RoundedClipBegin { .. } | Shape::OpacityBegin(_)
                    )
                }) && steps.next().is_none()
            })
        {
            return None;
        }
        let size = tiny_skia::IntSize::from_wh(size.0, size.1)?;
        let picture = Pixmap::from_vec(background.to_vec(), size)?;
        let mut painter = super::Painter::over(picture, self.list, self.images, self.videos);
        painter.glyphs = Some((self.glyphs, 1.));
        painter.patch_origin = origin;
        for group in groups {
            painter.run(group);
        }
        Some(painter.picture)
    }

    /// 局部刷新不透明视口，命令由渲染进程的损伤分析筛选。
    /// 只接受普通图元、横排文字和圆角裁剪组。其他组合需用整帧绘制。
    #[cfg(feature = "renderer-process")]
    pub fn render_patch(
        &self,
        commands: &[Command],
        origin: (i32, i32),
        size: (u32, u32),
        background: Rgba,
    ) -> Option<Pixmap> {
        self.render_patch_inner(commands, origin, size, background, None)
    }

    /// 与 [`Self::render_patch`] 相同，但在绘制 `holes` 中的直通视频/GPU 画布节点时
    /// 改为清除透明像素挖孔，以便宿主将原生 GPU 表面作为底层（underlay）合成到 HTML 之下。
    #[cfg(feature = "renderer-process")]
    pub fn render_patch_with_holes(
        &self,
        commands: &[Command],
        origin: (i32, i32),
        size: (u32, u32),
        background: Rgba,
        holes: &std::collections::HashSet<NodeId>,
    ) -> Option<Pixmap> {
        if holes.is_empty() {
            return self.render_patch(commands, origin, size, background);
        }
        self.render_patch_inner(commands, origin, size, background, Some(holes))
    }

    #[cfg(feature = "renderer-process")]
    fn render_patch_inner(
        &self,
        commands: &[Command],
        origin: (i32, i32),
        size: (u32, u32),
        background: Rgba,
        holes: Option<&std::collections::HashSet<NodeId>>,
    ) -> Option<Pixmap> {
        use crate::plan::Shape;
        if origin == (0, 0) && holes.is_none() {
            return self.render(commands, origin, size, Some(background));
        }
        if size.0 == 0 || size.1 == 0 || !self.scale.is_finite() || self.scale <= 0. {
            return None;
        }
        let [r, g, b, a] = background;
        let mut picture = Pixmap::new(size.0, size.1)?;
        picture.fill(super::Color::from_rgba(r, g, b, a)?);
        let placed: Cow<'_, [Command]> = if origin == (0, 0) {
            if self.scale == 1. {
                Cow::Borrowed(commands)
            } else {
                Cow::Owned(masked::moved_all(commands, (0, 0), self.scale))
            }
        } else {
            let mut moved = Vec::with_capacity(commands.len());
            let mut depth = 0usize;
            for command in commands {
                // 整个圆角组保留设备坐标。先减去局部原点再移动到组内会丢失
                // f32 的低位，导致组内半像素位置的静止文字错开一列。
                if matches!(command.shape, Shape::RoundedClipBegin { .. }) {
                    depth += 1;
                }
                let offset = if depth == 0 { origin } else { (0, 0) };
                let mut local = masked::moved(command, offset, self.scale)?;
                if matches!(command.shape, Shape::RoundedClipEnd) {
                    depth = depth.saturating_sub(1);
                } else if depth == 0
                    && let Shape::Glyphs { origin: pen, .. } = &command.shape
                    && let Shape::Glyphs {
                        origin: shifted, ..
                    } = &mut local.shape
                {
                    // 顶层文字的裁剪框仍在局部画布，字形取整后才减整数原点。
                    *shifted = pen.map(|v| v * self.scale);
                }
                moved.push(local);
            }
            Cow::Owned(moved)
        };
        let mut painter = super::Painter::over(picture, self.list, self.images, self.videos);
        painter.glyphs = Some((self.glyphs, self.scale));
        painter.patch_origin = origin;
        painter.video_holes = holes;
        painter.run(&placed);
        Some(painter.picture)
    }

    fn paint(
        &self,
        commands: &[Command],
        origin: (i32, i32),
        picture: Pixmap,
        background: Option<Rgba>,
    ) -> Option<Pixmap> {
        render_inner(
            self.list,
            self.images,
            self.videos,
            picture,
            background,
            || {
                if origin == (0, 0) && self.scale == 1. {
                    Cow::Borrowed(commands)
                } else {
                    Cow::Owned(masked::moved_all(commands, origin, self.scale))
                }
            },
            Some((self.glyphs, self.scale)),
        )
    }

    /// 按物理尺寸重用上一帧的内存。全帧覆盖，透明背景也不能带入旧像素。
    pub fn render_viewport(
        &self,
        (width, height): (u32, u32),
        background: Option<Rgba>,
        offset_of: &dyn Fn(NodeId) -> Option<[f32; 2]>,
        previous: Option<Pixmap>,
    ) -> Option<Pixmap> {
        if width == 0 || height == 0 || !self.scale.is_finite() || self.scale <= 0. {
            return None;
        }
        let picture = match previous.filter(|p| (p.width(), p.height()) == (width, height)) {
            Some(mut p) => {
                if background.is_none() {
                    p.data_mut().fill(0);
                }
                p
            }
            None => Pixmap::new(width, height)?,
        };
        let window = Rect::new(
            0.,
            0.,
            width as f32 / self.scale,
            height as f32 / self.scale,
        );
        let commands = plan::paint_plan_within(self.list, offset_of, window, false).commands;
        self.paint(&commands, (0, 0), picture, background)
    }
}

/// 仅栅格化可见视口。目标是设备像素宽、高及每 CSS 像素对应的设备像素数。
/// 滚动偏移和显示清单保留 CSS 坐标，字形栅格器接收设备像素字号。
pub fn render_viewport_with_text(
    list: &DisplayList,
    images: &ImageTable,
    videos: &VideoFrameTable,
    (width, height, scale): (u32, u32, f32),
    background: Option<Rgba>,
    offset_of: &dyn Fn(NodeId) -> Option<[f32; 2]>,
    glyphs: &dyn GlyphRaster,
) -> Option<Pixmap> {
    LayerRaster {
        list,
        images,
        videos,
        glyphs,
        scale,
    }
    .render_viewport((width, height), background, offset_of, None)
}

#[cfg(test)]
mod tests {
    use super::raster_target;

    #[test]
    fn raster_target_preserves_fractional_and_thumbnail_scales() {
        for (scale, w, h) in [
            (0.5, 270, 215),
            (1., 539, 430),
            (1.25, 674, 538),
            (1.5, 809, 645),
            (2., 1078, 860),
        ] {
            assert_eq!(
                raster_target((539., 430., scale), 2048, 1 << 20),
                Some((w, h, scale))
            );
        }
        assert_eq!(raster_target((0.1, 0.1, 1.), 1, 1), Some((1, 1, 1.)));
    }

    #[test]
    fn raster_target_caps_both_axes_with_one_scale() {
        assert_eq!(
            raster_target((16_384., 100., 1.), 8192, 16 << 20),
            Some((8192, 50, 0.5))
        );
        assert_eq!(
            raster_target((3072., 3072., 2.), 8192, 16 << 20),
            Some((4096, 4096, 4. / 3.))
        );
        assert_eq!(
            raster_target((200., 100., 2.), 400, 45_000),
            Some((300, 150, 1.5))
        );
    }

    #[test]
    fn raster_target_rejects_invalid_extents_and_empty_budgets() {
        for value in [0., -1., f32::NAN, f32::INFINITY] {
            for viewport in [(value, 1., 1.), (1., value, 1.), (1., 1., value)] {
                assert!(raster_target(viewport, 8192, 16 << 20).is_none());
            }
        }
        assert!(raster_target((f32::MAX, f32::MAX, 1.), 8192, 16 << 20).is_none());
        assert!(raster_target((540., 430., 1.), 0, 1024).is_none());
        assert!(raster_target((540., 430., 1.), 1024, 0).is_none());
    }
}
