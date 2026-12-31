//! 传输可见内容，不把网页对象、绘制命令或平台字体句柄带进宿主。
//! 增量只能按顺序解码。合帧发生在编码前或解码后，不能丢弃中间报文。

mod damage;
mod interaction;
mod projection;
mod repaint;
#[cfg(test)]
mod tests;
mod tiles;
mod trace;
mod visible;

use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};

use serde::{Deserialize, Serialize};
use verve_dom::{DropEffect, HostSnapshot, NodeId, Rect, Snapshot, Update};
use verve_layout::{DisplayList, ImageTable, PaintItem, PaintItems};
use verve_page::{PageView, VideoFrameTable};
use verve_webview::plan::{Command, paint_plan_within};
use verve_webview::screenshot::{GlyphRaster, LayerRaster};

use super::zoom::{Zoom, grown};
pub(crate) use interaction::ProjectedOverlay;
use interaction::{ExtractedSlots, Hit, Hits, Overlays, RemoteFrames, Scrollers, Select, finite};
use tiles::{Fingerprints, Grid, MAX_TILES, Patch, Tiles};
pub(crate) use tiles::{MAX_VIEWPORT, SLOT_STRIDE as FRAME_SLOT_STRIDE};

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

// 内核的绘制清单编号由小到大。宿主为投影从另一端分配，避免不同子进程
// 或新导航重用相同的局部 revision，导致 UI 跳过新文档的首次绘制。
static NEXT_REVISION: AtomicU64 = AtomicU64::new(u64::MAX);

pub fn is_projected_frame(list: &DisplayList) -> bool {
    list.revision > i64::MAX as u64
}

#[derive(Serialize, Deserialize)]
pub struct Frame {
    applied: u64,
    wants_frame: bool,
    #[serde(deserialize_with = "verve_dom::bounded_vec::<_, _, 65_536>")]
    gliding: Vec<NodeId>,
    ime_rect: Option<Rect>,
    drop_effect: Option<DropEffect>,
    open_select: Option<NodeId>,
    snapshot: Option<projection::Projection>,
    scale: f32,
    /// 这一帧的页面缩放。没有缩放时，页面坐标就是窗口坐标。
    zoom: Option<Zoom>,
    full: bool,
    #[serde(deserialize_with = "verve_dom::bounded_vec::<_, _, MAX_TILES>")]
    tiles: Vec<Patch>,
    hits: Option<Arc<Hits>>,
    select: Option<Select>,
    scrollers: Option<Arc<Scrollers>>,
    overlays: Option<Arc<Overlays>>,
    remote_frames: Option<Arc<RemoteFrames>>,
}

/// 画面、命中和可见文档投影都不变时，仍须逐次归还输入序号和帧请求。
/// None 表示没有文档更新，Some 则沿用接收端已验证的投影并推进版本。
#[derive(Serialize, Deserialize)]
pub enum FramePacket {
    Update(Box<Frame>),
    Repeat {
        applied: u64,
        wants_frame: bool,
        revision: Option<u64>,
        scale: f32,
    },
}

impl Frame {
    fn validate_metadata(&self) -> io::Result<()> {
        if self.ime_rect.is_some_and(|rect| !finite(rect))
            || self.gliding.len() > 65_536
            || (self.full && self.hits.is_none())
        {
            return Err(invalid("invalid renderer metadata"));
        }
        if let Some(hits) = &self.hits {
            Hit::validate(&hits.0)?;
        }
        if let Some(scrollers) = &self.scrollers {
            scrollers.validate()?;
        }
        if let Some(overlays) = &self.overlays {
            overlays.validate()?;
        }
        if let Some(remote_frames) = &self.remote_frames {
            remote_frames.validate()?;
        }
        Ok(())
    }

    fn can_repeat(&self) -> bool {
        !self.full
            && self.tiles.is_empty()
            && self.hits.is_none()
            && self.select.is_none()
            && self.scrollers.is_none()
            && self.overlays.is_none()
            && self.remote_frames.is_none()
            && self.open_select.is_none()
            && self.ime_rect.is_none()
            && self.drop_effect.is_none()
            && self.gliding.is_empty()
            && !matches!(self.snapshot, Some(projection::Projection::Full(_)))
    }

    pub fn into_packet(self) -> FramePacket {
        if !self.can_repeat() {
            return FramePacket::Update(Box::new(self));
        }
        let revision = match self.snapshot {
            Some(projection::Projection::Reuse(revision)) => Some(revision),
            None => None,
            Some(projection::Projection::Full(_)) => unreachable!(),
        };
        FramePacket::Repeat {
            applied: self.applied,
            wants_frame: self.wants_frame,
            revision,
            scale: self.scale,
        }
    }

    pub(super) fn measure_rows(&mut self, enable: bool) {
        for tile in &mut self.tiles {
            tile.measure_rows(enable);
        }
    }

    /// 将能容纳的图块像素直接打包到共享内存切片，避免像素载荷经管道二次拷贝。
    /// 共享内存空间不足时，剩余图块自动保留在管道内联传输，不中断绘制。
    pub fn externalize_to_shm(&mut self, shm: &mut verve_page::shm::ShmChild) -> usize {
        let slice = shm.as_mut_slice();
        let mut cursor = 0usize;
        for tile in &mut self.tiles {
            tile.externalize(slice, &mut cursor);
        }
        cursor
    }

    /// 宿主在校验与展开前先把共享内存中的图块完整复制到宿主私有缓冲区，
    /// 消除渲染子进程并发改写共享内存引发的 TOCTOU 竞态。
    pub(crate) fn materialize_from_shm(
        &mut self,
        shm: Option<&verve_page::shm::ShmHost>,
    ) -> io::Result<()> {
        for tile in &mut self.tiles {
            tile.materialize(shm)?;
        }
        Ok(())
    }
}

#[derive(Default)]
pub struct Encoder {
    scale: Option<f32>,
    zoom: Option<Zoom>,
    viewport: Option<(f32, f32)>,
    grid: Option<Grid>,
    revision: Option<u64>,
    images: Weak<ImageTable>,
    videos: Weak<VideoFrameTable>,
    dark: bool,
    transparent: bool,
    stamps: Fingerprints,
    damage: damage::Damage,
    scene: Option<visible::Scene>,
    underlay: Option<repaint::Underlay>,
    snapshot: Option<Snapshot>,
    projection: projection::Sender,
    hits: Arc<Hits>,
    scrollers: Arc<Scrollers>,
    overlays: Arc<Overlays>,
    remote_frames: Arc<RemoteFrames>,
    direct_nodes: HashSet<NodeId>,
    remote_frame_nodes: HashSet<NodeId>,
    underlay_holes: HashSet<NodeId>,
    surface_fallbacks: Vec<NodeId>,
    direct_dirty: bool,
}

#[derive(Default)]
struct Drawn {
    tiles: Vec<Patch>,
    hits: Option<Arc<Hits>>,
    scrollers: Option<Arc<Scrollers>>,
    overlays: Option<Arc<Overlays>>,
    remote_frames: Option<Arc<RemoteFrames>>,
}

struct DrawInput<'a> {
    list: &'a DisplayList,
    view: &'a PageView,
    grid: Grid,
    glyphs: Option<&'a dyn GlyphRaster>,
    background: [f32; 4],
    transparent: bool,
    force: bool,
    new_images: bool,
    refresh: bool,
}

struct FrameDamage {
    unchanged: bool,
    local: Option<repaint::Change>,
    region: Option<damage::Region>,
}

impl DrawInput<'_> {
    fn damage(
        &self,
        encoder: &Encoder,
        commands: &[Command],
        mut trace: Option<&mut trace::Trace>,
    ) -> FrameDamage {
        let Self {
            list,
            view,
            grid,
            glyphs,
            force,
            new_images,
            refresh,
            ..
        } = *self;
        let has_holes = !encoder.underlay_holes.is_empty();
        if let Some(t) = &mut trace {
            t.force = force;
            t.lap();
        }
        // 不复用投影和交互状态。只有全部可见绘制输入和所引用资源相同，
        // 才免去复杂效果的整帧光栅化、像素比较和分块。
        let unchanged = !force
            && encoder.scene.as_ref().is_some_and(|scene| {
                scene.matches(
                    grid.scale,
                    commands,
                    list,
                    new_images.then_some(view.images.as_ref()),
                )
            });
        // 允许动图切帧和 SVG 换键，资源表换代、视频、网格变化照常处理。
        let local = encoder
            .scene
            .as_ref()
            .filter(|_| !unchanged && !force && !has_holes)
            .and_then(|s| {
                // 同一清单在解码完成后再提交，只有图片表换代。按旧清单
                // 的所有引用求损伤，不沿用解码前的底图。
                if new_images && !refresh {
                    return s.image_damage(list, &view.images, grid);
                }
                let supported = if new_images {
                    s.same_resources(list, Some(&view.images))
                } else {
                    s.supports_patch(commands, list)
                };
                if !supported {
                    return None;
                }
                repaint::damage(&s.commands, commands, grid)
            });
        let region = if unchanged {
            None
        } else if let Some(change) = local {
            Some(change.region)
        } else if new_images && !force && list.vectors.is_empty() {
            encoder.damage.image_update(commands, grid, &view.images)
        } else {
            encoder
                .damage
                .update(commands, grid, force || new_images, glyphs)
        };
        if let Some(t) = &mut trace {
            t.damage_us = t.lap();
            t.size = region.map_or((0, 0), |r| r.size);
            t.svg_replaced = local.is_some()
                && encoder
                    .scene
                    .as_ref()
                    .is_some_and(|s| !s.same_resources(list, None));
        }

        FrameDamage {
            unchanged,
            local,
            region,
        }
    }

    fn pixels(
        &self,
        underlay: &mut Option<repaint::Underlay>,
        holes: &HashSet<NodeId>,
        commands: &[Command],
        region: damage::Region,
        local: Option<repaint::Change>,
        mut trace: Option<&mut trace::Trace>,
    ) -> io::Result<Vec<u8>> {
        let Self {
            list,
            view,
            grid,
            glyphs,
            background,
            ..
        } = *self;
        let mut pixels = match glyphs {
            Some(glyphs) => {
                let raster = LayerRaster {
                    list,
                    images: &view.images,
                    videos: &view.videos,
                    glyphs,
                    scale: grid.scale,
                };
                if let Some(change) = local {
                    change
                        .render(&raster, commands, grid, background, underlay)
                        .map(|(pixels, hit)| {
                            if let Some(t) = &mut trace {
                                t.underlay_hit = hit;
                            }
                            pixels
                        })
                } else {
                    raster
                        .render_patch_with_holes(
                            commands,
                            region.origin,
                            region.size,
                            background,
                            holes,
                        )
                        .map(|image| image.take())
                }
            }
            None => verve_webview::screenshot::render_with_videos(
                list,
                &view.images,
                &view.videos,
                region.size,
                Some(background),
                &|_| None,
            )
            .map(|image| image.take()),
        }
        .ok_or_else(|| invalid("cannot rasterize renderer viewport"))?;
        if self.transparent || !holes.is_empty() {
            // 光栅输出预乘 RGBA，纯色和位图图块均使用非预乘通道。
            verve_dom::canvas::unpremultiply(&mut pixels);
        }
        if let Some(t) = &mut trace {
            t.raster_us = t.lap();
        }
        Ok(pixels)
    }
}

impl Encoder {
    /// 让嵌入宿主在合成时提供窗口底色。透明模式在编码器的整个生命周期内固定。
    pub fn transparent() -> Self {
        Self {
            transparent: true,
            ..Self::default()
        }
    }

    pub(super) fn use_rgba_tiles(&mut self) {
        self.stamps.rgba = true;
    }

    pub fn set_scale(&mut self, scale: f32) {
        self.scale = Some(scale);
    }

    /// 同时更新绘制倍率。之后的帧按窗口坐标交给宿主。
    pub fn set_zoom(&mut self, zoom: Zoom) {
        self.scale = Some(zoom.scale());
        self.zoom = (zoom.factor != 1.).then_some(zoom);
    }

    /// 同步当前走跨进程直通通道（无需图块回读）的视频与 GPU 画布节点集合。
    pub fn set_direct_nodes(&mut self, nodes: HashSet<NodeId>) {
        if nodes != self.direct_nodes {
            self.direct_nodes = nodes;
            self.direct_dirty = true;
        }
    }

    pub(super) fn take_surface_fallbacks(&mut self) -> Vec<NodeId> {
        std::mem::take(&mut self.surface_fallbacks)
    }

    /// 同步当前已委派给跨进程 OOPIF 的 `<iframe>` 宿主节点集合。
    pub fn set_remote_frames(&mut self, nodes: HashSet<NodeId>) {
        if nodes != self.remote_frame_nodes {
            self.remote_frame_nodes = nodes;
            self.direct_dirty = true;
        }
    }

    pub(super) fn reset(&mut self) {
        let rgba = self.stamps.rgba;
        let direct_nodes = std::mem::take(&mut self.direct_nodes);
        let remote_frame_nodes = std::mem::take(&mut self.remote_frame_nodes);
        *self = Self {
            scale: self.scale,
            zoom: self.zoom,
            transparent: self.transparent,
            direct_nodes,
            remote_frame_nodes,
            ..Self::default()
        };
        self.stamps.rgba = rgba;
    }

    /// 在绘制线程上归还可重建缓存。仍允许宿主用最后一帧截图，后续增量也沿用
    /// 原来的图块指纹、投影和命中区域。只在双方都放弃基线时另调用 reset。
    pub fn trim_paint_caches(&mut self, glyphs: Option<&dyn GlyphRaster>) {
        self.damage = damage::Damage::default();
        // 宿主仍沿用图块基线时，保留有界的可见命令做逐项比较。非单位
        // 缩放无法使用局部合成路径，隐藏时也一并归还。
        if self.grid.is_none_or(|g| g.scale != 1.)
            || self.scene.as_ref().is_some_and(|s| !s.small_baseline())
        {
            self.scene = None;
        }
        self.underlay = None;
        if let Some(glyphs) = glyphs {
            glyphs.release_cached_glyphs();
        }
        // SVG 栅格缓存归绘制线程所有，页面线程冻结无法清除它。
        verve_webview::screenshot::clear_vector_cache();
        verve_page::allocator::purge_thread();
    }

    pub fn encode(
        &mut self,
        mut view: PageView,
        glyphs: Option<&dyn GlyphRaster>,
        dark: bool,
    ) -> io::Result<Frame> {
        let mut trace = trace::Trace::start();
        let list = view
            .display_list
            .as_deref()
            .ok_or_else(|| invalid("missing renderer display list"))?;
        let updated = view.update.is_some();
        if let Some(update) = view.update.take() {
            self.viewport = Some(update.snapshot.viewport);
            self.scale.get_or_insert(update.snapshot.device_pixel_ratio);
            self.snapshot = Some(update.snapshot.without_media_payloads());
        }
        let viewport = self
            .viewport
            .ok_or_else(|| invalid("missing initial renderer viewport"))?;
        let scale = self
            .scale
            .ok_or_else(|| invalid("missing initial renderer scale"))?;
        let grid = Grid::new(viewport, scale)?;
        let full = self.grid != Some(grid);
        let Drawn {
            tiles,
            hits,
            scrollers,
            overlays,
            remote_frames,
        } = self.draw(list, &view, grid, glyphs, dark, full, trace.as_mut())?;
        if let Some(t) = &mut trace {
            t.lap();
        }
        let select = self
            .snapshot
            .as_ref()
            .filter(|_| updated || hits.is_some())
            .and_then(|snapshot| Select::capture(list, snapshot));
        let snapshot = self
            .snapshot
            .as_ref()
            .filter(|_| updated || hits.is_some())
            .map(|snapshot| {
                self.projection.project(
                    snapshot,
                    self.hits
                        .0
                        .iter()
                        .map(|hit| hit.node)
                        .chain(view.open_select),
                )
            });
        if let Some(mut t) = trace {
            t.projection_us = t.lap();
            t.report(list, grid, full, tiles.len(), hits.is_some());
        }
        Ok(Frame {
            applied: view.applied,
            wants_frame: view.wants_frame,
            gliding: view.gliding,
            ime_rect: view.ime_rect,
            drop_effect: view.drop_effect,
            open_select: view.open_select,
            snapshot,
            scale,
            zoom: self.zoom.map(|zoom| Zoom {
                window: zoom.window_of(viewport),
                ..zoom
            }),
            full,
            tiles,
            hits,
            select,
            scrollers,
            overlays,
            remote_frames,
        })
    }

    fn project(
        &mut self,
        list: &DisplayList,
        grid: Grid,
        full: bool,
        refresh: bool,
        drawn: &mut Drawn,
        mut trace: Option<&mut trace::Trace>,
    ) -> Vec<Command> {
        let window = grid.window();
        let mut plan = paint_plan_within(list, &|_| None, window, refresh);
        visible::prune(&mut plan.commands, grid);
        let prev_overlays = (!full).then_some(self.overlays.as_ref());
        let prev_frames = (!full).then_some(self.remote_frames.as_ref());
        let ExtractedSlots {
            overlays: next_overlays,
            remote_frames: next_frames,
            underlay_holes: holes,
        } = Overlays::extract(
            &mut plan.commands,
            &self.direct_nodes,
            &self.remote_frame_nodes,
            window,
            prev_overlays,
            prev_frames,
        );
        if !self.direct_nodes.is_empty() {
            // 仍需源像素的可见命令（如滤镜）不能只保留 GPU 占位符。
            for cmd in &plan.commands {
                if let verve_webview::plan::Shape::Video { node, .. } = cmd.shape
                    && self.direct_nodes.contains(&node)
                    && !holes.contains(&node)
                {
                    self.surface_fallbacks.push(node);
                }
            }
        }
        if let Some(next) = next_overlays {
            self.overlays = Arc::new(next);
            drawn.overlays = Some(self.overlays.clone());
        }
        if let Some(next) = next_frames {
            self.remote_frames = Arc::new(next);
            drawn.remote_frames = Some(self.remote_frames.clone());
        }
        self.underlay_holes = holes;
        if let Some(t) = &mut trace {
            t.project_us = t.lap();
            t.commands = plan.commands.len();
            t.capacity = plan.commands.capacity();
        }
        if refresh {
            let previous = (!full).then_some(self.hits.0.as_slice());
            if let Some(next) = Hit::capture(
                &plan.hitboxes,
                &plan.texts,
                self.snapshot.as_ref(),
                window,
                previous,
            ) {
                self.hits = Arc::new(Hits(next));
                drawn.hits = Some(self.hits.clone());
            }
            let prev_scrollers = (!full).then_some(self.scrollers.as_ref());
            if let Some(next) = Scrollers::capture(list, window, prev_scrollers) {
                self.scrollers = Arc::new(next);
                drawn.scrollers = Some(self.scrollers.clone());
            }
            if let Some(t) = &mut trace {
                t.hits_us = t.lap();
            }
        }
        plan.commands
    }

    fn has_cached_commands(&self) -> bool {
        self.damage.commands().is_some() || self.scene.is_some()
    }

    #[allow(clippy::too_many_arguments)]
    fn draw(
        &mut self,
        list: &DisplayList,
        view: &PageView,
        grid: Grid,
        glyphs: Option<&dyn GlyphRaster>,
        dark: bool,
        full: bool,
        mut trace: Option<&mut trace::Trace>,
    ) -> io::Result<Drawn> {
        let new_list = self.revision != Some(list.revision);
        let new_images = self.images.as_ptr() != Arc::as_ptr(&view.images);
        if let Some(t) = &mut trace {
            t.cached = self.has_cached_commands();
            t.commands = self.damage.commands().map_or_else(
                || self.scene.as_ref().map_or(0, |s| s.commands.len()),
                |c| c.len(),
            );
            t.refresh = full || new_list;
            t.new_images = new_images;
            t.lap();
        }
        let mut drawn = Drawn::default();
        let direct_dirty = std::mem::take(&mut self.direct_dirty);
        // 输入确认和调度标志经常单独变化。弱引用既可识别资源换代，也不会
        // 在后台页面释放图片与视频时继续占用它们的像素。
        if full
            || new_list
            || direct_dirty
            || self.dark != dark
            || new_images
            || self.videos.as_ptr() != Arc::as_ptr(&view.videos)
        {
            // 滚动由清单版本标记，视口与缩放由网格标记。图片异步解码或画布换帧
            // 不改变命令和命中区域，直接借用损伤比较已有的基线，不再保留第二份清单。
            let refresh = full || new_list || direct_dirty;
            let projected = (refresh || !self.has_cached_commands())
                .then(|| self.project(list, grid, full, refresh, &mut drawn, trace.as_deref_mut()));
            let background = if self.transparent {
                [0.; 4]
            } else {
                verve_layout::canvas_color(self.snapshot.as_ref(), dark)
            };
            let force = full || direct_dirty || self.dark != dark || glyphs.is_none();
            let input = DrawInput {
                list,
                view,
                grid,
                glyphs,
                background,
                transparent: self.transparent,
                force,
                new_images,
                refresh,
            };
            let unchanged =
                self.rasterize(&input, projected.as_deref(), full, &mut drawn, trace)?;
            // 仅图片换代时复用复杂帧的命令，重画后仍须刷新弱引用和 SVG 版本。
            if !unchanged
                && let Some(commands) = projected.or_else(|| self.scene.take().map(|s| s.commands))
            {
                self.scene = self
                    .damage
                    .remember(commands)
                    .and_then(|other| visible::Scene::capture(other, list, &view.images));
            }
            if full || new_images || new_list {
                self.damage
                    .track_images(list.vectors.is_empty().then_some(view.images.as_ref()));
            }
            self.grid = Some(grid);
            self.revision = Some(list.revision);
            self.images = Arc::downgrade(&view.images);
            self.videos = Arc::downgrade(&view.videos);
            self.dark = dark;
        }
        Ok(drawn)
    }

    fn rasterize(
        &mut self,
        input: &DrawInput<'_>,
        projected: Option<&[Command]>,
        full: bool,
        drawn: &mut Drawn,
        mut trace: Option<&mut trace::Trace>,
    ) -> io::Result<bool> {
        let grid = input.grid;
        let cached = self
            .damage
            .commands()
            .or_else(|| self.scene.as_ref().map(|scene| scene.commands.as_slice()));
        let commands = projected
            .or(cached)
            .expect("fresh or cached renderer commands");
        let FrameDamage {
            unchanged,
            local,
            region,
        } = input.damage(self, commands, trace.as_deref_mut());
        if !unchanged && local.is_none() {
            self.underlay = None;
        }
        if let Some(region) = region {
            let pixels = input.pixels(
                &mut self.underlay,
                &self.underlay_holes,
                commands,
                region,
                local,
                trace.as_deref_mut(),
            )?;
            drawn.tiles = self.stamps.take_region(grid, pixels, full, region);
            if let Some(t) = trace {
                t.tile_us = t.lap();
                if !input.force
                    && drawn.tiles.is_empty()
                    && region == damage::Region::full(grid)
                    && let Some(previous) = &self.scene
                {
                    trace::empty_redraw(&previous.commands, commands, input.list.revision);
                }
            }
        }
        Ok(unchanged)
    }
}

#[derive(Default)]
pub struct Decoder {
    viewport: Option<(f32, f32)>,
    zoom: Option<Zoom>,
    tiles: Tiles,
    projection: projection::Receiver,
    list: Option<Arc<DisplayList>>,
    visuals: Arc<[PaintItem]>,
    hits: Arc<[PaintItem]>,
    select: Option<PaintItem>,
    raw_scrollers: Arc<Scrollers>,
    raw_overlays: Arc<Overlays>,
    raw_remote_frames: Arc<RemoteFrames>,
    scaled_remote_frames: Arc<[ProjectedOverlay]>,
    scrollers_items: Arc<[PaintItem]>,
    scrolls: HashMap<NodeId, [f32; 2]>,
    sticky_scrolls: Arc<Vec<NodeId>>,
    predict_root: Option<NodeId>,
    videos: Arc<VideoFrameTable>,
}

impl Decoder {
    pub fn receive(&mut self, packet: FramePacket) -> io::Result<PageView> {
        self.receive_with_shm(packet, None)
    }

    pub fn receive_with_shm(
        &mut self,
        packet: FramePacket,
        shm: Option<&verve_page::shm::ShmHost>,
    ) -> io::Result<PageView> {
        // 复用常规校验与提交路径。不能因没有像素就跳过缩放、菜单关闭或输入确认。
        let mut frame = match packet {
            FramePacket::Update(frame) => *frame,
            FramePacket::Repeat {
                applied,
                wants_frame,
                revision,
                scale,
            } => Frame {
                applied,
                wants_frame,
                gliding: Vec::new(),
                ime_rect: None,
                drop_effect: None,
                open_select: None,
                snapshot: revision.map(projection::Projection::Reuse),
                scale,
                zoom: self.zoom,
                full: false,
                tiles: Vec::new(),
                hits: None,
                select: None,
                scrollers: None,
                overlays: None,
                remote_frames: None,
            },
        };
        frame.materialize_from_shm(shm)?;
        self.decode(frame)
    }

    /// Electron 的隐藏通知只停止帧请求。宿主保留上一份清单时，图块表也必须
    /// 保持配对；复用解码器已有的引用，不复制像素，也不改变增量解码基线。
    pub fn hidden_view(&self, applied: u64) -> PageView {
        PageView {
            applied,
            update: None,
            wants_frame: false,
            gliding: Vec::new(),
            ime_rect: None,
            drop_effect: None,
            display_list: None,
            images: self.tiles.images.clone(),
            videos: self.videos.clone(),
            open_select: None,
        }
    }

    pub(super) fn use_rgba_tiles(&mut self) {
        self.tiles.rgba = true;
    }

    pub(crate) fn set_slot_base(&mut self, slot_base: u32) {
        self.tiles.slot_base = slot_base;
    }

    pub(crate) fn remote_frames(&self) -> &[ProjectedOverlay] {
        &self.scaled_remote_frames
    }

    pub(super) fn reset(&mut self) {
        let rgba = self.tiles.rgba;
        let slot_base = self.tiles.slot_base;
        *self = Self::default();
        self.tiles.rgba = rgba;
        self.tiles.slot_base = slot_base;
    }

    pub fn decode(&mut self, mut frame: Frame) -> io::Result<PageView> {
        let mut update = frame
            .snapshot
            .take()
            .map(|projection| self.projection.decode(projection))
            .transpose()?
            .map(|snapshot| Update {
                snapshot,
                changes: Default::default(),
            });
        let viewport = update
            .as_ref()
            .map(|u| u.snapshot.viewport)
            .or(self.viewport)
            .ok_or_else(|| invalid("missing initial renderer snapshot"))?;
        let grid = Grid::new(viewport, frame.scale)?;
        if (frame.zoom).is_some_and(|zoom| !zoom.is_valid() || zoom.scale() != frame.scale) {
            return Err(invalid("invalid renderer zoom"));
        }
        // 从这里起都换成窗口坐标，宿主不需要知道页面有没有缩放。
        let factor = frame.zoom.map_or(1., |zoom| zoom.factor);
        if let (Some(zoom), Some(update)) = (frame.zoom, &mut update) {
            update.snapshot = HostSnapshot::resized(&update.snapshot, zoom.window, zoom.density);
        }
        frame.validate_metadata()?;
        let select = (frame.select.map(|select| select.into_item(factor))).transpose()?;
        let select_changed = update.is_some() && select != self.select;
        let zoomed = self.zoom != frame.zoom;
        let scrollers_changed = frame.scrollers.is_some() || zoomed;
        let overlays_changed = frame.overlays.is_some();
        let remote_frames_changed = frame.remote_frames.is_some() || zoomed;
        let next_scrollers = frame.scrollers.as_ref().unwrap_or(&self.raw_scrollers);
        let next_predict_root = next_scrollers
            .predict_root
            .then_some(next_scrollers.root)
            .flatten();
        let predict_changed = next_predict_root != self.predict_root;
        let rebuild = self.tiles.apply(grid, frame.full, frame.tiles)?
            || zoomed
            || predict_changed
            || overlays_changed;
        self.viewport = Some(viewport);
        self.zoom = frame.zoom;
        if let Some(scrollers) = frame.scrollers {
            self.raw_scrollers = scrollers;
        }
        if let Some(overlays) = frame.overlays {
            self.raw_overlays = overlays;
        }
        if let Some(remote_frames) = frame.remote_frames {
            self.raw_remote_frames = remote_frames;
        }
        if remote_frames_changed {
            self.scaled_remote_frames = self.raw_remote_frames.scaled(factor);
        }
        self.predict_root = next_predict_root;
        if rebuild || frame.hits.is_some() || select_changed || scrollers_changed {
            self.rebuild_list(
                frame.hits,
                select,
                select_changed,
                rebuild,
                predict_changed,
                scrollers_changed,
                factor,
                frame.zoom,
            );
        }
        Ok(PageView {
            applied: frame.applied,
            update,
            wants_frame: frame.wants_frame,
            gliding: frame.gliding,
            ime_rect: frame.ime_rect.map(|rect| grown(rect, factor)),
            drop_effect: frame.drop_effect,
            display_list: self.list.clone(),
            images: self.tiles.images.clone(),
            videos: self.videos.clone(),
            open_select: frame.open_select,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn rebuild_list(
        &mut self,
        hits: Option<Arc<Hits>>,
        select: Option<PaintItem>,
        select_changed: bool,
        rebuild: bool,
        predict_changed: bool,
        scrollers_changed: bool,
        factor: f32,
        zoom: Option<Zoom>,
    ) {
        if let Some(hits) = hits {
            self.hits =
                wrap_scroll_segment(hits.0.iter().map(|hit| hit.item(factor)), self.predict_root);
        } else if predict_changed && !self.hits.is_empty() {
            self.hits = rewrap_scroll_segment(&self.hits, self.predict_root);
        }
        // 命中框独立成段。输入区域变化仍更新清单版本，不必重建所有图块和窗口图层。
        if rebuild || select_changed {
            if select_changed {
                self.select = select;
            }
            let mut items = Vec::new();
            if let Some(root) = self.predict_root {
                items.push(PaintItem::PushScroll { node: root });
            }
            // 控件仅作菜单锚点。已绘制的页面图块覆盖它，避免再绘制原生控件。
            items.extend(self.select.iter().cloned());
            self.raw_overlays.append(&mut items, factor, true);
            self.tiles.append(&mut items, zoom);
            self.raw_overlays.append(&mut items, factor, false);
            if self.predict_root.is_some() {
                items.push(PaintItem::PopScroll);
            }
            self.visuals = items.into();
        }
        if scrollers_changed {
            let (items, scrolls, sticky) = self.raw_scrollers.build(factor);
            self.scrollers_items = items.into();
            self.scrolls = scrolls;
            self.sticky_scrolls = Arc::new(sticky);
        }
        let mut segments = vec![self.visuals.clone(), self.hits.clone()];
        if !self.scrollers_items.is_empty() {
            segments.push(self.scrollers_items.clone());
        }
        self.list = Some(Arc::new(DisplayList {
            revision: NEXT_REVISION.fetch_sub(1, Ordering::Relaxed),
            items: PaintItems::from_segments(segments),
            root: self.raw_scrollers.root,
            scrolls: self.scrolls.clone(),
            baked_scrolls: self.scrolls.clone(),
            sticky_scrolls: self.sticky_scrolls.clone(),
            ..Default::default()
        }));
    }
}

fn wrap_scroll_segment(
    items: impl ExactSizeIterator<Item = PaintItem>,
    predict_root: Option<NodeId>,
) -> Arc<[PaintItem]> {
    if items.len() == 0 {
        return Arc::from([]);
    }
    let Some(root) = predict_root else {
        return items.collect();
    };
    let mut out = Vec::with_capacity(items.len() + 2);
    out.push(PaintItem::PushScroll { node: root });
    out.extend(items);
    out.push(PaintItem::PopScroll);
    out.into()
}

fn rewrap_scroll_segment(existing: &[PaintItem], predict_root: Option<NodeId>) -> Arc<[PaintItem]> {
    let inner = match (existing.first(), existing.last()) {
        (Some(PaintItem::PushScroll { .. }), Some(PaintItem::PopScroll)) if existing.len() >= 2 => {
            &existing[1..existing.len() - 1]
        }
        _ => existing,
    };
    wrap_scroll_segment(inner.iter().cloned(), predict_root)
}
