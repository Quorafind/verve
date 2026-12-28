//! 单页无窗口宿主。页面脚本使用与桌面标签页相同的权限，不开放文件或 Node API。

use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use verve_dom::{Document, FrameClock, LoadEvent, Options};
use verve_layout::DisplayList;
use verve_page::PageLayout;

#[cfg(test)]
mod tests;

const VIEWPORT: (u32, u32) = (1280, 800);
const TIMEOUT: Duration = Duration::from_secs(30);

pub struct Frame {
    pub title: String,
    pub list: Arc<DisplayList>,
    #[cfg(feature = "png-output")]
    pub png: Vec<u8>,
}

/// 地址栏输入或内存中的 HTML。HTML 必须显式指定基准地址，不能读取宿主文件。
pub enum Source<'input> {
    Address(&'input str),
    Html {
        base: &'input str,
        html: &'input str,
    },
}

/// 在独立的页面线程上执行脚本、加载依赖资源并生成首个加载完成后的画面。
pub fn render(source: Source<'_>) -> Result<Frame, String> {
    let (address, markup) = match source {
        Source::Address(input) => {
            if crate::url_bar::is_search_input(input) {
                return Err("expected a URL, not a search query".into());
            }
            (crate::url_bar::normalize_input(input), None)
        }
        Source::Html { base, html } => (base.to_owned(), Some(html)),
    };
    let url = url::Url::parse(&address).map_err(|error| error.to_string())?;
    if !matches!(url.scheme(), "http" | "https" | "data") && url.as_str() != "about:blank" {
        return Err("unsupported page URL".into());
    }
    thread::scope(|scope| {
        thread::Builder::new()
            .stack_size(16 * 1024 * 1024)
            .spawn_scoped(scope, || load(url.as_str(), markup))
            .map_err(|error| error.to_string())?
            .join()
            .map_err(|_| "page thread failed".to_owned())?
    })
}

fn load(url: &str, markup: Option<&str>) -> Result<Frame, String> {
    #[cfg(feature = "net-service")]
    let (transport, proxy) = {
        let partition = crate::net::Partition::default();
        partition.set(url);
        (crate::net::transport(&partition), crate::proxy::detect())
    };
    #[cfg(not(feature = "net-service"))]
    let (transport, proxy) = (None, None);
    let mut runtime = crate::sandbox::sandbox_runtime(transport, proxy);
    let deadline = Instant::now() + TIMEOUT;
    let interrupt = runtime.interrupt_handle();
    let (_done, stopped) = mpsc::channel::<()>();
    thread::Builder::new()
        .spawn(move || {
            if stopped.recv_timeout(TIMEOUT) == Err(mpsc::RecvTimeoutError::Timeout) {
                interrupt.interrupt();
            }
        })
        .map_err(|error| error.to_string())?;
    let document = verve_dom::install(
        &mut runtime,
        Options {
            viewport: (VIEWPORT.0 as f32, VIEWPORT.1 as f32),
            frames: FrameClock::Host,
            ..Options::default()
        },
    )?;
    #[cfg(feature = "png-output")]
    let fonts = Arc::new(crate::bundled_fonts::WasmFontSystem::new());
    #[cfg(not(feature = "png-output"))]
    let fonts = Arc::new(verve_layout::HeadlessMeasurer);
    let mut layout = PageLayout::install(&document, fonts.clone());
    match markup {
        Some(html) => document.load_html(&mut runtime, url, html),
        None if url == "about:blank" => document.load_html(&mut runtime, url, ""),
        None => document.navigate_initial(&mut runtime, url),
    }
    let title = finish_load(&document, &mut runtime, deadline)?;
    document.ensure_layout();
    let (list, _) = layout.list();
    Ok(Frame {
        title,
        #[cfg(feature = "png-output")]
        png: paint(&document, &list, fonts.as_ref(), deadline)?,
        list,
    })
}

fn finish_load(
    document: &Document,
    runtime: &mut verve::Runtime,
    deadline: Instant,
) -> Result<String, String> {
    let mut title = String::new();
    loop {
        runtime.run_due_until(Some(deadline));
        runtime.run_workers_until(deadline);
        runtime.run_microtasks();
        document.pump_loads(runtime);
        document.frame(runtime, runtime.now());
        for event in document.take_load_events() {
            match event {
                LoadEvent::Failed { description, .. } => return Err(description),
                LoadEvent::Title(value) => title = value,
                _ => {}
            }
        }
        if Instant::now() >= deadline {
            return Err("page load timed out".into());
        }
        if !document.is_loading() {
            return Ok(title);
        }
        if !document.needs_resume() {
            thread::sleep(Duration::from_millis(5));
        }
    }
}

#[cfg(feature = "png-output")]
fn paint(
    document: &Document,
    list: &DisplayList,
    fonts: &dyn verve_webview::screenshot::GlyphRaster,
    deadline: Instant,
) -> Result<Vec<u8>, String> {
    use verve_webview::screenshot::{encode_png, render_with_text};

    let (images, canvases, viewport) = document.media_state();
    let mut decoded = verve_page::PageImages::new();
    decoded.sync(&images, &canvases, (Some(list), viewport));
    while decoded.pending() > 0 {
        if Instant::now() >= deadline {
            return Err("image decode timed out".into());
        }
        thread::sleep(Duration::from_millis(2));
        decoded.poll_decoded();
    }
    let picture = render_with_text(
        list,
        &decoded.table().0,
        &Default::default(),
        VIEWPORT,
        Some([1.; 4]),
        &|_| None,
        fonts,
    )
    .ok_or("cannot allocate page pixels")?;
    encode_png(picture)
}
