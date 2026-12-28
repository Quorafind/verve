//! Verve 扩展。给本次 paint_image 临时注册一个外部 NV12 或 BGRA 纹理，
//! 仍由 GPUI 负责裁剪、圆角、批次排序和图像淘汰。
use std::cell::{Cell, RefCell};
use std::os::windows::io::{AsRawHandle, BorrowedHandle};
use std::rc::Rc;
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use gpui::{
    AtlasKey, AtlasTextureId, AtlasTextureKind, AtlasTile, Bounds, Corners, DevicePixels, Pixels,
    RenderImage, RenderImageParams, Window, point, size,
};
use windows::Win32::{
    Foundation::HANDLE,
    Graphics::{
        Direct3D::D3D_SRV_DIMENSION_TEXTURE2D,
        Direct3D11::{
            D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC_0, D3D11_TEX2D_SRV,
            D3D11_TEXTURE2D_DESC, ID3D11Device, ID3D11Device5, ID3D11DeviceContext,
            ID3D11DeviceContext4, ID3D11Fence, ID3D11ShaderResourceView, ID3D11Texture2D,
        },
        Dxgi::Common::{
            DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_FORMAT_R8_UNORM,
            DXGI_FORMAT_R8G8_UNORM,
        },
    },
};
use windows::core::Interface;

#[derive(Clone, Copy)]
pub enum Format {
    Bgra,
    Nv12 { bt601: bool },
}

/// 租约存在期间，生产者不能复用此槽。最后一个租约释放后还要等 release 栅栏。
pub trait SharedVideo {
    fn seq(&self) -> u64;
    fn size(&self) -> (u32, u32);
    fn format(&self) -> Format;
    fn texture_handle(&self) -> BorrowedHandle<'_>;
    fn ready_handle(&self) -> BorrowedHandle<'_>;
    fn release_handle(&self) -> BorrowedHandle<'_>;
    fn ready_value(&self) -> u64;
    fn reserve_release(&self) -> u64;
    fn disable(&self);
}

pub(crate) struct Pending {
    params: RenderImageParams,
    frame: Rc<dyn SharedVideo>,
    alpha: f32,
    imported: Cell<bool>,
}

// Window::paint_image 同步查找图集。线程局部注册只在本次调用内有效，
// 不给普通图片添加全局锁，也不需要改动 GPUI 的 RenderImage 布局。
thread_local! {
    static ACTIVE: RefCell<Option<Rc<Pending>>> = const { RefCell::new(None) };
}

struct Restore(Option<Rc<Pending>>);

impl Drop for Restore {
    fn drop(&mut self) {
        ACTIVE.with(|active| active.replace(self.0.take()));
    }
}

pub(crate) fn pending(params: &RenderImageParams) -> Option<Rc<Pending>> {
    ACTIVE.with(|active| {
        active
            .borrow()
            .as_ref()
            .filter(|p| p.params == *params)
            .cloned()
    })
}

/// marker 是由 GPUI 分配 ID 的透明单像素图片，每个新帧独占一个 ID。
/// 返回 false 时调用方应按普通图片提交原帧（包括非 D3D11 测试窗口）。
pub fn paint(
    window: &mut Window,
    visible: Bounds<Pixels>,
    bounds: Bounds<Pixels>,
    radii: Corners<Pixels>,
    alpha: f32,
    marker: Arc<RenderImage>,
    frame: Rc<dyn SharedVideo>,
) -> bool {
    let pending = Rc::new(Pending {
        params: RenderImageParams {
            image_id: marker.id,
            frame_index: 0,
        },
        frame,
        alpha: alpha.clamp(0., 1.),
        imported: Cell::new(false),
    });
    let _restore = Restore(ACTIVE.with(|active| active.replace(Some(pending.clone()))));
    let result = window.paint_image(visible, bounds, radii, marker, 0, false);
    if let Err(error) = result {
        pending.frame.disable();
        trace(
            pending.frame.seq(),
            format_args!("fallback import {error:#}"),
        );
        return false;
    }
    if !pending.imported.get() {
        trace(pending.frame.seq(), format_args!("fallback inactive-atlas"));
        return false;
    }
    true
}

fn trace(seq: u64, event: std::fmt::Arguments<'_>) {
    if std::env::var_os("VERVE_VIDEO_TRACE").is_some() {
        eprintln!("[video gpui] seq={seq} {event}");
    }
}

// 外部纹理使用独立编号空间。绝不把 NT 句柄值当作缓存键，操作系统会复用句柄。
const EXTERNAL: u32 = 1 << 31;
// 与 shaders.hlsl 的彩色精灵着色器一致。
const NV12: u32 = 1 << 30;
const BT601: u32 = 1 << 29;
pub(crate) fn is_external(id: AtlasTextureId) -> bool {
    id.kind == AtlasTextureKind::Polychrome && id.index & EXTERNAL != 0
}

#[derive(Default)]
pub(crate) struct VideoAtlas {
    next: u32,
    entries: Vec<Rc<Imported>>,
}

impl VideoAtlas {
    pub(crate) fn insert(
        &mut self,
        pending: Rc<Pending>,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
    ) -> Result<AtlasTile> {
        let video = if let Some(existing) = self.entries.iter().find(|v| v.params == pending.params)
        {
            ensure!(
                Rc::ptr_eq(&existing.frame, &pending.frame),
                "video image ID reused by another frame"
            );
            existing
        } else {
            let flags = match pending.frame.format() {
                Format::Bgra => 0,
                Format::Nv12 { bt601 } => NV12 | if bt601 { BT601 } else { 0 },
            };
            let id = AtlasTextureId {
                index: EXTERNAL | flags | self.next,
                kind: AtlasTextureKind::Polychrome,
            };
            self.next = self.next.wrapping_add(1) & (BT601 - 1);
            let imported = Imported::open(&pending, id, device, context)?;
            self.entries.push(Rc::new(imported));
            self.entries.last().unwrap()
        };
        pending.imported.set(true);
        let (width, height) = video.frame.size();
        Ok(AtlasTile {
            texture_id: video.id,
            tile_id: gpui::TileId(0),
            // 外部纹理无图集留边，用这一字段携带 CSS 不透明度。裁剪子区域仍保留此值。
            padding: pending.alpha.to_bits(),
            bounds: Bounds {
                origin: point(DevicePixels(0), DevicePixels(0)),
                size: size(DevicePixels(width as i32), DevicePixels(height as i32)),
            },
        })
    }

    pub(crate) fn get(&self, id: AtlasTextureId) -> Option<Rc<Imported>> {
        self.entries.iter().find(|entry| entry.id == id).cloned()
    }

    pub(crate) fn texture_bytes(&self, id: AtlasTextureId) -> usize {
        self.get(id).map_or(0, |video| {
            let (w, h) = video.frame.size();
            let pixels = w as usize * h as usize;
            if video.uv.is_some() {
                pixels * 3 / 2
            } else {
                pixels * 4
            }
        })
    }

    pub(crate) fn remove_where(&mut self, predicate: &mut dyn FnMut(&AtlasKey) -> bool) {
        self.entries
            .retain(|video| !predicate(&AtlasKey::Image(video.params)));
    }

    pub(crate) fn clear(&mut self) {
        for video in self.entries.drain(..) {
            video.frame.disable();
            trace(video.frame.seq(), format_args!("fallback device-lost"));
        }
    }
}

pub(crate) struct Imported {
    params: RenderImageParams,
    id: AtlasTextureId,
    frame: Rc<dyn SharedVideo>,
    pub(crate) view: ID3D11ShaderResourceView,
    pub(crate) uv: Option<ID3D11ShaderResourceView>,
    context: ID3D11DeviceContext4,
    release: ID3D11Fence,
}

impl Imported {
    fn open(
        pending: &Pending,
        id: AtlasTextureId,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
    ) -> Result<Self> {
        let frame = &pending.frame;
        let device: ID3D11Device5 = device.cast()?;
        let context: ID3D11DeviceContext4 = context.cast()?;
        let fence = |handle: BorrowedHandle<'_>| -> Result<ID3D11Fence> {
            let mut value = None;
            // SAFETY: 句柄从当前帧借用，OpenSharedFence 为导入的对象持有独立引用。
            unsafe { device.OpenSharedFence(HANDLE(handle.as_raw_handle()), &mut value)? };
            value.context("missing shared D3D11 fence")
        };
        let ready = fence(frame.ready_handle())?;
        let release = fence(frame.release_handle())?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: OpenSharedResource1 验证句柄和接口，随后检查实际资源格式。
        let texture: ID3D11Texture2D =
            unsafe { device.OpenSharedResource1(HANDLE(frame.texture_handle().as_raw_handle()))? };
        unsafe { texture.GetDesc(&mut desc) };
        let nv12 = id.index & NV12 != 0;
        let expected = if nv12 {
            DXGI_FORMAT_NV12
        } else {
            DXGI_FORMAT_B8G8R8A8_UNORM
        };
        ensure!(
            desc.Format == expected
                && (desc.Width, desc.Height) == frame.size()
                && desc.ArraySize == 1
                && desc.MipLevels == 1
                && desc.SampleDesc.Count == 1,
            "invalid external video texture"
        );
        let plane = |format| -> Result<ID3D11ShaderResourceView> {
            let desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                Format: format,
                ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_SRV {
                        MostDetailedMip: 0,
                        MipLevels: 1,
                    },
                },
            };
            let mut view = None;
            // SAFETY: 单层 2D 纹理，NV12 的 R8 和 R8G8 视图分别选择 Y 和 UV 平面。
            unsafe { device.CreateShaderResourceView(&texture, Some(&desc), Some(&mut view))? };
            view.context("missing video SRV")
        };
        let (view, uv) = if nv12 {
            (
                plane(DXGI_FORMAT_R8_UNORM)?,
                Some(plane(DXGI_FORMAT_R8G8_UNORM)?),
            )
        } else {
            (plane(expected)?, None)
        };
        // SAFETY: Wait 只排入 GPU 队列，各次重绘在同一 immediate context 中按序执行。
        unsafe { context.Wait(&ready, frame.ready_value())? };
        Ok(Self {
            params: pending.params,
            id,
            frame: frame.clone(),
            view,
            uv,
            context,
            release,
        })
    }

    pub(crate) fn finish(&self, drawn: bool) {
        let value = self.frame.reserve_release();
        // SAFETY: draw 已排在同一上下文的 Signal 之前。每次绘制（包括重放）都更新
        // 消费完成值；出错时禁用槽，避免等待永远不会到达的栅栏值。
        let result = unsafe { self.context.Signal(&self.release, value) };
        if drawn && result.is_ok() {
            trace(
                self.frame.seq(),
                format_args!("draw shared release={value}"),
            );
        } else {
            self.frame.disable();
            trace(
                self.frame.seq(),
                format_args!("fallback draw={drawn} signal={result:?}"),
            );
        }
    }
}
