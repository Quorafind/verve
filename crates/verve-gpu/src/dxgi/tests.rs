//! 在与生产者不同的 D3D11 设备上打开纹理和双栅栏，模拟 GPUI 的宿主采样。

use std::os::windows::io::AsRawHandle;

use windows::Win32::Foundation::HANDLE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIAdapter, IDXGIFactory4};
use windows::core::Interface;

use super::*;
use crate::webgl::{WebGlContext, constants::COLOR_BUFFER_BIT, state::WebGlAttributes};
use crate::webgpu::{
    WebGpuEngine,
    descriptors::{DeviceRequestDesc, TexelCopyTextureDesc},
};

fn capture(device: &wgpu::Device, frame: &CanvasTexture) -> windows::core::Result<Vec<u8>> {
    // SAFETY: 在生产者的适配器上创建设备，句柄借用时间由 frame 保证，
    // D3D11 的 Wait、Copy、Signal 在同一上下文上依序执行，映射仅在 CPU 读时有效。
    unsafe {
        let luid = device
            .as_hal::<Dx12>()
            .expect("DX12")
            .raw_device()
            .GetAdapterLuid();
        let factory: IDXGIFactory4 = CreateDXGIFactory1()?;
        let adapter: IDXGIAdapter = factory.EnumAdapterByLuid(luid)?;
        let mut d = None;
        let mut c = None;
        D3D11CreateDevice(
            &adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            Default::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut d),
            None,
            Some(&mut c),
        )?;
        let d: ID3D11Device5 = d.expect("D3D11 device").cast()?;
        let c: ID3D11DeviceContext4 = c.expect("D3D11 context").cast()?;
        let texture: ID3D11Texture2D =
            d.OpenSharedResource1(HANDLE(frame.texture_handle().as_raw_handle()))?;
        let mut ready: Option<ID3D11Fence> = None;
        let mut release: Option<ID3D11Fence> = None;
        d.OpenSharedFence(HANDLE(frame.ready_handle().as_raw_handle()), &mut ready)?;
        d.OpenSharedFence(HANDLE(frame.release_handle().as_raw_handle()), &mut release)?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        texture.GetDesc(&mut desc);
        assert_eq!(desc.Format, DXGI_FORMAT_B8G8R8A8_UNORM);
        let mut staging = None;
        d.CreateTexture2D(
            &D3D11_TEXTURE2D_DESC {
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                MiscFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                ..desc
            },
            None,
            Some(&mut staging),
        )?;
        let staging = staging.expect("staging");
        c.Wait(&ready.expect("ready"), frame.ready_value())?;
        c.CopyResource(&staging, &texture);
        let value = frame.release_value() + 1;
        c.Signal(&release.expect("release"), value)?;
        frame.record_release(value);
        c.Flush();
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        c.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
        let mut result = vec![];
        for y in 0..desc.Height as usize {
            let row = mapped.pData.cast::<u8>().add(y * mapped.RowPitch as usize);
            result.extend_from_slice(std::slice::from_raw_parts(row, desc.Width as usize * 4));
        }
        c.Unmap(&staging, 0);
        Ok(result)
    }
}

#[test]
#[ignore = "需要 Windows D3D12、D3D11.4 和支持共享纹理的适配器"]
fn webgl_lease_exhaustion_preserves_pixels_and_dirty_state() {
    for gl2 in [false, true] {
        let mut gl = WebGlContext::new(gl2, 2, 2, WebGlAttributes::default()).expect("webgl");
        let gpu = gl.ensure_gpu().expect("WebGL device");
        eprintln!("WebGL {}: {}", if gl2 { 2 } else { 1 }, gpu.adapter_name);
        // 不同驱动将 0.5 清屏为 127 或 128，以同设备的软件读回为逐字节基线。
        gl.state.clear_color = [0.25, 0., 0.5, 0.5];
        gl.clear(COLOR_BUFFER_BIT);
        let mut baseline = [0; 16];
        gl.readback_into_bgra_strided(&mut baseline, 8)
            .expect("readback")
            .expect("clear");
        assert_eq!(&baseline[..2], &[255, 0]);
        let mut held = vec![];
        for i in 0..MAX_SLOTS {
            gl.clear(COLOR_BUFFER_BIT);
            let frame = gl.export_dxgi().expect("free export slot");
            assert!(gl.dirty_size().is_none());
            assert_eq!(frame.ready_value(), 1);
            if i == 0 {
                assert_eq!(capture(&gpu.device, &frame).expect("read DXGI"), baseline);
                frame.record_release(0);
                assert_eq!(frame.release_value(), 1);
            }
            held.push(frame);
        }
        gl.state.clear_color = [0., 1., 0., 1.];
        gl.clear(COLOR_BUFFER_BIT);
        assert!(gl.export_dxgi().is_none());
        assert_eq!(gl.dirty_size(), Some((2, 2)));
        assert_eq!(
            gl.readback(false).expect("read").expect("fallback").2,
            [0, 255, 0, 255].repeat(4)
        );

        let first = held.remove(0);
        let handle = first.texture_handle().as_raw_handle();
        drop(first);
        gl.clear(COLOR_BUFFER_BIT);
        let next = gl.export_dxgi().expect("reuse completed slot");
        assert_eq!(next.texture_handle().as_raw_handle(), handle);
        assert_eq!((next.ready_value(), next.release_value()), (2, 1));
        assert_eq!(
            capture(&gpu.device, &next).expect("reused read"),
            [0, 255, 0, 255].repeat(4)
        );
        next.record_release(u64::MAX);
        drop(next);
        gl.clear(COLOR_BUFFER_BIT);
        let replaced = gl.export_dxgi().expect("replace unusable slot");
        assert_eq!(replaced.ready_value(), 1);
        gl.detach_presentation();
        let restored = gl.export_dxgi().expect("reattach without new draws");
        assert_ne!(
            replaced.texture_handle().as_raw_handle(),
            restored.texture_handle().as_raw_handle()
        );
        assert_eq!(
            capture(&gpu.device, &restored).expect("reattached WebGL"),
            [0, 255, 0, 255].repeat(4)
        );
        gl.resize(4, 2);
        gl.clear(COLOR_BUFFER_BIT);
        assert!(gl.export_dxgi().is_some());
        assert_eq!(
            capture(&gpu.device, &held[0]).expect("prior lease"),
            baseline
        );
    }
}

#[test]
#[ignore = "需要 Windows D3D12、D3D11.4 和支持共享纹理的适配器"]
fn webgpu_bgra_order_orientation_and_opaque_alpha() {
    let mut engine = WebGpuEngine::new();
    let adapter = engine
        .request_adapter(Default::default(), false)
        .expect("DX12 adapter");
    let device = engine
        .request_device(
            adapter,
            &DeviceRequestDesc {
                label: "DXGI test".into(),
                required_features: wgpu::Features::empty(),
                required_limits: None,
            },
        )
        .expect("WebGPU device");
    engine.register_canvas(7, 2, 2);
    engine
        .configure_canvas(
            7,
            device,
            FORMAT,
            wgpu::TextureUsages::COPY_DST,
            SurfaceAlpha::Opaque,
        )
        .expect("configure");
    let texture = engine.get_current_texture(7).expect("canvas texture");
    let dest = TexelCopyTextureDesc {
        texture,
        mip_level: 0,
        origin: wgpu::Origin3d::ZERO,
        aspect: wgpu::TextureAspect::All,
    };
    let layout = wgpu::TexelCopyBufferLayout {
        offset: 0,
        bytes_per_row: Some(8),
        rows_per_image: None,
    };
    let extent = wgpu::Extent3d {
        width: 2,
        height: 2,
        depth_or_array_layers: 1,
    };
    let pixels = [1, 2, 3, 0, 4, 5, 6, 32, 7, 8, 9, 16, 10, 11, 12, 255];
    engine
        .queue_write_texture(device, &dest, &pixels, layout, extent)
        .expect("write");
    let frame = engine.export_canvas_dxgi(7).expect("shared canvas");
    assert!(engine.export_canvas_dxgi(7).is_none());
    assert_eq!(
        capture(&engine.devices[&device].device, &frame).expect("read DXGI"),
        [1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255, 10, 11, 12, 255]
    );
    engine.detach_presentation(7);
    let restored = engine
        .export_canvas_dxgi(7)
        .expect("reattach without submitting");
    assert_eq!(
        capture(&engine.devices[&device].device, &restored).expect("reattached WebGPU"),
        [1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255, 10, 11, 12, 255]
    );
    engine
        .queue_write_texture(device, &dest, &pixels, layout, extent)
        .expect("update");
    engine.destroy_device(device);
    assert!(engine.export_canvas_dxgi(7).is_none());
    assert_eq!(engine.dirty_canvas_sizes(), [(7, 2, 2)]);
}
