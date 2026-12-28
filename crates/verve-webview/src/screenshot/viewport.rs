//! 同一张绘制清单既能绘制整窗，也能为 GPU 合成生成局部透明纹理。

use super::{Command, DisplayList, GlyphRaster, ImageTable, NodeId, Rect, Rgba, VideoFrameTable};
use super::{Pixmap, masked, plan, render_inner};
use std::borrow::Cow;
use std::hash::{DefaultHasher, Hash, Hasher};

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
        render_inner(
            self.list,
            self.images,
            self.videos,
            (width, height),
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
    if width == 0 || height == 0 || !scale.is_finite() || scale <= 0. {
        return None;
    }
    let window = Rect::new(0., 0., width as f32 / scale, height as f32 / scale);
    let commands = plan::plan_within(list, offset_of, window).commands;
    LayerRaster {
        list,
        images,
        videos,
        glyphs,
        scale,
    }
    .render(&commands, (0, 0), (width, height), background)
}
