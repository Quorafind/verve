//! The pictures a page shows, as the shell draws them: decoded, and looked up by key.
//!
//! The renderer decodes what a page loads into [`ImageFrames`] (straight-alpha BGRA, which is what
//! GPUI's sprite pipeline blends) and publishes the lot as an [`ImageTable`], an immutable
//! snapshot the shell reads. A picture is named by an [`ImageKey`] that is a function of its
//! address, so the display list can name a picture before it has been decoded.

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::time::Duration;

use crate::display_list::ImageKey;

/// The bits of an [`ImageKey`] that tell what kind of picture it names: the top two bits are
/// `00` for a picture a page loaded (the address hashed to 62 bits, so two addresses collide
/// with a chance of 2^-62 and would then show one picture), `1x` for a rasterised gradient (P30:
/// the hash with the top bit set and bit 62 arbitrary), and `01` for a canvas surface (P35,
/// second phase).
pub(crate) const KIND_BITS: u64 = 0b11 << 62;

/// One decoded picture: one or more frames, each with how long it shows.
#[derive(Clone, PartialEq, Eq)]
pub struct ImageFrames {
    pub width: u32,
    pub height: u32,
    /// Straight-alpha BGRA, row-major, `width * 4` bytes a row.
    pub frames: Vec<(Arc<[u8]>, Duration)>,
    /// How many times an animation plays; `0` is for ever. A picture of one frame has `1`.
    pub loops: u32,
}

impl std::fmt::Debug for ImageFrames {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "ImageFrames {{ {}x{}, {} frames }}",
            self.width,
            self.height,
            self.frames.len()
        )
    }
}

/// The decoded pictures of a page by key: a snapshot, shared by `Arc`.
#[derive(Clone, Debug, Default)]
pub struct ImageTable {
    pictures: HashMap<ImageKey, Arc<ImageFrames>>,
    #[cfg(feature = "renderer-process")]
    tiles: Option<Arc<HashMap<ImageKey, Tile>>>,
    /// The text of the SVG pictures, which the shell rasterises at the size it draws them.
    vectors: HashMap<ImageKey, VectorImage>,
}

/// 不可变的设备像素表面。每行紧密排列，BGRA 通道使用非预乘透明度。
#[cfg(feature = "renderer-process")]
pub trait BgraSurface: std::any::Any + Send + Sync + std::fmt::Debug {
    fn size(&self) -> (u32, u32);
    fn pixels(&self) -> &[u8];
}

#[cfg(feature = "renderer-process")]
#[derive(Clone)]
enum Storage {
    Rgba(Arc<[u8]>),
    Bgra(Arc<dyn BgraSurface>),
}

/// 两个后端直接使用原始表面。仅当截图等通用路径读取此块时才生成 ImageFrames。
#[cfg(feature = "renderer-process")]
struct Tile {
    width: u32,
    height: u32,
    storage: Storage,
    bgra: std::sync::OnceLock<Arc<ImageFrames>>,
}

#[cfg(feature = "renderer-process")]
impl std::fmt::Debug for Tile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Tile {{ {}x{} }}", self.width, self.height)
    }
}

/// 一次加载取得的外部 SVG。同一 URL 替换内容后，绘制缓存需要看到新的版本。
#[derive(Clone, Debug)]
pub struct VectorImage {
    source: Arc<[u8]>,
    revision: u64,
}

impl VectorImage {
    pub fn new(source: Arc<[u8]>) -> Self {
        Self {
            source,
            revision: crate::engine::next_revision(),
        }
    }

    pub fn source(&self) -> &Arc<[u8]> {
        &self.source
    }
}

impl ImageTable {
    pub fn new(pictures: HashMap<ImageKey, Arc<ImageFrames>>) -> Self {
        Self {
            pictures,
            #[cfg(feature = "renderer-process")]
            tiles: None,
            vectors: HashMap::new(),
        }
    }

    /// 进程图块以设备像素为单位，不能与普通 BGRA 帧混用同一键。
    #[cfg(feature = "renderer-process")]
    pub fn from_rgba_tiles(
        tiles: impl IntoIterator<Item = (ImageKey, u32, u32, Arc<[u8]>)>,
    ) -> Self {
        Self::from_tiles(
            tiles
                .into_iter()
                .map(|(key, w, h, bytes)| (key, w, h, Storage::Rgba(bytes))),
        )
    }

    #[cfg(feature = "renderer-process")]
    pub fn from_bgra_tiles<T: BgraSurface>(
        tiles: impl IntoIterator<Item = (ImageKey, Arc<T>)>,
    ) -> Self {
        Self::from_tiles(tiles.into_iter().map(|(key, surface)| {
            let (w, h) = surface.size();
            (key, w, h, Storage::Bgra(surface))
        }))
    }

    #[cfg(feature = "renderer-process")]
    fn from_tiles(tiles: impl Iterator<Item = (ImageKey, u32, u32, Storage)>) -> Self {
        let tiles = tiles
            .filter_map(|(key, width, height, storage)| {
                let len = match &storage {
                    Storage::Rgba(bytes) => bytes.len(),
                    Storage::Bgra(surface) => surface.pixels().len(),
                };
                let expected = (width as usize)
                    .checked_mul(height as usize)?
                    .checked_mul(4)?;
                if expected == 0 || expected != len {
                    return None;
                }
                Some((
                    key,
                    Tile {
                        width,
                        height,
                        storage,
                        bgra: Default::default(),
                    },
                ))
            })
            .collect::<HashMap<_, _>>();
        Self {
            tiles: (!tiles.is_empty()).then(|| Arc::new(tiles)),
            ..Default::default()
        }
    }

    #[cfg(feature = "renderer-process")]
    pub fn rgba_tile(&self, key: ImageKey) -> Option<(u32, u32, &Arc<[u8]>)> {
        let tile = self.tiles.as_ref()?.get(&key)?;
        let Storage::Rgba(bytes) = &tile.storage else {
            return None;
        };
        Some((tile.width, tile.height, bytes))
    }

    #[cfg(feature = "renderer-process")]
    pub fn bgra_tile<T: BgraSurface>(&self, key: ImageKey) -> Option<&T> {
        let Storage::Bgra(surface) = &self.tiles.as_ref()?.get(&key)?.storage else {
            return None;
        };
        let surface: &dyn std::any::Any = surface.as_ref();
        surface.downcast_ref()
    }

    /// The table with the SVG pictures `vectors` as well.
    pub fn with_vectors(mut self, vectors: HashMap<ImageKey, VectorImage>) -> Self {
        self.vectors = vectors;
        self
    }

    /// The text of the SVG picture under `key`.
    pub fn vector(&self, key: ImageKey) -> Option<&Arc<[u8]>> {
        self.vectors.get(&key).map(VectorImage::source)
    }

    /// 外部矢量资源的版本；内联 SVG 的键已经随文本内容变化。
    pub fn vector_revision(&self, key: ImageKey) -> Option<u64> {
        self.vectors.get(&key).map(|vector| vector.revision)
    }

    pub fn get(&self, key: ImageKey) -> Option<&Arc<ImageFrames>> {
        #[cfg(feature = "renderer-process")]
        if let Some(tiles) = &self.tiles {
            let tile = tiles.get(&key)?;
            if let Some(frames) = tile.bgra.get() {
                return Some(frames);
            }
            let bytes = match &tile.storage {
                Storage::Rgba(bytes) => bytes.as_ref(),
                Storage::Bgra(surface) => {
                    let bytes = surface.pixels();
                    // 即使外部实现违反不可变约定，也不能生成尺寸错误的帧。
                    if bytes.len() != tile.width as usize * tile.height as usize * 4 {
                        return None;
                    }
                    bytes
                }
            };
            return Some(tile.bgra.get_or_init(|| {
                let mut bgra: Arc<[u8]> = Arc::from(bytes);
                if matches!(tile.storage, Storage::Rgba(_)) {
                    for pixel in Arc::make_mut(&mut bgra).as_chunks_mut::<4>().0 {
                        pixel.swap(0, 2);
                    }
                }
                Arc::new(ImageFrames {
                    width: tile.width,
                    height: tile.height,
                    frames: vec![(bgra, Duration::ZERO)],
                    loops: 1,
                })
            }));
        }
        self.pictures.get(&key)
    }

    /// 检查位图是否存在，不触发通道转换。
    pub fn has_raster(&self, key: ImageKey) -> bool {
        #[cfg(feature = "renderer-process")]
        if let Some(tiles) = &self.tiles {
            return tiles.contains_key(&key);
        }
        self.pictures.contains_key(&key)
    }

    /// 零拷贝合并多个投影瓦片表（主文档 + 若干跨进程 OOPIF），供宿主同帧合成。
    /// 调用方须保证各表的 `canvas_key` 槽位区间互不重叠。
    #[cfg(feature = "renderer-process")]
    pub fn merge_tiles<'a>(tables: impl IntoIterator<Item = &'a Self>) -> Self {
        let mut merged: HashMap<ImageKey, Tile> = HashMap::new();
        for table in tables {
            if let Some(tiles) = &table.tiles {
                merged.reserve(tiles.len());
                for (&key, tile) in tiles.iter() {
                    let bgra = std::sync::OnceLock::new();
                    if let Some(existing) = tile.bgra.get() {
                        let _ = bgra.set(Arc::clone(existing));
                    }
                    merged.insert(
                        key,
                        Tile {
                            width: tile.width,
                            height: tile.height,
                            storage: tile.storage.clone(),
                            bgra,
                        },
                    );
                }
            }
        }
        Self {
            pictures: HashMap::new(),
            tiles: Some(Arc::new(merged)),
            vectors: HashMap::new(),
        }
    }

    pub fn len(&self) -> usize {
        #[cfg(feature = "renderer-process")]
        if let Some(tiles) = &self.tiles {
            return tiles.len() + self.vectors.len();
        }
        self.pictures.len() + self.vectors.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// The key of the surface a canvas has at `generation`: `01` in the top bits, the low 30 bits of
/// the canvas's node in bits 61–32 (the slot) and the low 32 bits of the generation below.
pub fn canvas_key(node: u32, generation: u64) -> ImageKey {
    ImageKey(0b01 << 62 | (u64::from(node) & 0x3fff_ffff) << 32 | (generation & 0xffff_ffff))
}

/// The slot of a canvas key: the same for every generation of one canvas. `None` for any other
/// kind of key.
pub fn canvas_slot(key: ImageKey) -> Option<u64> {
    (key.0 & KIND_BITS == 0b01 << 62).then_some((key.0 >> 32) & 0x3fff_ffff)
}

/// The key of the picture at `url` (resolved): the same address is always the same key, and no
/// page address is the key of a gradient or a canvas.
pub fn key_for_url(url: &str) -> ImageKey {
    let mut hasher = DefaultHasher::new();
    url.hash(&mut hasher);
    ImageKey(hasher.finish() & !KIND_BITS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "renderer-process")]
    #[derive(Debug)]
    struct Surface<const N: usize>(u32, u32, [u8; N]);

    #[cfg(feature = "renderer-process")]
    impl<const N: usize> BgraSurface for Surface<N> {
        fn size(&self) -> (u32, u32) {
            (self.0, self.1)
        }
        fn pixels(&self) -> &[u8] {
            &self.2
        }
    }

    #[cfg(feature = "renderer-process")]
    #[test]
    fn bgra_tiles_share_the_surface_and_copy_only_for_generic_access() {
        let key = canvas_key(0, 0);
        let surface = Arc::new(Surface(1, 1, [7, 21, 90, 125]));
        let table = ImageTable::from_bgra_tiles([(key, surface.clone())]);
        assert_eq!(table.len(), 1);
        assert!(table.has_raster(key));
        assert!(table.rgba_tile(key).is_none());
        assert!(table.bgra_tile::<Surface<8>>(key).is_none());
        let original = table.bgra_tile::<Surface<4>>(key).unwrap();
        assert!(std::ptr::eq(original, surface.as_ref()));
        assert!(table.tiles.as_ref().unwrap()[&key].bgra.get().is_none());
        let frames = table.get(key).unwrap();
        assert_eq!((frames.width, frames.height), original.size());
        assert_eq!(frames.frames[0].0.as_ref(), original.pixels());
        assert!(Arc::ptr_eq(frames, table.clone().get(key).unwrap()));
    }

    #[cfg(feature = "renderer-process")]
    #[test]
    fn tiles_reject_empty_mismatched_and_overflowing_extents() {
        let key = canvas_key(0, 0);
        for (w, h) in [(1, 2), (u32::MAX, u32::MAX)] {
            let table = ImageTable::from_bgra_tiles([(key, Arc::new(Surface(w, h, [0; 4])))]);
            assert!(table.is_empty());
            assert!(table.get(key).is_none());
            assert!(table.bgra_tile::<Surface<4>>(key).is_none());
            assert!(ImageTable::from_rgba_tiles([(key, w, h, Arc::from([0; 4]))]).is_empty());
        }
        assert!(ImageTable::from_bgra_tiles([(key, Arc::new(Surface(0, 1, [])))]).is_empty());
    }

    #[cfg(feature = "renderer-process")]
    #[test]
    fn rgba_tiles_convert_only_requested_keys_and_keep_bgra_contract() {
        let a = canvas_key(0, 0);
        let b = canvas_key(1, 0);
        let bytes: Arc<[u8]> = Arc::from([33, 44, 55, 255]);
        let table =
            ImageTable::from_rgba_tiles([(a, 1, 1, bytes.clone()), (b, 1, 1, bytes.clone())]);
        assert_eq!(table.len(), 2);
        assert!(!table.is_empty());
        assert!(table.has_raster(a));
        assert!(table.bgra_tile::<Surface<4>>(a).is_none());
        assert!(Arc::ptr_eq(table.rgba_tile(a).unwrap().2, &bytes));
        let tiles = table.tiles.as_ref().unwrap();
        assert!(tiles[&a].bgra.get().is_none());
        let frames = table.get(a).unwrap();
        assert_eq!(frames.frames[0].0.as_ref(), &[55, 44, 33, 255]);
        assert!(Arc::ptr_eq(frames, table.clone().get(a).unwrap()));
        assert!(tiles[&b].bgra.get().is_none());
        assert_eq!(bytes.as_ref(), &[33, 44, 55, 255]);
    }

    #[test]
    fn a_page_picture_key_is_stable_and_apart_from_gradients() {
        let a = key_for_url("http://h/a.png");
        assert_eq!(a, key_for_url("http://h/a.png"));
        assert_ne!(a, key_for_url("http://h/b.png"));
        assert_eq!(a.0 & KIND_BITS, 0);
    }

    #[test]
    fn a_canvas_key_keeps_its_slot_across_generations() {
        let first = canvas_key(7, 1);
        let next = canvas_key(7, 2);
        assert_ne!(first, next);
        assert_eq!(canvas_slot(first), canvas_slot(next));
        assert_ne!(canvas_slot(first), canvas_slot(canvas_key(8, 1)));
        assert_eq!(canvas_slot(key_for_url("http://h/a.png")), None);
        assert_eq!(canvas_slot(ImageKey(1 << 63)), None);
    }

    #[cfg(feature = "renderer-process")]
    #[test]
    fn merge_tiles_combines_disjoint_slots_without_copying_pixels() {
        let root_key = canvas_key(0, 1);
        let oopif_key = canvas_key(65_536, 1);
        let root_bytes: Arc<[u8]> = Arc::from([10, 20, 30, 255]);
        let child_bytes: Arc<[u8]> = Arc::from([40, 50, 60, 255]);
        let root_table = ImageTable::from_rgba_tiles([(root_key, 1, 1, root_bytes.clone())]);
        let child_table = ImageTable::from_rgba_tiles([(oopif_key, 1, 1, child_bytes.clone())]);

        let merged = ImageTable::merge_tiles([&root_table, &child_table]);
        assert_eq!(merged.len(), 2);
        assert!(Arc::ptr_eq(
            merged.rgba_tile(root_key).expect("root tile").2,
            &root_bytes
        ));
        assert!(Arc::ptr_eq(
            merged.rgba_tile(oopif_key).expect("oopif tile").2,
            &child_bytes
        ));
    }
}
