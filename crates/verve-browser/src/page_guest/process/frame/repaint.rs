//! 复杂页面中的局部动图和独立合成层。所有坐标都在原设备画布内，
//! 不把变换、透明度组和文字先移到小画布再移回，避免两次取整。
//! 只在已知完整影响范围时缩小重放和编码区域。
use verve_dom::Rect;
use verve_layout::ImageKey;
use verve_webview::plan::{Command, PaintStep, Shape, commands_bounds, paint_steps};
use verve_webview::screenshot::LayerRaster;

use super::damage::{Region, ink, union};
use super::{Grid, finite};

fn extent(step: PaintStep<'_>) -> Option<Rect> {
    let bounds = match &step.commands[0].shape {
        Shape::Picture { bounds, .. } | Shape::RoundedClipBegin { bounds, .. } => *bounds,
        Shape::Fill { bounds, .. }
        | Shape::EllipticalFill { bounds, .. }
        | Shape::Caret { bounds, .. }
            if step.commands.len() == 1 =>
        {
            *bounds
        }
        // 与 draw_opacity_group 分配的临时图层一致。只用于顶层和单位缩放。
        Shape::OpacityBegin(_) => commands_bounds(step.inner())?,
        _ => return None,
    };
    (finite(bounds) && bounds.width > 0. && bounds.height > 0.).then_some(bounds)
}

/// 只缓存可见窗口的一块静态底图。每帧与上次逐步比较，第一处变化前
/// 的命令和资源必须保持等效，不能仅凭矩形重用。隐藏时随场景一起释放。
pub(super) struct Underlay {
    region: Region,
    start: usize,
    pixels: Vec<u8>,
}

#[derive(Clone, Copy)]
pub(super) struct Change {
    pub region: Region,
    start: usize,
}

impl Change {
    /// 图片保持原设备画布，独立合成组可直接在小画布上贴回。
    /// 底图保留预乘通道，避免反预乘带来的舍入误差。
    fn composite(
        self,
        raster: &LayerRaster<'_>,
        commands: &[Command],
        grid: Grid,
        background: [f32; 4],
        cache: &mut Option<Underlay>,
    ) -> Option<(Vec<u8>, bool)> {
        let previous = cache.take();
        let Self { start, region } = self;
        const MAX_PIXELS: u32 = 320 * 1024 / 4;
        if start == 0 || region.size.0 * region.size.1 > MAX_PIXELS {
            return None;
        }
        let matching = previous.filter(|p| p.start == start && p.region == region);
        let hit = matching.is_some();
        if matches!(commands[start].shape, Shape::Picture { .. }) {
            // SVG 与动图常有分数坐标、遮挡和渐变。只复用前缀已合成的像素，
            // 不平移图元。damage 已排除会从区域外采样的背景滤镜。
            let size = (grid.width, grid.height);
            let (picture, base) = if let Some(base) = matching {
                let mut picture = raster.render(&[], (0, 0), size, None)?;
                for (row, range) in rows(grid, region).enumerate() {
                    let stride = range.len();
                    picture.data_mut()[range]
                        .copy_from_slice(&base.pixels[row * stride..(row + 1) * stride]);
                }
                (picture, base)
            } else {
                let prefix = select(raster, &commands[..start], grid, region);
                let picture = raster.render(&prefix, (0, 0), size, Some(background))?;
                let pixels = crop(picture.data(), grid, region);
                (
                    picture,
                    Underlay {
                        start,
                        region,
                        pixels,
                    },
                )
            };
            let suffix = select(raster, &commands[start..], grid, region);
            let patch = raster.paint_over(&suffix, picture)?;
            *cache = Some(base);
            return Some((crop(patch.data(), grid, region), hit));
        }
        let mut groups = Vec::new();
        for step in paint_steps(&commands[start..]) {
            let bounds = extent(step)?;
            if separate(bounds, region) {
                continue;
            }
            // 负设备原点由整帧绘制器处理，保留边缘像素取整规则。
            if bounds.x < 0.
                || bounds.y < 0.
                || !matches!(
                    step.commands[0].shape,
                    Shape::RoundedClipBegin { .. } | Shape::OpacityBegin(_)
                )
            {
                return None;
            }
            groups.push(step.commands);
        }
        if groups.is_empty() {
            return None;
        }
        let base = match matching {
            Some(base) => base,
            None => Underlay {
                start,
                region,
                pixels: render(raster, &commands[..start], grid, region, background)?,
            },
        };
        let patch = raster.composite_patch(&groups, region.origin, region.size, &base.pixels)?;
        *cache = Some(base);
        Some((patch.take(), hit))
    }

    pub(super) fn render(
        self,
        raster: &LayerRaster<'_>,
        commands: &[Command],
        grid: Grid,
        background: [f32; 4],
        cache: &mut Option<Underlay>,
    ) -> Option<(Vec<u8>, bool)> {
        self.composite(raster, commands, grid, background, cache)
            .or_else(|| {
                render(raster, commands, grid, self.region, background)
                    .map(|pixels| (pixels, false))
            })
    }
}

pub(super) fn damage(old: &[Command], new: &[Command], grid: Grid) -> Option<Change> {
    // 缩放时必须先缩放内部阴影与滤镜再求合成边界。
    if grid.scale != 1. {
        return None;
    }
    let mut dirty = None;
    let mut start = 0;
    let mut before = paint_steps(old);
    for step in paint_steps(new) {
        let previous = before.next()?;
        if previous.commands == step.commands
            || (matches!(previous.commands[0].shape, Shape::Glyphs { .. })
                && super::visible::same_pixels(previous.commands, step.commands, grid.scale))
        {
            continue;
        }
        if dirty.is_none() {
            start = step.prior.len();
        }
        let change = union(extent(previous)?, extent(step)?);
        dirty = Some(dirty.map_or(change, |area| union(area, change)));
    }
    if before.next().is_some() {
        return None;
    }
    bounded_change(new, grid, dirty?, start)
}

pub(super) fn image_damage(commands: &[Command], grid: Grid, key: ImageKey) -> Option<Change> {
    if grid.scale != 1. {
        return None;
    }
    let mut dirty = None;
    for step in paint_steps(commands) {
        for command in step.commands {
            match &command.shape {
                Shape::Picture { image, .. } if *image == key => {
                    if step.commands.len() != 1 {
                        return None;
                    }
                    let area = extent(step)?;
                    if area.x < 0.
                        || area.y < 0.
                        || area.x + area.width > grid.width as f32
                        || area.y + area.height > grid.height as f32
                    {
                        return None;
                    }
                    dirty = Some(dirty.map_or(area, |r| union(r, area)));
                }
                Shape::BorderImage {
                    paint: verve_webview::plan::Paint::Raster { key: image, .. },
                    ..
                } if *image == key => return None,
                _ => {}
            }
        }
    }
    // 解码恢复只发生一次，重放全部相交步骤，既不复用也不保留底图。
    bounded_change(commands, grid, dirty?, 0)
}

fn bounded_change(new: &[Command], grid: Grid, dirty: Rect, start: usize) -> Option<Change> {
    let region = Region::covering(grid, dirty)?;
    if region.size.0 * region.size.1 > grid.width * grid.height / 3 {
        return None;
    }
    // 背景滤镜从下面的已绘制像素取样，可能把变化扩散到损伤之外。
    // 仅顶层且采样框、最终绘制框都与损伤无交集时才可跳过。
    for step in paint_steps(new) {
        if let Shape::BackdropFilter { bounds, .. } = &step.commands[0].shape {
            if !separate(*bounds, region) {
                return None;
            }
        } else if step.commands.len() > 1
            && step
                .commands
                .iter()
                .any(|c| matches!(c.shape, Shape::BackdropFilter { .. }))
        {
            return None;
        }
    }
    Some(Change { region, start })
}

fn separate(r: Rect, region: Region) -> bool {
    let (x, y) = region.origin;
    let (w, h) = region.size;
    finite(r)
        && (r.x + r.width < x as f32 - 1.
            || r.y + r.height < y as f32 - 1.
            || r.x > x as f32 + w as f32 + 1.
            || r.y > y as f32 + h as f32 + 1.)
}

/// 按原顺序合成覆盖该区域的背景、动图与前景。无法证明无交集的组完整重放。
fn select(
    raster: &LayerRaster<'_>,
    commands: &[Command],
    grid: Grid,
    region: Region,
) -> Vec<Command> {
    let mut selected = Vec::new();
    let mut remaining = 512usize;
    for step in paint_steps(commands) {
        let shape = &step.commands[0].shape;
        let bounds = match shape {
            Shape::Glyphs { glyphs, .. } if glyphs.len() <= remaining => {
                remaining -= glyphs.len();
                ink(shape, grid, raster.glyphs)
            }
            Shape::BackdropFilter { .. } => continue, // damage 已排除参与采样的情况。
            _ => extent(step),
        };
        if bounds.is_none_or(|b| !separate(b, region)) {
            selected.extend_from_slice(step.commands);
        }
    }
    selected
}

fn rows(grid: Grid, region: Region) -> impl Iterator<Item = std::ops::Range<usize>> {
    let (x, y) = region.origin;
    let (w, h) = region.size;
    (y as u32..y as u32 + h).map(move |row| {
        let start = ((row * grid.width + x as u32) * 4) as usize;
        start..start + (w * 4) as usize
    })
}

fn crop(data: &[u8], grid: Grid, region: Region) -> Vec<u8> {
    let mut pixels = Vec::with_capacity((region.size.0 * region.size.1 * 4) as usize);
    for row in rows(grid, region) {
        pixels.extend_from_slice(&data[row]);
    }
    pixels
}

fn render(
    raster: &LayerRaster<'_>,
    commands: &[Command],
    grid: Grid,
    region: Region,
    background: [f32; 4],
) -> Option<Vec<u8>> {
    let selected = select(raster, commands, grid, region);
    // 保留整帧的设备原点和尺寸，保证渐变、字形、蒙版及嵌套变换的取整完全相同。
    // 裁出的像素只覆盖本次有变化的矩形，临时画布在返回前释放。
    let image = raster.render(
        &selected,
        (0, 0),
        (grid.width, grid.height),
        Some(background),
    )?;
    Some(crop(image.data(), grid, region))
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Raster;
    impl verve_webview::screenshot::GlyphRaster for Raster {
        fn glyph(
            &self,
            _: FontKey,
            _: u32,
            _: f32,
        ) -> Option<Arc<verve_webview::screenshot::GlyphMask>> {
            Some(Arc::new(verve_webview::screenshot::GlyphMask {
                left: 0,
                top: -4,
                width: 3,
                height: 4,
                coverage: vec![255; 12],
            }))
        }
    }
    use std::sync::Arc;
    use std::time::Duration;
    use verve_layout::{
        DisplayList, FontKey, GlyphOrientation, ImageFrames, ImageKey, ImageTable, PlacedGlyph,
    };
    use verve_page::VideoFrameTable;
    use verve_webview::plan::Paint;

    fn cmd(shape: Shape) -> Command {
        Command { clip: None, shape }
    }
    fn solid(r: Rect, c: [f32; 4]) -> Command {
        cmd(Shape::Fill {
            bounds: r,
            radii: [0.; 4],
            paint: Paint::Solid(c),
        })
    }
    fn photo(frame: u32) -> Command {
        let bounds = Rect::new(210.49, 53.5, 110.25, 96.2);
        Command {
            clip: Some(Rect::new(210.2, 52., 102.5, 92.5)),
            shape: Shape::Picture {
                image: ImageKey(4),
                frame,
                alpha: 0.87,
                bounds,
                visible: bounds,
                radii: [5.; 4],
            },
        }
    }
    fn compare(before: &[Command], after: &[Command]) {
        let grid = Grid::new((660., 315.), 1.).unwrap();
        let change = damage(before, after, grid).unwrap();
        let area = change.region;
        assert!(area.origin.0 > 0 && area.origin.1 > 0 && area.size.0 < 160 && area.size.1 < 160);
        let frames = Arc::new(ImageFrames {
            width: 2,
            height: 2,
            frames: vec![
                (
                    Arc::from([45, 160, 128, 170].repeat(4)),
                    Duration::from_millis(50),
                ),
                (
                    Arc::from([120, 55, 180, 80].repeat(4)),
                    Duration::from_millis(50),
                ),
            ],
            loops: 0,
        });
        let images = ImageTable::new([(ImageKey(4), frames)].into());
        let layer = LayerRaster {
            list: &DisplayList::default(),
            images: &images,
            videos: &VideoFrameTable::default(),
            scale: 1.,
            glyphs: &Raster,
        };
        for background in [[0.; 4], [1.; 4]] {
            let full = |list| {
                layer
                    .render(list, (0, 0), (grid.width, grid.height), Some(background))
                    .unwrap()
                    .take()
            };
            let mut restored = full(before);
            let expected = full(after);
            assert!(restored != expected);
            let mut cache = None;
            let (patch, hit) = change
                .render(&layer, after, grid, background, &mut cache)
                .unwrap();
            assert!(!hit);
            let supported = matches!(
                after[change.start].shape,
                Shape::Picture { .. } | Shape::RoundedClipBegin { .. } | Shape::OpacityBegin(_)
            );
            assert_eq!(cache.is_some(), supported);
            let reverse = damage(after, before, grid).unwrap();
            let (back, hit) = reverse
                .render(&layer, before, grid, background, &mut cache)
                .unwrap();
            assert_eq!(hit, supported);
            assert!(back == render(&layer, before, grid, area, background).unwrap());
            if supported && matches!(before[0].shape, Shape::Picture { .. }) {
                let mut edited = before.to_vec();
                edited[0] = photo(1);
                let update = damage(before, &edited, grid).unwrap();
                let (bytes, hit) = update
                    .render(&layer, &edited, grid, background, &mut cache)
                    .unwrap();
                assert!(!hit && cache.is_none());
                assert!(bytes == render(&layer, &edited, grid, update.region, background).unwrap());
            }
            for (y, row) in patch.chunks_exact(area.size.0 as usize * 4).enumerate() {
                let i = ((y + area.origin.1 as usize) * grid.width as usize
                    + area.origin.0 as usize)
                    * 4;
                restored[i..i + row.len()].copy_from_slice(row);
            }
            assert_eq!(
                restored.iter().zip(&expected).position(|(a, b)| a != b),
                None
            );
        }
    }

    #[test]
    fn restored_picture_repaints_every_use_without_retaining_underlay() {
        use super::super::visible::Scene;
        let grid = Grid::new((660., 315.), 1.).unwrap();
        let list = DisplayList::default();
        let empty = ImageTable::default();
        let frames = Arc::new(ImageFrames {
            width: 2,
            height: 2,
            frames: vec![(Arc::from([45, 160, 128, 170].repeat(4)), Duration::ZERO)],
            loops: 1,
        });
        let loaded = ImageTable::new([(ImageKey(4), frames)].into());
        let mut second = photo(0);
        second.clip = None;
        if let Shape::Picture {
            bounds, visible, ..
        } = &mut second.shape
        {
            bounds.x += 135.;
            *visible = *bounds;
        }
        let commands = vec![
            solid(grid.window(), [0.3, 0.2, 0.4, 0.6]),
            photo(0),
            second,
            solid(Rect::new(295., 70., 120., 60.), [0.4; 4]),
        ];
        let videos = VideoFrameTable::default();
        let raster = LayerRaster {
            list: &list,
            images: &empty,
            videos: &videos,
            scale: 1.,
            glyphs: &Raster,
        };
        let size = (grid.width, grid.height);
        for (old, new) in [(&empty, &loaded), (&loaded, &empty)] {
            let scene = Scene::capture(commands.clone(), &list, old).unwrap();
            let change = scene.image_damage(&list, new, grid).unwrap();
            let region = change.region;
            assert!(region.size.0 > 240 && region.size.0 < 260);
            let before = LayerRaster {
                images: old,
                ..raster
            };
            let after = LayerRaster {
                images: new,
                ..raster
            };
            for bg in [[0.; 4], [1.; 4]] {
                let mut canvas = before.render(&commands, (0, 0), size, Some(bg)).unwrap();
                let expected = after.render(&commands, (0, 0), size, Some(bg)).unwrap();
                assert!(canvas.data() != expected.data());
                let mut cache = None;
                let (patch, hit) = change
                    .render(&after, &commands, grid, bg, &mut cache)
                    .unwrap();
                assert!(!hit && cache.is_none());
                for (row, pixels) in
                    rows(grid, region).zip(patch.chunks_exact(region.size.0 as usize * 4))
                {
                    canvas.data_mut()[row].copy_from_slice(pixels);
                }
                assert!(canvas.data() == expected.data());
            }
        }
        let grouped = vec![
            photo(0),
            cmd(Shape::OpacityBegin(0.5)),
            photo(0),
            cmd(Shape::OpacityEnd),
        ];
        let scene = Scene::capture(grouped, &list, &empty).unwrap();
        assert!(scene.image_damage(&list, &loaded, grid).is_none());
    }

    #[test]
    fn only_offscreen_text_clips_are_pruned_not_ink_with_overhang() {
        let text = |y| Command {
            clip: Some(Rect::new(0., y, 26., 19.)),
            shape: Shape::Glyphs {
                origin: [5., 10.],
                size: 14.,
                color: [1.; 4],
                bounds: Rect::new(0., 10059., 26., 19.),
                orientation: GlyphOrientation::Horizontal,
                glyphs: vec![PlacedGlyph {
                    id: 1,
                    x: 0.25,
                    font: FontKey(1),
                    byte: 0,
                    is_emoji: false,
                }]
                .into(),
            },
        };
        for scale in [1., 1.25] {
            let grid = Grid::new((30., 30.), scale).unwrap();
            let layer = LayerRaster {
                list: &DisplayList::default(),
                images: &ImageTable::default(),
                videos: &VideoFrameTable::default(),
                scale,
                glyphs: &Raster,
            };
            let draw = |items: &[Command]| {
                layer
                    .render(items, (0, 0), (grid.width, grid.height), Some([0.; 4]))
                    .unwrap()
                    .take()
            };
            let mut items = vec![text(10062.7); 5];
            let blank = draw(&items);
            super::super::visible::prune(&mut items, grid);
            assert!(items.is_empty() && draw(&items) == blank);
            items.extend([text(-200.), text(1.), text(30.3)]);
            let reference = draw(&items);
            super::super::visible::prune(&mut items, grid);
            assert_eq!(items, [text(1.), text(30.3)]);
            assert!(draw(&items) == reference && blank != reference);
            let mut nested = vec![
                cmd(Shape::TransformBegin([1., 0., 0., 1., 0., -10000.])),
                text(10062.7),
                cmd(Shape::TransformEnd),
            ];
            super::super::visible::prune(&mut nested, grid);
            assert_eq!(nested.len(), 3);
        }
    }

    #[test]
    fn transparent_groups_match_device_pixels_at_the_rounding_boundary() {
        let bounds = Rect::new(3., 3., 10., 9.);
        for scale in [1., 1.25] {
            let grid = Grid::new((30., 30.), scale).unwrap();
            let layer = LayerRaster {
                list: &DisplayList::default(),
                images: &ImageTable::default(),
                videos: &VideoFrameTable::default(),
                scale,
                glyphs: &Raster,
            };
            for (alpha, visible) in [(0.49 / 255., false), (0.5 / 255., true), (0.8, true)] {
                let mut commands = vec![
                    cmd(Shape::OpacityBegin(alpha)),
                    solid(bounds, [1.; 4]),
                    cmd(Shape::OpacityEnd),
                ];
                let draw = |items: &[Command]| {
                    layer
                        .render(items, (0, 0), (grid.width, grid.height), Some([0.; 4]))
                        .unwrap()
                        .take()
                };
                let reference = draw(&commands);
                assert_eq!(reference.iter().any(|v| *v != 0), visible);
                super::super::visible::prune(&mut commands, grid);
                assert_eq!(!commands.is_empty(), visible);
                assert!(draw(&commands) == reference);
            }
        }
    }

    #[test]
    fn animated_picture_preserves_overlapping_text_clips_and_static_layers() {
        let text = cmd(Shape::Glyphs {
            origin: [253.49998, 66.5],
            size: 14.,
            color: [1.; 4],
            bounds: Rect::new(251., 60., 24., 12.),
            orientation: GlyphOrientation::Horizontal,
            glyphs: vec![PlacedGlyph {
                id: u32::from('A'),
                x: 1.,
                font: FontKey(3),
                byte: 0,
                is_emoji: false,
            }]
            .into(),
        });
        let scene = |f| {
            vec![
                solid(Rect::new(1., 1., 80., 36.), [1.; 4]),
                solid(Rect::new(200., 40., 70., 95.), [0.1, 0.5, 0.5, 0.9]),
                photo(f),
                text.clone(),
                cmd(Shape::OpacityBegin(0.6)),
                solid(Rect::new(252.2, 58., 28., 15.), [0., 0., 0., 1.]),
                text.clone(),
                cmd(Shape::OpacityEnd),
                cmd(Shape::TransformBegin([1., 0., 0., 1., 255., 0.])),
                solid(Rect::new(0., 53., 7., 18.), [0.9, 0.1, 0.6, 0.8]),
                cmd(Shape::TransformEnd),
            ]
        };
        compare(&scene(0), &scene(1));
        compare(&scene(1), &scene(0));
    }

    #[test]
    fn rotating_particles_keep_their_original_compositing_origin() {
        let scene = |offset| {
            vec![
                photo(0),
                cmd(Shape::RoundedClipBegin {
                    bounds: Rect::new(193.5, 54.75, 133.2, 117.),
                    radii: [12.; 4],
                }),
                cmd(Shape::OpacityBegin(0.63)),
                cmd(Shape::TransformBegin([1., 0.06, -0.06, 1., offset, 0.])),
                solid(Rect::new(235., 60., 33., 40.), [0.5, 0.8, 0.3, 1.]),
                cmd(Shape::TransformEnd),
                cmd(Shape::OpacityEnd),
                cmd(Shape::RoundedClipEnd),
            ]
        };
        compare(&scene(2.), &scene(19.));
    }

    #[test]
    fn unknown_bounds_or_backdrop_sampling_require_a_full_frame() {
        let grid = Grid::new((660., 315.), 1.).unwrap();
        let scene = |frame, x| {
            vec![
                photo(frame),
                cmd(Shape::BackdropFilter {
                    bounds: Rect::new(x, 65., 54., 30.),
                    radii: [0.; 4],
                    filters: vec![verve_layout::FilterOp::Blur(5.)],
                }),
            ]
        };
        assert!(damage(&scene(0, 244.), &scene(1, 244.), grid).is_none());
        assert!(damage(&scene(0, 4.), &scene(1, 4.), grid).is_some());
        assert!(
            damage(
                &scene(0, 4.),
                &scene(1, 4.),
                Grid::new((660., 315.), 1.25).unwrap()
            )
            .is_none()
        );
        let transformed = |n| {
            vec![
                cmd(Shape::TransformBegin([1., 0., 0., 1., n, 0.])),
                photo(0),
                cmd(Shape::TransformEnd),
            ]
        };
        assert!(damage(&transformed(2.), &transformed(5.), grid).is_none());
        assert!(damage(&[photo(0)], &[], grid).is_none());
    }
}
