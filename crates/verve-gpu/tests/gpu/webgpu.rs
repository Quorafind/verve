use verve_gpu::GpuErrorKind;
use verve_gpu::surface::SurfaceAlpha;
use verve_gpu::webgpu::descriptors::*;
use verve_gpu::webgpu::{BufferMapAccess, BufferMapState, WebGpuEngine};
use verve_gpu::wgpu;

fn init_device() -> (WebGpuEngine, u32) {
    let mut engine = WebGpuEngine::new();
    let adapter = engine
        .request_adapter(wgpu::PowerPreference::None, false)
        .expect("adapter");
    let device = engine
        .request_device(
            adapter,
            &DeviceRequestDesc {
                label: "test-device".into(),
                required_features: wgpu::Features::empty(),
                required_limits: None,
            },
        )
        .expect("device");
    (engine, device)
}

#[test]
fn invalid_handles_and_empty_error_scope_return_validation_errors() {
    let mut engine = WebGpuEngine::new();
    let bad_adapter = engine.request_device(
        999,
        &DeviceRequestDesc {
            label: String::new(),
            required_features: wgpu::Features::empty(),
            required_limits: None,
        },
    );
    assert_eq!(bad_adapter.unwrap_err().kind, GpuErrorKind::Validation);

    assert_eq!(
        engine.pop_error_scope(999).unwrap_err().kind,
        GpuErrorKind::Validation
    );
    assert_eq!(
        engine
            .create_command_encoder(999, String::new())
            .unwrap_err()
            .kind,
        GpuErrorKind::Validation
    );
    assert_eq!(
        engine
            .create_texture_view(999, &TextureViewDesc::default())
            .unwrap_err()
            .kind,
        GpuErrorKind::Validation
    );
    assert_eq!(
        engine.shader_compilation_info(999).unwrap_err().kind,
        GpuErrorKind::Validation
    );
    assert_eq!(
        engine.queue_submit(999, &[999]).unwrap_err().kind,
        GpuErrorKind::Validation
    );
    assert_eq!(
        engine.get_current_texture(77).unwrap_err().kind,
        GpuErrorKind::Validation
    );

    let (mut engine, device) = init_device();
    assert_eq!(
        engine.pop_error_scope(device).unwrap_err().kind,
        GpuErrorKind::Validation
    );
    assert_eq!(
        engine
            .configure_canvas(
                42,
                device,
                wgpu::TextureFormat::Rgba8Unorm,
                wgpu::TextureUsages::RENDER_ATTACHMENT,
                SurfaceAlpha::Opaque,
            )
            .unwrap_err()
            .kind,
        GpuErrorKind::Validation
    );
}

#[test]
fn buffer_mapping_state_machine_enforces_bounds_and_double_map_rejection() {
    let (mut engine, device) = init_device();
    let src = engine
        .create_buffer(
            device,
            &BufferDesc {
                label: "mapped-init-src".into(),
                size: 16,
                usage: wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: true,
            },
        )
        .expect("mapped src buffer");
    let dst = engine
        .create_buffer(
            device,
            &BufferDesc {
                label: "staging-dst".into(),
                size: 16,
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            },
        )
        .expect("staging dst buffer");
    assert!(matches!(
        engine.buffers[&src].map_state,
        BufferMapState::Mapped {
            access: BufferMapAccess::Write,
            offset: 0,
            size: 16
        }
    ));

    // Double-mapping while already mapped must fail.
    assert_eq!(
        engine
            .map_buffer(src, BufferMapAccess::Write, 0, Some(16))
            .unwrap_err()
            .kind,
        GpuErrorKind::Validation
    );
    // Out-of-range read_mapped_range fails even while mapped.
    assert_eq!(
        engine.read_mapped_range(src, 8, Some(16)).unwrap_err().kind,
        GpuErrorKind::Validation
    );

    // Commit writes at an 8-byte-aligned offset on unmap, then copy into staging buffer.
    let payload = [1u8, 2, 3, 4, 5, 6, 7, 8];
    engine
        .unmap_buffer(src, &[(8, &payload)])
        .expect("unmap commits writes");
    assert_eq!(engine.buffers[&src].map_state, BufferMapState::Unmapped);

    let enc = engine
        .create_command_encoder(device, "copy-enc".into())
        .expect("enc");
    engine
        .encoder_copy_buffer_to_buffer(enc, src, 0, dst, 0, 16)
        .expect("copy");
    let cb = engine
        .finish_command_encoder(enc, "copy-cb".into())
        .expect("finish");
    engine.queue_submit(device, &[cb]).expect("submit");

    // Reading while unmapped must fail.
    assert_eq!(
        engine.read_mapped_range(dst, 0, Some(8)).unwrap_err().kind,
        GpuErrorKind::Validation
    );
    // Out-of-bounds map_buffer must fail before touching wgpu.
    assert_eq!(
        engine
            .map_buffer(dst, BufferMapAccess::Read, 12, Some(8))
            .unwrap_err()
            .kind,
        GpuErrorKind::Validation
    );

    engine
        .map_buffer(dst, BufferMapAccess::Read, 0, Some(16))
        .expect("map for read");
    let (len, bytes) = engine.read_mapped_range(dst, 8, Some(8)).expect("read");
    assert_eq!(len, 8);
    assert_eq!(bytes, payload);

    // Destroying resets map state to Unmapped cleanly.
    engine.destroy_buffer(dst);
    assert_eq!(engine.buffers[&dst].map_state, BufferMapState::Unmapped);
    engine.destroy_buffer(src);
}

#[test]
fn incompatible_buffer_usage_is_captured_by_validation_error_scope() {
    let (mut engine, device) = init_device();
    engine.push_error_scope(device, wgpu::ErrorFilter::Validation);
    let _invalid = engine
        .create_buffer(
            device,
            &BufferDesc {
                label: "bad-usage".into(),
                size: 16,
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: false,
            },
        )
        .expect("handle registered");
    let err = engine
        .pop_error_scope(device)
        .expect("pop")
        .expect("incompatible MAP_READ|COPY_SRC usage must produce validation error");
    assert_eq!(err.kind, GpuErrorKind::Validation);
}

#[test]
fn encoder_finish_and_pass_end_state_transitions_and_oob_copy_validation() {
    let (mut engine, device) = init_device();
    let src = engine
        .create_buffer(
            device,
            &BufferDesc {
                label: "src".into(),
                size: 16,
                usage: wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: false,
            },
        )
        .expect("src");
    let dst = engine
        .create_buffer(
            device,
            &BufferDesc {
                label: "dst".into(),
                size: 8,
                usage: wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            },
        )
        .expect("dst");

    // 1. Finishing an encoder twice or recording after finish fails synchronously.
    let enc = engine
        .create_command_encoder(device, "enc".into())
        .expect("enc");
    let cpass = engine
        .begin_compute_pass(enc, "cp".into())
        .expect("begin compute pass");
    engine.cpass_end(cpass).expect("end compute pass");
    // Using a compute pass after end must fail.
    assert_eq!(
        engine
            .cpass_dispatch_workgroups(cpass, 1, 1, 1)
            .unwrap_err()
            .kind,
        GpuErrorKind::Validation
    );
    let cb = engine
        .finish_command_encoder(enc, "cb".into())
        .expect("finish");
    assert_eq!(
        engine
            .finish_command_encoder(enc, "cb2".into())
            .unwrap_err()
            .kind,
        GpuErrorKind::Validation
    );
    assert_eq!(
        engine
            .encoder_copy_buffer_to_buffer(enc, src, 0, dst, 0, 4)
            .unwrap_err()
            .kind,
        GpuErrorKind::Validation
    );
    engine.queue_submit(device, &[cb]).expect("submit empty cb");

    // 2. Out-of-bounds buffer copy is caught by a WebGPU validation error scope (no panic).
    engine.push_error_scope(device, wgpu::ErrorFilter::Validation);
    let oob_enc = engine
        .create_command_encoder(device, "oob".into())
        .expect("oob enc");
    engine
        .encoder_copy_buffer_to_buffer(oob_enc, src, 0, dst, 0, 16)
        .expect("encoded");
    let oob_cb = engine
        .finish_command_encoder(oob_enc, "oob-cb".into())
        .expect("finish oob");
    engine.queue_submit(device, &[oob_cb]).expect("submit oob");
    let captured = engine
        .pop_error_scope(device)
        .expect("pop error scope")
        .expect("wgpu must report validation error for OOB buffer copy");
    assert_eq!(captured.kind, GpuErrorKind::Validation);
    assert!(!captured.message.is_empty());
}

#[test]
fn invalid_wgsl_shader_reports_compilation_error_and_canvas_lifecycle_cleans_up() {
    let (mut engine, device) = init_device();

    // Invalid WGSL inside an error scope does not panic and reports diagnostics.
    engine.push_error_scope(device, wgpu::ErrorFilter::Validation);
    let bad_shader = engine
        .create_shader_module(device, "broken".into(), "@compute fn main( { broken !!!")
        .expect("shader handle created");
    let messages = engine
        .shader_compilation_info(bad_shader)
        .expect("compilation info");
    assert!(
        messages.iter().any(|m| m.kind == "error"),
        "expected compilation error diagnostic, got: {messages:?}"
    );
    let scope_err = engine.pop_error_scope(device).expect("pop");
    assert!(scope_err.is_some());

    // Canvas registration -> unconfigured rejection -> zero-size rejection -> resize -> cleanup.
    let ctx = 7;
    engine.register_canvas(ctx, 0, 0);
    assert_eq!(
        engine.get_current_texture(ctx).unwrap_err().kind,
        GpuErrorKind::Validation
    );
    engine
        .configure_canvas(
            ctx,
            device,
            wgpu::TextureFormat::Rgba8Unorm,
            wgpu::TextureUsages::RENDER_ATTACHMENT,
            SurfaceAlpha::Premultiplied,
        )
        .expect("configure");
    assert_eq!(
        engine.get_current_texture(ctx).unwrap_err().kind,
        GpuErrorKind::Validation
    );

    engine.resize_canvas(ctx, 8, 8);
    let tex1 = engine.get_current_texture(ctx).expect("tex1");
    let tex1_again = engine.get_current_texture(ctx).expect("tex1 cached");
    assert_eq!(tex1, tex1_again);
    assert!(engine.textures.contains_key(&tex1));

    // Resizing drops the old texture record and allocates a new one on next request.
    engine.resize_canvas(ctx, 16, 16);
    assert!(!engine.textures.contains_key(&tex1));
    let tex2 = engine.get_current_texture(ctx).expect("tex2");
    assert_ne!(tex1, tex2);

    // Unconfiguring and forgetting clean up all canvas texture records.
    engine.unconfigure_canvas(ctx);
    assert!(!engine.textures.contains_key(&tex2));
    assert_eq!(
        engine.get_current_texture(ctx).unwrap_err().kind,
        GpuErrorKind::Validation
    );
    engine.forget_canvas(ctx);
    assert!(!engine.canvases.contains_key(&ctx));

    // Device limits mapping and destruction lifecycle.
    let limits_map = WebGpuEngine::limits_entries(&engine.devices[&device].limits);
    assert!(limits_map["maxTextureDimension2D"] >= 2048);
    assert!(limits_map["maxBindGroups"] >= 4);
    engine.push_error_scope(device, wgpu::ErrorFilter::Validation);
    engine.destroy_device(device);
    assert!(engine.devices[&device].destroyed);
    assert!(engine.devices[&device].error_scopes.is_empty());
}
