//! WebGL/WebGPU 共用的 D3D12 画布导出。跨进程只传 NT 句柄和栅栏值。
//! 驱动不支持共享、导出槽耗尽或设备丢失时，调用方保留原画布用于软件绘制。

use std::os::windows::io::{AsHandle, BorrowedHandle, FromRawHandle, OwnedHandle};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use wgpu::hal::api::Dx12;
use windows::Win32::Foundation::GENERIC_ALL;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};

use crate::surface::SurfaceAlpha;

const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Bgra8Unorm;
const MAX_SLOTS: usize = 4;

#[cfg(test)]
mod tests;

fn share(device: &ID3D12Device, object: &ID3D12DeviceChild) -> Option<OwnedHandle> {
    // SAFETY: 同一设备上的共享对象，不命名、不继承，句柄仅交给 OwnedHandle 一次。
    unsafe {
        let handle = device
            .CreateSharedHandle(object, None, GENERIC_ALL.0, None)
            .ok()?;
        Some(OwnedHandle::from_raw_handle(handle.0))
    }
}

struct Fence {
    gpu: ID3D12Fence,
    handle: OwnedHandle,
}

impl Fence {
    fn new(device: &ID3D12Device) -> Option<Self> {
        // SAFETY: 由创建纹理的同一个 D3D12 设备创建，0 表示尚无读写。
        let gpu: ID3D12Fence = unsafe { device.CreateFence(0, D3D12_FENCE_FLAG_SHARED).ok()? };
        let handle = share(device, &gpu)?;
        Some(Self { gpu, handle })
    }
}

/// 共享槽的只读租约。宿主完成最后一次绘制后回报 release 值，随后才能丢弃租约。
pub struct CanvasTexture {
    view: wgpu::TextureView,
    handle: OwnedHandle,
    ready: Fence,
    release: Fence,
    write: u64,
    read: AtomicU64,
}

impl CanvasTexture {
    pub fn texture_handle(&self) -> BorrowedHandle<'_> {
        self.handle.as_handle()
    }

    pub fn ready_handle(&self) -> BorrowedHandle<'_> {
        self.ready.handle.as_handle()
    }

    pub fn release_handle(&self) -> BorrowedHandle<'_> {
        self.release.handle.as_handle()
    }

    pub fn ready_value(&self) -> u64 {
        self.write
    }

    pub fn release_value(&self) -> u64 {
        self.read.load(Ordering::Acquire)
    }

    pub fn record_release(&self, value: u64) {
        self.read.fetch_max(value, Ordering::AcqRel);
    }

    fn reusable(&self) -> bool {
        // SAFETY: 仅查询仍由本槽持有的栅栏。设备移除返回 MAX，不能视为完成。
        let finished = unsafe { self.release.gpu.GetCompletedValue() };
        finished != u64::MAX && finished >= self.release_value()
    }

    fn new(device: &wgpu::Device, size: wgpu::Extent3d) -> Option<Self> {
        // SAFETY: 仅克隆设备引用，不接管或销毁 wgpu 的原生对象。
        let raw = unsafe { device.as_hal::<Dx12>()? }.raw_device().clone();
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            CreationNodeMask: 1,
            VisibleNodeMask: 1,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: u64::from(size.width),
            Height: size.height,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
            ..Default::default()
        };
        let mut resource: Option<ID3D12Resource> = None;
        // SAFETY: 描述符与输出指针在整个调用期间有效，默认堆按系统规则清零。
        unsafe {
            raw.CreateCommittedResource(
                &heap,
                D3D12_HEAP_FLAG_SHARED,
                &desc,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut resource,
            )
            .ok()?;
        }
        let resource = resource?;
        let handle = share(&raw, &resource)?;
        let ready = Fence::new(&raw)?;
        let release = Fence::new(&raw)?;
        // SAFETY: 单层、单采样、单 mip，原生资源和描述符完全一致。由当前设备创建且
        // 初始化为 COMMON，首次提交先清屏再覆盖全图，提交前不会向外发布句柄。
        let texture = unsafe {
            let hal = wgpu::hal::dx12::Device::texture_from_raw(
                resource,
                FORMAT,
                wgpu::TextureDimension::D2,
                size,
                1,
                1,
            );
            device.create_texture_from_hal::<Dx12>(
                hal,
                &wgpu::TextureDescriptor {
                    label: Some("canvas-dxgi"),
                    size,
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: FORMAT,
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                    view_formats: &[],
                },
            )
        };
        Some(Self {
            view: texture.create_view(&Default::default()),
            handle,
            ready,
            release,
            write: 0,
            read: AtomicU64::new(0),
        })
    }
}

// 导出内部错误不能泄漏到网页自己的 WebGPU 错误栈。
fn checked<T>(device: &wgpu::Device, run: impl FnOnce() -> Option<T>) -> Option<T> {
    let oom = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
    let internal = device.push_error_scope(wgpu::ErrorFilter::Internal);
    let validation = device.push_error_scope(wgpu::ErrorFilter::Validation);
    let result = run();
    for scope in [validation, internal, oom] {
        if let Some(err) = pollster::block_on(scope.pop()) {
            if std::env::var_os("VERVE_VIDEO_TRACE").is_some() {
                eprintln!("[canvas-dxgi] {err}");
            }
            return None;
        }
    }
    result
}

pub(crate) struct Pool {
    size: wgpu::Extent3d,
    pipeline: wgpu::RenderPipeline,
    source: wgpu::BindGroup,
    slots: Vec<Arc<CanvasTexture>>,
}

impl Pool {
    pub(crate) fn new(
        device: &wgpu::Device,
        src: &wgpu::Texture,
        alpha: SurfaceAlpha,
    ) -> Option<Self> {
        // sRGB 采样会自动线性化，而画布导出要求保留原始编码。非常规格式留给软件路径。
        if !matches!(
            src.format(),
            wgpu::TextureFormat::Rgba8Unorm
                | wgpu::TextureFormat::Bgra8Unorm
                | wgpu::TextureFormat::Rgba16Float
        ) {
            return None;
        }
        let pipeline = checked(device, || {
            let module = device.create_shader_module(wgpu::include_wgsl!("dxgi.wgsl"));
            Some(
                device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some("canvas-to-dxgi"),
                    layout: None,
                    vertex: wgpu::VertexState {
                        module: &module,
                        entry_point: Some("fullscreen"),
                        compilation_options: Default::default(),
                        buffers: &[],
                    },
                    primitive: Default::default(),
                    depth_stencil: None,
                    multisample: Default::default(),
                    fragment: Some(wgpu::FragmentState {
                        module: &module,
                        entry_point: Some(match alpha {
                            SurfaceAlpha::Opaque => "opaque",
                            SurfaceAlpha::Premultiplied => "straight",
                        }),
                        compilation_options: Default::default(),
                        targets: &[Some(FORMAT.into())],
                    }),
                    multiview_mask: None,
                    cache: None,
                }),
            )
        })?;
        let source = checked(device, || {
            Some(device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("canvas-dxgi-source"),
                layout: &pipeline.get_bind_group_layout(0),
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(
                        &src.create_view(&Default::default()),
                    ),
                }],
            }))
        })?;
        Some(Self {
            size: src.size(),
            pipeline,
            source,
            slots: Vec::new(),
        })
    }

    fn acquire(&mut self, device: &wgpu::Device) -> Option<usize> {
        if let Some(i) = self
            .slots
            .iter()
            .position(|slot| Arc::strong_count(slot) == 1 && slot.reusable())
        {
            return Some(i);
        }
        if self.slots.len() == MAX_SLOTS {
            // 没有可用槽时不等待宿主。已归还但无法确认最后一次读完成的资源只能淘汰。
            let i = self
                .slots
                .iter()
                .position(|slot| Arc::strong_count(slot) == 1)?;
            self.slots.swap_remove(i);
        }
        let slot = checked(device, || CanvasTexture::new(device, self.size))?;
        self.slots.push(Arc::new(slot));
        Some(self.slots.len() - 1)
    }

    pub(crate) fn publish(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
    ) -> Option<Arc<CanvasTexture>> {
        let index = self.acquire(device)?;
        let slot = Arc::get_mut(&mut self.slots[index])?;
        let value = slot.write.checked_add(1)?;
        checked(device, || {
            let mut encoder = device.create_command_encoder(&Default::default());
            {
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &slot.view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    ..Default::default()
                });
                pass.set_pipeline(&self.pipeline);
                pass.set_bind_group(0, &self.source, &[]);
                pass.draw(0..3, 0..1);
            }
            // wgpu-hal 的 DX12 后端将 PRESENT 映射到 COMMON。通过跟踪器转换，
            // 让下一次复用与宿主读完后归还的状态一致。
            encoder.transition_resources(
                std::iter::empty(),
                std::iter::once(wgpu::TextureTransition {
                    texture: slot.view.texture(),
                    selector: None,
                    state: wgpu::TextureUses::PRESENT,
                }),
            );
            queue.submit(Some(encoder.finish()));
            Some(())
        })?;
        // SAFETY: 用提交绘制的同一队列发信号，跨进程消费者在等待 ready 之前不会读取。
        unsafe {
            queue
                .as_hal::<Dx12>()?
                .as_raw()
                .Signal(&slot.ready.gpu, value)
                .ok()?
        };
        slot.write = value;
        Some(Arc::clone(&self.slots[index]))
    }
}
