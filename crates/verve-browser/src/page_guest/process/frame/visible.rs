//! 复杂效果只能复用完全相同的结果，不能使用普通图元的局部重绘路径。
use std::collections::HashSet;
use std::sync::{Arc, Weak};
use verve_dom::Rect;
use verve_layout::{
    DisplayList, FilterOp, Glyphs, Gradient, ImageFrames, ImageKey, ImageTable, RasterSpec,
};
use verve_webview::plan::{Command, Paint, Shape, commands_bounds, paint_steps};

use super::Grid;

const SVG_BYTES: usize = 256 * 1024;
const GLYPH_BYTES: usize = 512 * 1024;

/// 普通页面在检查命令时顺便累计上界，不分配集合。超出时再按底层缓冲
/// 去重，避免一段长文字折成多行后被重复计费。指针只在本次借用期间使用。
#[derive(Default)]
pub(super) struct GlyphBudget(usize);

impl GlyphBudget {
    pub(super) fn add(&mut self, glyphs: &Glyphs) {
        self.0 = self.0.saturating_add(glyphs.backing().byte_size());
    }

    pub(super) fn fits(self, commands: &[Command]) -> bool {
        if self.0 <= GLYPH_BYTES {
            return true;
        }
        let mut seen = HashSet::new();
        let mut remaining = GLYPH_BYTES;
        for command in commands {
            if let Shape::Glyphs { glyphs, .. } = &command.shape {
                let buffer = glyphs.backing();
                if seen.insert(std::ptr::from_ref(buffer)) {
                    let Some(next) = remaining.checked_sub(buffer.byte_size()) else {
                        return false;
                    };
                    remaining = next;
                }
            }
        }
        true
    }
}

/// 只检查最外层绘制单元，避免用窗口坐标裁掉组内经过变换的内容。
/// 命中框已经独立生成，透明和离屏图元仍能参与交互与后续滚动。
pub(super) fn prune(commands: &mut Vec<Command>, grid: Grid) {
    // 使用与软件绘制相同的效果组边界。先借用清单，最后一次性压紧；
    // 没有被裁掉的图元时不分配，也不搬动命令。
    let mut skipped: Vec<std::ops::Range<usize>> = Vec::new();
    for step in paint_steps(commands) {
        let cmd = &step.commands[0];
        let remove = match &cmd.shape {
            // 与软件绘制器的叶节点裁剪规则一致。字形可有负侧承，不能按
            // 行框裁掉，只在整个设备裁剪框都在视口外时排除。
            Shape::Glyphs { .. }
            | Shape::Picture { .. }
            | Shape::Fill { .. }
            | Shape::EllipticalFill { .. }
            | Shape::Caret { .. }
                if step.commands.len() == 1 && cmd.clip.is_some_and(|c| outside(c, grid)) =>
            {
                true
            }
            Shape::Picture {
                alpha,
                bounds,
                visible,
                ..
            } => *alpha == 0. || outside(*bounds, grid) || outside(*visible, grid),
            Shape::Fill { bounds, .. }
            | Shape::EllipticalFill { bounds, .. }
            | Shape::Caret { bounds, .. }
                if step.commands.len() == 1 =>
            {
                outside(*bounds, grid)
            }
            Shape::MaskBegin(mask) => outside(mask.bounds, grid),
            Shape::RoundedClipBegin { bounds, .. } => outside(*bounds, grid),
            Shape::TextClipBegin(plan) => outside(plan.bounds, grid),
            Shape::OpacityBegin(alpha) => {
                // Opacity 的最终合成区域取整组子命令的并集。非单位缩放下内层
                // 阴影、滤镜等在设备空间重新扩边，不能用 CSS 并集推测。
                // 顶层合成为 SourceOver，scale_opacity 将每个预乘通道乘以
                // alpha 后取整。即使通道为 255 也会变成零时，整组不可见。
                *alpha * 255. < 0.5
                    || (grid.scale == 1.
                        && commands_bounds(step.inner()).is_none_or(|b| outside(b, grid)))
            }
            _ => false,
        };
        if remove {
            let start = step.prior.len();
            let end = start + step.commands.len();
            if let Some(last) = skipped.last_mut().filter(|r| r.end == start) {
                last.end = end;
            } else {
                skipped.push(start..end);
            }
        }
    }
    if skipped.is_empty() {
        return;
    }
    let mut ranges = skipped.into_iter().peekable();
    let mut index = 0;
    commands.retain(|_| {
        if ranges.peek().is_some_and(|r| r.end == index) {
            ranges.next();
        }
        let keep = ranges.peek().is_none_or(|r| index < r.start);
        index += 1;
        keep
    });
}

fn outside(bounds: Rect, grid: Grid) -> bool {
    // 遮罩先按设备像素向外取整。保留边缘一圈，避免分数缩放的舍入误差。
    let [x, y, w, h] = [bounds.x, bounds.y, bounds.width, bounds.height].map(|v| v * grid.scale);
    [x, y, w, h, x + w, y + h].into_iter().all(f32::is_finite)
        && w > 0.
        && h > 0.
        && (x > grid.width as f32 + 1. || y > grid.height as f32 + 1. || x + w < -1. || y + h < -1.)
}

// 图片表会因不可见的动画或解码而换代。只追踪本帧引用的资源，弱引用不延长像素寿命。
struct Source {
    key: ImageKey,
    frames: Option<Weak<ImageFrames>>,
    external: Option<u64>,
    inline: Option<Arc<[u8]>>,
}

impl Source {
    fn matches_image(&self, images: &ImageTable) -> bool {
        self.frames.as_ref().map(Weak::as_ptr) == images.get(self.key).map(Arc::as_ptr)
            && self.external == images.vector_revision(self.key)
    }
}

pub(super) struct Scene {
    pub(super) commands: Vec<Command>,
    sources: Vec<Source>,
    rasters: Arc<Vec<RasterSpec>>,
}

fn vector(list: &DisplayList, key: ImageKey) -> Option<&Arc<[u8]>> {
    list.vectors
        .iter()
        .find(|v| v.key == key)
        .map(|v| &v.source)
}

// 只有顶层横排文字直接按设备像素取整。组内文字可以改变图层边界或受变换影响，
// 不做近似比较。原始 CSS 坐标和命中框不改动。
pub(super) fn same_pixels(a: &[Command], b: &[Command], scale: f32) -> bool {
    use verve_layout::GlyphOrientation::Horizontal;
    if std::ptr::eq(a, b) {
        return true;
    }
    if a.len() != b.len() {
        return false;
    }
    for step in paint_steps(a) {
        let start = step.prior.len();
        let current = &b[start..start + step.commands.len()];
        if step.commands == current {
            continue;
        }
        let ([left], [right]) = (step.commands, current) else {
            return false;
        };
        if left.clip != right.clip {
            return false;
        }
        let (
            Shape::Glyphs {
                origin: l,
                size: ls,
                color: lc,
                glyphs: lg,
                orientation: Horizontal,
                ..
            },
            Shape::Glyphs {
                origin: r,
                size: rs,
                color: rc,
                glyphs: rg,
                orientation: Horizontal,
                ..
            },
        ) = (&left.shape, &right.shape)
        else {
            return false;
        };
        if ls != rs
            || lc != rc
            || lg != rg
            || (l[1] * scale).round() != (r[1] * scale).round()
            // 与 draw_lent_glyphs 保持同样的浮点计算顺序。只取整行首会
            // 忽略分数字距造成的后续字形跨像素变化。
            || (l[0] != r[0]
                && (lg.len() > 512
                    || lg.iter().any(|g| {
                        let advance = g.x * scale;
                        (l[0] * scale + advance).round() != (r[0] * scale + advance).round()
                    })))
        {
            return false;
        }
    }
    true
}

impl Scene {
    pub(super) fn capture(
        commands: Vec<Command>,
        list: &DisplayList,
        images: &ImageTable,
    ) -> Option<Self> {
        // 限制跨帧持有的资源和比较成本。SVG 只记录实际引用的源，包含缺图状态。
        if commands.len() > 1024 || list.rasters.capacity() > 64 || list.vectors.len() > 512 {
            return None;
        }
        let mut stops = 1024usize;
        for raster in list.rasters.iter() {
            let colors = match &raster.gradient {
                Gradient::Linear { stops, .. }
                | Gradient::Radial { stops, .. }
                | Gradient::Conic { stops, .. } => stops,
            };
            stops = stops.checked_sub(colors.capacity())?;
        }
        let mut sources = Vec::new();
        let mut budget = SVG_BYTES;
        let mut glyph_budget = GlyphBudget::default();
        let mut filter_slots = 256usize;
        for cmd in &commands {
            match &cmd.shape {
                // 子清单可能引用其他资源，视频可在清单不变时独立换帧。
                Shape::MaskBegin(_) | Shape::TextClipBegin(_) | Shape::Video { .. } => return None,
                Shape::Glyphs { glyphs, .. } => glyph_budget.add(glyphs),
                Shape::FilterBegin { filters, .. } | Shape::BackdropFilter { filters, .. } => {
                    if filters.capacity() > 32 {
                        return None;
                    }
                    filter_slots = filter_slots.checked_sub(filters.capacity())?;
                    // SVG 滤镜与图片共用源数据预算，数组容量不包括 Arc 指向的文本。
                    for filter in filters {
                        if let FilterOp::SvgFilter { id, defs, .. } = filter {
                            budget = budget.checked_sub(id.len())?.checked_sub(defs.len())?;
                        }
                    }
                }
                Shape::Picture { image, .. }
                | Shape::BorderImage {
                    paint: Paint::Raster { key: image, .. },
                    ..
                } => {
                    if sources.len() == 96 {
                        return None;
                    }
                    let source = vector(list, *image);
                    budget = budget.checked_sub(source.map_or(0, |s| s.len()))?;
                    sources.push(Source {
                        key: *image,
                        frames: images.get(*image).map(Arc::downgrade),
                        external: images.vector_revision(*image),
                        inline: source.cloned(),
                    });
                }
                _ => {}
            }
        }
        if !glyph_budget.fits(&commands) {
            return None;
        }
        // 投影按裁剪前的图元数预留空间。仅在有效清单已通过所有检查时
        // 收紧过大的容量，保留同一个跨帧上限。
        let commands = if commands.capacity() > 1024 {
            commands.into_boxed_slice().into_vec()
        } else {
            commands
        };
        Some(Self {
            commands,
            sources,
            rasters: list.rasters.clone(),
        })
    }

    /// 隐藏时只留下小型比较基线。按容量计入所有可变长数据，重复引用
    /// 按上界计费。图片仅有弱引用，不保留已解码像素、字形掩码或底图。
    pub(super) fn small_baseline(&self) -> bool {
        fn bytes<T>(v: &Vec<T>) -> usize {
            v.capacity() * size_of::<T>()
        }
        const LIMIT: usize = 256 * 1024;
        let mut size = bytes(&self.commands) + bytes(&self.sources) + bytes(&self.rasters);
        for r in self.rasters.iter() {
            let colors = match &r.gradient {
                Gradient::Linear { stops, .. }
                | Gradient::Radial { stops, .. }
                | Gradient::Conic { stops, .. } => stops,
            };
            size += bytes(colors);
        }
        for source in &self.sources {
            size += source.inline.as_ref().map_or(0, |svg| svg.len());
        }
        for cmd in &self.commands {
            match &cmd.shape {
                Shape::Glyphs { glyphs, .. } => {
                    size = size.saturating_add(glyphs.backing().byte_size());
                }
                Shape::FilterBegin { filters, .. } | Shape::BackdropFilter { filters, .. } => {
                    if filters
                        .iter()
                        .any(|f| matches!(f, FilterOp::SvgFilter { .. }))
                    {
                        return false;
                    }
                    size += bytes(filters);
                }
                _ => {}
            }
            if size > LIMIT {
                return false;
            }
        }
        size <= LIMIT
    }

    pub(super) fn matches(
        &self,
        scale: f32,
        commands: &[Command],
        list: &DisplayList,
        changed: Option<&ImageTable>,
    ) -> bool {
        same_pixels(&self.commands, commands, scale) && self.same_resources(list, changed)
    }

    /// 图片表没换代时，动画 SVG 可能因为正文改变而生成新键。
    /// 只放行已被新帧彻底移除的旧源。新旧图元的位置随后都计入损伤。
    /// 同键改源，或同一旧键还在别处使用，必须回退到完整重画。
    pub(super) fn supports_patch(&self, commands: &[Command], list: &DisplayList) -> bool {
        self.rasters == list.rasters
            && list.vectors.len() <= 512
            && self.sources.iter().all(|src| {
                let current = vector(list, src.key);
                if src.inline.as_ref() == current {
                    return true;
                }
                current.is_none()
                    && !commands.iter().any(|cmd| match &cmd.shape {
                        Shape::Picture { image, .. }
                        | Shape::BorderImage {
                            paint: Paint::Raster { key: image, .. },
                            ..
                        } => *image == src.key,
                        _ => false,
                    })
            })
    }

    pub(super) fn same_resources(&self, list: &DisplayList, changed: Option<&ImageTable>) -> bool {
        self.rasters == list.rasters
            && list.vectors.len() <= 512
            && self.sources.iter().all(|src| {
                src.inline.as_ref() == vector(list, src.key)
                    && changed.is_none_or(|images| src.matches_image(images))
            })
    }

    /// 只允许同一张图的像素换代。位图可能重复使用，每处都要纳入损伤。
    pub(super) fn image_damage(
        &self,
        list: &DisplayList,
        images: &ImageTable,
        grid: Grid,
    ) -> Option<super::repaint::Change> {
        if !self.same_resources(list, None) {
            return None;
        }
        let mut changed = self.sources.iter().filter(|s| !s.matches_image(images));
        let key = changed.next()?.key;
        if changed.any(|s| s.key != key) {
            return None;
        }
        super::repaint::image_damage(&self.commands, grid, key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use verve_layout::VectorSpec;
    use verve_webview::plan::MaskPlan;

    fn command(shape: Shape) -> Command {
        Command { clip: None, shape }
    }

    fn image(alpha: f32) -> Command {
        let bounds = Rect::new(0., 0., 4., 4.);
        command(Shape::Picture {
            bounds,
            visible: bounds,
            radii: [0.; 4],
            image: ImageKey(3),
            frame: 0,
            alpha,
        })
    }

    fn mask(y: f32) -> Command {
        command(Shape::MaskBegin(Arc::new(MaskPlan {
            bounds: Rect::new(1., y, 20., 8.),
            layers: Vec::new(),
            clip_shape: None,
        })))
    }

    #[test]
    fn horizontal_text_compares_snapped_device_baselines_only_outside_groups() {
        let text = |y| {
            command(Shape::Glyphs {
                origin: [3., y],
                size: 14.,
                color: [1.; 4],
                bounds: Rect::new(3., y, 26., 16.),
                orientation: verve_layout::GlyphOrientation::Horizontal,
                glyphs: vec![verve_layout::PlacedGlyph {
                    id: 2,
                    x: 1.,
                    font: verve_layout::FontKey(3),
                    byte: 0,
                    is_emoji: false,
                }]
                .into(),
            })
        };
        let mut shifted = text(10.1);
        let Shape::Glyphs { origin, glyphs, .. } = &mut shifted.shape else {
            unreachable!()
        };
        origin[0] = 3.04;
        let mut glyph = glyphs.iter().next().unwrap();
        glyph.x = 0.375;
        *glyphs = vec![glyph].into();
        let original = [shifted.clone()];
        let Shape::Glyphs { origin, .. } = &mut shifted.shape else {
            unreachable!()
        };
        origin[0] = 3.1;
        assert!(same_pixels(&original, &[shifted.clone()], 1.));
        let Shape::Glyphs { origin, .. } = &mut shifted.shape else {
            unreachable!()
        };
        origin[0] = 3.0 + 0.14;
        assert!(!same_pixels(&original, &[shifted], 1.));

        let pair = [text(10.1), text(10.4)];
        assert!(same_pixels(&pair[..1], &pair[1..], 1.));
        assert!(!same_pixels(&pair[..1], &pair[1..], 2.));
        let group = |y| {
            [
                command(Shape::OpacityBegin(0.5)),
                text(y),
                command(Shape::OpacityEnd),
            ]
        };
        assert!(!same_pixels(&group(10.1), &group(10.4), 1.));
        let mut clipped = text(10.3);
        clipped.clip = Some(Rect::new(3., 4., 6., 18.));
        assert!(!same_pixels(&pair[..1], &[clipped], 1.));
    }

    fn fill(y: f32) -> Command {
        command(Shape::Fill {
            bounds: Rect::new(4., y, 40., 20.),
            radii: [0.; 4],
            paint: Paint::Solid([1., 0., 0., 0.75]),
        })
    }

    #[test]
    fn offscreen_fills_and_opacity_groups_do_not_dirty_the_visible_scene() {
        let grid = Grid::new((96., 80.), 1.).unwrap();
        let mut commands = vec![
            fill(3.),
            fill(10_046.),
            command(Shape::OpacityBegin(0.5)),
            fill(10_246.),
            fill(10_248.),
            command(Shape::OpacityEnd),
            fill(80.5),
            fill(-70.),
            fill(21.),
        ];
        prune(&mut commands, grid);
        assert_eq!(commands, [fill(3.), fill(80.5), fill(21.)]);
        let mut returned = vec![
            fill(6.),
            command(Shape::OpacityBegin(0.4)),
            fill(10_246.),
            fill(23.),
            command(Shape::OpacityEnd),
        ];
        let original = returned.clone();
        prune(&mut returned, grid);
        assert_eq!(returned, original);
    }

    #[test]
    fn effects_that_move_content_back_into_view_are_kept_as_a_whole() {
        for scale in [1., 1.25] {
            let grid = Grid::new((96., 80.), scale).unwrap();
            let mut commands = vec![
                command(Shape::OpacityBegin(0.7)),
                command(Shape::TransformBegin([1., 0., 0., 1., 0., -100.])),
                fill(110.),
                command(Shape::TransformEnd),
                command(Shape::OpacityEnd),
            ];
            let original = commands.clone();
            prune(&mut commands, grid);
            assert_eq!(commands, original);
            let mut mixed = vec![
                command(Shape::RoundedClipBegin {
                    bounds: Rect::new(0., 180., 80., 20.),
                    radii: [2.; 4],
                }),
                fill(183.),
                command(Shape::RoundedClipEnd),
                fill(80.25),
            ];
            prune(&mut mixed, grid);
            assert_eq!(mixed, [fill(80.25)]);
        }
    }

    #[test]
    fn only_top_level_invisible_pictures_and_whole_offscreen_masks_are_removed() {
        let grid = Grid::new((96., 80.), 1.25).unwrap();
        let mut commands = vec![
            image(0.),
            mask(100.),
            mask(101.),
            image(1.),
            command(Shape::MaskEnd),
            command(Shape::MaskEnd),
            image(0.01),
        ];
        prune(&mut commands, grid);
        assert_eq!(commands, [image(0.01)]);

        for start in [
            Shape::TransformBegin([1., 0., 0., 1., 0., -96.]),
            Shape::OpacityBegin(0.5),
            Shape::FilterBegin {
                bounds: Rect::new(0., 0., 80., 80.),
                filters: vec![],
            },
        ] {
            let end = match start {
                Shape::TransformBegin(_) => Shape::TransformEnd,
                Shape::OpacityBegin(_) => Shape::OpacityEnd,
                _ => Shape::FilterEnd,
            };
            let mut group = vec![
                command(start),
                mask(100.),
                image(0.),
                command(Shape::MaskEnd),
                command(end),
            ];
            let original = group.clone();
            prune(&mut group, grid);
            assert_eq!(group, original);
        }
        for y in [-8.2, -2., 79.75, 80.1] {
            let mut group = vec![mask(y), image(1.), command(Shape::MaskEnd)];
            prune(&mut group, grid);
            assert_eq!(group.len(), 3);
        }
    }

    #[test]
    fn inline_filter_definitions_share_the_svg_source_budget() {
        let bounds = Rect::new(0., 0., 4., 4.);
        let list = DisplayList {
            vectors: Arc::new(vec![VectorSpec {
                key: ImageKey(3),
                source: vec![1; 256].into(),
            }]),
            ..Default::default()
        };
        let capture = |length: usize, backdrop: bool| {
            let filters = vec![FilterOp::SvgFilter {
                id: "f".into(),
                defs: "x".repeat(length).into(),
                margin: 0.,
                scale: 1.,
            }];
            let commands = if backdrop {
                vec![
                    image(1.),
                    command(Shape::BackdropFilter {
                        bounds,
                        radii: [0.; 4],
                        filters,
                    }),
                ]
            } else {
                vec![
                    command(Shape::FilterBegin { bounds, filters }),
                    image(1.),
                    command(Shape::FilterEnd),
                ]
            };
            Scene::capture(commands, &list, &ImageTable::default())
        };
        for backdrop in [false, true] {
            assert!(capture(SVG_BYTES - 257, backdrop).is_some());
            assert!(capture(SVG_BYTES - 256, backdrop).is_none());
        }

        let one = command(Shape::BackdropFilter {
            bounds,
            radii: [0.; 4],
            filters: vec![FilterOp::Blur(1.); 32],
        });
        assert!(Scene::capture(vec![one.clone(); 8], &list, &ImageTable::default()).is_some());
        assert!(Scene::capture(vec![one; 9], &list, &ImageTable::default()).is_none());
    }

    #[test]
    fn visible_scene_requires_identical_commands_and_referenced_svg_sources() {
        let mut list = DisplayList::default();
        let commands = vec![
            command(Shape::TransformBegin([1., 0., 0., 1., 1., 0.])),
            image(1.),
            command(Shape::TransformEnd),
        ];
        let absent = Scene::capture(commands.clone(), &list, &ImageTable::default()).unwrap();
        let set = |list: &mut DisplayList, key, value| {
            list.vectors = Arc::new(vec![VectorSpec {
                key: ImageKey(key),
                source: Arc::from([value]),
            }]);
        };
        set(&mut list, 4, 1);
        assert!(absent.matches(1., &commands, &list, None));
        set(&mut list, 3, 1);
        assert!(!absent.matches(1., &commands, &list, None));
        let first = Scene::capture(commands.clone(), &list, &ImageTable::default()).unwrap();
        let mut other = commands.clone();
        other[1] = image(0.98);
        assert!(!first.matches(1., &other, &list, None));
        set(&mut list, 3, 2);
        assert!(!first.matches(1., &commands, &list, None));
        assert!(
            Scene::capture(
                vec![mask(0.), command(Shape::MaskEnd)],
                &list,
                &ImageTable::default()
            )
            .is_none()
        );
        assert!(Scene::capture(vec![image(1.); 1025], &list, &ImageTable::default()).is_none());
        Arc::make_mut(&mut list.vectors)[0].source = vec![0; 256 * 1024 + 1].into();
        assert!(Scene::capture(commands, &list, &ImageTable::default()).is_none());
    }
    #[test]
    fn animated_svg_can_retire_a_key_only_after_the_last_reference_changes() {
        let mut list = DisplayList::default();
        let svg = |key, value| VectorSpec {
            key: ImageKey(key),
            source: Arc::from([value]),
        };
        list.vectors = Arc::new(vec![svg(3, 1)]);
        let old = vec![image(1.)];
        let scene = Scene::capture(old.clone(), &list, &ImageTable::default()).unwrap();
        let mut replacement = image(1.);
        let Shape::Picture { image: key, .. } = &mut replacement.shape else {
            unreachable!()
        };
        *key = ImageKey(4);
        list.vectors = Arc::new(vec![svg(4, 2)]);
        let next = std::slice::from_ref(&replacement);
        assert!(!scene.matches(1., next, &list, None));
        assert!(scene.supports_patch(next, &list));
        assert!(
            super::super::repaint::damage(&old, next, Grid::new((100., 90.), 1.).unwrap())
                .is_some()
        );
        assert!(!scene.supports_patch(&[image(1.), replacement.clone()], &list));
        list.vectors = Arc::new(vec![svg(3, 2)]);
        assert!(!scene.supports_patch(&old, &list));
    }

    #[test]
    fn compact_visible_commands_by_length_and_bound_the_sleeping_scene() {
        let mut list = DisplayList::default();
        let images = ImageTable::default();
        let mut small = Vec::with_capacity(1536);
        small.push(image(1.));
        let scene = Scene::capture(small, &list, &images).unwrap();
        assert!(scene.commands.capacity() <= 1024 && scene.small_baseline());
        assert!(Scene::capture(vec![fill(1.); 1025], &list, &images).is_none());
        list.vectors = Arc::new(vec![VectorSpec {
            key: ImageKey(3),
            source: vec![0; SVG_BYTES].into(),
        }]);
        let scene = Scene::capture(vec![image(1.)], &list, &images).unwrap();
        assert!(!scene.small_baseline());
    }

    #[test]
    fn unrelated_decodes_preserve_the_scene_but_replacements_and_removals_repaint() {
        use verve_layout::VectorImage;
        let list = DisplayList::default();
        let key = ImageKey(3);
        let pixels = Arc::new(ImageFrames {
            width: 1,
            height: 1,
            frames: vec![(Arc::from([10, 20, 30, 255]), std::time::Duration::ZERO)],
            loops: 1,
        });
        let commands = vec![image(1.)];
        let empty = ImageTable::default();
        let absent = Scene::capture(commands.clone(), &list, &empty).unwrap();
        let first = ImageTable::new([(key, pixels.clone())].into());
        assert!(!absent.matches(1., &commands, &list, Some(&first)));
        let scene = Scene::capture(commands.clone(), &list, &first).unwrap();
        let extra = ImageTable::new([(key, pixels.clone()), (ImageKey(7), pixels.clone())].into());
        assert!(scene.matches(1., &commands, &list, Some(&extra)));
        let replaced = ImageTable::new([(key, Arc::new((*pixels).clone()))].into());
        assert!(!scene.matches(1., &commands, &list, Some(&replaced)));
        assert!(!scene.matches(1., &commands, &list, Some(&empty)));
        drop((first, extra));
        assert_eq!(Arc::strong_count(&pixels), 1);
        let vector = |value| {
            ImageTable::default().with_vectors([(key, VectorImage::new(Arc::from([value])))].into())
        };
        let svg = vector(1);
        let scene = Scene::capture(commands.clone(), &list, &svg).unwrap();
        assert!(scene.matches(1., &commands, &list, Some(&svg.clone())));
        assert!(!scene.matches(1., &commands, &list, Some(&vector(2))));
    }
}
