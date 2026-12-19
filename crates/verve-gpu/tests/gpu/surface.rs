use verve_gpu::surface::{MAX_SURFACE_SIDE, OffscreenSurface, SurfaceAlpha};
use verve_gpu::{GpuErrorKind, request_adapter, request_device, wgpu};

#[test]
fn offscreen_surface_enforces_size_bounds_and_state_transitions() {
    let mut surface = OffscreenSurface::new(
        0,
        16,
        wgpu::TextureFormat::Rgba8Unorm,
        wgpu::TextureUsages::RENDER_ATTACHMENT,
        SurfaceAlpha::Opaque,
    );
    assert!(!surface.has_valid_size());
    assert!(!surface.is_dirty());

    surface.resize(16, 0);
    assert!(!surface.has_valid_size());
    assert!(surface.is_dirty());

    // Exact maximum side is allowed when total pixels fit budget.
    surface.resize(MAX_SURFACE_SIDE, MAX_SURFACE_SIDE);
    assert!(surface.has_valid_size());

    // Exceeding maximum side is rejected.
    surface.resize(MAX_SURFACE_SIDE + 1, 1);
    assert!(!surface.has_valid_size());

    // Valid dimensions mark dirty once; repeating same dimensions does not re-dirty.
    surface.resize(32, 24);
    assert!(surface.has_valid_size());
    surface.clear_dirty();
    surface.resize(32, 24);
    assert!(!surface.is_dirty());

    // Identical configure call is a no-op; changing alpha or format marks dirty.
    surface.configure(
        wgpu::TextureFormat::Rgba8Unorm,
        wgpu::TextureUsages::RENDER_ATTACHMENT,
        SurfaceAlpha::Opaque,
    );
    assert!(!surface.is_dirty());
    surface.configure(
        wgpu::TextureFormat::Bgra8Unorm,
        wgpu::TextureUsages::RENDER_ATTACHMENT,
        SurfaceAlpha::Premultiplied,
    );
    assert!(surface.is_dirty());
    assert_eq!(surface.format(), wgpu::TextureFormat::Bgra8Unorm);
    assert_eq!(surface.alpha(), SurfaceAlpha::Premultiplied);

    surface.unconfigure();
    assert!(!surface.is_dirty());
    assert!(surface.texture().is_none());
}

#[test]
fn offscreen_surface_rejects_unsupported_readback_format_and_empty_surface() {
    let adapter = request_adapter(wgpu::PowerPreference::None, false).expect("adapter");
    let (device, _queue, _errors) =
        request_device(&adapter, &wgpu::DeviceDescriptor::default()).expect("device");

    // Unsupported readback format (depth texture) yields a validation error.
    let mut depth_surface = OffscreenSurface::new(
        4,
        4,
        wgpu::TextureFormat::Depth24Plus,
        wgpu::TextureUsages::RENDER_ATTACHMENT,
        SurfaceAlpha::Opaque,
    );
    assert!(depth_surface.ensure_texture(&device).is_some());
    let mut enc = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    let err = depth_surface
        .encode_readback_copy(&device, &mut enc)
        .err()
        .expect("depth format cannot be read back as RGBA8");
    assert_eq!(err.kind, GpuErrorKind::Validation);

    // Zero-sized surface never allocates a texture and returns None on readback copy.
    let mut zero_surface = OffscreenSurface::new(
        0,
        0,
        wgpu::TextureFormat::Rgba8Unorm,
        wgpu::TextureUsages::RENDER_ATTACHMENT,
        SurfaceAlpha::Premultiplied,
    );
    assert!(zero_surface.ensure_texture(&device).is_none());
    let ticket = zero_surface
        .encode_readback_copy(&device, &mut enc)
        .expect("no error for unallocated zero surface");
    assert!(ticket.is_none());
}
