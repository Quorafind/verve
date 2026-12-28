//! 复用色彩志的页面和渲染脚本。只注入 preload 的首帧数据，IPC 由实窗测试覆盖。

use std::path::Path;
use std::sync::Arc;

use gpui::{AppContext, Context, HeadlessAppContext, px, size};
use verve_electron::msg::{BrowserPage, BrowserTab, BrowserTabs, WindowOp};
use verve_webview::{DomView, GpuiMeasurer};

use super::{ChromeRoot, Component, Config};

const WINDOW: (f32, f32) = (1232., 802.);

fn showcase(viewport: (f32, f32), cx: &mut Context<DomView>) -> DomView {
    let measurer = Arc::new(GpuiMeasurer::new(Arc::clone(cx.text_system())));
    const STACK: usize = 64 << 20;
    let (snapshot, list) = std::thread::Builder::new()
        .stack_size(STACK)
        .spawn(move || {
            verve::set_thread_stack(STACK);
            let mut runtime = verve::Runtime::new();
            let document = verve_dom::install(&mut runtime, verve_dom::Options {
                viewport,
                ..Default::default()
            }).expect("document");
            let demo = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../examples/showcase/electron/06-browser-components");
            let read = |file: &str| std::fs::read_to_string(demo.join(file)).expect(file);
            let html = read("index.html").replace(
                r#"<link rel="stylesheet" href="styles.css">"#,
                &format!("<style>{}</style>", read("styles.css")),
            );
            let (root, body) = (document.document_node(), document.body());
            verve_dom::host::with_dom(runtime.context(), |dom| {
                dom.empty(body);
                verve_dom::html::parse_document(dom, root, &html);
            });
            runtime.eval("window.coast = { onUpdate: render => render({enabled:true, number:0, title:'雾中灯塔'}) };").expect("preload");
            runtime.eval(&read("renderer.js")).expect("renderer");
            let update = document.update();
            let mut engine = verve_layout::LayoutEngine::new(measurer);
            engine.update(&update.snapshot, &update.changes);
            (update.snapshot, engine.display_list())
        })
        .expect("page thread").join().expect("layout");
    let mut page = DomView::new(Some(verve_webview::white()));
    page.attach(cx);
    page.set_page(snapshot, (None, 1, &[]));
    page.show(list);
    page
}

#[test]
#[ignore = "需要 GPUI 离屏渲染器，显式运行时向 target 写入两张整窗截图"]
fn browser_components_window_snapshots() {
    use Component::*;
    let config = Config {
        left: vec![Navigation, Address, Favorites, Pinned, Spaces],
        right: vec![Tools, Tabs],
        top: vec![TabBar],
        left_open: true,
        right_open: true,
        left_width: 220.,
        right_width: 208.,
        hidden: vec![],
        ..Default::default()
    };
    let tabs = BrowserTabs {
        active_id: Some("mist".into()),
        tabs: [
            ("mist", "雾中灯塔"),
            ("bay", "白沙湾"),
            ("cape", "北岬"),
            ("moon", "月升"),
        ]
        .into_iter()
        .map(|(id, title)| BrowserTab {
            id: id.into(),
            title: title.into(),
            url: format!("verve://coast/{id}"),
            favorite: id == "mist",
            pinned: id == "bay",
        })
        .collect(),
    };
    let info = BrowserPage {
        url: tabs.tabs[0].url.clone(),
        title: "雾中灯塔 · Verve 色彩志".into(),
        ..Default::default()
    };
    let mut app = HeadlessAppContext::with_platform(
        gpui_platform::current_text_system(),
        Arc::new(()),
        gpui_platform::current_headless_renderer,
    );
    let window = app
        .open_window(size(px(WINDOW.0), px(WINDOW.1)), move |window, cx| {
            let page = cx.new(|cx| showcase(config.electron_viewport(WINDOW), cx));
            cx.new(|cx| {
                let mut root = ChromeRoot::new(page, Some(config), |_| {}, cx);
                root.apply(WindowOp::SetBrowserPage(info), window, cx);
                root.apply(WindowOp::SetBrowserTabs(tabs), window, cx);
                root
            })
        })
        .expect("open");
    let output = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target");
    std::fs::create_dir_all(&output).expect("target");
    let mut capture = |editing: bool, file: &str| {
        window
            .update(&mut app, |root, window, cx| {
                root.apply(WindowOp::SetBrowserCustomizing(editing), window, cx);
            })
            .expect("customize");
        app.run_until_parked();
        app.update_window(window.into(), |_, window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
        })
        .expect("draw");
        app.run_until_parked();
        let frame = app.capture_screenshot(window.into()).expect("screenshot");
        let width = frame.size().width.0 as u32;
        let height = frame.size().height.0 as u32;
        let image = image::RgbaImage::from_fn(width, height, |x, y| {
            let [b, g, r, a] = frame.pixels()[(y * width + x) as usize];
            image::Rgba([r, g, b, a])
        });
        image.save(output.join(file)).expect("PNG");
        image
    };
    let normal = capture(false, "electron-components.png");
    let editor = capture(true, "electron-components-editor.png");
    assert_eq!(normal.dimensions(), editor.dimensions());
    assert!(
        normal
            .pixels()
            .filter(|p| p[0] > 240 && p[1] < 160 && p[2] < 120)
            .count()
            > 100,
        "画册首幅的橙色色块应可见"
    );
    assert!(
        normal
            .pixels()
            .zip(editor.pixels())
            .filter(|(a, b)| a != b)
            .count()
            > 10_000,
        "应显示自定义面板"
    );
}
