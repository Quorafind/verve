// Modified by Verve: import registered video frames without uploading pixels.
use etagere::AtlasAllocator;
use std::cell::RefCell;
use windows::Win32::Graphics::{
    Direct3D11::{
        D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
        ID3D11Device, ID3D11DeviceContext, ID3D11ShaderResourceView, ID3D11Texture2D,
    },
    Dxgi::Common::{
        DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM,
        DXGI_SAMPLE_DESC,
    },
};

use gpui::{
    AtlasBackend, AtlasInvalidationFlag, AtlasKey, AtlasState, AtlasTextureId, AtlasTextureKind,
    AtlasTextureList, AtlasTile, Bounds, DevicePixels, PlatformAtlas, Point, Size,
};

const DEFAULT_ATLAS_SIZE: Size<DevicePixels> = Size {
    width: DevicePixels(1024),
    height: DevicePixels(1024),
};

const MAX_ATLAS_SIZE: Size<DevicePixels> = Size {
    width: DevicePixels(16384),
    height: DevicePixels(16384),
};

const DEDICATED_TEXTURE_THRESHOLD: i32 = 512;
const MAX_PACKED_TILES_PER_TEXTURE: u32 = 16_384;

fn is_dedicated_size(size: Size<DevicePixels>) -> bool {
    size.width.0 > DEDICATED_TEXTURE_THRESHOLD || size.height.0 > DEDICATED_TEXTURE_THRESHOLD
}

pub(crate) struct DirectXAtlas {
    state: RefCell<AtlasState<DirectXAtlasTextures>>,
    glyphs_invalidated: AtlasInvalidationFlag,
    pub(crate) videos: RefCell<crate::video::VideoAtlas>,
}

struct DirectXAtlasTextures {
    #[cfg(feature = "compact-image-atlas")]
    trace_id: usize,
    device: ID3D11Device,
    device_context: ID3D11DeviceContext,
    monochrome_textures: AtlasTextureList<DirectXAtlasTexture>,
    polychrome_textures: AtlasTextureList<DirectXAtlasTexture>,
    subpixel_textures: AtlasTextureList<DirectXAtlasTexture>,
}

struct DirectXAtlasTexture {
    #[cfg(feature = "compact-image-atlas")]
    trace_id: usize,
    id: AtlasTextureId,
    dedicated: bool,
    is_image: bool,
    byte_size: usize,
    bytes_per_pixel: u32,
    allocator: AtlasAllocator,
    texture: ID3D11Texture2D,
    view: [Option<ID3D11ShaderResourceView>; 1],
    live_atlas_keys: u32,
}

#[cfg(feature = "compact-image-atlas")]
fn atlas_trace_id() -> usize {
    use std::sync::{
        OnceLock,
        atomic::{AtomicUsize, Ordering},
    };
    static ENABLED: OnceLock<bool> = OnceLock::new();
    static NEXT: AtomicUsize = AtomicUsize::new(1);
    if *ENABLED.get_or_init(|| {
        std::env::var_os("VERVE_ATLAS_TRACE").as_deref() == Some(std::ffi::OsStr::new("1"))
    }) {
        NEXT.fetch_add(1, Ordering::Relaxed)
    } else {
        0
    }
}

#[cfg(feature = "compact-image-atlas")]
impl DirectXAtlasTexture {
    // 仅记录宿主持有的纹理像素字节，驱动可能延后释放物理显存。
    fn trace(&self, event: &str) {
        if self.trace_id == 0 {
            return;
        }
        use std::io::Write;
        let size = self.allocator.size();
        let _ = writeln!(
            std::io::stderr().lock(),
            "verve_atlas event={event} pid={} atlas={} kind={:?} index={} image={} dedicated={} width={} height={} bytes={}",
            std::process::id(),
            self.trace_id,
            self.id.kind,
            self.id.index,
            self.is_image,
            self.dedicated,
            size.width,
            size.height,
            self.byte_size
        );
    }
}

#[cfg(feature = "compact-image-atlas")]
impl Drop for DirectXAtlasTexture {
    fn drop(&mut self) {
        self.trace("drop");
    }
}

impl DirectXAtlas {
    pub(crate) fn new(device: &ID3D11Device, device_context: &ID3D11DeviceContext) -> Self {
        let state = AtlasState::new(DirectXAtlasTextures {
            #[cfg(feature = "compact-image-atlas")]
            trace_id: atlas_trace_id(),
            device: device.clone(),
            device_context: device_context.clone(),
            monochrome_textures: Default::default(),
            polychrome_textures: Default::default(),
            subpixel_textures: Default::default(),
        });
        let glyphs_invalidated = state.glyphs_invalidated_flag();
        DirectXAtlas {
            state: RefCell::new(state),
            glyphs_invalidated,
            videos: RefCell::default(),
        }
    }

    /// Returns the view backing `id`, or `None` once every tile in it has been
    /// removed. A scene can still reference such a texture when a cached view
    /// replays a paint from before the image was dropped, so callers must skip
    /// those sprites rather than assume the texture exists.
    pub(crate) fn get_texture_view(
        &self,
        id: AtlasTextureId,
    ) -> Option<[Option<ID3D11ShaderResourceView>; 1]> {
        let state = self.state.borrow();
        let texture = state.backend.texture(id)?;
        Some(texture.view.clone())
    }

    pub(crate) fn handle_device_lost(
        &self,
        device: &ID3D11Device,
        device_context: &ID3D11DeviceContext,
    ) {
        self.videos.borrow_mut().clear();
        self.state.borrow_mut().clear(|textures| {
            textures.device = device.clone();
            textures.device_context = device_context.clone();
            textures.monochrome_textures = AtlasTextureList::default();
            textures.polychrome_textures = AtlasTextureList::default();
            textures.subpixel_textures = AtlasTextureList::default();
        });
    }
}

impl PlatformAtlas for DirectXAtlas {
    fn get_or_insert_svg_with(
        &self,
        key: gpui::RenderSvgParams,
        build: &mut dyn FnMut() -> anyhow::Result<Option<gpui::SvgAlphaMask>>,
    ) -> anyhow::Result<Option<gpui::AtlasEntry>> {
        self.state.borrow_mut().get_or_insert_svg_with(key, build)
    }

    fn max_texture_dimension(&self) -> DevicePixels {
        MAX_ATLAS_SIZE.width
    }

    fn get_or_insert_with<'a>(
        &self,
        key: AtlasKey,
        build: &mut dyn FnMut() -> anyhow::Result<
            Option<(Size<DevicePixels>, std::borrow::Cow<'a, [u8]>)>,
        >,
    ) -> anyhow::Result<Option<AtlasTile>> {
        if let AtlasKey::Image(params) = &key
            && let Some(pending) = crate::video::pending(params)
        {
            let state = self.state.borrow();
            return self
                .videos
                .borrow_mut()
                .insert(
                    pending,
                    &state.backend.device,
                    &state.backend.device_context,
                )
                .map(Some);
        }
        self.state.borrow_mut().get_or_insert_with(key, build)
    }

    fn remove(&self, key: &AtlasKey) {
        if matches!(key, AtlasKey::Image(_)) {
            self.videos.borrow_mut().remove_where(&mut |k| k == key);
        }
        self.state.borrow_mut().remove(key);
    }

    fn remove_where(&self, predicate: &mut dyn FnMut(&AtlasKey) -> bool) {
        self.videos.borrow_mut().remove_where(predicate);
        self.state.borrow_mut().remove_where(predicate);
    }

    fn texture_bytes(&self, texture_id: AtlasTextureId) -> usize {
        if crate::video::is_external(texture_id) {
            return self.videos.borrow().texture_bytes(texture_id);
        }
        self.state.borrow().texture_bytes(texture_id)
    }

    fn take_glyphs_invalidated(&self) -> bool {
        self.glyphs_invalidated.take()
    }
}

impl AtlasBackend for DirectXAtlasTextures {
    fn insert(
        &mut self,
        kind: AtlasTextureKind,
        is_image: bool,
        size: Size<DevicePixels>,
        bytes: &[u8],
    ) -> anyhow::Result<AtlasTile> {
        let tile = self
            .allocate(size, kind, is_image)
            .ok_or_else(|| anyhow::anyhow!("failed to allocate"))?;
        let texture = self
            .texture(tile.texture_id)
            .ok_or_else(|| anyhow::anyhow!("allocated tile refers to a missing texture"))?;
        texture.upload(&self.device_context, tile.bounds, bytes);
        Ok(tile)
    }

    fn remove(&mut self, tile: AtlasTile) {
        let id = tile.texture_id;

        let textures = match id.kind {
            AtlasTextureKind::Monochrome => &mut self.monochrome_textures,
            AtlasTextureKind::Polychrome => &mut self.polychrome_textures,
            AtlasTextureKind::Subpixel => &mut self.subpixel_textures,
        };

        let Some(texture_slot) = textures.textures.get_mut(id.index as usize) else {
            return;
        };

        if let Some(mut texture) = texture_slot.take() {
            texture.allocator.deallocate(tile.tile_id.into());
            texture.decrement_ref_count();
            if texture.is_unreferenced() {
                textures.free_list.push(texture.id.index as usize);
            } else {
                *texture_slot = Some(texture);
            }
        }
    }

    fn texture_bytes(&self, texture_id: AtlasTextureId) -> usize {
        self.texture(texture_id)
            .map_or(0, |texture| texture.byte_size)
    }
}

impl DirectXAtlasTextures {
    fn allocate(
        &mut self,
        size: Size<DevicePixels>,
        texture_kind: AtlasTextureKind,
        is_image: bool,
    ) -> Option<AtlasTile> {
        if size.width.0 <= 0
            || size.height.0 <= 0
            || size.width > MAX_ATLAS_SIZE.width
            || size.height > MAX_ATLAS_SIZE.height
        {
            return None;
        }
        let dedicated = is_dedicated_size(size);
        if !dedicated {
            let textures = match texture_kind {
                AtlasTextureKind::Monochrome => &mut self.monochrome_textures,
                AtlasTextureKind::Polychrome => &mut self.polychrome_textures,
                AtlasTextureKind::Subpixel => &mut self.subpixel_textures,
            };

            if let Some(tile) = textures
                .iter_mut()
                .rev()
                .filter(|texture| !texture.dedicated && texture.is_image == is_image)
                .find_map(|texture| texture.allocate(size))
            {
                return Some(tile);
            }
        }

        let texture = self.push_texture(size, texture_kind, dedicated, is_image)?;
        texture.allocate(size)
    }

    fn push_texture(
        &mut self,
        min_size: Size<DevicePixels>,
        kind: AtlasTextureKind,
        dedicated: bool,
        is_image: bool,
    ) -> Option<&mut DirectXAtlasTexture> {
        let texture_list = match kind {
            AtlasTextureKind::Monochrome => &mut self.monochrome_textures,
            AtlasTextureKind::Polychrome => &mut self.polychrome_textures,
            AtlasTextureKind::Subpixel => &mut self.subpixel_textures,
        };
        let size = if dedicated {
            min_size.min(&MAX_ATLAS_SIZE)
        } else {
            DEFAULT_ATLAS_SIZE
        };
        #[cfg(feature = "compact-image-atlas")]
        let size = if dedicated || (is_image && kind != AtlasTextureKind::Polychrome) {
            size
        } else {
            // 整行容纳四个 256 图块。较高图片和各类字形先用一张短页，
            // 同类页用满后恢复正常高度，限制绘制批次。短图页不计入高图页。
            let height = if min_size.height.0 <= 256 { 256 } else { 512 };
            let use_short_page = (is_image && height == 256)
                || !texture_list.textures.iter().flatten().any(|page| {
                    !page.dedicated
                        && page.is_image == is_image
                        && (!is_image || page.allocator.size().height >= height)
                });
            if use_short_page {
                Size {
                    height: DevicePixels(height),
                    ..size
                }
            } else {
                size
            }
        };
        let pixel_format;
        let bind_flag;
        let bytes_per_pixel;
        match kind {
            AtlasTextureKind::Monochrome => {
                pixel_format = DXGI_FORMAT_R8_UNORM;
                bind_flag = D3D11_BIND_SHADER_RESOURCE;
                bytes_per_pixel = 1;
            }
            AtlasTextureKind::Polychrome => {
                pixel_format = DXGI_FORMAT_B8G8R8A8_UNORM;
                bind_flag = D3D11_BIND_SHADER_RESOURCE;
                bytes_per_pixel = 4;
            }
            AtlasTextureKind::Subpixel => {
                pixel_format = DXGI_FORMAT_R8G8B8A8_UNORM;
                bind_flag = D3D11_BIND_SHADER_RESOURCE;
                bytes_per_pixel = 4;
            }
        }
        let texture_desc = D3D11_TEXTURE2D_DESC {
            Width: size.width.0 as u32,
            Height: size.height.0 as u32,
            MipLevels: 1,
            ArraySize: 1,
            Format: pixel_format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: bind_flag.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut texture: Option<ID3D11Texture2D> = None;
        unsafe {
            // This only returns None if the device is lost, which we will recreate later.
            // So it's ok to return None here.
            self.device
                .CreateTexture2D(&texture_desc, None, Some(&mut texture))
                .ok()?;
        }
        let texture = texture.unwrap();

        let index = texture_list.free_list.pop();
        let view = unsafe {
            let mut view = None;
            self.device
                .CreateShaderResourceView(&texture, None, Some(&mut view))
                .ok()?;
            [view]
        };
        let byte_size = (size.width.0 as usize)
            .saturating_mul(size.height.0 as usize)
            .saturating_mul(bytes_per_pixel as usize);
        let atlas_texture = DirectXAtlasTexture {
            #[cfg(feature = "compact-image-atlas")]
            trace_id: self.trace_id,
            id: AtlasTextureId {
                index: index.unwrap_or(texture_list.textures.len()) as u32,
                kind,
            },
            dedicated,
            is_image,
            byte_size,
            bytes_per_pixel,
            allocator: AtlasAllocator::new(device_size_to_etagere(size)),
            texture,
            view,
            live_atlas_keys: 0,
        };
        #[cfg(feature = "compact-image-atlas")]
        atlas_texture.trace("create");
        if let Some(ix) = index {
            texture_list.textures[ix] = Some(atlas_texture);
            texture_list.textures.get_mut(ix).unwrap().as_mut()
        } else {
            texture_list.textures.push(Some(atlas_texture));
            texture_list.textures.last_mut().unwrap().as_mut()
        }
    }

    fn texture(&self, id: AtlasTextureId) -> Option<&DirectXAtlasTexture> {
        let textures = match id.kind {
            AtlasTextureKind::Monochrome => &self.monochrome_textures,
            AtlasTextureKind::Polychrome => &self.polychrome_textures,
            AtlasTextureKind::Subpixel => &self.subpixel_textures,
        };
        textures.textures.get(id.index as usize)?.as_ref()
    }
}

impl DirectXAtlasTexture {
    fn allocate(&mut self, size: Size<DevicePixels>) -> Option<AtlasTile> {
        if !self.dedicated && self.live_atlas_keys >= MAX_PACKED_TILES_PER_TEXTURE {
            return None;
        }
        let allocation = self.allocator.allocate(device_size_to_etagere(size))?;
        let tile = AtlasTile {
            texture_id: self.id,
            tile_id: allocation.id.into(),
            bounds: Bounds {
                origin: etagere_point_to_device(allocation.rectangle.min),
                size,
            },
            padding: 0,
        };
        self.live_atlas_keys += 1;
        Some(tile)
    }

    fn upload(
        &self,
        device_context: &ID3D11DeviceContext,
        bounds: Bounds<DevicePixels>,
        bytes: &[u8],
    ) {
        // `UpdateSubresource` reads `row_pitch * height` bytes from `bytes` based on the
        // `D3D11_BOX` below. If the caller hands us a slice shorter than that, the driver would
        // over-read past the end of the source buffer (potentially by multiple megabytes), so bail
        // out instead. This is a first-insert path rather than a per-frame one, so the check is
        // effectively free.
        let row_bytes = bounds.size.width.to_bytes(self.bytes_per_pixel as u8) as usize;
        let expected = row_bytes * bounds.size.height.0.max(0) as usize;
        if bytes.len() < expected {
            log::error!(
                "DirectXAtlasTexture::upload: source slice is {} bytes but the {}x{} region \
                 requires {} bytes; skipping upload to avoid a driver over-read",
                bytes.len(),
                bounds.size.width.0,
                bounds.size.height.0,
                expected,
            );
            return;
        }
        unsafe {
            device_context.UpdateSubresource(
                &self.texture,
                0,
                Some(&D3D11_BOX {
                    left: bounds.left().0 as u32,
                    top: bounds.top().0 as u32,
                    front: 0,
                    right: bounds.right().0 as u32,
                    bottom: bounds.bottom().0 as u32,
                    back: 1,
                }),
                bytes.as_ptr() as _,
                bounds.size.width.to_bytes(self.bytes_per_pixel as u8),
                0,
            );
        }
    }

    fn decrement_ref_count(&mut self) {
        self.live_atlas_keys -= 1;
    }

    fn is_unreferenced(&mut self) -> bool {
        self.live_atlas_keys == 0
    }
}

fn device_size_to_etagere(size: Size<DevicePixels>) -> etagere::Size {
    etagere::Size::new(size.width.into(), size.height.into())
}

fn etagere_point_to_device(value: etagere::Point) -> Point<DevicePixels> {
    Point {
        x: DevicePixels::from(value.x),
        y: DevicePixels::from(value.y),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{ImageId, RenderImageParams};
    use std::borrow::Cow;
    use windows::Win32::{
        Foundation::HMODULE,
        Graphics::{
            Direct3D::D3D_DRIVER_TYPE_WARP,
            Direct3D11::{D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice},
        },
    };

    fn create_atlas() -> DirectXAtlas {
        let mut device: Option<ID3D11Device> = None;
        let mut device_context: Option<ID3D11DeviceContext> = None;
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_WARP,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut device_context),
            )
        }
        .expect("failed to create a WARP Direct3D 11 device");
        DirectXAtlas::new(
            &device.expect("D3D11CreateDevice returned no device"),
            &device_context.expect("D3D11CreateDevice returned no device context"),
        )
    }

    fn make_image_key(image_id: usize) -> AtlasKey {
        AtlasKey::Image(RenderImageParams {
            image_id: ImageId(image_id),
            frame_index: 0,
        })
    }

    fn insert_tile(atlas: &DirectXAtlas, key: AtlasKey, size: Size<DevicePixels>) -> AtlasTile {
        atlas
            .get_or_insert_with(key, &mut || {
                let byte_count = (size.width.0 as usize) * (size.height.0 as usize) * 4;
                Ok(Some((size, Cow::Owned(vec![0u8; byte_count]))))
            })
            .expect("allocation should succeed")
            .expect("callback returns Some")
    }

    #[test]
    fn image_tiles_share_a_row_and_taller_images_still_fit() {
        let atlas = create_atlas();
        let size = Size {
            width: DevicePixels(256),
            height: DevicePixels(256),
        };
        let id = insert_tile(&atlas, make_image_key(0), size).texture_id;
        let bytes = if cfg!(feature = "compact-image-atlas") {
            1024 * 256 * 4
        } else {
            1024 * 1024 * 4
        };
        assert_eq!(atlas.texture_bytes(id), bytes);
        for i in 1..4 {
            assert_eq!(insert_tile(&atlas, make_image_key(i), size).texture_id, id);
        }
        let tall = Size {
            height: DevicePixels(257),
            ..size
        };
        let other = insert_tile(&atlas, make_image_key(4), tall).texture_id;
        if cfg!(feature = "compact-image-atlas") {
            assert_eq!(atlas.texture_bytes(other), 1024 * 512 * 4);
            assert_ne!(id, other);
            for i in 0..4 {
                atlas.remove(&make_image_key(i));
            }
            assert!(atlas.get_texture_view(id).is_none());
            assert!(atlas.get_texture_view(other).is_some());
        } else {
            assert_eq!(atlas.texture_bytes(other), 1024 * 1024 * 4);
        }
    }

    #[cfg(feature = "compact-image-atlas")]
    #[test]
    fn compact_pages_pack_then_grow_by_kind_and_content() {
        let atlas = create_atlas();
        let mut state = atlas.state.borrow_mut();
        let backend = &mut state.backend;
        use AtlasTextureKind::*;
        for (kind, image, height, bpp) in [
            (Polychrome, true, 512, 4usize),
            (Polychrome, false, 256, 4),
            (Monochrome, false, 256, 1),
            (Subpixel, false, 256, 4),
        ] {
            let size = Size {
                width: DevicePixels(512),
                height: DevicePixels(height),
            };
            let a = backend.allocate(size, kind, image).unwrap();
            let b = backend.allocate(size, kind, image).unwrap();
            let c = backend.allocate(size, kind, image).unwrap();
            assert_eq!(a.texture_id, b.texture_id);
            assert_ne!(a.texture_id, c.texture_id);
            assert_eq!(
                backend.texture_bytes(a.texture_id),
                1024 * height as usize * bpp
            );
            assert_eq!(backend.texture_bytes(c.texture_id), 1024 * 1024 * bpp);
        }
    }

    #[test]
    fn test_oversized_tiles_use_dedicated_exact_size_textures() {
        let atlas = create_atlas();

        let wide = Size {
            width: DevicePixels(1400),
            height: DevicePixels(300),
        };
        let small = Size {
            width: DevicePixels(32),
            height: DevicePixels(32),
        };

        let wide_key = make_image_key(1);
        let small_key = make_image_key(2);

        let wide_tile = insert_tile(&atlas, wide_key.clone(), wide);
        let small_tile = insert_tile(&atlas, small_key, small);

        assert_ne!(wide_tile.texture_id, small_tile.texture_id);
        atlas.remove(&wide_key);
        assert!(atlas.get_texture_view(wide_tile.texture_id).is_none());
        assert!(atlas.get_texture_view(small_tile.texture_id).is_some());
    }
}
