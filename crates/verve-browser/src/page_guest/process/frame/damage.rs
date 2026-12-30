//! 局部重画只保留上一帧的可见命令和图片身份。变换、组滤镜等无法证明
//! 影响范围的场景仍完整绘制并逐块校验像素。
use std::sync::{Arc, Weak};
use verve_dom::Rect;
use verve_layout::{GlyphOrientation, ImageFrames, ImageTable};
use verve_webview::plan::{Command, Paint, Shape};
use verve_webview::screenshot::GlyphRaster;

use super::tiles::Grid;
use super::visible::GlyphBudget;

/// 比较阶段的额外掩码查询上限，所有变化的字形串共用。
const MAX_INK_QUERIES: usize = 512;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct Region {
    pub origin: (i32, i32),
    pub size: (u32, u32),
}

impl Region {
    pub fn full(grid: Grid) -> Self {
        Self {
            origin: (0, 0),
            size: (grid.width, grid.height),
        }
    }

    // 只保留一圈抗锯齿像素。扩到图块边界会连带重画同块中未变的文字。
    pub(super) fn covering(grid: Grid, rect: Rect) -> Option<Self> {
        let span = |start: f32, length: f32, limit: u32| {
            let a = (start * grid.scale - 1.).floor() as u32;
            let b = ((start + length) * grid.scale + 1.).ceil() as u32;
            (a, b.min(limit).saturating_sub(a))
        };
        let (x, w) = span(rect.x, rect.width, grid.width);
        let (y, h) = span(rect.y, rect.height, grid.height);
        (w != 0 && h != 0).then_some(Self {
            origin: (x as i32, y as i32),
            size: (w, h),
        })
    }
}

#[derive(Default)]
pub(super) struct Damage {
    previous: Option<Vec<Command>>,
    // 弱引用指向帧描述而非像素切片，最后一个强引用消失时即可释放所有像素。
    pictures: Vec<Option<Weak<ImageFrames>>>,
}

impl Damage {
    pub fn commands(&self) -> Option<&[Command]> {
        self.previous.as_deref()
    }

    pub fn update(
        &self,
        commands: &[Command],
        grid: Grid,
        full: bool,
        raster: Option<&dyn GlyphRaster>,
    ) -> Option<Region> {
        let Some(previous) = self
            .previous
            .as_ref()
            .filter(|old| !full && old.len() == commands.len())
        else {
            return Some(Region::full(grid));
        };
        if std::ptr::eq(previous.as_slice(), commands) {
            return None;
        }
        let mut dirty: Option<Rect> = None;
        let mut text = false;
        // 比较只为少量变化文字查询掩码。长段落换色或整页滚动直接重画。
        let mut remaining = MAX_INK_QUERIES;
        for (a, b) in previous.iter().zip(commands) {
            if a == b {
                continue;
            }
            let change = if matches!(
                (&a.shape, &b.shape),
                (Shape::Glyphs { .. }, Shape::Glyphs { .. })
            ) {
                text = true;
                raster
                    .and_then(|raster| ink_change(&a.shape, &b.shape, grid, raster, &mut remaining))
            } else {
                changed_bounds(a, b)
            };
            let Some(change) = change else {
                return Some(Region::full(grid));
            };
            dirty = Some(dirty.map_or(change, |r| union(r, change)));
        }
        let region = Region::covering(grid, dirty?)?;
        if text
            && commands.iter().any(|cmd| {
                matches!(
                    cmd.shape,
                    Shape::RoundedClipBegin { .. } | Shape::RoundedClipEnd
                )
            })
        {
            return Some(Region::full(grid));
        }
        Some(region)
    }

    /// 仅图片表或清单换代时刷新。按绘制顺序记录，重复背景的每一格都有自己的范围。
    pub fn track_images(&mut self, images: Option<&ImageTable>) {
        self.pictures.clear();
        let (Some(commands), Some(images)) = (&self.previous, images) else {
            return;
        };
        for cmd in commands {
            match &cmd.shape {
                Shape::Picture {
                    image, frame: 0, ..
                } if images.vector(*image).is_none() => {
                    let source = images.get(*image);
                    if source.is_none_or(|frames| frames.frames.len() == 1) {
                        self.pictures.push(source.map(Arc::downgrade));
                        continue;
                    }
                }
                Shape::Picture { .. } | Shape::RoundedClipBegin { .. } | Shape::RoundedClipEnd => {}
                _ => continue,
            }
            self.pictures.clear();
            return;
        }
    }

    /// 只在命令逐项相等时按图片身份求差。解码前后缺图也是一种状态。
    pub fn image_update(
        &self,
        commands: &[Command],
        grid: Grid,
        images: &ImageTable,
    ) -> Option<Region> {
        let full = Some(Region::full(grid));
        let Some(previous) = self.commands() else {
            return full;
        };
        if !std::ptr::eq(previous, commands) && previous != commands {
            return full;
        }
        let mut dirty = None;
        let mut sources = self.pictures.iter();
        for cmd in commands {
            let Shape::Picture { image, bounds, .. } = &cmd.shape else {
                continue;
            };
            // 没有图片命令时，视口之外的解码无需重画。若命令有图片却未能
            // 追踪其身份（如动画、圆角组），仍回退整帧。
            let Some(old) = sources.next() else {
                return full;
            };
            let new = images.get(*image);
            if images.vector(*image).is_some() || new.is_some_and(|f| f.frames.len() != 1) {
                return full;
            }
            if old.as_ref().map(Weak::as_ptr) == new.map(Arc::as_ptr) {
                continue;
            }
            // 不按 CSS clip 收窄，保留采样边缘。只处理视口内设备像素对齐的矩形。
            if grid.window().intersection(bounds) != Some(*bounds)
                || ![bounds.x, bounds.y, bounds.width, bounds.height]
                    .into_iter()
                    .all(|v| (v * grid.scale).fract() == 0.)
            {
                return full;
            }
            dirty = Some(dirty.map_or(*bounds, |r| union(r, *bounds)));
        }
        dirty.and_then(|r| Region::covering(grid, r))
    }

    pub fn remember(&mut self, commands: Vec<Command>) -> Option<Vec<Command>> {
        // 不额外克隆清单，也不为超大页面保留无上限的跨帧缓存。
        let mut glyph_budget = GlyphBudget::default();
        let partial = commands.capacity() <= 2048
            && commands.iter().all(|cmd| {
                if let Shape::Glyphs { glyphs, .. } = &cmd.shape {
                    glyph_budget.add(glyphs);
                }
                matches!(
                    cmd.shape,
                    Shape::Fill {
                        paint: Paint::Solid(_),
                        ..
                    } | Shape::Glyphs {
                        orientation: GlyphOrientation::Horizontal,
                        ..
                    } | Shape::Decoration { .. }
                        | Shape::Picture { .. }
                        | Shape::Caret { .. }
                        | Shape::Border { .. }
                        | Shape::StyledBorder { .. }
                        | Shape::RoundedClipBegin { .. }
                        | Shape::RoundedClipEnd
                )
            });
        if partial {
            // 当前帧已完成光栅化。超限时同时取消两种基线，后续更新走整帧。
            self.previous = glyph_budget.fits(&commands).then_some(commands);
            None
        } else {
            self.previous = None;
            Some(commands)
        }
    }
}

/// 字体可能有负侧承和溢出的墨迹。按实际掩码求并集，不依赖排版估算框。
pub(super) fn ink(shape: &Shape, grid: Grid, raster: &dyn GlyphRaster) -> Option<Rect> {
    let Shape::Glyphs {
        origin,
        size,
        glyphs,
        orientation: GlyphOrientation::Horizontal,
        ..
    } = shape
    else {
        return None;
    };
    let scale = grid.scale;
    let size = *size * scale;
    if !size.is_finite() || size <= 0. {
        return None;
    }
    let mut run = None;
    for glyph in glyphs.iter() {
        let px = origin[0] * scale + glyph.x * scale;
        let py = origin[1] * scale;
        if !px.is_finite() || !py.is_finite() {
            return None;
        }
        let mask = raster.glyph(glyph.font, glyph.id, size)?;
        if let Some(visible) = mask.visible_ink(px, py, (grid.width, grid.height)) {
            run = Some(run.map_or(visible, |r| union(r, visible)));
        }
    }
    let r = run?;
    Some(Rect::new(
        r.x / scale,
        r.y / scale,
        r.width / scale,
        r.height / scale,
    ))
}

fn ink_change(
    before: &Shape,
    after: &Shape,
    grid: Grid,
    raster: &dyn GlyphRaster,
    remaining: &mut usize,
) -> Option<Rect> {
    let (
        Shape::Glyphs {
            origin: a,
            size: sa,
            glyphs: ga,
            orientation: GlyphOrientation::Horizontal,
            ..
        },
        Shape::Glyphs {
            origin: b,
            size: sb,
            glyphs: gb,
            orientation: GlyphOrientation::Horizontal,
            ..
        },
    ) = (before, after)
    else {
        return None;
    };
    *remaining = remaining.checked_sub(ga.len())?;
    let same = a == b && sa == sb && ga == gb;
    if !same {
        *remaining = remaining.checked_sub(gb.len())?;
    }
    let old = ink(before, grid, raster)?;
    if same {
        Some(old)
    } else {
        Some(union(old, ink(after, grid, raster)?))
    }
}

pub(super) fn union(a: Rect, b: Rect) -> Rect {
    let x = a.x.min(b.x);
    let y = a.y.min(b.y);
    Rect::new(
        x,
        y,
        (a.x + a.width).max(b.x + b.width) - x,
        (a.y + a.height).max(b.y + b.height) - y,
    )
}

fn changed_bounds(before: &Command, after: &Command) -> Option<Rect> {
    let (a, b) = match (&before.shape, &after.shape) {
        (
            Shape::Fill {
                bounds: a,
                radii: ra,
                paint: Paint::Solid(ca),
            },
            Shape::Fill {
                bounds: b,
                radii: rb,
                paint: Paint::Solid(cb),
            },
        ) => {
            // 同色矩形单边伸缩只影响两条边之间的带状区域。
            if before.clip == after.clip
                && ca == cb
                && *ra == [0.; 4]
                && *rb == [0.; 4]
                && a.x == b.x
                && a.y == b.y
                && a.width >= 0.
                && b.width >= 0.
                && a.height >= 0.
                && b.height >= 0.
            {
                if a.height == b.height {
                    return Some(Rect::new(
                        a.x + a.width.min(b.width),
                        a.y,
                        (a.width - b.width).abs(),
                        a.height,
                    ));
                }
                if a.width == b.width {
                    return Some(Rect::new(
                        a.x,
                        a.y + a.height.min(b.height),
                        a.width,
                        (a.height - b.height).abs(),
                    ));
                }
            }
            (a, b)
        }
        (Shape::Caret { bounds: a, .. }, Shape::Caret { bounds: b, .. }) => (a, b),
        _ => return None,
    };
    Some(union(*a, *b))
}

#[cfg(test)]
mod tests {
    use super::*;
    use verve_layout::{DisplayList, FontKey, ImageKey, VectorImage, canvas_key};
    use verve_page::VideoFrameTable;
    use verve_webview::screenshot::{GlyphMask, LayerRaster};

    struct NoText;

    impl GlyphRaster for NoText {
        fn glyph(&self, _: FontKey, _: u32, _: f32) -> Option<Arc<GlyphMask>> {
            unreachable!("矩形和光标无需栅格化字形")
        }
    }

    // 对比两条独立路径：全屏重画，以及将局部栅格按设备像素坐标贴回旧帧。
    fn compare(grid: Grid, before: Vec<Command>, after: Vec<Command>, expected: Region) {
        let images = ImageTable::default();
        compare_pixels(grid, before, after, &images, &images, &NoText, expected);
    }

    fn compare_pixels(
        grid: Grid,
        before: Vec<Command>,
        after: Vec<Command>,
        old: &ImageTable,
        new: &ImageTable,
        glyphs: &dyn GlyphRaster,
        expected: Region,
    ) {
        let draw = |commands: &[Command], region: Region, images: &ImageTable| {
            LayerRaster {
                list: &DisplayList::default(),
                images,
                videos: &VideoFrameTable::default(),
                glyphs,
                scale: grid.scale,
            }
            .render_patch(commands, region.origin, region.size, [1.; 4])
            .unwrap()
        };
        let full = Region::full(grid);
        let mut restored = draw(&before, full, old).take();
        let mut damage = Damage::default();
        damage.remember(before);
        damage.track_images(Some(old));
        let region = if std::ptr::eq(old, new) {
            damage.update(&after, grid, false, Some(glyphs))
        } else {
            damage.image_update(&after, grid, new)
        }
        .unwrap();
        assert_eq!(region, expected);
        assert_ne!(region, full);
        let reference = draw(&after, full, new);
        let patch = draw(&after, region, new);
        assert!(
            restored.as_slice() != reference.data(),
            "两帧必须存在可见变化"
        );
        let (x, y) = region.origin;
        for (row, bytes) in patch
            .data()
            .chunks_exact(region.size.0 as usize * 4)
            .enumerate()
        {
            let offset = ((y as usize + row) * grid.width as usize + x as usize) * 4;
            restored[offset..offset + bytes.len()].copy_from_slice(bytes);
        }
        if let Some(i) = restored
            .iter()
            .zip(reference.data())
            .position(|(a, b)| a != b)
        {
            let pixel = i / 4;
            panic!(
                "设备像素 ({}, {}) 通道 {} 不一致，局部 {}，整屏 {}",
                pixel % grid.width as usize,
                pixel / grid.width as usize,
                i % 4,
                restored[i],
                reference.data()[i],
            );
        }
    }

    struct Ink(f32);

    impl GlyphRaster for Ink {
        fn glyph(&self, _: FontKey, id: u32, size: f32) -> Option<Arc<GlyphMask>> {
            assert_eq!(size, 12. * self.0);
            if id == 0 {
                return None;
            }
            Some(Arc::new(GlyphMask {
                left: -5,
                top: -8,
                width: 7,
                height: 5,
                coverage: vec![if id == 1 { 180 } else { 255 }; 35],
            }))
        }
    }

    fn label(x: f32, id: u32) -> Command {
        Command {
            clip: None,
            shape: Shape::Glyphs {
                origin: [x, 24.],
                size: 12.,
                color: [0.1, 0.3, 0.4, 1.],
                // 故意不覆盖墨迹。若使用逻辑框，旧字左侧和上方都会残留。
                bounds: Rect::new(x, 24., 1., 1.),
                orientation: GlyphOrientation::Horizontal,
                glyphs: vec![verve_layout::PlacedGlyph {
                    id,
                    x: 2.,
                    font: FontKey(1),
                    byte: 0,
                    is_emoji: false,
                }]
                .into(),
            },
        }
    }

    #[test]
    fn partial_fill_keeps_static_ink_at_a_half_pixel() {
        let grid = Grid::new((320., 64.), 1.).unwrap();
        let images = ImageTable::default();
        // 笔位 195.5 的全帧结果是 196，先减局部原点再取整会变成 195。
        let scene = |width| vec![fill(width), label(193.5, 1)];
        compare_pixels(
            grid,
            scene(192.),
            scene(196.),
            &images,
            &images,
            &Ink(1.),
            Region {
                origin: (196, 19),
                size: (6, 32),
            },
        );
    }

    #[test]
    fn partial_image_keeps_static_ink_at_a_half_pixel() {
        let grid = Grid::new((320., 64.), 1.).unwrap();
        let key = ImageKey(1);
        let rect = Rect::new(197., 20., 4., 4.);
        let scene = vec![
            Command {
                clip: None,
                shape: Shape::Picture {
                    image: key,
                    bounds: rect,
                    visible: rect,
                    frame: 0,
                    alpha: 1.,
                    radii: [0.; 4],
                },
            },
            label(193.5, 1),
        ];
        let images = |blue| ImageTable::new([(key, frames(blue, 1))].into());
        compare_pixels(
            grid,
            scene.clone(),
            scene,
            &images(25),
            &images(140),
            &Ink(1.),
            Region {
                origin: (196, 19),
                size: (6, 6),
            },
        );
    }

    #[test]
    fn partial_fill_does_not_round_grouped_text_twice() {
        let images = ImageTable::default();
        let mut text = label(32.500_008, 1);
        if let Shape::Glyphs { glyphs, .. } = &mut text.shape {
            let mut glyph = glyphs.iter().next().unwrap();
            // 先减去局部原点再移入离屏组会丢掉笔位末位。整帧恰好取整到 198。
            glyph.x = 164.999_98;
            *glyphs = vec![glyph].into();
        }
        let scene = |width| {
            vec![
                fill(width),
                Command {
                    clip: None,
                    shape: Shape::RoundedClipBegin {
                        bounds: Rect::new(0., 0., 320., 64.),
                        radii: [4.; 4],
                    },
                },
                text.clone(),
                Command {
                    clip: None,
                    shape: Shape::RoundedClipEnd,
                },
            ]
        };
        compare_pixels(
            Grid::new((320., 64.), 1.).unwrap(),
            scene(192.),
            scene(196.),
            &images,
            &images,
            &Ink(1.),
            Region {
                origin: (196, 19),
                size: (6, 32),
            },
        );
    }

    #[test]
    fn partial_fill_keeps_grouped_and_plain_text_in_their_own_coordinate_spaces() {
        let images = ImageTable::default();
        for (scale, origin, size) in [
            (1., (196, 19), (6, 32)),
            (1.25, (245, 24), (8, 40)),
            (1.5, (294, 29), (9, 47)),
            (2., (393, 39), (10, 62)),
        ] {
            let grid = Grid::new((320., 64.), scale).unwrap();
            let begin = Command {
                clip: None,
                shape: Shape::RoundedClipBegin {
                    bounds: Rect::new(185.25, 12.5, 64., 42.),
                    radii: [4.; 4],
                },
            };
            let end = Command {
                clip: None,
                shape: Shape::RoundedClipEnd,
            };
            let edge = (origin.0 as f32 - 0.5) / scale - 2.;
            let scene = |width| {
                vec![
                    fill(width),
                    begin.clone(),
                    begin.clone(),
                    label(198., 1),
                    end.clone(),
                    end.clone(),
                    label(edge, 2),
                ]
            };
            compare_pixels(
                grid,
                scene(192.),
                scene(196.),
                &images,
                &images,
                &Ink(scale),
                Region { origin, size },
            );
        }
    }

    #[test]
    fn glyph_damage_charges_recolored_ink_once_and_shares_a_frame_budget() {
        use std::cell::Cell;
        struct Count(Cell<usize>);
        impl GlyphRaster for Count {
            fn glyph(&self, font: FontKey, id: u32, size: f32) -> Option<Arc<GlyphMask>> {
                self.0.set(self.0.get() + 1);
                Ink(1.).glyph(font, id, size)
            }
        }
        let grid = Grid::new((320., 64.), 1.).unwrap();
        let run = |n| {
            let mut cmd = label(20., 1);
            if let Shape::Glyphs { glyphs, .. } = &mut cmd.shape {
                let glyph = glyphs.iter().next().unwrap();
                *glyphs = vec![glyph; n].into();
            }
            cmd
        };
        for (last, expected, calls) in [
            (
                1,
                Region {
                    origin: (16, 15),
                    size: (9, 7),
                },
                MAX_INK_QUERIES,
            ),
            (2, Region::full(grid), MAX_INK_QUERIES - 1),
        ] {
            let before = vec![run(MAX_INK_QUERIES - 1), run(last)];
            let mut after = before.clone();
            for cmd in &mut after {
                if let Shape::Glyphs { color, .. } = &mut cmd.shape {
                    *color = [0.2, 0.5, 0.3, 1.];
                }
            }
            let raster = Count(Cell::new(0));
            let mut damage = Damage::default();
            damage.remember(before);
            assert_eq!(
                damage.update(&after, grid, false, Some(&raster)),
                Some(expected)
            );
            assert_eq!(raster.0.get(), calls);
        }
    }

    #[test]
    fn glyph_damage_does_not_rasterize_unbounded_runs_while_comparing() {
        let grid = Grid::new((320., 64.), 1.).unwrap();
        let mut before = label(20., 1);
        if let Shape::Glyphs { glyphs, .. } = &mut before.shape {
            let glyph = glyphs.iter().next().unwrap();
            *glyphs = vec![glyph; 4096].into();
        }
        let mut after = before.clone();
        if let Shape::Glyphs { color, .. } = &mut after.shape {
            *color = [0.2, 0.5, 0.3, 1.];
        }
        let mut damage = Damage::default();
        damage.remember(vec![before]);
        assert_eq!(
            damage.update(&[after], grid, false, Some(&NoText)),
            Some(Region::full(grid))
        );
    }

    #[test]
    fn glyph_damage_tracks_both_masks_and_repaints_overlapping_static_ink() {
        let images = ImageTable::default();
        for (scale, origin, size) in [
            (1., (196, 15), (17, 7)),
            (1.25, (247, 21), (19, 7)),
            (2., (398, 39), (25, 7)),
        ] {
            let grid = Grid::new((320., 64.), scale).unwrap();
            let fixed = label(198., 1);
            compare_pixels(
                grid,
                vec![fixed.clone(), label(200., 1)],
                vec![fixed, label(208., 2)],
                &images,
                &images,
                &Ink(scale),
                Region { origin, size },
            );
        }
    }

    #[test]
    fn glyph_damage_clips_overhang_at_the_viewport_and_preserves_the_command_clip() {
        let grid = Grid::new((32., 32.), 1.).unwrap();
        let images = ImageTable::default();
        let mut old = label(-1.5, 1);
        let mut new = label(-1.5, 2);
        old.clip = Some(Rect::new(1., 16., 8., 3.));
        new.clip = Some(Rect::new(0., 18., 2., 3.));
        compare_pixels(
            grid,
            vec![old],
            vec![new],
            &images,
            &images,
            &Ink(1.),
            Region {
                origin: (0, 15),
                size: (4, 7),
            },
        );
    }

    #[test]
    fn glyph_damage_falls_back_for_unknown_ink_orientation_and_groups() {
        let grid = Grid::new((320., 64.), 1.).unwrap();
        let full = Some(Region::full(grid));
        let mut damage = Damage::default();
        let changed = label(208., 2);
        damage.remember(vec![label(200., 1)]);
        assert_eq!(
            damage.update(std::slice::from_ref(&changed), grid, false, None),
            full
        );
        assert_eq!(
            damage.update(&[label(208., 0)], grid, false, Some(&Ink(1.))),
            full
        );
        let mut vertical = changed.clone();
        if let Shape::Glyphs { orientation, .. } = &mut vertical.shape {
            *orientation = GlyphOrientation::VerticalUpright;
        }
        assert_eq!(
            damage.update(&[vertical], grid, false, Some(&Ink(1.))),
            full
        );
        let images = ImageTable::default();
        compare_pixels(
            grid,
            vec![label(200., 1), label(193.5, 1)],
            vec![changed.clone(), label(193.5, 1)],
            &images,
            &images,
            &Ink(1.),
            Region {
                origin: (196, 15),
                size: (17, 7),
            },
        );
        for guard in [
            Command {
                clip: None,
                shape: Shape::RoundedClipEnd,
            },
            Command {
                clip: None,
                shape: Shape::TransformEnd,
            },
        ] {
            damage.remember(vec![label(200., 1), guard.clone()]);
            assert_eq!(
                damage.update(&[changed.clone(), guard], grid, false, Some(&Ink(1.))),
                full
            );
        }
    }

    fn photo(image: ImageKey, x: f32) -> Command {
        let bounds = Rect::new(x, 8., 4., 4.);
        Command {
            clip: Some(Rect::new(0., 0., 300., 11.)),
            shape: Shape::Picture {
                image,
                bounds,
                visible: bounds,
                frame: 0,
                alpha: 1.,
                radii: [0.; 4],
            },
        }
    }

    fn frames(blue: u8, count: usize) -> Arc<ImageFrames> {
        Arc::new(ImageFrames {
            width: 4,
            height: 4,
            frames: vec![
                (
                    Arc::from([blue, 25, 75, 220].repeat(16)),
                    std::time::Duration::ZERO
                );
                count
            ],
            loops: 1,
        })
    }

    #[test]
    fn image_damage_repaints_each_occurrence_on_decode_replace_and_remove() {
        let commands = vec![
            photo(ImageKey(1), 250.),
            photo(ImageKey(2), 2.),
            photo(ImageKey(1), 262.),
        ];
        let fixed = frames(10, 1);
        let empty = ImageTable::new([(ImageKey(2), fixed.clone())].into());
        let a =
            ImageTable::new([(ImageKey(1), frames(130, 1)), (ImageKey(2), fixed.clone())].into());
        let b = ImageTable::new([(ImageKey(1), frames(200, 1)), (ImageKey(2), fixed)].into());
        for (scale, origin, size) in [(1., (249, 7), (18, 6)), (2., (499, 15), (34, 10))] {
            let grid = Grid::new((320., 24.), scale).unwrap();
            for (old, new) in [(&empty, &a), (&a, &b), (&b, &empty)] {
                compare_pixels(
                    grid,
                    commands.clone(),
                    commands.clone(),
                    old,
                    new,
                    &NoText,
                    Region { origin, size },
                );
            }
        }
    }

    #[test]
    fn glyph_budgets_charge_whole_buffers_once_and_fall_back_to_full_refresh() {
        use super::super::visible::Scene;
        use verve_layout::{GlyphBuf, Glyphs};

        let mut text = label(0., 1);
        let Shape::Glyphs { glyphs, .. } = &mut text.shape else {
            unreachable!()
        };
        // 两个内容相同、分配不同的 320 KiB 缓冲。每条命令只显示一个字形。
        let placed = vec![glyphs.first().unwrap(); 40_960];
        let a = GlyphBuf::from_placed(&placed);
        let b = GlyphBuf::from_placed(&placed);
        *glyphs = Glyphs::part(&a, 0..1, 0., 0);
        let mut other = text.clone();
        if let Shape::Glyphs { glyphs, .. } = &mut other.shape {
            *glyphs = Glyphs::part(&b, 0..1, 0., 0);
        }
        let list = DisplayList::default();
        let mut damage = Damage::default();
        let shared = vec![text.clone(); 8];
        assert!(Scene::capture(shared.clone(), &list, &ImageTable::default()).is_some());
        assert!(damage.remember(shared).is_none());
        assert!(damage.commands().is_some());

        let distinct = vec![text, other];
        assert!(Scene::capture(distinct.clone(), &list, &ImageTable::default()).is_none());
        assert!(damage.remember(distinct).is_none());
        assert!(damage.commands().is_none());
        assert_eq!(Arc::strong_count(&a), 1);
        assert_eq!(Arc::strong_count(&b), 1);
        let grid = Grid::new((320., 64.), 1.).unwrap();
        assert_eq!(
            damage.image_update(&[fill(60.)], grid, &ImageTable::default()),
            Some(Region::full(grid))
        );
        damage.remember(vec![fill(60.)]);
        assert!(damage.commands().is_some());
    }

    #[test]
    fn image_refresh_uses_only_safe_bounded_command_baselines() {
        let grid = Grid::new((320., 64.), 1.).unwrap();
        let images = ImageTable::new([(ImageKey(1), frames(82, 1))].into());
        let mut damage = Damage::default();
        damage.remember(vec![fill(60.)]);
        damage.track_images(Some(&ImageTable::default()));
        let commands = damage.commands().unwrap();
        assert_eq!(damage.image_update(commands, grid, &images), None);
        assert_eq!(damage.update(commands, grid, false, Some(&NoText)), None);
        assert_eq!(
            damage.update(commands, grid, true, Some(&NoText)),
            Some(Region::full(grid))
        );
        for commands in [
            vec![fill(60.); 2049],
            vec![
                Command {
                    clip: None,
                    shape: Shape::TransformBegin([1., 0., 0., 1., 2., 3.]),
                },
                fill(60.),
                Command {
                    clip: None,
                    shape: Shape::TransformEnd,
                },
            ],
        ] {
            damage.remember(commands);
            assert!(damage.commands().is_none());
            assert_eq!(
                damage.image_update(&[fill(60.)], grid, &images),
                Some(Region::full(grid))
            );
        }
    }

    #[test]
    fn image_damage_ignores_unrelated_updates_and_releases_pixels() {
        let key = ImageKey(1);
        let grid = Grid::new((320., 24.), 1.).unwrap();
        let commands = vec![photo(key, 250.)];
        let mut damage = Damage::default();
        damage.remember(commands.clone());
        let frame = frames(7, 1);
        let pixels = frame.frames[0].0.clone();
        let old = ImageTable::new([(key, frame.clone())].into());
        damage.track_images(Some(&old));
        let next = ImageTable::new([(key, frame), (ImageKey(2), frames(8, 1))].into());
        assert_eq!(damage.image_update(&commands, grid, &next), None);
        drop((old, next));
        assert_eq!(Arc::strong_count(&pixels), 1);
        assert_eq!(Arc::weak_count(&pixels), 0);
        assert!(
            damage
                .image_update(&commands, grid, &ImageTable::default())
                .is_some()
        );
    }

    #[test]
    fn image_damage_falls_back_for_animations_vectors_and_uncertain_geometry() {
        let key = ImageKey(1);
        let grid = Grid::new((320., 24.), 1.).unwrap();
        let full = Some(Region::full(grid));
        let mut damage = Damage::default();
        let commands = vec![photo(key, 250.)];
        let empty = ImageTable::default();
        damage.remember(commands.clone());
        let animated = ImageTable::new([(key, frames(80, 2))].into());
        let svg = ImageTable::default()
            .with_vectors([(key, VectorImage::new(Arc::from(&b"<svg/>"[..])))].into());
        for table in [&animated, &svg] {
            damage.track_images(Some(&empty));
            assert_eq!(damage.image_update(&commands, grid, table), full);
            damage.track_images(Some(table));
            assert_eq!(damage.image_update(&commands, grid, &empty), full);
        }
        damage.track_images(Some(&empty));
        assert_eq!(damage.image_update(&[photo(key, 251.)], grid, &empty), full);
        let still = ImageTable::new([(key, frames(90, 1))].into());
        for commands in [
            vec![photo(key, 250.25)],
            vec![photo(key, -1.)],
            vec![
                photo(key, 250.),
                Command {
                    clip: None,
                    shape: Shape::TransformEnd,
                },
            ],
            vec![
                photo(key, 250.),
                Command {
                    clip: None,
                    shape: Shape::RoundedClipEnd,
                },
            ],
        ] {
            damage.remember(commands.clone());
            damage.track_images(Some(&empty));
            assert_eq!(damage.image_update(&commands, grid, &still), full);
        }
    }

    fn bar(bounds: Rect) -> Vec<Command> {
        vec![
            Command {
                clip: None,
                shape: Shape::Fill {
                    bounds: Rect::new(0., 0., 664., 445.),
                    radii: [0.; 4],
                    paint: Paint::Solid([0.22, 0.11, 0.34, 1.]),
                },
            },
            Command {
                clip: Some(Rect::new(12., 8., 630., 420.)),
                shape: Shape::Fill {
                    bounds,
                    radii: [0.; 4],
                    paint: Paint::Solid([0.8, 0.7, 0.1, 0.75]),
                },
            },
        ]
    }

    #[test]
    fn fractional_horizontal_growth_and_shrink_match_full_pixels_across_columns() {
        let grid = Grid::new((664., 445.), 1.25).unwrap();
        let row = |w| bar(Rect::new(22.25, 236.5, w, 26.75));
        let band = Region {
            origin: (467, 294),
            size: (343, 37),
        };
        compare(grid, row(352.5), row(624.75), band);
        compare(grid, row(624.75), row(352.5), band);
    }

    #[test]
    fn fractional_vertical_growth_and_shrink_match_full_pixels_across_rows() {
        let grid = Grid::new((664., 445.), 1.5).unwrap();
        let column = |h| bar(Rect::new(350.5, 11.25, 32.25, h));
        let band = Region {
            origin: (524, 462),
            size: (52, 96),
        };
        compare(grid, column(298.), column(360.), band);
        compare(grid, column(360.), column(298.), band);
    }

    #[test]
    fn moving_caret_restores_original_pixels_across_both_tile_axes() {
        let grid = Grid::new((664., 445.), 1.).unwrap();
        let caret = |x| {
            vec![Command {
                clip: None,
                shape: Shape::Caret {
                    bounds: Rect::new(x, 254.25, 1.5, 16.5),
                    color: [0.8, 0.1, 0.7, 1.],
                },
            }]
        };
        compare(
            grid,
            caret(510.),
            caret(515.5),
            Region {
                origin: (509, 253),
                size: (9, 19),
            },
        );
    }

    #[test]
    fn resource_changes_and_unbounded_damage_require_full_rasterization() {
        let grid = Grid::new((664., 445.), 1.25).unwrap();
        let full = Some(Region::full(grid));
        let mut damage = Damage::default();
        let bounds = Rect::new(45., 65., 33., 70.);
        let picture = Command {
            clip: None,
            shape: Shape::Picture {
                image: canvas_key(1, 0),
                bounds,
                visible: bounds,
                radii: [0.; 4],
                alpha: 1.,
                frame: 0,
            },
        };
        // 不可变图片表没有换代时，仅相邻进度条变化无需重绘整张图片。
        damage.remember(vec![picture.clone(), fill(42.)]);
        assert_eq!(
            damage.update(&[picture.clone(), fill(42.)], grid, false, None),
            None
        );
        assert_ne!(
            damage.update(&[picture.clone(), fill(60.)], grid, false, None),
            full
        );
        // 图片表换代即使命令完全相同也要重画，动画帧索引变化同理。
        assert_eq!(
            damage.update(&[picture.clone(), fill(42.)], grid, true, None),
            full
        );
        let mut next = picture;
        if let Shape::Picture { frame, .. } = &mut next.shape {
            *frame += 1;
        }
        assert_eq!(damage.update(&[next, fill(42.)], grid, false, None), full);
        damage.remember(vec![fill(42.)]);
        assert_eq!(
            damage.update(&[fill(42.), fill(60.)], grid, false, None),
            full
        );
        assert_eq!(
            damage.update(
                &[Command {
                    clip: None,
                    shape: Shape::OpacityEnd
                }],
                grid,
                false,
                None
            ),
            full
        );
        let mut large = Vec::with_capacity(2049);
        large.push(fill(42.));
        damage.remember(large);
        assert_eq!(damage.update(&[fill(43.)], grid, false, None), full);
    }

    fn fill(width: f32) -> Command {
        Command {
            clip: None,
            shape: Shape::Fill {
                bounds: Rect::new(5., 20., width, 30.),
                radii: [0.; 4],
                paint: Paint::Solid([0.1, 0.3, 0.2, 1.]),
            },
        }
    }

    #[test]
    fn damage_clips_to_viewport_and_skips_fully_offscreen_changes() {
        let grid = Grid::new((100., 35.), 1.).unwrap();
        compare(
            grid,
            vec![fill(80.)],
            vec![fill(115.)],
            Region {
                origin: (84, 19),
                size: (16, 16),
            },
        );
        assert_eq!(
            Region::covering(grid, Rect::new(-10., -8., 15., 30.)),
            Some(Region {
                origin: (0, 0),
                size: (6, 23),
            })
        );
        let mut damage = Damage::default();
        damage.remember(vec![fill(115.)]);
        assert_eq!(damage.update(&[fill(135.)], grid, false, None), None);
        for (x, y) in [(-11., 0.), (101., 0.), (0., -11.), (0., 36.)] {
            assert_eq!(Region::covering(grid, Rect::new(x, y, 10., 10.)), None);
        }
    }

    #[test]
    fn progress_redraws_only_the_changed_strip_and_includes_antialiasing() {
        let grid = Grid::new((850., 610.), 1.).unwrap();
        let mut d = Damage::default();
        d.remember(vec![fill(340.)]);
        assert_eq!(d.update(&[fill(340.)], grid, false, None), None);
        assert_eq!(
            d.update(&[fill(355.)], grid, false, None),
            Some(Region {
                origin: (344, 19),
                size: (17, 32)
            })
        );
        assert_eq!(
            d.update(&[fill(507.)], grid, false, None),
            Some(Region {
                origin: (344, 19),
                size: (169, 32)
            })
        );
        assert_eq!(
            d.update(&[fill(210.)], grid, true, None),
            Some(Region::full(grid))
        );
        let transform = Command {
            clip: None,
            shape: Shape::TransformEnd,
        };
        d.remember(vec![transform.clone(), fill(10.)]);
        assert_eq!(
            d.update(&[transform, fill(15.)], grid, false, None),
            Some(Region::full(grid))
        );
    }
}
