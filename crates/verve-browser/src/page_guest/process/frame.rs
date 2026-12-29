//! 传输可见内容，不把网页对象、绘制命令或平台字体句柄带进宿主。
//! 增量只能按顺序解码。合帧发生在编码前或解码后，不能丢弃中间报文。

mod damage;
mod interaction;
mod projection;
#[cfg(test)]
mod tests;
mod tiles;

use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};

use serde::{Deserialize, Serialize};
use verve_dom::{DropEffect, HostSnapshot, NodeId, Rect, Snapshot, Update};
use verve_layout::{DisplayList, ImageTable, PaintItem, PaintItems};
use verve_page::{PageView, VideoFrameTable};
use verve_webview::plan::paint_plan_within;
use verve_webview::screenshot::{GlyphRaster, LayerRaster};

use interaction::{Hit, Hits, Select, finite};
use tiles::{Fingerprints, Grid, MAX_TILES, Patch, Tiles};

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
    full: bool,
    #[serde(deserialize_with = "verve_dom::bounded_vec::<_, _, MAX_TILES>")]
    tiles: Vec<Patch>,
    hits: Option<Arc<Hits>>,
    select: Option<Select>,
}

impl Frame {
    pub(super) fn measure_rows(&mut self, enable: bool) {
        for tile in &mut self.tiles {
            tile.measure_rows(enable);
        }
    }
}

#[derive(Default)]
pub struct Encoder {
    scale: Option<f32>,
    viewport: Option<(f32, f32)>,
    grid: Option<Grid>,
    revision: Option<u64>,
    images: Weak<ImageTable>,
    videos: Weak<VideoFrameTable>,
    dark: bool,
    transparent: bool,
    stamps: Fingerprints,
    damage: damage::Damage,
    projection: projection::Sender,
    snapshot: Option<Snapshot>,
    hits: Arc<Hits>,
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

    pub(super) fn reset(&mut self) {
        let rgba = self.stamps.rgba;
        *self = Self {
            scale: self.scale,
            transparent: self.transparent,
            ..Self::default()
        };
        self.stamps.rgba = rgba;
    }

    pub fn encode(
        &mut self,
        view: PageView,
        glyphs: Option<&dyn GlyphRaster>,
        dark: bool,
    ) -> io::Result<Frame> {
        let list = view
            .display_list
            .as_deref()
            .ok_or_else(|| invalid("missing renderer display list"))?;
        if let Some(update) = &view.update {
            self.viewport = Some(update.snapshot.viewport);
            self.scale.get_or_insert(update.snapshot.device_pixel_ratio);
            self.snapshot = Some(update.snapshot.clone().without_media_payloads());
        }
        let viewport = self
            .viewport
            .ok_or_else(|| invalid("missing initial renderer viewport"))?;
        let scale = self
            .scale
            .ok_or_else(|| invalid("missing initial renderer scale"))?;
        let grid = Grid::new(viewport, scale)?;
        let full = self.grid != Some(grid);
        let (tiles, hits) = self.draw(list, &view, grid, glyphs, dark, full)?;
        let select = view
            .update
            .as_ref()
            .and_then(|update| Select::capture(list, &update.snapshot));
        let snapshot = view
            .update
            .as_ref()
            .map(|update| &update.snapshot)
            .or_else(|| hits.is_some().then_some(self.snapshot.as_ref()).flatten())
            .map(|snapshot| {
                self.projection.capture(HostSnapshot::capture(
                    snapshot,
                    self.hits
                        .0
                        .iter()
                        .map(|hit| hit.node)
                        .chain(view.open_select),
                ))
            });
        Ok(Frame {
            applied: view.applied,
            wants_frame: view.wants_frame,
            gliding: view.gliding,
            ime_rect: view.ime_rect,
            drop_effect: view.drop_effect,
            open_select: view.open_select,
            snapshot,
            scale,
            full,
            tiles,
            hits,
            select,
        })
    }

    fn draw(
        &mut self,
        list: &DisplayList,
        view: &PageView,
        grid: Grid,
        glyphs: Option<&dyn GlyphRaster>,
        dark: bool,
        full: bool,
    ) -> io::Result<(Vec<Patch>, Option<Arc<Hits>>)> {
        let new_list = self.revision != Some(list.revision);
        let new_images = self.images.as_ptr() != Arc::as_ptr(&view.images);
        let mut tiles = Vec::new();
        let mut hits = None;
        // 输入确认和调度标志经常单独变化。弱引用既可识别资源换代，也不会
        // 在后台页面释放图片与视频时继续占用它们的像素。
        if full
            || new_list
            || self.dark != dark
            || new_images
            || self.videos.as_ptr() != Arc::as_ptr(&view.videos)
        {
            let window = grid.window();
            let plan = paint_plan_within(list, &|_| None, window, full || new_list);
            if full || new_list {
                let next = Hit::capture(plan.hitboxes, plan.texts, self.snapshot.as_ref(), window);
                if full || self.hits.0 != next {
                    self.hits = Arc::new(Hits(next));
                    hits = Some(self.hits.clone());
                }
            }
            let background = if self.transparent {
                [0.; 4]
            } else if dark {
                [0.1, 0.1, 0.1, 1.]
            } else {
                [1.; 4]
            };
            let force = full || self.dark != dark || glyphs.is_none();
            let region = if new_images && !force && list.vectors.is_empty() {
                self.damage.image_update(&plan.commands, grid, &view.images)
            } else {
                self.damage
                    .update(&plan.commands, grid, force || new_images, glyphs)
            };
            if let Some(region) = region {
                let image = match glyphs {
                    Some(glyphs) => LayerRaster {
                        list,
                        images: &view.images,
                        videos: &view.videos,
                        glyphs,
                        scale: grid.scale,
                    }
                    .render_patch(
                        &plan.commands,
                        region.origin,
                        region.size,
                        background,
                    ),
                    None => verve_webview::screenshot::render_with_videos(
                        list,
                        &view.images,
                        &view.videos,
                        region.size,
                        Some(background),
                        &|_| None,
                    ),
                }
                .ok_or_else(|| invalid("cannot rasterize renderer viewport"))?;
                let mut pixels = image.take();
                if self.transparent {
                    // 光栅输出预乘 RGBA，纯色和位图图块均使用非预乘通道。
                    verve_dom::canvas::unpremultiply(&mut pixels);
                }
                tiles = self.stamps.take_region(grid, pixels, full, region);
            }
            self.damage.remember(plan.commands);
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
        Ok((tiles, hits))
    }
}

#[derive(Default)]
pub struct Decoder {
    viewport: Option<(f32, f32)>,
    tiles: Tiles,
    projection: projection::Receiver,
    list: Option<Arc<DisplayList>>,
    visuals: Arc<[PaintItem]>,
    hits: Arc<[PaintItem]>,
    select: Option<PaintItem>,
    videos: Arc<VideoFrameTable>,
}

impl Decoder {
    pub(super) fn use_rgba_tiles(&mut self) {
        self.tiles.rgba = true;
    }

    pub(super) fn reset(&mut self) {
        let rgba = self.tiles.rgba;
        *self = Self::default();
        self.tiles.rgba = rgba;
    }

    pub fn decode(&mut self, frame: Frame) -> io::Result<PageView> {
        let update = frame
            .snapshot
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
        if frame.ime_rect.is_some_and(|rect| !finite(rect))
            || frame.gliding.len() > 65_536
            || (frame.full && frame.hits.is_none())
        {
            return Err(invalid("invalid renderer metadata"));
        }
        if let Some(hits) = &frame.hits {
            Hit::validate(&hits.0)?;
        }
        let select = frame.select.map(Select::into_item).transpose()?;
        let select_changed = update.is_some() && select != self.select;
        let rebuild = self.tiles.apply(grid, frame.full, frame.tiles)?;
        self.viewport = Some(viewport);
        if rebuild || frame.hits.is_some() || select_changed {
            if let Some(hits) = frame.hits {
                self.hits = hits.0.iter().map(Hit::item).collect();
            }
            // 命中框独立成段。输入区域变化仍更新清单版本，不必重建所有图块和窗口图层。
            if rebuild || select_changed {
                if select_changed {
                    self.select = select;
                }
                let mut items = Vec::new();
                // 控件仅作菜单锚点。已绘制的页面图块覆盖它，避免再绘制原生控件。
                items.extend(self.select.iter().cloned());
                self.tiles.append(&mut items);
                self.visuals = items.into();
            }
            self.list = Some(Arc::new(DisplayList {
                revision: NEXT_REVISION.fetch_sub(1, Ordering::Relaxed),
                items: PaintItems::from_segments(vec![self.visuals.clone(), self.hits.clone()]),
                ..Default::default()
            }));
        }
        Ok(PageView {
            applied: frame.applied,
            update,
            wants_frame: frame.wants_frame,
            gliding: frame.gliding,
            ime_rect: frame.ime_rect,
            drop_effect: frame.drop_effect,
            display_list: self.list.clone(),
            images: self.tiles.images.clone(),
            videos: self.videos.clone(),
            open_select: frame.open_select,
        })
    }
}
