//! 用同一张本地网页对照 Rune 的软件绘制和 GPU 合成。
use super::{Renderer, Window, capture_with_renderer};

// 绿色 2×2 PNG 溢出蓝色容器，右半部分由红色矩形遮住。
// 复用标题栏脚本，收起侧栏后点击按钮，等待 DOM 同时更新标题和按钮底色。
const PAGE: &str = r#"<!doctype html><title>Layers</title>
<style>
html, body { margin:0; height:100%; background:#eff4ff }
div, img { position:absolute }
#clip { left:20px; top:20px; width:140px; height:100px; overflow:hidden; background:#2050c0 }
img { left:20px; top:20px; width:180px; height:60px }
#over { left:90px; top:60px; width:40px; height:80px; background:#dc2030 }
#leaf { left:210px; top:20px; width:120px; height:80px; background:#2050c0; border-radius:0 80px }
#text { left:20px; top:160px; color:black; font:32px/48px sans-serif }
#save { left:20px; top:260px; width:300px; height:160px; background:red }
</style>
<div id="clip"><img src="data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAIAAAD91JpzAAAAEElEQVR4nGMQ2RIARAwQCgAdvgRhu56OBQAAAABJRU5ErkJggg=="></div>
<div id="over"></div><div id="leaf"></div><div id="text">Rune GPU</div>
<div id="save" onclick="this.style.backgroundColor='rgb(128,40,200)';document.title='Saved'">Save</div>"#;

fn check_page(window: &Window) -> usize {
    assert!(window.element("page-title:Saved").is_some());
    let [left, top, ..] = window.rect("viewport");
    let pixel = |x: u32, y: u32| {
        let p = window
            .frame
            .get_pixel(left.round() as u32 + x, top.round() as u32 + y);
        [p[0], p[1], p[2]]
    };
    for (x, y, expected) in [
        (30, 30, [32, 80, 192]),    // 容器底色
        (60, 80, [20, 180, 80]),    // 图像
        (110, 80, [220, 32, 48]),   // 遮挡图像
        (190, 80, [239, 244, 255]), // 被裁掉的图像应露出页面底色
        (300, 30, [239, 244, 255]), // 非对称的 80px 圆角不能截到半高
        (270, 60, [32, 80, 192]),
        (60, 310, [128, 40, 200]), // 点击后的重绘
    ] {
        let rgb = pixel(x, y);
        assert!(
            rgb.into_iter()
                .zip(expected)
                .all(|(a, b)| a.abs_diff(b) <= 4),
            "page pixel ({x}, {y}): {rgb:?}, expected {expected:?}"
        );
    }
    // 字形边缘的采样位置可以不同，比较文字区域深色像素的覆盖量。
    let ink = (155..220)
        .flat_map(|y| (10..260).map(move |x| (x, y)))
        .filter(|&(x, y)| pixel(x, y).into_iter().all(|v| v < 128))
        .count();
    assert!(ink > 150, "missing page text: {ink} dark pixels");
    ink
}

#[test]
#[ignore = "需要可用的 Rune GPU 适配器"]
fn gpu_page_composition_matches_cpu_after_input() {
    let encoded: String = url::form_urlencoded::byte_serialize(PAGE.as_bytes()).collect();
    let url = format!("data:text/html,{}", encoded.replace('+', "%20"));
    let render = |renderer| {
        capture_with_renderer(
            [url.as_str()],
            Some("rune-titlebar.json"),
            (480, 600),
            None,
            renderer,
        )
    };
    let cpu = render(Renderer::Cpu);
    let gpu = render(Renderer::Gpu);
    // 独立渲染已经栅格化网页，CPU 窗口也按图块复用场景。
    assert_eq!(
        cpu.element("page-gpu-1").is_some(),
        cfg!(feature = "renderer-process")
    );
    assert!(gpu.element("page-gpu-1").is_some());
    assert_eq!(cpu.rect("viewport"), gpu.rect("viewport"));
    let baseline = check_page(&cpu);
    let actual = check_page(&gpu);
    assert!(
        baseline.abs_diff(actual) <= baseline / 5,
        "text coverage: CPU {baseline}, GPU {actual}"
    );
}

#[cfg(windows)]
#[test]
#[ignore = "需要 Windows Media Foundation、Rune GPU 和带 libx264 的 ffmpeg"]
fn gpu_video_advances_behind_clipped_page_content() {
    // 前 1/4 秒全黑，确保截图读到同一表面的后续帧。测试不联网、不使用外部视频。
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sample.mp4");
    let status = std::process::Command::new("ffmpeg")
        .args(["-v", "error", "-f", "lavfi", "-i", "color=blue:size=320x180:rate=24:duration=4",
            "-vf", "drawbox=x=0:y=0:w=160:h=180:color=red:t=fill,drawbox=color=black:t=fill:enable='lt(t,0.25)'",
            "-c:v", "libx264", "-pix_fmt", "yuv420p", "-movflags", "+faststart", "-an"])
        .arg(&path)
        .status()
        .expect("generate silent video");
    assert!(status.success());
    let sample = verve::encoding::base64(&std::fs::read(path).unwrap(), false);
    let html = format!(
        r#"<!doctype html><title>Video</title>
        <style>html,body{{margin:0;background:#efefef}}
        #clip{{position:absolute;left:30px;top:30px;width:280px;height:180px;border-radius:30px;overflow:hidden}}
        video{{position:absolute;left:-20px;top:0;width:320px;height:180px}}
        #front{{position:absolute;left:140px;top:48px;width:56px;height:48px;background:#ff00ff}}</style>
        <div id="clip"><video muted autoplay playsinline loop src="data:video/mp4;base64,{sample}"></video></div>
        <div id="front"></div><script>const v=document.querySelector("video");v.muted=true;v.play()</script>"#
    );
    let encoded: String = url::form_urlencoded::byte_serialize(html.as_bytes()).collect();
    let url = format!("data:text/html,{}", encoded.replace('+', "%20"));
    let render = |renderer| {
        capture_with_renderer(
            [url.as_str(), "--settle-ms", "1400"],
            None,
            (900, 540),
            None,
            renderer,
        )
    };
    let win = render(Renderer::Gpu);
    assert!(win.element("page-gpu-1").is_some());
    if cfg!(feature = "renderer-process") {
        assert!(
            win.trace.matches("[renderer-surface] import Video").count() > 4
                && win.trace.contains("[renderer-surface] release")
                && win.trace.contains("[rune-video] nv12 seq=")
                && !win.trace.contains("[video-texture] readback")
                && !win.trace.contains("[video-texture] software")
                && !win.trace.contains("[rune-video] shared-copy")
                && !win.trace.contains("[rune-video] bytes")
                && !win.trace.contains("[rune-video] fallback"),
            "missing cross-process video import, repeated playback or release\n{}",
            win.trace
        );
    } else {
        assert!(
            win.trace.contains("[rune-video] nv12 seq=")
                && win.trace.contains("[rune-video] release seq="),
            "missing D3D12 NV12 import or release signal\n{}",
            win.trace
        );
        for event in [
            "[video-texture] readback",
            "[video-texture] software",
            "[rune-video] shared-copy",
            "[rune-video] bytes",
            "[rune-video] fallback",
        ] {
            assert!(
                !win.trace.contains(event),
                "unexpected {event}\n{}",
                win.trace
            );
        }
    }
    check_video_pixels(&win);
    check_video_pixels(&render(Renderer::Cpu));
}

#[cfg(windows)]
fn check_video_pixels(win: &Window) {
    let [left, top, ..] = win.rect("viewport");
    for (x, y, expected) in [
        (60, 120, [255, 0, 0]),
        (280, 120, [0, 0, 255]),
        (168, 72, [255, 0, 255]),
        (32, 32, [239, 239, 239]),
        (320, 100, [239, 239, 239]),
    ] {
        let actual = win
            .frame
            .get_pixel(left.round() as u32 + x, top.round() as u32 + y);
        assert!(
            actual.0[..3]
                .iter()
                .zip(expected)
                .all(|(&a, b)| a.abs_diff(b) < 20),
            "video pixel ({x}, {y}): {actual:?}, expected {expected:?}"
        );
    }
}

#[cfg(all(
    windows,
    feature = "renderer-process",
    feature = "gpu",
    feature = "media"
))]
#[test]
#[ignore = "需要 Windows D3D12 适配器和 Rune GPU"]
fn gpu_canvases_reach_the_window_and_match_cpu_tiles() {
    let html = r#"<!doctype html><title>Canvas</title>
        <style>html,body{margin:0;background:#eff4ff}canvas,div{position:absolute;top:20px}
        #gl{left:20px}#wg{left:200px}div{left:90px;top:65px;background:#ee22aa;width:60px;height:40px}
        #soft{left:20px;top:180px;opacity:0.5}#front{top:225px}</style>
        <canvas id="gl" width="160" height="128"></canvas>
        <canvas id="wg" width="160" height="128"></canvas><div></div>
        <canvas id="soft" width="160" height="128"></canvas><div id="front"></div>
        <script>
        const gl = document.getElementById("gl").getContext("webgl2");
        gl.clearColor(1, 0, 0, 1); gl.clear(gl.COLOR_BUFFER_BIT);
        const soft = document.getElementById("soft").getContext("webgl");
        soft.clearColor(0, 1, 0, 1); soft.clear(soft.COLOR_BUFFER_BIT);
        (async () => {
          const ctx = document.getElementById("wg").getContext("webgpu");
          const adapter = await navigator.gpu.requestAdapter();
          const device = await adapter.requestDevice();
          ctx.configure({device,format:navigator.gpu.getPreferredCanvasFormat(),alphaMode:"opaque"});
          const encoder = device.createCommandEncoder();
          const pass = encoder.beginRenderPass({colorAttachments:[{
            view:ctx.getCurrentTexture().createView(), loadOp:"clear",storeOp:"store",
            clearValue:{r:0,g:0.5,b:1,a:1}
          }]});
          pass.end(); device.queue.submit([encoder.finish()]);
          document.title="Painted";
        })();
        </script>"#;
    let encoded: String = url::form_urlencoded::byte_serialize(html.as_bytes()).collect();
    let url = format!("data:text/html,{}", encoded.replace('+', "%20"));
    let capture = |renderer| {
        capture_with_renderer(
            [url.as_str(), "--settle-ms", "1300"],
            None,
            (900, 540),
            None,
            renderer,
        )
    };
    let gpu = capture(Renderer::Gpu);
    assert!(
        gpu.trace
            .matches("[renderer-surface] import GpuCanvas")
            .count()
            >= 3
            && gpu.trace.matches("[rune-video] shared-copy").count() >= 2
            && gpu.trace.contains("[renderer-surface] release")
            && !gpu.trace.contains("[rune-video] fallback"),
        "{}",
        gpu.trace
    );
    let cpu = capture(Renderer::Cpu);
    for window in [&gpu, &cpu] {
        assert!(
            window.element("page-title:Painted").is_some(),
            "{}",
            window.trace
        );
        let [left, top, ..] = window.rect("viewport");
        for (x, y, rgb) in [
            (45, 75, [255, 0, 0]),
            (110, 80, [238, 34, 170]),
            (270, 80, [0, 128, 255]),
            (190, 80, [239, 244, 255]),
            // 遮挡的半透明画布必须主动回到瓦片。脚本只画一次，不能等下一帧。
            (45, 235, [119, 250, 127]),
            (110, 240, [238, 34, 170]),
        ] {
            let pixel = window
                .frame
                .get_pixel(left.round() as u32 + x, top.round() as u32 + y);
            assert!(
                pixel.0[..3]
                    .iter()
                    .zip(rgb)
                    .all(|(a, b)| a.abs_diff(b) <= 4),
                "canvas pixel ({x},{y}) {pixel:?} expected {rgb:?}\n{}",
                window.trace
            );
        }
    }
}
