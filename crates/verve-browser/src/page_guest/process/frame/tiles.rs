//! 每个槽位只对应视口内一个设备像素块，位置、跨度都由视口推导。

use std::hash::{BuildHasher, Hasher, RandomState};
use std::io;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use verve_dom::Rect;
use verve_layout::{BoxItem, ImageTable, ObjectFit, PaintItem, canvas_key};
use verve_page::shm::ShmHost;
use verve_webview::WindowTile;
use verve_webview::screenshot::raster_target;

#[cfg(test)]
mod bands_tests;
mod blocks;
mod partial;

use self::partial::PatchArea;
use super::{Zoom, damage::Region, invalid};
use crate::shell::frame::{MAX_PIXELS, MAX_SIDE};

pub(super) const SIDE: u32 = 256;
/// 页面视口单边的上限，单位为页面像素。
pub(crate) const MAX_VIEWPORT: f32 = 16_384.;
pub(super) const MAX_TILES: usize = (MAX_SIDE.div_ceil(SIDE) * MAX_SIDE.div_ceil(SIDE)) as usize;
const BAND_HEIGHT: u32 = 64;
const BANDS: usize = (SIDE / BAND_HEIGHT) as usize;
/// Disjoint `canvas_key` slot stride per frame (`4 * MAX_TILES`) so host-side OOPIF compositing
/// merges parent and subframe `ImageTable`s with zero key collisions.
pub(crate) const SLOT_STRIDE: u32 = (BANDS * MAX_TILES) as u32;

// 每一行条带占用独立的图像键区间，首条沿用原键。不可用同一画布的不同代次。
fn band_slot(slot: usize, row: usize) -> u32 {
    (slot + row * MAX_TILES) as u32
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Grid {
    pub width: u32,
    pub height: u32,
    pub scale: f32,
    unit_scale: bool,
}

impl Grid {
    pub fn new((w, h): (f32, f32), scale: f32) -> io::Result<Self> {
        if ![w, h, scale].into_iter().all(|v| v.is_finite() && v > 0.)
            || w.max(h) > MAX_VIEWPORT
            || scale > 32.
        {
            return Err(invalid("invalid renderer viewport"));
        }
        let requested = scale;
        let (width, height, scale) = raster_target((w, h, scale), MAX_SIDE, MAX_PIXELS)
            .ok_or_else(|| invalid("renderer viewport exceeds pixel budget"))?;
        let grid = Self {
            width,
            height,
            scale,
            unit_scale: requested == 1. && scale == 1.,
        };
        let window = grid.window();
        if !super::finite(window) || window.width.max(window.height) > 32_768. {
            return Err(invalid("renderer viewport exceeds pixel budget"));
        }
        Ok(grid)
    }

    fn fits(self) -> bool {
        (1..=MAX_SIDE).contains(&self.width)
            && (1..=MAX_SIDE).contains(&self.height)
            && u64::from(self.width) * u64::from(self.height) <= MAX_PIXELS
            && self.scale.is_finite()
            && self.scale > 0.
    }

    pub fn window(self) -> Rect {
        Rect::new(
            0.,
            0.,
            self.width as f32 / self.scale,
            self.height as f32 / self.scale,
        )
    }

    fn count(self) -> usize {
        (self.width.div_ceil(SIDE) * self.height.div_ceil(SIDE)) as usize
    }

    fn tile(self, slot: usize) -> Tile {
        let columns = self.width.div_ceil(SIDE);
        let x = slot as u32 % columns * SIDE;
        let y = slot as u32 / columns * SIDE;
        Tile {
            x,
            y,
            w: SIDE.min(self.width - x),
            h: SIDE.min(self.height - y),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
struct Trim {
    background: [u8; 4],
    left: u8,
    top: u8,
    right: u8,
    bottom: u8,
}

#[derive(Clone, Copy)]
struct Tile {
    x: u32,
    y: u32,
    w: u32,
    h: u32,
}

impl Tile {
    fn band(self, row: usize) -> Self {
        Self {
            y: self.y + row as u32 * BAND_HEIGHT,
            h: BAND_HEIGHT,
            ..self
        }
    }

    fn bgra(self, bytes: Vec<u8>) -> Arc<WindowTile> {
        Arc::new(WindowTile::new(self.w, self.h, bytes).expect("validated tile dimensions"))
    }

    /// 槽位只由整窗决定，数据地址则相对于局部栅格。调用方保证两者相交。
    fn within(self, region: Region) -> (Self, Option<PatchArea>) {
        let (x, y) = (region.origin.0 as u32, region.origin.1 as u32);
        let left = x.saturating_sub(self.x);
        let top = y.saturating_sub(self.y);
        let right = (self.x + self.w).saturating_sub(x + region.size.0);
        let bottom = (self.y + self.h).saturating_sub(y + region.size.1);
        debug_assert!(left + right < self.w && top + bottom < self.h);
        let area = (left | top | right | bottom != 0).then_some(PatchArea {
            left: left as u8,
            top: top as u8,
            right: right as u8,
            bottom: bottom as u8,
        });
        (
            Self {
                x: self.x.saturating_sub(x),
                y: self.y.saturating_sub(y),
                w: self.w - left - right,
                h: self.h - top - bottom,
            },
            area,
        )
    }

    fn solid(self, data: &[u8], width: u32) -> Option<[u8; 4]> {
        let mut rows = self.rows(data, width);
        let first = rows.next().expect("nonempty grid tile");
        (first[4..] == first[..first.len() - 4] && rows.all(|row| row == first))
            .then(|| [first[0], first[1], first[2], first[3]])
    }

    fn hash(self, data: &[u8], width: u32, keys: &RandomState) -> u64 {
        let mut hash = keys.build_hasher();
        for row in self.rows(data, width) {
            hash.write(row);
        }
        hash.finish()
    }

    fn region_for(self, trim: Option<Trim>) -> Option<Self> {
        match trim {
            Some(trim) => self.cropped(trim),
            None => Some(self),
        }
    }

    fn cropped(self, trim: Trim) -> Option<Self> {
        let [left, top, right, bottom] =
            [trim.left, trim.top, trim.right, trim.bottom].map(u32::from);
        (left + right < self.w && top + bottom < self.h && trim.background[3] == 255).then(|| {
            Self {
                x: self.x + left,
                y: self.y + top,
                w: self.w - left - right,
                h: self.h - top - bottom,
            }
        })
    }

    // 文字和图标往往只占一块的很小部分。取对角同色的候选底色，
    // 只检查仍可能收紧的边缘；照片等四角不同的内容可直接跳过。
    fn trim(self, data: &[u8], width: u32) -> Option<(Trim, Self)> {
        if self.len() < 4096 {
            return None;
        }
        let pixel = |x: u32, y: u32| {
            let index = ((self.y + y) * width + self.x + x) as usize;
            data.as_chunks::<4>().0[index]
        };
        let (x, y) = (self.w - 1, self.h - 1);
        let background = if pixel(0, 0) == pixel(x, y) {
            pixel(0, 0)
        } else if pixel(x, 0) == pixel(0, y) {
            pixel(x, 0)
        } else {
            return None;
        };
        let w = self.w as usize;
        let h = self.h as usize;
        let solid = [background; SIDE as usize];
        let (mut left, mut top, mut right, mut bottom) = (w, h, w, h);
        for (i, row) in self.rows(data, width).enumerate() {
            let pixels = row.as_chunks::<4>().0;
            if pixels == &solid[..w] {
                continue;
            }
            top = top.min(i);
            bottom = h - i - 1;
            if let Some(n) = pixels[..left].iter().position(|p| *p != background) {
                left = n;
            }
            if let Some(n) = pixels[w - right..]
                .iter()
                .rev()
                .position(|p| *p != background)
            {
                right = n;
            }
        }
        // 图像边缘留一像素同色保护带，缩放时双线性采样仍能取到原来的邻点。
        let guard = |n: usize| n.saturating_sub(1) as u8;
        let trim = Trim {
            background,
            left: guard(left),
            top: guard(top),
            right: guard(right),
            bottom: guard(bottom),
        };
        let area = self.cropped(trim)?;
        // 只有节省至少四分之一像素时才值得增加一条绘制指令。
        // 透明像素叠在底色上会改变颜色，保留原块。
        if area.len() * 4 > self.len() * 3
            || area
                .rows(data, width)
                .any(|row| row.iter().skip(3).step_by(4).any(|a| *a != 255))
        {
            return None;
        }
        Some((trim, area))
    }

    fn rows<'a>(&self, data: &'a [u8], width: u32) -> impl Iterator<Item = &'a [u8]> + Clone {
        let stride = (width * 4) as usize;
        let start = (self.x * 4) as usize;
        let end = start + (self.w * 4) as usize;
        data[self.y as usize * stride..]
            .chunks_exact(stride)
            .take(self.h as usize)
            .map(move |row| &row[start..end])
    }

    fn bounds(&self, scale: f32) -> Rect {
        let x = self.x as f32 / scale;
        let y = self.y as f32 / scale;
        Rect::new(
            x,
            y,
            (self.x + self.w) as f32 / scale - x,
            (self.y + self.h) as f32 / scale - y,
        )
    }

    fn pack(self, data: &[u8], width: u32, rgba: bool) -> Vec<u8> {
        let mut bytes = vec![0u8; self.len()];
        self.pack_into(data, width, rgba, &mut bytes);
        bytes
    }

    fn pack_into(self, data: &[u8], width: u32, rgba: bool, out: &mut [u8]) {
        #[cfg(test)]
        PACKS.set(PACKS.get() + 1);
        debug_assert_eq!(out.len(), self.len());
        let row_bytes = (self.w * 4) as usize;
        for (dst, row) in out.chunks_exact_mut(row_bytes).zip(self.rows(data, width)) {
            dst.copy_from_slice(row);
        }
        if !rgba {
            for pixel in out.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
            }
        }
    }

    fn len(&self) -> usize {
        (self.w * self.h * 4) as usize
    }
}

#[derive(PartialEq)]
enum Stamp {
    Solid([u8; 4]),
    // 局部写入后先前整块的指纹就失效。不同位置即使字节完全相同也要发送。
    Raster(u64, Option<PatchArea>),
    Blocks(u64, Option<Trim>),
}

#[derive(Serialize, Deserialize)]
enum Pixels {
    Solid([u8; 4]),
    // 连接建立时确定通道顺序，Rune 用 RGBA，其他宿主用 BGRA。
    Raster(Buffer),
    Inset(Trim, Buffer),
    Partial(PatchArea, Buffer),
    Blocks(Option<Trim>, blocks::Blocks),
}

// 栅格化产生的原始缓冲直接交给图块。对于大帧，编码时一次只打包一个图块，
// 不复制第二张整屏位图。小的局部更新直接打包，尽早释放原始缓冲。
struct RasterSource {
    pixels: Vec<u8>,
    width: u32,
    rgba: bool,
}

/// 仅在本次栅格化期间借用数据。原始大图块可以把所有权延续到写管道时。
struct TileSource<'a> {
    data: &'a [u8],
    width: u32,
    rgba: bool,
    shared: Option<&'a Arc<RasterSource>>,
    reuse_rows: bool,
}

impl TileSource<'_> {
    fn buffer(&self, area: Tile) -> Buffer {
        match self.shared {
            Some(raster) => Buffer::Rows {
                raster: Arc::clone(raster),
                area,
                measuring: false,
            },
            None => Buffer::Packed(area.pack(self.data, self.width, self.rgba)),
        }
    }

    fn change(
        &self,
        tile: Tile,
        area: Option<PatchArea>,
        keys: &RandomState,
        previous: Option<&Stamp>,
    ) -> Option<(Stamp, Pixels)> {
        if let Some(rect) = area {
            let stamp = Stamp::Raster(tile.hash(self.data, self.width, keys), Some(rect));
            return (previous != Some(&stamp))
                .then(|| (stamp, Pixels::Partial(rect, self.buffer(tile))));
        }
        if let Some(color) = tile.solid(self.data, self.width) {
            let stamp = Stamp::Solid(color);
            return (previous != Some(&stamp)).then_some((stamp, Pixels::Solid(color)));
        }
        // Rune 按句柄和尺寸复用图集槽。动态裁边会重复分配纹理页。
        let crop = if self.rgba {
            None
        } else {
            tile.trim(self.data, self.width)
        };
        let (trim, inner) = crop.map_or((None, tile), |(trim, area)| (Some(trim), area));
        if self.reuse_rows
            && let Some(rows) = blocks::Blocks::encode(inner, self.data, self.width, self.rgba)
        {
            // 编码还原唯一。指纹同时包含裁边和底色，不必再逐行遍历原始像素。
            let stamp = Stamp::Blocks(rows.fingerprint(keys), trim);
            return (previous != Some(&stamp)).then_some((stamp, Pixels::Blocks(trim, rows)));
        }
        let stamp = Stamp::Raster(tile.hash(self.data, self.width, keys), None);
        if previous == Some(&stamp) {
            return None;
        }
        let pixels = match trim {
            Some(trim) => Pixels::Inset(trim, self.buffer(inner)),
            None => Pixels::Raster(self.buffer(tile)),
        };
        Some((stamp, pixels))
    }
}

// 两种接收缓冲都只分配一次。大图按行打包的来源只存在于发送端；
// 启用跨进程共享内存时，像素直接打包至 Shm 切片，管道只传轻量偏移描述符。
#[derive(Deserialize)]
enum Buffer {
    Packed(#[serde(deserialize_with = "read_tile")] Vec<u8>),
    Shared(#[serde(deserialize_with = "read_tile")] Arc<[u8]>),
    Shm {
        offset: u32,
        len: u32,
        shared: bool,
    },
    #[serde(skip)]
    Rows {
        raster: Arc<RasterSource>,
        area: Tile,
        measuring: bool,
    },
    // 发送端已经打包的 RGBA。直接写为 Shared，避免在发送前再复制到 Arc。
    #[serde(skip)]
    PackedShared(Vec<u8>),
}

impl Buffer {
    fn is_shm(&self) -> bool {
        matches!(self, Self::Shm { .. })
    }

    fn len(&self) -> usize {
        match self {
            Self::Packed(bytes) | Self::PackedShared(bytes) => bytes.len(),
            Self::Shared(bytes) => bytes.len(),
            Self::Shm { len, .. } => *len as usize,
            Self::Rows { area, .. } => area.len(),
        }
    }

    fn bytes(&self) -> std::borrow::Cow<'_, [u8]> {
        match self {
            Self::Packed(bytes) | Self::PackedShared(bytes) => std::borrow::Cow::Borrowed(bytes),
            Self::Shared(bytes) => std::borrow::Cow::Borrowed(bytes),
            Self::Shm { .. } => unreachable!("unmaterialized renderer shm tile"),
            Self::Rows { raster, area, .. } => {
                std::borrow::Cow::Owned(area.pack(&raster.pixels, raster.width, raster.rgba))
            }
        }
    }

    fn into_vec(self) -> Vec<u8> {
        match self {
            Self::Packed(bytes) | Self::PackedShared(bytes) => bytes,
            Self::Shared(bytes) => bytes.to_vec(),
            Self::Shm { .. } => unreachable!("unmaterialized renderer shm tile"),
            Self::Rows { raster, area, .. } => area.pack(&raster.pixels, raster.width, raster.rgba),
        }
    }

    fn externalize(&mut self, shm: &mut [u8], cursor: &mut usize) -> bool {
        if self.is_shm() {
            return true;
        }
        let len = self.len();
        let offset = (*cursor + 7) & !7;
        let Some(end) = offset.checked_add(len) else {
            return false;
        };
        if len == 0 || end > shm.len() || end > u32::MAX as usize {
            return false;
        }
        let dst = &mut shm[offset..end];
        let shared = match self {
            Self::Packed(bytes) => {
                dst.copy_from_slice(bytes);
                false
            }
            Self::PackedShared(bytes) => {
                dst.copy_from_slice(bytes);
                true
            }
            Self::Shared(bytes) => {
                dst.copy_from_slice(bytes);
                true
            }
            Self::Rows { raster, area, .. } => {
                area.pack_into(&raster.pixels, raster.width, raster.rgba, dst);
                raster.rgba
            }
            Self::Shm { .. } => unreachable!(),
        };
        *cursor = end;
        *self = Self::Shm {
            offset: offset as u32,
            len: len as u32,
            shared,
        };
        true
    }

    fn materialize(&mut self, shm: Option<&ShmHost>) -> io::Result<()> {
        let Self::Shm {
            offset,
            len,
            shared,
        } = *self
        else {
            return Ok(());
        };
        let len = len as usize;
        if len == 0 || len > (SIDE * SIDE * 4) as usize || !len.is_multiple_of(4) {
            return Err(invalid("invalid renderer shm tile length"));
        }
        let shm = shm.ok_or_else(|| invalid("unexpected renderer shm tile"))?;
        *self = if shared {
            let arc = shm
                .copy_to_arc(offset as usize, len)
                .ok_or_else(|| invalid("out-of-bounds renderer shm tile"))?;
            Self::Shared(arc)
        } else {
            let vec = shm
                .copy_to_vec(offset as usize, len)
                .ok_or_else(|| invalid("out-of-bounds renderer shm tile"))?;
            Self::Packed(vec)
        };
        Ok(())
    }
}

impl Serialize for Buffer {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if let Self::Shm {
            offset,
            len,
            shared,
        } = self
        {
            use serde::ser::SerializeStructVariant;
            let mut state = serializer.serialize_struct_variant("Buffer", 2, "Shm", 3)?;
            state.serialize_field("offset", offset)?;
            state.serialize_field("len", len)?;
            state.serialize_field("shared", shared)?;
            return state.end();
        }
        // 字节串长度仅由字节数决定。计数时借等长片段，真正写入时才拼接图块。
        let packed;
        let (shared, bytes): (_, &[u8]) = match self {
            Self::Packed(bytes) => (false, bytes),
            Self::PackedShared(bytes) => (true, bytes),
            Self::Shared(bytes) => (true, bytes),
            Self::Shm { .. } => unreachable!(),
            Self::Rows {
                raster,
                area,
                measuring,
            } => {
                let slice = if *measuring {
                    &raster.pixels[..area.len()]
                } else {
                    packed = area.pack(&raster.pixels, raster.width, raster.rgba);
                    &packed
                };
                (raster.rgba, slice)
            }
        };
        // 只声明接收缓冲类型，通道顺序仍由连接设置决定。小的矩形补丁
        // 可直接借用解码出的 Vec，只有整块 Rune 纹理才需要交给共享缓冲。
        let (tag, name) = if shared { (1, "Shared") } else { (0, "Packed") };
        serializer.serialize_newtype_variant("Buffer", tag, name, serde_bytes::Bytes::new(bytes))
    }
}

fn read_tile<'de, D, T>(decoder: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: for<'a> From<&'a [u8]>,
{
    struct PixelsVisitor<T>(std::marker::PhantomData<T>);

    impl<'de, T: for<'a> From<&'a [u8]>> serde::de::Visitor<'de> for PixelsVisitor<T> {
        type Value = T;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a bounded renderer tile")
        }

        fn visit_bytes<E: serde::de::Error>(self, bytes: &[u8]) -> Result<T, E> {
            if bytes.is_empty()
                || bytes.len() > (SIDE * SIDE * 4) as usize
                || !bytes.len().is_multiple_of(4)
            {
                return Err(E::custom("invalid renderer pixel payload"));
            }
            Ok(T::from(bytes))
        }
    }
    decoder.deserialize_byte_buf(PixelsVisitor(std::marker::PhantomData))
}

#[derive(Serialize, Deserialize)]
pub(super) struct Patch {
    slot: u16,
    pixels: Pixels,
}

impl Patch {
    fn buffer_mut(&mut self) -> Option<&mut Buffer> {
        match &mut self.pixels {
            Pixels::Solid(_) | Pixels::Blocks(..) => None,
            Pixels::Raster(b) | Pixels::Inset(_, b) | Pixels::Partial(_, b) => Some(b),
        }
    }

    pub(super) fn measure_rows(&mut self, enable: bool) {
        if let Some(Buffer::Rows { measuring, .. }) = self.buffer_mut() {
            *measuring = enable;
        }
    }

    pub(super) fn externalize(&mut self, shm: &mut [u8], cursor: &mut usize) -> bool {
        match &mut self.pixels {
            Pixels::Solid(_) => true,
            Pixels::Blocks(_, blocks) => blocks.externalize(shm, cursor),
            Pixels::Raster(buf) | Pixels::Inset(_, buf) | Pixels::Partial(_, buf) => {
                buf.externalize(shm, cursor)
            }
        }
    }

    pub(super) fn materialize(&mut self, shm: Option<&ShmHost>) -> io::Result<()> {
        match &mut self.pixels {
            Pixels::Solid(_) => Ok(()),
            Pixels::Blocks(_, blocks) => blocks.materialize(shm),
            Pixels::Raster(buf) | Pixels::Inset(_, buf) | Pixels::Partial(_, buf) => {
                buf.materialize(shm)
            }
        }
    }

    // 重显后常常只有一个图块变化。把原本写管道时的打包提前到这里，
    // 以便在生成投影、排队发送前释放整帧。总临时空间不超过一个完整图块。
    fn pack_sparse(patches: &mut [Self], source_len: usize) {
        let mut budget = (source_len / 4).min((SIDE * SIDE * 4) as usize);
        for buffer in patches.iter_mut().filter_map(Self::buffer_mut) {
            let Some(left) = budget.checked_sub(buffer.len()) else {
                return;
            };
            budget = left;
        }
        for buffer in patches.iter_mut().filter_map(Self::buffer_mut) {
            if let Buffer::Rows { raster, area, .. } = buffer {
                let bytes = area.pack(&raster.pixels, raster.width, raster.rgba);
                *buffer = if raster.rgba {
                    Buffer::PackedShared(bytes)
                } else {
                    Buffer::Packed(bytes)
                };
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Fingerprints {
    pub(super) rgba: bool,
    keys: RandomState,
    previous: Vec<Stamp>,
}

impl Fingerprints {
    #[cfg(test)]
    fn diff(&mut self, grid: Grid, data: &[u8], full: bool) -> Vec<Patch> {
        self.diff_region(grid, data, full, Region::full(grid))
    }

    #[cfg(test)]
    pub fn diff_region(
        &mut self,
        grid: Grid,
        data: &[u8],
        full: bool,
        region: Region,
    ) -> Vec<Patch> {
        self.take_region(grid, data.to_vec(), full, region)
    }

    /// 只有变动的像素进入管道，静止的相邻字形仍使用原来的像素。
    pub fn take_region(
        &mut self,
        grid: Grid,
        pixels: Vec<u8>,
        full: bool,
        region: Region,
    ) -> Vec<Patch> {
        let shared;
        let (data, source) = if pixels.len() > 512 * 1024 {
            shared = Arc::new(RasterSource {
                pixels,
                width: region.size.0,
                rgba: self.rgba,
            });
            (shared.pixels.as_slice(), Some(&shared))
        } else {
            (pixels.as_slice(), None)
        };
        let (x, y) = (region.origin.0 as u32, region.origin.1 as u32);
        let (width, height) = region.size;
        debug_assert!(!full || region == Region::full(grid));
        debug_assert_eq!(data.len(), (width * height * 4) as usize);
        if full {
            self.previous.clear();
        }
        let batch = TileSource {
            data,
            width,
            rgba: self.rgba,
            shared: source,
            // 在相同视口内，完整图块不随本次重画区域大小改变编码和指纹。
            reuse_rows: grid.width * grid.height > 128 * 1024,
        };
        let mut patches = Vec::new();
        let columns = grid.width.div_ceil(SIDE);
        let slots = (y / SIDE..(y + height).div_ceil(SIDE)).flat_map(|row| {
            let start = row * columns;
            start + x / SIDE..start + (x + width).div_ceil(SIDE)
        });
        for slot in slots {
            let slot = slot as usize;
            let (tile, area) = grid.tile(slot).within(region);
            let Some((stamp, pixels)) =
                batch.change(tile, area, &self.keys, self.previous.get(slot))
            else {
                continue;
            };
            if full {
                self.previous.push(stamp);
            } else {
                self.previous[slot] = stamp;
            }
            patches.push(Patch {
                slot: slot as u16,
                pixels,
            });
        }
        if !full && source.is_some_and(|r| Arc::strong_count(r) > 1) {
            Patch::pack_sparse(&mut patches, data.len());
        }
        patches
    }
}

enum Cell {
    Solid([u8; 4]),
    Image(Option<Trim>, Raster),
    Bands([Arc<WindowTile>; BANDS]),
}

impl Cell {
    fn image(trim: Option<Trim>, area: Tile, bytes: Buffer, rgba: bool) -> Self {
        let raster = if rgba {
            let shared = match bytes {
                Buffer::Shared(value) => value,
                other => other.into_vec().into(),
            };
            Raster::Rgba(area.w, area.h, shared)
        } else {
            Raster::Bgra(area.bgra(bytes.into_vec()))
        };
        Self::Image(trim, raster)
    }
}

enum Raster {
    Bgra(Arc<WindowTile>),
    Rgba(u32, u32, Arc<[u8]>),
}

#[derive(Default)]
pub(super) struct Tiles {
    pub(super) rgba: bool,
    pub(super) slot_base: u32,
    grid: Option<Grid>,
    cells: Vec<Cell>,
    pub images: Arc<ImageTable>,
}

impl Tiles {
    fn validate_patches(&self, grid: Grid, full: bool, patches: &[Patch]) -> io::Result<()> {
        if !grid.fits() || (!full && self.grid != Some(grid)) {
            return Err(invalid("renderer grid missing or invalid"));
        }
        if full && patches.len() != grid.count() {
            return Err(invalid("incomplete renderer key frame"));
        }
        let mut last = None;
        for patch in patches {
            let index = patch.slot as usize;
            if index >= grid.count() || last.is_some_and(|old| old >= index) {
                return Err(invalid("invalid renderer tile order"));
            }
            let tile = grid.tile(index);
            match &patch.pixels {
                Pixels::Solid(_) => {}
                Pixels::Raster(bytes) if !bytes.is_shm() && bytes.len() == tile.len() => {}
                Pixels::Blocks(trim, blocks)
                    if tile
                        .region_for(*trim)
                        .is_some_and(|area| blocks.valid(area)) => {}
                Pixels::Inset(trim, bytes)
                    if !bytes.is_shm()
                        && tile
                            .cropped(*trim)
                            .is_some_and(|area| area.len() == bytes.len()) => {}
                Pixels::Partial(area, bytes)
                    if !full
                        && !bytes.is_shm()
                        && area
                            .rect(tile)
                            .is_some_and(|part| part.len() == bytes.len()) => {}
                _ => return Err(invalid("invalid renderer tile length")),
            }
            last = Some(index);
        }
        Ok(())
    }

    /// 所有长度与顺序通过校验之后才替换旧块，错误报文不能留下半帧。
    pub fn apply(&mut self, grid: Grid, full: bool, patches: Vec<Patch>) -> io::Result<bool> {
        self.validate_patches(grid, full, &patches)?;
        if patches.is_empty() {
            return Ok(false);
        }
        if full {
            self.cells.clear();
            self.grid = Some(grid);
        }
        // 同一位置的位图内容变化时保留清单，仅换表。两端以 Arc 身份判断纹理是否可复用。
        let mut rebuild = full;
        let mut images_changed = full;
        for patch in patches {
            let slot = patch.slot as usize;
            let tile = grid.tile(slot);
            let value = match patch.pixels {
                Pixels::Solid(color) => Cell::Solid(color),
                Pixels::Raster(bytes) => Cell::image(None, tile, bytes, self.rgba),
                Pixels::Blocks(trim, blocks) => {
                    let area = tile.region_for(trim).expect("validated tile dimensions");
                    Cell::image(trim, area, blocks.expand(area, self.rgba), self.rgba)
                }
                Pixels::Inset(trim, bytes) => Cell::image(
                    Some(trim),
                    tile.cropped(trim).expect("validated tile dimensions"),
                    bytes,
                    self.rgba,
                ),
                Pixels::Partial(area, bytes) => {
                    self.cells[slot].update_partial(tile, area, bytes, self.rgba, grid.unit_scale)
                }
            };
            if full {
                self.cells.push(value);
            } else {
                // 纯色在清单里，条带也可能只收到未变的边缘像素。保留图像表身份，
                // 避免显示端把这些更新当成整张表换代，逐个重新核对图片缓存。
                match (&self.cells[slot], &value) {
                    (Cell::Solid(a), Cell::Solid(b)) => rebuild |= a != b,
                    (Cell::Bands(a), Cell::Bands(b)) => {
                        if !images_changed && a.iter().zip(b).all(|(a, b)| Arc::ptr_eq(a, b)) {
                            continue;
                        }
                        images_changed = true;
                    }
                    (Cell::Image(a, _), Cell::Image(b, _)) => {
                        rebuild |= a != b;
                        images_changed = true;
                    }
                    _ => {
                        rebuild = true;
                        images_changed = true;
                    }
                }
                self.cells[slot] = value;
            }
        }
        if images_changed {
            self.rebuild_images();
        }
        Ok(rebuild)
    }

    fn rebuild_images(&mut self) {
        let base = self.slot_base;
        let cells = self.cells.iter().enumerate();
        self.images = Arc::new(if self.rgba {
            ImageTable::from_rgba_tiles(cells.filter_map(|(slot, cell)| match cell {
                Cell::Image(_, Raster::Rgba(w, h, bytes)) => {
                    Some((canvas_key(base + slot as u32, 0), *w, *h, bytes.clone()))
                }
                _ => None,
            }))
        } else {
            // 整块复用第零条带的键。直接交给图像表建索引，每帧只散列一遍。
            ImageTable::from_bgra_tiles(cells.flat_map(|(slot, cell)| {
                let bands: &[Arc<WindowTile>] = match cell {
                    Cell::Image(_, Raster::Bgra(image)) => std::slice::from_ref(image),
                    Cell::Bands(bands) => bands,
                    _ => &[],
                };
                bands.iter().enumerate().map(move |(row, band)| {
                    (canvas_key(base + band_slot(slot, row), 0), band.clone())
                })
            }))
        });
    }

    pub fn append(&self, items: &mut Vec<PaintItem>, zoom: Option<Zoom>) {
        let Some(grid) = self.grid else { return };
        // 图块按物理像素切分，除以窗口的像素比就是窗口坐标。画面超出像素预算时采样率更低。
        let density = zoom.map_or(grid.scale, |zoom| {
            if grid.scale == zoom.scale() {
                zoom.density
            } else {
                grid.scale / zoom.factor
            }
        });
        let base = self.slot_base;
        items.reserve(self.cells.len());
        for (slot, cell) in self.cells.iter().enumerate() {
            let tile = grid.tile(slot);
            let solid = |rgba: [u8; 4]| {
                PaintItem::Box(Box::new(BoxItem::solid(
                    0,
                    tile.bounds(density),
                    [0.; 4],
                    rgba.map(|c| f32::from(c) / 255.),
                )))
            };
            let image = |area: Tile, key: u32| {
                let bounds = area.bounds(density);
                PaintItem::Image {
                    node: 0,
                    bounds,
                    clip: bounds,
                    image: canvas_key(base + key, 0),
                    fit: ObjectFit::Fill,
                    frame: 0,
                }
            };
            let area = match cell {
                Cell::Solid(rgba) => {
                    items.push(solid(*rgba));
                    continue;
                }
                Cell::Image(None, _) => tile,
                Cell::Image(Some(trim), _) => {
                    items.push(solid(trim.background));
                    tile.cropped(*trim).expect("validated tile dimensions")
                }
                Cell::Bands(_) => {
                    for row in 0..BANDS {
                        items.push(image(tile.band(row), band_slot(slot, row)));
                    }
                    continue;
                }
            };
            items.push(image(area, slot as u32));
        }
    }
}

#[cfg(test)]
thread_local! {
    pub(super) static PACKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn solid_and_unchanged_band_updates_preserve_the_image_table() {
        let grid = Grid::new((257., 256.), 1.).unwrap();
        let mut tiles = Tiles::default();
        let solid = |value| Patch {
            slot: 1,
            pixels: Pixels::Solid([value; 4]),
        };
        let raster = Patch {
            slot: 0,
            pixels: Pixels::Raster(Buffer::Packed(vec![0; grid.tile(0).len()])),
        };
        assert!(tiles.apply(grid, true, vec![raster, solid(0)]).unwrap());
        let old = tiles.images.clone();
        assert!(tiles.apply(grid, false, vec![solid(10)]).unwrap());
        assert!(Arc::ptr_eq(&old, &tiles.images));

        let patch = |value| Patch {
            slot: 0,
            pixels: Pixels::Partial(
                PatchArea {
                    left: 0,
                    top: 63,
                    right: 255,
                    bottom: 191,
                },
                Buffer::Packed(vec![value; 8]),
            ),
        };
        assert!(tiles.apply(grid, false, vec![patch(50)]).unwrap());
        assert!(!Arc::ptr_eq(&old, &tiles.images));
        let bands = tiles.images.clone();
        assert!(!tiles.apply(grid, false, vec![patch(50)]).unwrap());
        assert!(Arc::ptr_eq(&bands, &tiles.images));
        assert!(
            tiles
                .apply(grid, false, vec![patch(50), solid(11)])
                .unwrap()
        );
        assert!(Arc::ptr_eq(&bands, &tiles.images));
        assert!(!tiles.apply(grid, false, vec![patch(51)]).unwrap());
        assert!(!Arc::ptr_eq(&bands, &tiles.images));
    }

    #[test]
    fn only_dirty_tiles_travel_and_unchanged_pixels_are_shared() {
        let grid = Grid::new((259., 257.), 1.).unwrap();
        let mut data = vec![255; (grid.width * grid.height * 4) as usize];
        let mut hashes = Fingerprints::default();
        let mut tiles = Tiles::default();
        let solid = hashes.diff(grid, &data, true);
        assert!(postcard::to_allocvec(&solid).unwrap().len() < 40);
        assert!(tiles.apply(grid, true, solid).unwrap());
        assert!(tiles.images.is_empty());
        assert!(hashes.diff(grid, &data, false).is_empty());
        data[0] = 0;
        *data.iter_mut().rev().nth(3).unwrap() = 12;
        let patches = hashes.diff(grid, &data, false);
        assert_eq!(patches.len(), 2);
        assert_eq!((patches[0].slot, patches[1].slot), (0, 3));
        assert!(tiles.apply(grid, false, patches).unwrap());
        let old = tiles.images.clone();
        let key = canvas_key(3, 0);
        let corner = old.get(key).unwrap();
        assert_eq!((corner.width, corner.height), (3, 1));
        assert_eq!(&corner.frames[0].0[8..], &[255, 255, 12, 255]);
        data[1] = 88;
        let changed = hashes.diff(grid, &data, false);
        assert_eq!(changed.len(), 1);
        assert!(!tiles.apply(grid, false, changed).unwrap());
        let same = |key| {
            std::ptr::eq(
                old.bgra_tile::<WindowTile>(key).unwrap(),
                tiles.images.bgra_tile::<WindowTile>(key).unwrap(),
            )
        };
        assert!(same(key));
        assert!(!same(canvas_key(0, 0)));
    }

    #[test]
    fn rune_uses_stable_texture_dimensions_while_pictures_load() {
        let grid = Grid::new((256., 256.), 1.).unwrap();
        let mut stamps = Fingerprints {
            rgba: true,
            ..Default::default()
        };
        let mut tiles = Tiles {
            rgba: true,
            ..Default::default()
        };
        let mut pixels = vec![255; (SIDE * SIDE * 4) as usize];
        for (index, offset) in [212, 24_500, 64_800].into_iter().enumerate() {
            pixels[offset * 4] = 1;
            let full = index == 0;
            let patches = stamps.diff(grid, &pixels, full);
            assert_eq!(patches.len(), 1);
            assert!(matches!(patches[0].pixels, Pixels::Raster(_)));
            assert_eq!(tiles.apply(grid, full, patches).unwrap(), full);
            let (w, h, raw) = tiles.images.rgba_tile(canvas_key(0, 0)).unwrap();
            assert_eq!((w, h), (SIDE, SIDE));
            assert!(raw.as_ref() == pixels);
        }
    }

    #[test]
    fn inset_roundtrip_preserves_pixels_and_updates_scaled_geometry() {
        use verve_layout::DisplayList;
        use verve_webview::screenshot::render_with;

        let grid = Grid::new((396., 256.), 1.).unwrap();
        let mut data = [9, 37, 163, 255].repeat((grid.width * grid.height) as usize);
        let offset = (42 * grid.width as usize + 331) * 4;
        data[offset..offset + 4].copy_from_slice(&[133, 2, 74, 255]);
        let mut hashes = Fingerprints::default();
        let mut tiles = Tiles::default();
        let wire = postcard::to_allocvec(&hashes.diff(grid, &data, true)).unwrap();
        assert!(wire.len() < 80);
        assert!(
            tiles
                .apply(grid, true, postcard::from_bytes(&wire).unwrap())
                .unwrap()
        );
        let mut items = Vec::new();
        tiles.append(&mut items, None);
        let list = DisplayList {
            items: items.into(),
            ..Default::default()
        };
        let picture = render_with(
            &list,
            &tiles.images,
            (grid.width, grid.height),
            None,
            &|_| None,
        )
        .unwrap();
        assert_eq!(picture.data(), data.as_slice());

        let scaled = Grid::new((264., 256. / 1.5), 1.5).unwrap();
        assert!(
            tiles
                .apply(scaled, true, hashes.diff(scaled, &data, true))
                .unwrap()
        );
        let mut items = Vec::new();
        tiles.append(&mut items, None);
        let Some(PaintItem::Image { bounds, .. }) = items.last() else {
            panic!("missing cropped image")
        };
        assert_eq!(
            *bounds,
            Tile {
                x: 330,
                y: 41,
                w: 3,
                h: 3
            }
            .bounds(1.5)
        );
        data[offset] += 1;
        assert!(
            !tiles
                .apply(scaled, false, hashes.diff(scaled, &data, false))
                .unwrap()
        );
        data[offset + 4] += 1;
        assert!(
            tiles
                .apply(scaled, false, hashes.diff(scaled, &data, false))
                .unwrap()
        );
        data[offset + 3] = 192;
        let delta = hashes.diff(scaled, &data, false);
        assert!(matches!(delta[0].pixels, Pixels::Raster(_)));
        assert!(tiles.apply(scaled, false, delta).unwrap());
    }

    #[test]
    fn inset_rejects_zero_extent_overflow_and_wrong_byte_count() {
        let grid = Grid::new((32., 32.), 1.).unwrap();
        let mut tiles = Tiles::default();
        for (left, right, bytes) in [(31, 1, 4), (255, 255, 4), (30, 1, 4)] {
            let trim = Trim {
                background: [255; 4],
                left,
                top: 0,
                right,
                bottom: 0,
            };
            let patch = Patch {
                slot: 0,
                pixels: Pixels::Inset(trim, Buffer::Packed(vec![255; bytes])),
            };
            assert!(tiles.apply(grid, true, vec![patch]).is_err());
        }
    }

    #[test]
    fn partial_updates_cross_both_axes_and_invalidate_full_tile_fingerprints() {
        let grid = Grid::new((520., 270.), 1.).unwrap();
        let mut source = vec![0; (grid.width * grid.height * 4) as usize];
        for (i, px) in source.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            px.copy_from_slice(&[(i % 211) as u8, (i % 47) as u8, 64, 255]);
        }
        for rgba in [true, false] {
            let mut tiles = Tiles {
                rgba,
                ..Default::default()
            };
            let mut stamps = Fingerprints {
                rgba,
                ..Default::default()
            };
            tiles
                .apply(grid, true, stamps.diff(grid, &source, true))
                .unwrap();
            let pristine = tiles.images.clone();
            let mut expected = source.clone();
            for region in [
                Region {
                    origin: (254, 251),
                    size: (265, 19),
                },
                Region {
                    origin: (517, 262),
                    size: (3, 8),
                },
                Region {
                    origin: (214, 12),
                    size: (1, 1),
                },
                Region {
                    origin: (217, 12),
                    size: (1, 1),
                },
            ] {
                let (w, h) = region.size;
                // 跨界更新也会完整覆盖底部的中央图块。保持其为位图，
                // 只检验内容更新，避免把合法的纯色化误判为重建清单。
                let bytes: Vec<_> = (0..w * h)
                    .flat_map(|i| [180, 31, (i % 217) as u8, 255])
                    .collect();
                let delta = stamps.diff_region(grid, &bytes, false, region);
                assert!(!delta.is_empty());
                let wire = postcard::to_allocvec(&delta).unwrap();
                assert!(wire.len() <= bytes.len() + 16 * delta.len() + 1);
                let received = postcard::from_bytes(&wire).unwrap();
                // 只有首个 BGRA 小范围更新把上方两个大块拆成条带。
                assert_eq!(
                    tiles.apply(grid, false, received).unwrap(),
                    !rgba && region.origin == (254, 251)
                );
                assert!(stamps.diff_region(grid, &bytes, false, region).is_empty());
                for (i, row) in bytes.chunks_exact(w as usize * 4).enumerate() {
                    let start = ((region.origin.1 as usize + i) * grid.width as usize
                        + region.origin.0 as usize)
                        * 4;
                    expected[start..start + row.len()].copy_from_slice(row);
                }
                for slot in 0..grid.count() {
                    let check = |images: &ImageTable, pixels: &[u8]| {
                        let key = canvas_key(slot as u32, 0);
                        let reference = grid.tile(slot).pack(pixels, grid.width, rgba);
                        if rgba {
                            assert_eq!(images.rgba_tile(key).unwrap().2.as_ref(), reference);
                        } else {
                            let stored = (0..BANDS)
                                .filter_map(|row| images.get(canvas_key(band_slot(slot, row), 0)))
                                .flat_map(|image| image.frames[0].0.iter().copied());
                            assert!(stored.eq(reference), "slot {slot}, region {region:?}");
                        }
                    };
                    check(&tiles.images, &expected);
                    check(&pristine, &source);
                }
            }
            // 第一块到末块都写过局部区域。重画到最初画面时不能被旧的整块指纹误判成未变化。
            let restored = stamps.diff(grid, &source, false);
            assert_eq!(restored.len(), grid.count());
            tiles.apply(grid, false, restored).unwrap();
            assert!(stamps.diff(grid, &source, false).is_empty());
        }
    }

    #[test]
    fn partial_requires_existing_frame_and_valid_area_before_mutation() {
        let grid = Grid::new((259., 1.), 1.).unwrap();
        let first = || Patch {
            slot: 0,
            pixels: Pixels::Solid([255; 4]),
        };
        let part = |left, n| Patch {
            slot: 1,
            pixels: Pixels::Partial(
                PatchArea {
                    left,
                    top: 0,
                    right: 0,
                    bottom: 0,
                },
                Buffer::Packed(vec![0; n]),
            ),
        };
        let mut tiles = Tiles::default();
        assert!(tiles.apply(grid, true, vec![first(), part(1, 8)]).is_err());
        let start = Fingerprints::default().diff(grid, &[31; 259 * 4], true);
        tiles.apply(grid, true, start).unwrap();
        let old = tiles.images.clone();
        for invalid in [part(1, 4), part(2, 8), part(3, 0), part(0, 12)] {
            assert!(tiles.apply(grid, false, vec![first(), invalid]).is_err());
            assert!(Arc::ptr_eq(&old, &tiles.images));
            assert!(matches!(tiles.cells[0], Cell::Solid([31, 31, 31, 31])));
        }
    }

    #[test]
    fn malformed_deltas_cannot_partially_replace_tiles() {
        let grid = Grid::new((300., 1.), 1.).unwrap();
        let mut tiles = Tiles::default();
        let solid = |slot| Patch {
            slot,
            pixels: Pixels::Solid([255; 4]),
        };
        assert!(tiles.apply(grid, false, vec![solid(0)]).is_err());
        assert!(tiles.apply(grid, true, vec![solid(0)]).is_err());
        assert!(tiles.apply(grid, true, vec![solid(0), solid(1)]).is_ok());
        let old = tiles.images.clone();
        for bad in [
            vec![solid(0), solid(0)],
            vec![solid(1), solid(0)],
            vec![solid(2)],
            vec![
                solid(0),
                Patch {
                    slot: 1,
                    pixels: Pixels::Raster(Buffer::Packed(vec![0; 4])),
                },
            ],
        ] {
            assert!(tiles.apply(grid, false, bad).is_err());
            assert!(Arc::ptr_eq(&old, &tiles.images));
        }
        assert!(
            tiles
                .apply(Grid::new((400., 1.), 1.).unwrap(), false, vec![])
                .is_err()
        );
    }

    #[test]
    fn sparse_redraw_releases_full_raster_and_packs_once_without_changing_wire_bytes() {
        let grid = Grid::new((884., 541.), 1.).unwrap();
        for rgba in [true, false] {
            let data: Vec<_> = (0..grid.height)
                .flat_map(|y| (0..grid.width).flat_map(move |x| [x as u8, y as u8, 9, 255]))
                .collect();
            let mut stamps = Fingerprints {
                rgba,
                ..Default::default()
            };
            let all = stamps.diff(grid, &data, true);
            let expected = postcard::to_allocvec(&all[0]).unwrap();
            drop(all);
            let mut previous = data.clone();
            previous[0] = 12;
            previous[SIDE as usize * 4] = 12;
            let dense = stamps.diff(grid, &previous, false);
            assert_eq!(dense.len(), 2);
            assert!(
                dense
                    .iter()
                    .all(|p| matches!(p.pixels, Pixels::Raster(Buffer::Rows { .. })))
            );
            previous[0] = 0;
            PACKS.set(0);
            let mut sparse = stamps.take_region(grid, previous, false, Region::full(grid));
            assert_eq!(sparse.len(), 1);
            assert_eq!(
                matches!(sparse[0].pixels, Pixels::Raster(Buffer::PackedShared(_))),
                rgba
            );
            assert_eq!(PACKS.get(), 1);
            for measuring in [true, false] {
                sparse[0].measure_rows(measuring);
                assert!(postcard::to_allocvec(&sparse[0]).unwrap() == expected);
            }
            assert_eq!(PACKS.get(), 1);
        }
    }

    #[test]
    fn large_frame_shares_one_source_and_preserves_strided_edge_pixels() {
        let grid = Grid::new((522., 276.), 1.).unwrap();
        let pixel = |x: u32, y: u32| [(x % 233) as u8, 1, (y % 231) as u8, 255];
        for rgba in [true, false] {
            let data: Vec<_> = (0..grid.height)
                .flat_map(|y| (0..grid.width).flat_map(move |x| pixel(x, y)))
                .collect();
            let base = data.as_ptr();
            let mut stamps = Fingerprints {
                rgba,
                ..Default::default()
            };
            let patches = stamps.take_region(grid, data, true, Region::full(grid));
            assert_eq!(patches.len(), grid.count());
            for patch in &patches {
                let Pixels::Raster(Buffer::Rows { raster, area, .. }) = &patch.pixels else {
                    panic!("frame must keep strided tiles until encoding")
                };
                assert_eq!(raster.pixels.as_ptr(), base);
                assert_eq!(Arc::strong_count(raster), patches.len());
                let wire = postcard::to_allocvec(patch).unwrap();
                let decoded: Patch = postcard::from_bytes(&wire).unwrap();
                let Pixels::Raster(buffer) = decoded.pixels else {
                    panic!("a complete raster is required")
                };
                assert_eq!(matches!(buffer, Buffer::Shared(_)), rgba);
                let bytes = buffer.bytes();
                assert_eq!(bytes.len(), area.len());
                for (i, actual) in bytes.as_chunks::<4>().0.iter().enumerate() {
                    let mut expected =
                        pixel(area.x + i as u32 % area.w, area.y + i as u32 / area.w);
                    if !rgba {
                        expected.swap(0, 2);
                    }
                    assert_eq!(*actual, expected);
                }
            }
        }
    }

    #[test]
    fn packet_pixels_go_straight_to_the_image_table_and_have_a_hard_limit() {
        let grid = Grid::new((2., 1.), 1.).unwrap();
        for rgba in [true, false] {
            let encoded = |n| {
                let bytes = if rgba {
                    Buffer::Shared(vec![0; n].into())
                } else {
                    Buffer::Packed(vec![0; n])
                };
                postcard::to_allocvec(&Patch {
                    slot: 0,
                    pixels: Pixels::Raster(bytes),
                })
                .unwrap()
            };
            for n in [0, 7, (SIDE * SIDE * 4 + 4) as usize] {
                assert!(postcard::from_bytes::<Patch>(&encoded(n)).is_err());
            }
            let patch = postcard::from_bytes::<Patch>(&encoded(8)).unwrap();
            let Pixels::Raster(bytes) = &patch.pixels else {
                panic!("expected full tile");
            };
            let received = bytes.bytes().as_ptr();
            let mut tiles = Tiles {
                rgba,
                ..Default::default()
            };
            tiles.apply(grid, true, vec![patch]).unwrap();
            let key = canvas_key(0, 0);
            let stored = if rgba {
                tiles.images.rgba_tile(key).unwrap().2.as_ptr()
            } else {
                tiles
                    .images
                    .bgra_tile::<WindowTile>(key)
                    .unwrap()
                    .pixels()
                    .as_ptr()
            };
            assert_eq!(received, stored);
        }
    }

    #[test]
    fn grid_budget_applies_to_device_pixels() {
        for bad in [0., -1., f32::NAN, f32::INFINITY, f32::MAX] {
            assert!(Grid::new((1., bad), 1.).is_err());
            assert!(Grid::new((1., 1.), bad).is_err());
        }
        let bounded = Grid::new((4096., 4096.), 2.).unwrap();
        assert_eq!(
            (bounded.width, bounded.height, bounded.scale),
            (4096, 4096, 1.)
        );
        let wide = Grid::new((16_384., 100.), 1.).unwrap();
        assert_eq!(wide.width, MAX_SIDE);
        assert_eq!(wide.window().width, 16_384.);
    }
}
