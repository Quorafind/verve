//! The pictures a window has given GPUI: rasterised gradients and the pictures a page loaded.
//!
//! The pictures a page loaded come from the renderer's [`ImageTable`] (decoded, straight-alpha
//! BGRA) and are made into a `RenderImage` the first time a frame draws them. A picture the table
//! replaces with another is made again, and one that leaves the table (the renderer lets go of the
//! ones far from the window once its list is still) is given up at once. One that a frame did not
//! draw is kept, the least recently drawn going first, within a byte budget, so that scrolling
//! back does not upload it again; an SVG drawn at a size no frame draws is given up as a
//! gradient is.
//!
//! A gradient the GPUI painter has no shader for ([`verve_layout::RasterSpec`]) is drawn here, once
//! for the window's scale, into straight-alpha BGRA, which is what GPUI's sprite pipeline blends.
//! The picture of a box that is faded is a copy with only its alpha channel scaled; a picture keeps
//! one such copy, for the opacity it was last drawn at. A picture that a frame did not draw is
//! given up at the end of that frame, and what is given up reaches GPUI's atlas a frame later
//! ([`Pictures::take_retired`]), when no scene refers to it any more.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::hash::Hasher as _;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{RenderImage, TextSystem};
use verve_dom::{NodeId, Rect};
use verve_layout::{
    BlendMode, DisplayList, FilterOp, ImageFrames, ImageKey, ImageTable, RasterSpec, VectorSpec,
    canvas_slot,
};
use verve_page::media::VideoSample;
use verve_page::{VideoFrame, VideoFrameTable};

mod video;
use video::VideoPicture;

use crate::effect_key::{
    self, hash_commands, hash_filters, hash_mask_plan, hash_paint, hash_rect_shifted,
    hash_viewport_if_clipped,
};

use crate::effects_bake::{self, Backdrop, BorderImageSpec, ShadowSpec, StyledBorderSpec};
use crate::glyph_raster::GlyphRasterizer;
use crate::masked::BakeSurface;
use crate::plan::{Command, MaskPlan, Paint, TextClipPlan};
use crate::raster;
use crate::screenshot::{GlyphCtx, filter_margin};

/// The pictures of one window.
#[derive(Default)]
pub(crate) struct Pictures {
    by_gradient: HashMap<(ImageKey, u32), Picture>,
    by_page: HashMap<ImageKey, PagePicture>,
    /// SVG pictures by key and the size in pixels they were drawn at.
    by_vector: HashMap<(ImageKey, u32, u32), Picture>,
    /// Live video textures indexed by DOM `NodeId` and monotonic frame sequence number.
    by_video: HashMap<NodeId, (u64, VideoPicture)>,
    /// Offscreen effect groups (mask, filter, transform, blend, backdrop-filter, text-clip,
    /// elliptical fill, rounded clip, opacity, styled border, border image, shadow cutout) made
    /// into pictures, keyed by shift-normalized content hash with bounded idle retention.
    by_mask: HashMap<u64, BakedEntry>,
    /// Lazy software glyph rasterizer for offscreen text effects.
    glyphs: GlyphRasterizer,
    /// The color under the page, transparent where the window is: what `backdrop-filter` and
    /// `mix-blend-mode` find where nothing is painted.
    pub(crate) backing: [f32; 4],
    table: Arc<ImageTable>,
    videos: Arc<VideoFrameTable>,
    /// 直通期间 videos 只为离屏效果保留纹理引用，完整截图还需要恢复 CPU 图片。
    direct_videos: bool,
    /// 隐藏窗口不会上传新帧，替换的直通视频也无需排队等待下一次绘制。
    suspended: bool,
    retired: Vec<Arc<RenderImage>>,
    /// What the window's pictures tell the memory trace, when a hook is registered.
    mem: Option<Box<dyn crate::hooks::MemorySink>>,
}

/// A mask group as GPUI's picture, and where its top left is in device pixels.
#[derive(Clone)]
pub(crate) struct Baked {
    pub image: Arc<RenderImage>,
    pub x: i32,
    pub y: i32,
}

/// Cached offscreen bake storing coordinates relative to its anchor's integer device shift.
struct BakedEntry {
    baked: Option<Baked>,
    drawn: bool,
    idle: u32,
    last_drawn: Option<Instant>,
    reused: bool,
}

struct Picture {
    plain: Arc<RenderImage>,
    /// The copy for an opacity below 1, and the opacity's bits.
    faded: Option<(u32, Arc<RenderImage>)>,
    drawn: bool,
    /// How many frames in a row have not drawn it.
    idle: u32,
}

/// Cached GPU texture for a single decoded page image frame (animated images upload only the
/// currently displayed frame and retire the previous one on frame advance).
struct PagePicture {
    // 窗口图块直接由 picture.plain 持有，不构造通用帧表。
    frames: Option<Arc<ImageFrames>>,
    frame: usize,
    picture: Picture,
}

enum PageSource<'a> {
    Decoded(&'a Arc<ImageFrames>),
    #[cfg(feature = "renderer-process")]
    Tile(&'a Arc<RenderImage>),
}

impl<'a> PageSource<'a> {
    fn lookup(table: &'a ImageTable, key: ImageKey) -> Option<Self> {
        // 换表和绘制都先查原始表面，get 会按需创建截图用的像素副本。
        #[cfg(feature = "renderer-process")]
        if let Some(tile) = table.bgra_tile::<crate::WindowTile>(key) {
            return Some(Self::Tile(&tile.image));
        }
        table.get(key).map(Self::Decoded)
    }

    fn matches(&self, cached: &PagePicture) -> bool {
        match self {
            Self::Decoded(frames) => cached
                .frames
                .as_ref()
                .is_some_and(|old| Arc::ptr_eq(old, frames)),
            #[cfg(feature = "renderer-process")]
            Self::Tile(image) => Arc::ptr_eq(&cached.picture.plain, image),
        }
    }
}

/// How many bytes of pixels the page pictures that a frame did not draw are kept for, the least
/// recently drawn going first: scrolling a picture out of the window and back must not make the
/// window copy and upload its pixels again, but a page of hundreds of pictures must not be held
/// whole.
const IDLE_BYTES: usize = 4 << 20;

/// Maximum bytes of idle rasterized SVG pictures kept across scroll frames.
const VECTOR_IDLE_BYTES: usize = 3 << 20;

/// Hard upper bound on total offscreen effect bakes (`by_mask`) retained across frames.
const MASK_BUDGET: usize = 12 << 20;

/// How many consecutive frames an undrawn offscreen effect bake stays cached before retiring,
/// limiting transient animation/video bake buildup (also capped by [`IDLE_BYTES`]).
const MASK_IDLE_FRAMES: u32 = 15;

/// 已跨帧复用的烘焙保留到一次滚动折返之后；像素占用仍受原字节预算限制。
const REUSED_MASK_MAX_IDLE: Duration = Duration::from_secs(2);

/// How many consecutive frames an undrawn rasterized SVG stays cached so scrolling icons slightly
/// past the viewport does not re-run CPU `resvg` rasterization on the way back.
const VECTOR_IDLE_FRAMES: u32 = 60;

/// An SVG is not drawn larger than this many pixels a side, or in more than this many in all.
const MOST_SIDE: u32 = 8192;
const MOST_PIXELS: u64 = 64 << 20;

impl Pictures {
    /// The picture of `spec` for a window at `scale`, shown at `opacity`.
    pub(crate) fn get(
        &mut self,
        spec: &RasterSpec,
        scale: f32,
        opacity: f32,
    ) -> Option<Arc<RenderImage>> {
        let id = (spec.key, scale as u32);
        let picture = match self.by_gradient.entry(id) {
            Entry::Occupied(slot) => slot.into_mut(),
            Entry::Vacant(slot) => slot.insert(Picture {
                plain: Arc::new(draw(spec, scale)?),
                faded: None,
                drawn: false,
                idle: 0,
            }),
        };
        shown(picture, opacity, &mut self.retired)
    }

    /// Whether offscreen software glyph rasterization is available on this platform.
    pub(crate) fn glyphs_available(&mut self) -> bool {
        self.glyphs.is_available()
    }

    /// The picture of a mask group (see [`crate::masked`]) for a window at `scale`: made when
    /// none was made from the same shapes, mask, pictures and scale, kept while frames draw it.
    pub(crate) fn masked(
        &mut self,
        list: &DisplayList,
        (mask, group): (&MaskPlan, &[Command]),
        scale: f32,
        text_system: Option<&Arc<TextSystem>>,
    ) -> Option<Baked> {
        let (dev_shift, shift) = anchor_shift([mask.bounds.x, mask.bounds.y], scale);
        let mut hasher = self.effect_hasher(list, scale, 1, group, shift);
        hash_mask_plan(
            &mut hasher,
            list,
            &self.table,
            &self.videos,
            mask,
            shift,
            scale,
        );
        let key = hasher.finish();
        self.bake_cached_shifted(key, dev_shift, |table, videos, glyphs| {
            let ctx = glyphs.is_available().then_some(GlyphCtx {
                rasterizer: glyphs,
                text_system,
                scale,
            });
            let surface = BakeSurface {
                list,
                images: table,
                videos,
                scale,
            };
            crate::masked::bake(surface, group, mask, ctx, None)
        })
    }

    /// Cached offscreen bake of a CSS `filter` group.
    pub(crate) fn filtered(
        &mut self,
        list: &DisplayList,
        (bounds, filters, group): (Rect, &[FilterOp], &[Command]),
        viewport: Rect,
        scale: f32,
        text_system: Option<&Arc<TextSystem>>,
    ) -> Option<Baked> {
        use std::hash::Hash;
        let (dev_shift, shift) = anchor_shift([bounds.x, bounds.y], scale);
        let margin = filter_margin(filters);
        let expanded = expand_rect(bounds, margin);
        let view_pad = expand_rect(viewport, margin);
        let mut hasher = self.effect_hasher(list, scale, 2, group, shift);
        hash_rect_shifted(&mut hasher, bounds, shift, scale);
        match effects_bake::bake_clip_box(expanded, view_pad, scale) {
            Some(clip_vp) => hash_viewport_if_clipped(&mut hasher, clip_vp, expanded, shift, scale),
            None => false.hash(&mut hasher),
        }
        hash_filters(&mut hasher, filters);
        let key = hasher.finish();
        self.bake_cached_shifted(key, dev_shift, |table, videos, glyphs| {
            let ctx = glyphs.is_available().then_some(GlyphCtx {
                rasterizer: glyphs,
                text_system,
                scale,
            });
            let surface = BakeSurface {
                list,
                images: table,
                videos,
                scale,
            };
            effects_bake::bake_filter(surface, bounds, filters, group, viewport, ctx)
        })
    }

    /// Cached offscreen bake of a non-translation 2D `transform` group.
    pub(crate) fn transformed(
        &mut self,
        list: &DisplayList,
        (matrix, group): ([f32; 6], &[Command]),
        viewport: Rect,
        scale: f32,
        text_system: Option<&Arc<TextSystem>>,
    ) -> Option<Baked> {
        use std::hash::Hash;
        let raw = effects_bake::commands_bounds(group);
        let (dev_shift, shift) = raw
            .map(|b| anchor_shift([b.x, b.y], scale))
            .unwrap_or(([0, 0], [0., 0.]));
        let mut hasher = self.effect_hasher(list, scale, 3, group, shift);
        let [a, b, c, d, e, f] = matrix;
        let [dx, dy] = shift;
        let le = e + a * dx + c * dy - dx;
        let lf = f + b * dx + d * dy - dy;
        (
            [a, b, c, d].map(f32::to_bits),
            effect_key::quantize_px(le, scale),
            effect_key::quantize_px(lf, scale),
        )
            .hash(&mut hasher);
        if let Some(raw) = raw {
            let transformed = effects_bake::transform_rect(raw, matrix);
            match effects_bake::bake_clip_box(transformed, viewport, scale) {
                Some(clip_vp) => {
                    hash_viewport_if_clipped(&mut hasher, clip_vp, transformed, shift, scale);
                }
                None => false.hash(&mut hasher),
            }
        } else {
            hash_rect_shifted(&mut hasher, viewport, shift, scale);
        }
        let key = hasher.finish();
        self.bake_cached_shifted(key, dev_shift, |table, videos, glyphs| {
            let ctx = glyphs.is_available().then_some(GlyphCtx {
                rasterizer: glyphs,
                text_system,
                scale,
            });
            let surface = BakeSurface {
                list,
                images: table,
                videos,
                scale,
            };
            effects_bake::bake_transform(surface, matrix, group, viewport, ctx)
        })
    }

    /// Cached offscreen bake of a `backdrop-filter` region against intersecting prior commands.
    pub(crate) fn backdrop_filtered(
        &mut self,
        list: &DisplayList,
        (under, bounds, radii, filters): (&[Command], Rect, [f32; 4], &[FilterOp]),
        viewport: Rect,
        scale: f32,
        text_system: Option<&Arc<TextSystem>>,
        host_document: Option<u64>,
    ) -> Option<Baked> {
        use std::hash::Hash;
        // 宿主浮层不读取直通视频，也不复用其他文档的结果。网页自己的 CSS 路径不变。
        if host_document.is_some() && (!self.by_video.is_empty() || !self.videos.is_empty()) {
            return None;
        }
        let (dev_shift, shift) = anchor_shift([bounds.x, bounds.y], scale);
        let mut hasher = self.effect_hasher(list, scale, 4, under, shift);
        if let Some(document) = host_document {
            document.hash(&mut hasher);
        }
        hash_rect_shifted(&mut hasher, bounds, shift, scale);
        radii.map(f32::to_bits).hash(&mut hasher);
        hash_viewport_if_clipped(&mut hasher, viewport, bounds, shift, scale);
        hash_filters(&mut hasher, filters);
        let backing = self.backing;
        backing.map(f32::to_bits).hash(&mut hasher);
        let key = hasher.finish();
        self.bake_cached_shifted(key, dev_shift, |table, videos, glyphs| {
            let ctx = glyphs.is_available().then_some(GlyphCtx {
                rasterizer: glyphs,
                text_system,
                scale,
            });
            let surface = BakeSurface {
                list,
                images: table,
                videos,
                scale,
            };
            let behind = Backdrop { under, backing };
            effects_bake::bake_backdrop_filter(
                surface, behind, bounds, radii, filters, viewport, ctx,
            )
        })
    }

    /// Cached offscreen bake of a `mix-blend-mode` group against intersecting prior commands.
    pub(crate) fn blended(
        &mut self,
        list: &DisplayList,
        (under, mode, group): (&[Command], BlendMode, &[Command]),
        viewport: Rect,
        scale: f32,
        text_system: Option<&Arc<TextSystem>>,
    ) -> Option<Baked> {
        use std::hash::Hash;
        let full = effects_bake::commands_bounds(group);
        let anchor = full.map_or([0., 0.], |b| [b.x, b.y]);
        let (dev_shift, shift) = anchor_shift(anchor, scale);
        let mut hasher = self.effect_hasher(list, scale, 5, group, shift);
        hash_commands(
            &mut hasher,
            list,
            &self.table,
            &self.videos,
            under,
            shift,
            scale,
        );
        (mode as u8).hash(&mut hasher);
        let backing = self.backing;
        backing.map(f32::to_bits).hash(&mut hasher);
        if let Some(bounds) = full {
            hash_viewport_if_clipped(&mut hasher, viewport, bounds, shift, scale);
        } else {
            hash_rect_shifted(&mut hasher, viewport, shift, scale);
        }
        let key = hasher.finish();
        self.bake_cached_shifted(key, dev_shift, |table, videos, glyphs| {
            let ctx = glyphs.is_available().then_some(GlyphCtx {
                rasterizer: glyphs,
                text_system,
                scale,
            });
            let surface = BakeSurface {
                list,
                images: table,
                videos,
                scale,
            };
            let behind = Backdrop { under, backing };
            effects_bake::bake_blend(surface, behind, mode, group, viewport, ctx)
        })
    }

    /// Cached offscreen bake of a `background-clip: text` group.
    pub(crate) fn text_clipped(
        &mut self,
        list: &DisplayList,
        (plan, group): (&Arc<TextClipPlan>, &[Command]),
        scale: f32,
        text_system: Option<&Arc<TextSystem>>,
    ) -> Option<Baked> {
        let (dev_shift, shift) = anchor_shift([plan.bounds.x, plan.bounds.y], scale);
        let mut hasher = self.effect_hasher(list, scale, 6, group, shift);
        hash_rect_shifted(&mut hasher, plan.bounds, shift, scale);
        hash_commands(
            &mut hasher,
            list,
            &self.table,
            &self.videos,
            &plan.fills,
            shift,
            scale,
        );
        let key = hasher.finish();
        self.bake_cached_shifted(key, dev_shift, |table, videos, glyphs| {
            let ctx = glyphs.is_available().then_some(GlyphCtx {
                rasterizer: glyphs,
                text_system,
                scale,
            });
            let surface = BakeSurface {
                list,
                images: table,
                videos,
                scale,
            };
            effects_bake::bake_text_clip(surface, plan, group, ctx)
        })
    }

    /// Cached offscreen bake of a single elliptical `border-radius: rx / ry` fill.
    pub(crate) fn elliptical_fill(
        &mut self,
        list: &DisplayList,
        (bounds, radii_x, radii_y, paint): (Rect, [f32; 4], [f32; 4], &Paint),
        scale: f32,
    ) -> Option<Baked> {
        use std::hash::Hash;
        let (dev_shift, shift) = anchor_shift([bounds.x, bounds.y], scale);
        let mut hasher = self.effect_hasher(list, scale, 7, &[], shift);
        hash_rect_shifted(&mut hasher, bounds, shift, scale);
        radii_x.map(f32::to_bits).hash(&mut hasher);
        radii_y.map(f32::to_bits).hash(&mut hasher);
        hash_paint(&mut hasher, list, &self.table, paint);
        let key = hasher.finish();
        self.bake_cached_shifted(key, dev_shift, |table, videos, _| {
            let surface = BakeSurface {
                list,
                images: table,
                videos,
                scale,
            };
            effects_bake::bake_elliptical_fill(surface, bounds, radii_x, radii_y, paint)
        })
    }

    /// Cached offscreen bake of a rounded clip group (`overflow: hidden` with `border-radius`).
    pub(crate) fn rounded_clipped(
        &mut self,
        list: &DisplayList,
        (bounds, radii, group): (Rect, [f32; 4], &[Command]),
        viewport: Rect,
        scale: f32,
        text_system: Option<&Arc<TextSystem>>,
    ) -> Option<Baked> {
        use std::hash::Hash;
        let (dev_shift, shift) = anchor_shift([bounds.x, bounds.y], scale);
        let mut hasher = self.effect_hasher(list, scale, 8, group, shift);
        hash_rect_shifted(&mut hasher, bounds, shift, scale);
        radii.map(f32::to_bits).hash(&mut hasher);
        match effects_bake::bake_clip_box(bounds, viewport, scale) {
            Some(clip_vp) => hash_viewport_if_clipped(&mut hasher, clip_vp, bounds, shift, scale),
            None => false.hash(&mut hasher),
        }
        let key = hasher.finish();
        self.bake_cached_shifted(key, dev_shift, |table, videos, glyphs| {
            let ctx = glyphs.is_available().then_some(GlyphCtx {
                rasterizer: glyphs,
                text_system,
                scale,
            });
            let surface = BakeSurface {
                list,
                images: table,
                videos,
                scale,
            };
            effects_bake::bake_rounded_clip(surface, bounds, radii, group, viewport, ctx)
        })
    }

    /// Cached offscreen bake of an isolated group-opacity compositing scope.
    pub(crate) fn opacity_group(
        &mut self,
        list: &DisplayList,
        (alpha, group): (f32, &[Command]),
        viewport: Rect,
        scale: f32,
        text_system: Option<&Arc<TextSystem>>,
    ) -> Option<Baked> {
        use std::hash::Hash;
        let full = effects_bake::commands_bounds(group);
        let anchor = full.map_or([0., 0.], |b| [b.x, b.y]);
        let (dev_shift, shift) = anchor_shift(anchor, scale);
        let mut hasher = self.effect_hasher(list, scale, 9, group, shift);
        alpha.to_bits().hash(&mut hasher);
        if let Some(bounds) = full {
            match effects_bake::bake_clip_box(bounds, viewport, scale) {
                Some(clip_vp) => {
                    hash_viewport_if_clipped(&mut hasher, clip_vp, bounds, shift, scale);
                }
                None => false.hash(&mut hasher),
            }
        } else {
            hash_rect_shifted(&mut hasher, viewport, shift, scale);
        }
        let key = hasher.finish();
        self.bake_cached_shifted(key, dev_shift, |table, videos, glyphs| {
            let ctx = glyphs.is_available().then_some(GlyphCtx {
                rasterizer: glyphs,
                text_system,
                scale,
            });
            let surface = BakeSurface {
                list,
                images: table,
                videos,
                scale,
            };
            effects_bake::bake_opacity_group(surface, alpha, group, viewport, ctx)
        })
    }

    /// Cached offscreen bake of a complex styled border.
    pub(crate) fn styled_border(
        &mut self,
        list: &DisplayList,
        border: StyledBorderSpec,
        scale: f32,
    ) -> Option<Baked> {
        use std::hash::Hash;
        let (dev_shift, shift) = anchor_shift([border.bounds.x, border.bounds.y], scale);
        let mut hasher = self.effect_hasher(list, scale, 10, &[], shift);
        hash_rect_shifted(&mut hasher, border.bounds, shift, scale);
        border.radii.map(f32::to_bits).hash(&mut hasher);
        border.widths.map(f32::to_bits).hash(&mut hasher);
        border.colors.map(|c| c.map(f32::to_bits)).hash(&mut hasher);
        border.styles.map(|s| s as u8).hash(&mut hasher);
        let key = hasher.finish();
        self.bake_cached_shifted(key, dev_shift, |table, videos, _| {
            let surface = BakeSurface {
                list,
                images: table,
                videos,
                scale,
            };
            effects_bake::bake_styled_border(surface, border)
        })
    }

    /// Cached offscreen bake of a 9-slice `border-image`.
    pub(crate) fn border_image(
        &mut self,
        list: &DisplayList,
        spec: BorderImageSpec<'_>,
        scale: f32,
    ) -> Option<Baked> {
        use std::hash::Hash;
        let (dev_shift, shift) = anchor_shift([spec.bounds.x, spec.bounds.y], scale);
        let mut hasher = self.effect_hasher(list, scale, 11, &[], shift);
        hash_rect_shifted(&mut hasher, spec.bounds, shift, scale);
        spec.widths.map(f32::to_bits).hash(&mut hasher);
        spec.slice.map(f32::to_bits).hash(&mut hasher);
        spec.fill_center.hash(&mut hasher);
        hash_paint(&mut hasher, list, &self.table, spec.paint);
        let key = hasher.finish();
        self.bake_cached_shifted(key, dev_shift, |table, videos, _| {
            let surface = BakeSurface {
                list,
                images: table,
                videos,
                scale,
            };
            effects_bake::bake_border_image(surface, spec)
        })
    }

    /// Cached offscreen bake of an outer drop shadow with interior cutout.
    pub(crate) fn shadow_cutout(
        &mut self,
        list: &DisplayList,
        shadow: ShadowSpec,
        viewport: Rect,
        scale: f32,
    ) -> Option<Baked> {
        use std::hash::Hash;
        let ShadowSpec {
            bounds,
            radii,
            offset,
            blur,
            spread,
            color,
        } = shadow;
        let (dev_shift, shift) = anchor_shift([bounds.x, bounds.y], scale);
        let shape = crate::plan::shadow_bounds(bounds, offset, blur, spread);
        shape.intersection(&viewport)?;
        let mut hasher = self.effect_hasher(list, scale, 12, &[], shift);
        hash_rect_shifted(&mut hasher, bounds, shift, scale);
        radii.map(f32::to_bits).hash(&mut hasher);
        offset.map(f32::to_bits).hash(&mut hasher);
        (blur.to_bits(), spread.to_bits()).hash(&mut hasher);
        color.map(f32::to_bits).hash(&mut hasher);
        match effects_bake::bake_clip_box(shape, viewport, scale) {
            Some(clip_vp) => hash_viewport_if_clipped(&mut hasher, clip_vp, shape, shift, scale),
            None => false.hash(&mut hasher),
        }
        let key = hasher.finish();
        self.bake_cached_shifted(key, dev_shift, |table, videos, _| {
            let surface = BakeSurface {
                list,
                images: table,
                videos,
                scale,
            };
            effects_bake::bake_shadow_cutout(surface, shadow, viewport)
        })
    }

    fn effect_hasher(
        &self,
        list: &DisplayList,
        scale: f32,
        tag: u8,
        commands: &[Command],
        shift: [f32; 2],
    ) -> std::collections::hash_map::DefaultHasher {
        use std::hash::Hash;
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        (tag, scale.to_bits()).hash(&mut hasher);
        hash_commands(
            &mut hasher,
            list,
            &self.table,
            &self.videos,
            commands,
            shift,
            scale,
        );
        hasher
    }

    fn bake_cached_shifted(
        &mut self,
        key: u64,
        dev_shift: [i32; 2],
        make: impl FnOnce(
            &ImageTable,
            &VideoFrameTable,
            &mut GlyphRasterizer,
        ) -> Option<crate::masked::Baked>,
    ) -> Option<Baked> {
        let table = &self.table;
        let videos = &self.videos;
        let glyphs = &mut self.glyphs;
        let mut hit = true;
        let t_miss = crate::img_diag::enabled().then(Instant::now);
        let made = self.by_mask.entry(key).or_insert_with(|| {
            hit = false;
            let baked = make(table, videos, glyphs)
                .and_then(pixmap_to_baked)
                .map(|mut b| {
                    b.x -= dev_shift[0];
                    b.y -= dev_shift[1];
                    b
                });
            BakedEntry {
                baked,
                drawn: false,
                idle: 0,
                last_drawn: None,
                reused: false,
            }
        });
        if let Some(t) = t_miss {
            if hit {
                crate::img_diag::with_mut(|d| d.bake_hit_n += 1);
            } else {
                let ms = t.elapsed().as_secs_f64() * 1000.0;
                crate::img_diag::with_mut(|d| {
                    d.bake_miss_n += 1;
                    d.bake_miss_ms += ms;
                });
            }
        }
        made.reused |= made.last_drawn.is_some();
        made.drawn = true;
        made.idle = 0;
        made.baked.as_ref().map(|b| Baked {
            image: Arc::clone(&b.image),
            x: b.x + dev_shift[0],
            y: b.y + dev_shift[1],
        })
    }

    /// The pictures the page has decoded, as of now.
    pub(crate) fn set_table(&mut self, table: Arc<ImageTable>) {
        if Arc::ptr_eq(&self.table, &table) {
            return;
        }
        // 同一个图块键可以在下一帧换像素。换表时就交还旧纹理，
        // 避免页面在这一帧静止后，旧纹理一直等到再次绘制才被回收。
        let retired = &mut self.retired;
        self.by_page.retain(|key, entry| {
            let keep = PageSource::lookup(&table, *key).is_some_and(|new| new.matches(entry));
            if !keep {
                entry.picture.give_up(retired);
            }
            keep
        });
        self.by_vector.retain(|&(key, _, _), picture| {
            let same_source = match (self.table.vector(key), table.vector(key)) {
                (None, None) => true,
                (Some(before), Some(after)) => Arc::ptr_eq(before, after),
                _ => false,
            };
            if !same_source {
                picture.give_up(retired);
            }
            same_source
        });
        self.table = table;
    }

    /// 旧文档的同号节点不属于新清单。纹理仍由正常的帧末清理路径回收。
    pub(crate) fn clear_videos(&mut self) {
        self.direct_videos = false;
        for (_, (_, mut picture)) in self.by_video.drain() {
            if !self.suspended {
                picture.image.give_up(&mut self.retired);
            }
        }
        if !self.videos.is_empty() {
            self.videos = Arc::new(VideoFrameTable::default());
        }
    }

    /// 直通视频已将 BGRA 缓冲区移交给 RenderImage。仅在显式截图时读取，
    /// 避免在正常播放路径保留第二份视频帧或提前消费下一帧。
    pub(crate) fn capture_videos(&self) -> Arc<VideoFrameTable> {
        if !self.direct_videos || self.by_video.is_empty() {
            return Arc::clone(&self.videos);
        }
        let frames = self.by_video.iter().filter_map(|(&node, (seq, picture))| {
            #[cfg(all(windows, feature = "gpu-video"))]
            if let Some(frame) = &picture.shared {
                return Some((node, VideoSample::Texture(Arc::clone(&frame.0))));
            }
            let picture = &picture.image;
            let size = picture.plain.size(0);
            let frame = VideoFrame {
                seq: *seq,
                width: u32::try_from(size.width.0).ok()?,
                height: u32::try_from(size.height.0).ok()?,
                pixels: Arc::new(picture.plain.as_bytes(0)?.to_vec()),
            };
            Some((node, VideoSample::Bgra(Arc::new(frame))))
        });
        Arc::new(VideoFrameTable::from_samples(frames.collect()))
    }

    /// Updates the current video frame snapshot table without invalidating the display list or
    /// layout plan. Returns `true` when any node's frame sequence changed or left the table.
    pub(crate) fn set_videos(&mut self, table: Arc<VideoFrameTable>) -> bool {
        if !self.direct_videos
            && (Arc::ptr_eq(&self.videos, &table) || self.videos.same_seqs(&table))
        {
            return false;
        }
        self.direct_videos = false;
        let stale: Vec<NodeId> = self
            .by_video
            .iter()
            .filter(|(node, (seq, _))| table.sample(**node).is_none_or(|frame| frame.seq() != *seq))
            .map(|(node, _)| *node)
            .collect();
        for node in stale {
            if let Some((_, mut picture)) = self.by_video.remove(&node)
                && !self.suspended
            {
                picture.image.give_up(&mut self.retired);
            }
        }
        self.videos = table;
        true
    }

    /// Applies an incremental direct-channel video update, moving uniquely owned frame pixel
    /// buffers directly into GPU sprite images without retaining a duplicate `VideoFrameTable`
    /// copy in CPU RAM.
    pub(crate) fn apply_live_videos(&mut self, table: VideoFrameTable, removed: &[NodeId]) -> bool {
        if !self.direct_videos {
            self.videos = Arc::default();
            self.direct_videos = true;
        }
        let changed = table.apply_delta(removed, &mut self.by_video, |_, frame, old| {
            if let Some(mut old) = old
                && !self.suspended
            {
                old.image.give_up(&mut self.retired);
            }
            VideoPicture::new(frame?)
        });
        #[cfg(all(windows, feature = "gpu-video"))]
        if changed {
            // 只有需要软件合成的效果组才会通过 get() 触发实际回读。
            let textures = self.by_video.iter().filter_map(|(&node, (_, picture))| {
                let lease = picture.shared.as_ref()?;
                Some((node, VideoSample::Texture(Arc::clone(&lease.0))))
            });
            self.videos = Arc::new(VideoFrameTable::from_samples(textures.collect()));
        }
        changed
    }

    fn video_for_node(&mut self, node: NodeId) -> Option<&mut VideoPicture> {
        if let Entry::Vacant(entry) = self.by_video.entry(node) {
            let sample = self.videos.sample(node)?;
            entry.insert((sample.seq(), VideoPicture::new(sample.clone())?));
        }
        self.by_video.get_mut(&node).map(|(_, picture)| picture)
    }

    /// Returns the GPU sprite image for the latest video frame of `node` at `opacity`.
    pub(crate) fn video(&mut self, node: NodeId, opacity: f32) -> Option<Arc<RenderImage>> {
        self.video_for_node(node)?;
        let (_, picture) = self.by_video.get_mut(&node)?;
        #[cfg(all(windows, feature = "gpu-video"))]
        if let Some(frame) = &picture.shared {
            let cpu = VideoPicture::new(VideoSample::Bgra(Arc::clone(frame.0.cpu()?)))?;
            picture.image.give_up(&mut self.retired);
            *picture = cpu;
        }
        shown(&mut picture.image, opacity, &mut self.retired)
    }

    /// The picture under `key` (at animation frame `frame`) for a place `pixels` wide and high (in
    /// window pixels), shown at `opacity`: the pixels the page has for it if it has them, else the
    /// drawing in `vectors` or the table, rasterised at that size.
    pub(crate) fn page(
        &mut self,
        key: ImageKey,
        frame: usize,
        opacity: f32,
        vectors: &[VectorSpec],
        pixels: [f32; 2],
    ) -> Option<Arc<RenderImage>> {
        if let Some(picture) = self.image(key, frame, opacity) {
            return Some(picture);
        }
        let (width, height) = crate::screenshot::clamp_svg_raster_size(pixels[0], pixels[1]);
        if width > MOST_SIDE
            || height > MOST_SIDE
            || u64::from(width) * u64::from(height) > MOST_PIXELS
        {
            return None;
        }
        if let Some(picture) = self.by_vector.get_mut(&(key, width, height)) {
            return shown(picture, opacity, &mut self.retired);
        }
        let source = self.table.vector(key).or_else(|| {
            vectors
                .iter()
                .find(|spec| spec.key == key)
                .map(|spec| &spec.source)
        })?;
        let bytes = verve_layout::rasterize_svg(source, width, height)?;
        let image = image::RgbaImage::from_raw(width, height, bytes)?;
        // 同一张图只留两个尺寸。第三个尺寸到来时，优先保留本帧已画的尺寸。
        let mut sizes = self
            .by_vector
            .iter()
            .filter(|(seen, _)| seen.0 == key)
            .map(|(&seen, picture)| (seen, (!picture.drawn, picture.idle)));
        if let (Some(first), Some(second)) = (sizes.next(), sizes.next()) {
            let older = if first.1 > second.1 {
                first.0
            } else {
                second.0
            };
            if let Some(mut old) = self.by_vector.remove(&older) {
                old.give_up(&mut self.retired);
            }
        }
        let picture = self
            .by_vector
            .entry((key, width, height))
            .or_insert(Picture {
                plain: Arc::new(RenderImage::new(vec![image::Frame::new(image)])),
                faded: None,
                drawn: false,
                idle: 0,
            });
        shown(picture, opacity, &mut self.retired)
    }

    /// The picture the page loaded under `key`, uploaded for the single requested `frame` and
    /// shown at `opacity`; `None` before it is decoded.
    pub(crate) fn image(
        &mut self,
        key: ImageKey,
        frame: usize,
        opacity: f32,
    ) -> Option<Arc<RenderImage>> {
        let source = PageSource::lookup(&self.table, key)?;
        let frame_idx = match &source {
            PageSource::Decoded(frames) => frame.min(frames.frames.len().checked_sub(1)?),
            #[cfg(feature = "renderer-process")]
            PageSource::Tile(_) => 0,
        };
        if let Some(seen) = self.by_page.get_mut(&key)
            && source.matches(seen)
            && seen.frame == frame_idx
        {
            return shown(&mut seen.picture, opacity, &mut self.retired);
        }
        if let Some(mut old) = self.by_page.remove(&key) {
            old.picture.give_up(&mut self.retired);
        }
        // 普通画布绘制新一代时立即回收旧帧。窗口图块也使用 canvas_key，但由
        // set_table 按完整键回收，逐图块扫描全部槽位会使整页换帧变成平方开销。
        if matches!(source, PageSource::Decoded(_))
            && let Some(slot) = canvas_slot(key)
        {
            let older: Vec<ImageKey> = self
                .by_page
                .keys()
                .filter(|seen| **seen != key && canvas_slot(**seen) == Some(slot))
                .copied()
                .collect();
            for old in older {
                if let Some(mut entry) = self.by_page.remove(&old) {
                    entry.picture.give_up(&mut self.retired);
                }
            }
        }
        let t0 = crate::img_diag::enabled().then(std::time::Instant::now);
        let (frames, plain) = match source {
            PageSource::Decoded(frames) => (
                Some(Arc::clone(frames)),
                Arc::new(page_picture(frames, frame_idx)?),
            ),
            #[cfg(feature = "renderer-process")]
            PageSource::Tile(image) => (None, Arc::clone(image)),
        };
        if let Some(t) = t0 {
            let ms = t.elapsed().as_secs_f64() * 1000.0;
            crate::img_diag::with_mut(|d| {
                d.img_new_n += 1;
                d.img_new_ms += ms;
            });
        }
        let entry = self.by_page.entry(key).or_insert(PagePicture {
            frames,
            frame: frame_idx,
            picture: Picture {
                plain,
                faded: None,
                drawn: false,
                idle: 0,
            },
        });
        shown(&mut entry.picture, opacity, &mut self.retired)
    }

    /// The frame was drawn: the pictures it did not draw are given up.
    pub(crate) fn end_frame(&mut self) {
        if !self.by_mask.is_empty() {
            self.trim_masks(Instant::now());
        }
        let retired = &mut self.retired;
        self.by_gradient
            .retain(|_, picture| picture.keep(retired, 0));
        // Keep scrolled-off SVG icons briefly so reversing scroll direction avoids re-rasterizing.
        self.by_vector
            .retain(|_, picture| picture.keep(retired, VECTOR_IDLE_FRAMES));
        self.by_video
            .retain(|_, (_, picture)| picture.image.keep(retired, u32::MAX));
        self.by_page
            .retain(|_, entry| entry.picture.keep(retired, u32::MAX));
        self.trim_idle_vectors();
        self.trim_idle_pages();
        self.say_memory();
    }

    fn trim_masks(&mut self, now: Instant) {
        let retired = &mut self.retired;
        self.by_mask.retain(|_, entry| {
            if std::mem::take(&mut entry.drawn) {
                entry.idle = 0;
                entry.last_drawn = Some(now);
                return true;
            }
            entry.idle = entry.idle.saturating_add(1);
            let expired = if entry.reused {
                entry
                    .last_drawn
                    .is_some_and(|last| now.saturating_duration_since(last) >= REUSED_MASK_MAX_IDLE)
            } else {
                entry.idle > MASK_IDLE_FRAMES
            };
            if entry.baked.is_none() || expired {
                if let Some(baked) = entry.baked.take() {
                    retired.push(baked.image);
                }
                return false;
            }
            true
        });
        let mut mask_entries: Vec<(u64, u32, usize)> = self
            .by_mask
            .iter()
            .map(|(key, entry)| {
                let bytes = entry.baked.as_ref().map_or(0, |b| bytes_of(&b.image));
                (*key, entry.idle, bytes)
            })
            .collect();
        mask_entries.sort_by_key(|(_, idle, _)| *idle);
        let (mut held_idle_masks, mut held_all_masks, mut evicted) = (0usize, 0usize, 0usize);
        for (key, idle, bytes) in mask_entries {
            held_all_masks += bytes;
            let over_idle = if idle > 0 {
                held_idle_masks += bytes;
                held_idle_masks > IDLE_BYTES
            } else {
                false
            };
            if (over_idle || held_all_masks > MASK_BUDGET)
                && let Some(entry) = self.by_mask.remove(&key)
                && let Some(baked) = entry.baked
            {
                retired.push(baked.image);
                evicted += 1;
            }
        }
        if evicted > 0 {
            crate::img_diag::with_mut(|d| d.evict_mask_n += evicted);
        }
    }

    fn trim_idle_vectors(&mut self) {
        let mut idle_vectors: Vec<((ImageKey, u32, u32), u32, usize)> = self
            .by_vector
            .iter()
            .filter(|(_, picture)| picture.idle > 0)
            .map(|(key, picture)| (*key, picture.idle, weight(picture)))
            .collect();
        idle_vectors.sort_by_key(|(_, idle, _)| *idle);
        let mut held = 0usize;
        for (key, _, bytes) in idle_vectors {
            held += bytes;
            if held > VECTOR_IDLE_BYTES
                && let Some(mut picture) = self.by_vector.remove(&key)
            {
                picture.give_up(&mut self.retired);
            }
        }
    }

    fn trim_idle_pages(&mut self) {
        let mut idle: Vec<(ImageKey, u32, usize)> = self
            .by_page
            .iter()
            .filter(|(_, entry)| entry.picture.idle > 0)
            .map(|(key, entry)| (*key, entry.picture.idle, weight(&entry.picture)))
            .collect();
        idle.sort_by_key(|(_, idle, _)| *idle);
        let mut held = 0;
        let mut evicted = 0usize;
        for (key, _, bytes) in idle {
            held += bytes;
            if held > IDLE_BYTES
                && let Some(mut entry) = self.by_page.remove(&key)
            {
                entry.picture.give_up(&mut self.retired);
                evicted += 1;
            }
        }
        if evicted > 0 {
            crate::img_diag::with_mut(|d| d.evict_page_n += evicted);
        }
    }

    /// Reports the CPU/GPU picture caches held by this window, in bytes and counts.
    pub(crate) fn memory(&self) -> Vec<(&'static str, u64)> {
        let sum = |all: &mut dyn Iterator<Item = &Picture>| -> (u64, u64) {
            all.fold((0, 0), |(n, bytes), picture| {
                (n + 1, bytes + weight(picture) as u64)
            })
        };
        let (gradients, gradient_bytes) = sum(&mut self.by_gradient.values());
        let (pages, page_bytes) = sum(&mut self.by_page.values().map(|entry| &entry.picture));
        let (vectors, vector_bytes) = sum(&mut self.by_vector.values());
        let (videos, video_bytes) =
            sum(&mut self.by_video.values().map(|(_, picture)| &picture.image));
        let (masks, mask_bytes) = self.by_mask.values().fold((0u64, 0u64), |(n, b), entry| {
            entry
                .baked
                .as_ref()
                .map_or((n, b), |baked| (n + 1, b + bytes_of(&baked.image) as u64))
        });
        let retired: u64 = self
            .retired
            .iter()
            .map(|image| bytes_of(image) as u64)
            .sum();
        vec![
            ("gradients", gradients),
            ("gradient_bytes", gradient_bytes),
            ("pages", pages),
            ("page_bytes", page_bytes),
            ("vectors", vectors),
            ("vector_bytes", vector_bytes),
            ("videos", videos),
            ("video_bytes", video_bytes),
            ("masks", masks),
            ("mask_bytes", mask_bytes),
            ("retired_bytes", retired),
        ]
    }

    /// Says what the pictures hold to the memory trace, if it is on and a second has gone: the
    /// pixels this window keeps for GPUI (each a copy of what the page decoded) by kind.
    fn say_memory(&mut self) {
        use std::sync::atomic::{AtomicU32, Ordering};
        static WINDOWS: AtomicU32 = AtomicU32::new(0);
        if !crate::hooks::memory_enabled() {
            return;
        }
        if self.mem.is_none() {
            let n = WINDOWS.fetch_add(1, Ordering::Relaxed);
            self.mem = crate::hooks::make_memory_source(format!("pictures {n}"));
        }
        if !self.mem.as_ref().is_some_and(|source| source.due()) {
            return;
        }
        let fields = self.memory();
        if let Some(source) = self.mem.as_ref() {
            source.set(fields);
        }
    }

    /// The pictures given up before this frame, for it to give back to GPUI.
    pub(crate) fn take_retired(&mut self) -> Vec<Arc<RenderImage>> {
        std::mem::take(&mut self.retired)
    }

    /// Immediately returns all undrawn (`idle > 0`) and previously retired atlas textures while
    /// keeping everything drawn in the most recent frame intact so the foreground view stays crisp.
    pub(crate) fn trim_idle_now(&mut self, window: &mut gpui::Window) {
        let retired = &mut self.retired;
        self.by_mask.retain(|_, entry| {
            if entry.idle == 0 {
                return true;
            }
            if let Some(baked) = entry.baked.take() {
                retired.push(baked.image);
            }
            false
        });
        self.by_vector.retain(|_, picture| {
            if picture.idle == 0 {
                return true;
            }
            picture.give_up(retired);
            false
        });
        self.by_page.retain(|_, entry| {
            if entry.picture.idle == 0 {
                return true;
            }
            entry.picture.give_up(retired);
            false
        });
        for image in self.retired.drain(..) {
            let _ = window.drop_image(image);
        }
        self.retired.shrink_to_fit();
        crate::screenshot::clear_vector_cache();
    }

    /// Drops every cached GPU/CPU picture immediately and returns them to GPUI's sprite atlas.
    pub(crate) fn clear_all(&mut self, window: &mut gpui::Window) {
        self.clear_videos();
        self.table = Arc::new(ImageTable::default());
        self.release_cache(window);
        crate::screenshot::clear_vector_cache();
    }

    /// 暂停呈现只回收可再生资源。原始图片表和视频源仍供后台截图和恢复首帧使用。
    /// 返回是否有纹理可能仍被上一帧引用。
    pub(crate) fn set_visibility(&mut self, visible: bool, window: &mut gpui::Window) -> bool {
        self.suspended = !visible;
        if visible {
            return false;
        }
        for (_, picture) in self.by_video.values_mut() {
            picture.image.give_up(&mut self.retired);
        }
        // 直通视频的当前像素只在 by_video 中，不能跟普通视频的缓存一起丢弃。
        if !self.direct_videos {
            self.by_video.clear();
        }
        self.release_cache(window)
    }

    fn release_cache(&mut self, window: &mut gpui::Window) -> bool {
        for (_, mut picture) in self.by_gradient.drain() {
            picture.give_up(&mut self.retired);
        }
        for (_, mut entry) in self.by_page.drain() {
            entry.picture.give_up(&mut self.retired);
        }
        for (_, mut picture) in self.by_vector.drain() {
            picture.give_up(&mut self.retired);
        }
        for (_, entry) in self.by_mask.drain() {
            if let Some(baked) = entry.baked {
                self.retired.push(baked.image);
            }
        }
        self.by_gradient.shrink_to_fit();
        self.by_page.shrink_to_fit();
        self.by_vector.shrink_to_fit();
        self.by_video.shrink_to_fit();
        self.by_mask.shrink_to_fit();
        self.glyphs.clear();
        let had_images = !self.retired.is_empty();
        for image in self.retired.drain(..) {
            let _ = window.drop_image(image);
        }
        self.retired.shrink_to_fit();
        had_images
    }
}

fn pixmap_to_baked(baked: crate::masked::Baked) -> Option<Baked> {
    let (width, height) = (baked.pixmap.width(), baked.pixmap.height());
    let mut bytes = baked.pixmap.take();
    // Premultiplied RGBA to the straight-alpha BGRA of GPUI's sprites.
    verve_dom::canvas::unpremultiply(&mut bytes);
    for pixel in bytes.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    let image = image::RgbaImage::from_raw(width, height, bytes)?;
    Some(Baked {
        image: Arc::new(RenderImage::new(vec![image::Frame::new(image)])),
        x: baked.x,
        y: baked.y,
    })
}

/// Computes the integer device-pixel shift `(sx, sy)` and exact logical anchor shift `(dx, dy)`
/// so coordinates normalize relative to the effect origin and remain cache-invariant across both
/// integer and fractional smooth scrolling.
fn anchor_shift(anchor: [f32; 2], scale: f32) -> ([i32; 2], [f32; 2]) {
    let sx = (anchor[0] * scale).round() as i32;
    let sy = (anchor[1] * scale).round() as i32;
    ([sx, sy], anchor)
}

fn expand_rect(rect: Rect, margin: f32) -> Rect {
    Rect::new(
        rect.x - margin,
        rect.y - margin,
        rect.width + 2. * margin,
        rect.height + 2. * margin,
    )
}

impl Picture {
    /// Whether the picture is kept: a frame drew it, or fewer than `grace` frames have not.
    fn keep(&mut self, retired: &mut Vec<Arc<RenderImage>>, grace: u32) -> bool {
        if std::mem::take(&mut self.drawn) {
            self.idle = 0;
            return true;
        }
        self.idle += 1;
        let keep = self.idle <= grace;
        if !keep {
            self.give_up(retired);
        }
        keep
    }

    fn give_up(&mut self, retired: &mut Vec<Arc<RenderImage>>) {
        retired.push(Arc::clone(&self.plain));
        retired.extend(self.faded.take().map(|(_, faded)| faded));
    }
}

/// The picture ready to draw at `opacity`: the plain one, or the copy for that opacity.
fn shown(
    picture: &mut Picture,
    opacity: f32,
    retired: &mut Vec<Arc<RenderImage>>,
) -> Option<Arc<RenderImage>> {
    picture.drawn = true;
    if opacity >= 1. {
        return Some(Arc::clone(&picture.plain));
    }
    let bits = opacity.to_bits();
    if let Some((seen, faded)) = &picture.faded
        && *seen == bits
    {
        return Some(Arc::clone(faded));
    }
    let faded = Arc::new(fade(&picture.plain, opacity)?);
    let old = picture.faded.replace((bits, Arc::clone(&faded)));
    retired.extend(old.map(|(_, old)| old));
    Some(faded)
}

/// The bytes of pixels of `image`, all its frames.
fn weight(picture: &Picture) -> usize {
    let faded = picture
        .faded
        .as_ref()
        .map_or(0, |(_, faded)| bytes_of(faded));
    bytes_of(&picture.plain) + faded
}

fn bytes_of(image: &RenderImage) -> usize {
    (0..image.frame_count())
        .map(|at| {
            let size = image.size(at);
            size.width.0.max(0) as usize * size.height.0.max(0) as usize * 4
        })
        .sum()
}

/// Uploads only the single displayed frame of a decoded page image into a GPUI picture so
/// multi-frame animations do not keep every frame resident in CPU RAM and the GPU sprite atlas.
fn page_picture(frames: &ImageFrames, frame_idx: usize) -> Option<RenderImage> {
    let (bytes, _) = frames.frames.get(frame_idx)?;
    let image = image::RgbaImage::from_raw(frames.width, frames.height, bytes.to_vec())?;
    Some(RenderImage::new(vec![image::Frame::new(image)]))
}

/// Converts a single decoded straight-alpha BGRA video frame into a GPUI sprite image.
///
/// Moves the pixel `Vec<u8>` directly into `image::RgbaImage` without copying when both the
/// `VideoFrame` and its pixel buffer are uniquely owned; falls back to cloning when shared with
/// the media backend or an offscreen effect snapshot.
fn video_picture(frame: Arc<VideoFrame>) -> Option<RenderImage> {
    let (width, height) = (frame.width, frame.height);
    let bytes = frame.into_bgra()?;
    let image = image::RgbaImage::from_raw(width, height, bytes)?;
    Some(RenderImage::new(vec![image::Frame::new(image)]))
}

/// `spec` drawn at `scale`, as straight-alpha BGRA.
fn draw(spec: &RasterSpec, scale: f32) -> Option<RenderImage> {
    let drawn = raster::rasterize(spec, scale);
    let mut bytes = drawn.rgba;
    // The raster is premultiplied, as CSS mixes colors; the sprite pipeline wants straight alpha.
    verve_dom::canvas::unpremultiply(&mut bytes);
    for pixel in bytes.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    let image = image::RgbaImage::from_raw(drawn.width, drawn.height, bytes)?;
    Some(RenderImage::new(vec![image::Frame::new(image)]))
}

/// A copy of `plain` that shows through at `opacity`: only the alpha channel changes.
fn fade(plain: &RenderImage, opacity: f32) -> Option<RenderImage> {
    let lut: [u8; 256] = std::array::from_fn(|alpha| (alpha as f32 * opacity).round() as u8);
    let count = plain.frame_count();
    let mut faded = Vec::with_capacity(count);
    for at in 0..count {
        let size = plain.size(at);
        let mut bytes = plain.as_bytes(at)?.to_vec();
        for pixel in bytes.as_chunks_mut::<4>().0 {
            pixel[3] = lut[usize::from(pixel[3])];
        }
        let image = image::RgbaImage::from_raw(
            u32::try_from(size.width.0).ok()?,
            u32::try_from(size.height.0).ok()?,
            bytes,
        )?;
        faded.push(image::Frame::from_parts(
            image,
            0,
            0,
            image::Delay::from_numer_denom_ms(100, 1),
        ));
    }
    Some(RenderImage::new(faded))
}

#[cfg(test)]
mod tests;
