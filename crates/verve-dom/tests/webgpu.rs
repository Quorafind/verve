//! End-to-end WebGPU JavaScript tests: `navigator.gpu`, compute shaders + buffer mapping,
//! render pipelines on `<canvas>`, `copyExternalImageToTexture`, error scopes, and canvas export.

#![cfg(feature = "gpu")]
#![allow(
    clippy::unwrap_used,
    reason = "test helpers unwrap fixtures directly; a failure is the test failing"
)]

mod common;

use common::{Page, on_page};
use verve_dom::Options;

fn page(html: &str) -> Page {
    let mut p = Page::new(Options::default());
    p.document
        .load_html(&mut p.runtime, "https://example.test/", html);
    p
}

fn eval_async(page: &mut Page, body: &str) -> String {
    let script = format!(
        "globalThis.__done = null; globalThis.__err = null;
         (async () => {{ {body} }})().then(
           v => {{ globalThis.__done = String(v); }},
           e => {{ globalThis.__err = String(e && e.stack ? e.stack : e); }}
         ); 'started'"
    );
    page.eval(&script);
    page.runtime.run_microtasks();
    let err = page.eval("globalThis.__err");
    assert_eq!(err, "null", "async JS error: {err}");
    page.eval("globalThis.__done")
}

#[test]
fn navigator_gpu_exposes_adapter_device_and_constants() {
    on_page(|| {
        let mut p = page("<!doctype html><body></body>");
        let out = eval_async(
            &mut p,
            "if (!navigator.gpu) throw new Error('missing navigator.gpu');
             const fmt = navigator.gpu.getPreferredCanvasFormat();
             const adapter = await navigator.gpu.requestAdapter();
             if (!adapter) throw new Error('no adapter');
             const device = await adapter.requestDevice({ label: 'main' });
             return [
               fmt === 'bgra8unorm' || fmt === 'rgba8unorm',
               adapter instanceof GPUAdapter,
               device instanceof GPUDevice,
               device.queue instanceof GPUQueue,
               device.label,
               device.limits.maxTextureDimension2D >= 2048,
               GPUBufferUsage.STORAGE === 128,
               GPUTextureUsage.RENDER_ATTACHMENT === 16,
               GPUShaderStage.COMPUTE === 4,
               GPUMapMode.READ === 1,
             ].join(',');",
        );
        assert_eq!(out, "true,true,true,true,main,true,true,true,true,true");
    });
}

#[test]
fn compute_shader_writes_storage_buffer_and_maps_back() {
    on_page(|| {
        let mut p = page("<!doctype html><body></body>");
        let out = eval_async(
            &mut p,
            "const adapter = await navigator.gpu.requestAdapter();
             const device = await adapter.requestDevice();
             const module = device.createShaderModule({ code: `
               @group(0) @binding(0) var<storage, read_write> buf: array<f32>;
               @compute @workgroup_size(4)
               fn main(@builtin(global_invocation_id) id: vec3<u32>) {
                 buf[id.x] = buf[id.x] * 3.0 + 2.0;
               }
             ` });
             const pipe = device.createComputePipeline({
               layout: 'auto',
               compute: { module, entryPoint: 'main' }
             });
             const storage = device.createBuffer({
               size: 16,
               usage: GPUBufferUsage.STORAGE | GPUBufferUsage.COPY_SRC,
               mappedAtCreation: true,
             });
             const mappedIn = storage.getMappedRange();
             new Float32Array(mappedIn).set([1, 2, 3, 4]);
             storage.unmap();
             const detachedAfterUnmap = mappedIn.byteLength === 0;
             const readback = device.createBuffer({
               size: 16,
               usage: GPUBufferUsage.COPY_DST | GPUBufferUsage.MAP_READ,
             });
             const bg = device.createBindGroup({
               layout: pipe.getBindGroupLayout(0),
               entries: [{ binding: 0, resource: { buffer: storage } }],
             });
             const enc = device.createCommandEncoder();
             const pass = enc.beginComputePass();
             pass.setPipeline(pipe);
             pass.setBindGroup(0, bg);
             pass.dispatchWorkgroups(1);
             pass.end();
             enc.copyBufferToBuffer(storage, 0, readback, 0, 16);
             device.queue.submit([enc.finish()]);
             await readback.mapAsync(GPUMapMode.READ);
             const result = Array.from(new Float32Array(readback.getMappedRange()));
             readback.unmap();
             return detachedAfterUnmap + ':' + result.join(',');",
        );
        assert_eq!(out, "true:5,8,11,14");
    });
}

#[test]
fn render_pipeline_paints_canvas_and_exports_to_frame_and_2d() {
    on_page(|| {
        let mut p = page(
            "<!doctype html><body><canvas id='gpu' width='16' height='16'></canvas><canvas id='c2d' width='16' height='16'></canvas></body>",
        );
        let out = eval_async(
            &mut p,
            "const canvas = document.getElementById('gpu');
             const ctx = canvas.getContext('webgpu');
             if (!(ctx instanceof GPUCanvasContext) || ctx.canvas !== canvas) {
               throw new Error('bad GPUCanvasContext');
             }
             const adapter = await navigator.gpu.requestAdapter();
             const device = await adapter.requestDevice();
             const format = navigator.gpu.getPreferredCanvasFormat();
             ctx.configure({ device, format, alphaMode: 'opaque' });
             const module = device.createShaderModule({ code: `
               @vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
                 var pos = array<vec2<f32>, 3>(
                   vec2<f32>(-1.0, -1.0),
                   vec2<f32>( 3.0, -1.0),
                   vec2<f32>(-1.0,  3.0)
                 );
                 return vec4<f32>(pos[i], 0.0, 1.0);
               }
               @fragment fn fs() -> @location(0) vec4<f32> {
                 return vec4<f32>(1.0, 0.25, 0.0, 1.0);
               }
             ` });
             const pipe = device.createRenderPipeline({
               layout: 'auto',
               vertex: { module, entryPoint: 'vs' },
               fragment: { module, entryPoint: 'fs', targets: [{ format }] },
             });
             const enc = device.createCommandEncoder();
             const pass = enc.beginRenderPass({
               colorAttachments: [{
                 view: ctx.getCurrentTexture().createView(),
                 clearValue: { r: 0, g: 0, b: 0, a: 1 },
                 loadOp: 'clear',
                 storeOp: 'store',
               }]
             });
             pass.setPipeline(pipe);
             pass.draw(3);
             pass.end();
             device.queue.submit([enc.finish()]);
             // Copy WebGPU canvas into a Canvas 2D context and verify pixels.
             const c2d = document.getElementById('c2d').getContext('2d');
             c2d.drawImage(canvas, 0, 0);
             const px = Array.from(c2d.getImageData(8, 8, 1, 1).data);
             const url = canvas.toDataURL();
             return px.join(',') + '|' + url.startsWith('data:image/png;base64,');",
        );
        let (px_str, ok_url) = out.split_once('|').unwrap();
        assert_eq!(ok_url, "true");
        let px: Vec<u8> = px_str.split(',').map(|s| s.parse().unwrap()).collect();
        assert_eq!(px[0], 255);
        assert!((63..=64).contains(&px[1]), "px={px:?}");
        assert_eq!(px[2], 0);
        assert_eq!(px[3], 255);

        // Also check Document snapshot exposes the committed CanvasFrame.
        let update = p.document.update();
        assert!(!update.snapshot.canvases.is_empty());
        let frame = update.snapshot.canvases.values().next().unwrap();
        assert_eq!((frame.width, frame.height), (16, 16));
        let center = (8 * 16 + 8) * 4;
        assert_eq!(frame.pixels[center], 255);
        assert!((63..=64).contains(&frame.pixels[center + 1]));
        assert_eq!(frame.pixels[center + 2], 0);
        assert_eq!(frame.pixels[center + 3], 255);
    });
}

#[test]
fn canvas_context_mode_locking_rejects_conflicting_contexts() {
    on_page(|| {
        let mut p =
            page("<!doctype html><body><canvas id='a'></canvas><canvas id='b'></canvas></body>");
        let out = p.eval(
            "const a = document.getElementById('a');
             const g1 = a.getContext('webgpu');
             const g2 = a.getContext('webgpu');
             const c2dAfterGpu = a.getContext('2d');
             const b = document.getElementById('b');
             const c2d = b.getContext('2d');
             const gpuAfter2d = b.getContext('webgpu');
             [g1 === g2, c2dAfterGpu === null, c2d !== null, gpuAfter2d === null].join(',');",
        );
        assert_eq!(out, "true,true,true,true");
    });
}

#[test]
fn copy_external_image_uploads_2d_canvas_into_webgpu_texture() {
    on_page(|| {
        let mut p = page(
            "<!doctype html><body><canvas id='src' width='4' height='4'></canvas><canvas id='dst' width='4' height='4'></canvas></body>",
        );
        let out = eval_async(
            &mut p,
            "const src = document.getElementById('src');
             const s2d = src.getContext('2d');
             s2d.fillStyle = '#0080ff';
             s2d.fillRect(0, 0, 4, 4);
             const dst = document.getElementById('dst');
             const ctx = dst.getContext('webgpu');
             const adapter = await navigator.gpu.requestAdapter();
             const device = await adapter.requestDevice();
             const format = 'rgba8unorm';
             ctx.configure({ device, format, alphaMode: 'opaque' });
             const tex = device.createTexture({
               size: [4, 4],
               format: 'rgba8unorm',
               usage: GPUTextureUsage.TEXTURE_BINDING | GPUTextureUsage.COPY_DST | GPUTextureUsage.RENDER_ATTACHMENT,
             });
             device.queue.copyExternalImageToTexture({ source: src }, { texture: tex }, [4, 4]);
             const sampler = device.createSampler({ magFilter: 'nearest', minFilter: 'nearest' });
             const module = device.createShaderModule({ code: `
               @group(0) @binding(0) var s: sampler;
               @group(0) @binding(1) var t: texture_2d<f32>;
               @vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
                 var pos = array<vec2<f32>, 3>(vec2(-1.0, -1.0), vec2(3.0, -1.0), vec2(-1.0, 3.0));
                 return vec4<f32>(pos[i], 0.0, 1.0);
               }
               @fragment fn fs() -> @location(0) vec4<f32> {
                 return textureSample(t, s, vec2<f32>(0.5, 0.5));
               }
             ` });
             const pipe = device.createRenderPipeline({
               layout: 'auto',
               vertex: { module, entryPoint: 'vs' },
               fragment: { module, entryPoint: 'fs', targets: [{ format }] },
             });
             const bg = device.createBindGroup({
               layout: pipe.getBindGroupLayout(0),
               entries: [
                 { binding: 0, resource: sampler },
                 { binding: 1, resource: tex.createView() },
               ],
             });
             const enc = device.createCommandEncoder();
             const pass = enc.beginRenderPass({
               colorAttachments: [{
                 view: ctx.getCurrentTexture().createView(),
                 loadOp: 'clear', storeOp: 'store',
               }],
             });
             pass.setPipeline(pipe);
             pass.setBindGroup(0, bg);
             pass.draw(3);
             pass.end();
             device.queue.submit([enc.finish()]);
             // Sample result back via Canvas2D drawImage.
             const check = new OffscreenCanvas(4, 4).getContext('2d');
             check.drawImage(dst, 0, 0);
             return Array.from(check.getImageData(2, 2, 1, 1).data).join(',');",
        );
        assert_eq!(out, "0,128,255,255");
    });
}

#[test]
fn error_scope_captures_validation_errors_without_panicking() {
    on_page(|| {
        let mut p = page("<!doctype html><body></body>");
        let out = eval_async(
            &mut p,
            "const adapter = await navigator.gpu.requestAdapter();
             const device = await adapter.requestDevice();
             device.pushErrorScope('validation');
             device.createShaderModule({ code: 'this is not valid wgsl @@@' });
             const err = await device.popErrorScope();
             return [err !== null, err instanceof GPUValidationError, err.message.length > 0].join(',');",
        );
        assert_eq!(out, "true,true,true");
    });
}
