//! End-to-end `verve-browser` integration smoke test verifying WebGPU and WebGL2 canvases reach
//! the display list and `ImageTable` through `TabSession` + `PageLayout` + `PageImages`.

#![allow(
    clippy::unwrap_used,
    reason = "integration tests unwrap fixture handles directly"
)]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use verve_browser::cookies::BrowserCookies;
use verve_browser::page_guest::{TabInit, TabSession};
use verve_layout::HeadlessMeasurer;

const GPU_DEMO_HTML: &str = r#"<!doctype html>
<html>
<head>
  <meta charset="utf-8">
  <title>GPU Smoke</title>
  <style>
    body { margin: 20px; background: #141820; color: #f0f4f8; font-family: sans-serif; }
    .row { display: flex; gap: 20px; margin-top: 12px; }
    canvas { display: block; border: 2px solid #556; }
  </style>
</head>
<body>
  <h1>Verve WebGPU + WebGL2</h1>
  <div id="status">init</div>
  <div class="row">
    <canvas id="wgpu" width="240" height="180"></canvas>
    <canvas id="gl2" width="240" height="180"></canvas>
  </div>
  <script>
    (function runWebGL2() {
      const gl = document.getElementById('gl2').getContext('webgl2');
      const vs = `#version 300 es
        layout(location = 0) in vec2 aPos;
        layout(location = 1) in vec3 aCol;
        out vec3 vCol;
        void main() { vCol = aCol; gl_Position = vec4(aPos, 0.0, 1.0); }
      `;
      const fs = `#version 300 es
        precision highp float;
        in vec3 vCol;
        out vec4 outCol;
        void main() { outCol = vec4(vCol, 1.0); }
      `;
      const prog = gl.createProgram();
      for (const [t, s] of [[gl.VERTEX_SHADER, vs], [gl.FRAGMENT_SHADER, fs]]) {
        const sh = gl.createShader(t);
        gl.shaderSource(sh, s);
        gl.compileShader(sh);
        gl.attachShader(prog, sh);
      }
      gl.linkProgram(prog);
      gl.useProgram(prog);
      const buf = gl.createBuffer();
      gl.bindBuffer(gl.ARRAY_BUFFER, buf);
      gl.bufferData(gl.ARRAY_BUFFER, new Float32Array([
         0.0,  0.75, 1.0, 0.2, 0.3,
        -0.75,-0.65, 0.2, 0.9, 0.4,
         0.75,-0.65, 0.2, 0.5, 1.0,
      ]), gl.STATIC_DRAW);
      gl.enableVertexAttribArray(0);
      gl.vertexAttribPointer(0, 2, gl.FLOAT, false, 20, 0);
      gl.enableVertexAttribArray(1);
      gl.vertexAttribPointer(1, 3, gl.FLOAT, false, 20, 8);
      gl.viewport(0, 0, 240, 180);
      gl.clearColor(0.08, 0.1, 0.16, 1.0);
      gl.clear(gl.COLOR_BUFFER_BIT);
      gl.drawArrays(gl.TRIANGLES, 0, 3);
      window.__glDone = true;
    })();

    (async function runWebGPU() {
      const canvas = document.getElementById('wgpu');
      const ctx = canvas.getContext('webgpu');
      const adapter = await navigator.gpu.requestAdapter();
      const device = await adapter.requestDevice();
      const format = navigator.gpu.getPreferredCanvasFormat();
      ctx.configure({ device, format, alphaMode: 'opaque' });
      const module = device.createShaderModule({ code: `
        struct VsOut { @builtin(position) pos: vec4<f32>, @location(0) col: vec3<f32> };
        @vertex fn vs(@builtin(vertex_index) i: u32) -> VsOut {
          var p = array<vec2<f32>, 3>(vec2(0.0, 0.75), vec2(-0.75, -0.65), vec2(0.75, -0.65));
          var c = array<vec3<f32>, 3>(vec3(1.0, 0.85, 0.1), vec3(0.95, 0.2, 0.6), vec3(0.1, 0.85, 0.95));
          return VsOut(vec4<f32>(p[i], 0.0, 1.0), c[i]);
        }
        @fragment fn fs(in: VsOut) -> @location(0) vec4<f32> {
          return vec4<f32>(in.col, 1.0);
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
          clearValue: { r: 0.05, g: 0.12, b: 0.14, a: 1.0 },
          loadOp: 'clear',
          storeOp: 'store',
        }],
      });
      pass.setPipeline(pipe);
      pass.draw(3);
      pass.end();
      device.queue.submit([enc.finish()]);
      document.getElementById('status').textContent = 'done';
      window.__gpuDone = true;
    })();
  </script>
</body>
</html>"#;

fn serve_html(html: &'static str) -> (String, Arc<AtomicBool>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    std::thread::spawn(move || {
        while !flag.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let mut buf = [0u8; 1024];
                    let _ = stream.read(&mut buf);
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        html.len(),
                        html
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    (format!("http://127.0.0.1:{}/", addr.port()), stop)
}

#[test]
fn renders_webgpu_and_webgl2_canvases_end_to_end() {
    let (url, stop) = serve_html(GPU_DEMO_HTML);
    let mut tab = TabSession::new(TabInit {
        id: 1,
        url,
        viewport: (800., 400., 1.),
        dark: false,
        visible: true,
        measurer: Arc::new(HeadlessMeasurer),
        cookies: BrowserCookies::new(),
        remote_fonts: false,
        wake: Arc::new(|| {}),
    });

    let mut latest_list = None;
    let mut latest_images = Arc::new(verve_layout::ImageTable::default());
    let mut latest_videos = Arc::new(verve_page::VideoFrameTable::default());
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(10) {
        let (view, _) = tab.poll();
        if let Some(v) = view {
            if let Some(list) = v.display_list {
                latest_list = Some(list);
            }
            latest_images = v.images;
            latest_videos = v.videos;
        }
        if !tab.is_loading() && latest_images.len() >= 2 {
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }

    let status = tab
        .eval_blocking(
            "String(window.__glDone) + ',' + String(window.__gpuDone)".into(),
            Duration::from_secs(2),
        )
        .unwrap();
    assert_eq!(status, "true,true");
    assert!(
        latest_images.len() >= 2,
        "expected both WebGPU and WebGL2 canvases in ImageTable, got {}",
        latest_images.len()
    );
    let list = latest_list.expect("display list produced");
    if let Ok(path) = std::env::var("VERVE_GPU_DEMO_PNG") {
        verve_webview::screenshot::write_with_videos(
            &PathBuf::from(&path),
            &list,
            &latest_images,
            &latest_videos,
            (800, 400),
            Some([1., 1., 1., 1.]),
        )
        .unwrap();
    }
    stop.store(true, Ordering::Relaxed);
}

#[test]
#[ignore = "live network check against https://ai-killchain.airwars.org/"]
fn live_airwars_threejs_smoke() {
    let mut tab = TabSession::new(TabInit {
        id: 1,
        url: "https://ai-killchain.airwars.org/".into(),
        viewport: (1280., 800., 1.),
        dark: false,
        visible: true,
        measurer: Arc::new(HeadlessMeasurer),
        cookies: BrowserCookies::new(),
        remote_fonts: false,
        wake: Arc::new(|| {}),
    });

    let mut latest_list = None;
    let mut latest_images = Arc::new(verve_layout::ImageTable::default());
    let mut latest_videos = Arc::new(verve_page::VideoFrameTable::default());
    let start = Instant::now();
    let mut settled_at: Option<Instant> = None;
    let mut frame_ticks = 0u32;
    while start.elapsed() < Duration::from_secs(30) {
        let (view, _) = tab.poll();
        if let Some(v) = view {
            if let Some(list) = v.display_list {
                latest_list = Some(list);
            }
            latest_images = v.images;
            latest_videos = v.videos;
        }
        let now = start.elapsed().as_secs_f64() * 1000.0;
        let _ = tab.send_input(verve_page::PageInput::Frame { now });
        if !tab.is_loading() && latest_list.is_some() {
            let since = *settled_at.get_or_insert_with(Instant::now);
            frame_ticks += 1;
            if since.elapsed() >= Duration::from_secs(4) && frame_ticks >= 40 {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    let diag = tab
        .eval_blocking(
            "(() => {
               const canvases = Array.from(document.querySelectorAll('canvas')).map(c => ({
                 w: c.width, h: c.height, cls: c.className,
                 parentCls: c.parentElement ? c.parentElement.className : '',
               }));
               const bodyText = (document.body ? document.body.innerText : '').slice(0, 600);
               return JSON.stringify({
                 title: document.title,
                 url: location.href,
                 canvases,
                 bodyText,
                 htmlLen: document.documentElement ? document.documentElement.innerHTML.length : 0,
               });
             })()"
                .into(),
            Duration::from_secs(10),
        )
        .unwrap_or_else(|e| format!("eval_err:{e}"));
    println!("AIRWARS DIAG: {diag}");
    println!(
        "AIRWARS STATS: elapsed_ms={} loading={} images={} display_items={}",
        start.elapsed().as_millis(),
        tab.is_loading(),
        latest_images.len(),
        latest_list.as_ref().map_or(0, |l| l.items.len()),
    );
    if let (Ok(path), Some(list)) = (std::env::var("VERVE_AIRWARS_PNG"), &latest_list) {
        verve_webview::screenshot::write_with_videos(
            &PathBuf::from(&path),
            list,
            &latest_images,
            &latest_videos,
            (1280, 800),
            Some([0., 0., 0., 1.]),
        )
        .unwrap();
        println!("WROTE SCREENSHOT: {path}");
    }
}
