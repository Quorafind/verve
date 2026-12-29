//! 隐藏窗口的软件截图只说明源图块正确。这里直接读回 GPUI 的 D3D11 场景，
//! 检查不再发布新清单时，首次显示、原样恢复与换图恢复是否都能重新上传纹理。
use std::{sync::Arc, time::Duration};

use gpui::{AppContext as _, Bounds, QuitMode, WindowBounds, WindowOptions, point, px, size};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use verve_dom::Rect;
use verve_layout::{DisplayList, ImageTable, ObjectFit, PaintItem, canvas_key};
use verve_webview::{DomView, WindowTile};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    SW_HIDE, SW_SHOWMINNOACTIVE, SW_SHOWNOACTIVATE, ShowWindow,
};

fn tiles(red: u8) -> Arc<ImageTable> {
    let tile = WindowTile::new(8, 8, [24, 80, red, 255].repeat(64)).unwrap();
    Arc::new(ImageTable::from_bgra_tiles([(
        canvas_key(1, 0),
        Arc::new(tile),
    )]))
}

#[test]
#[ignore = "opens a native D3D11 window without activating it"]
fn native_window_rebuilds_latest_tile_after_hide_and_minimize() {
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let success = Arc::clone(&done);
    gpui_platform::application()
        .with_quit_mode(QuitMode::Explicit)
        .run(move |cx| {
            cx.spawn(async move |cx| {
                let bounds = Bounds::new(point(px(90.), px(90.)), size(px(320.), px(240.)));
                let options = WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    show: false,
                    focus: false,
                    ..Default::default()
                };
                let handle = cx
                    .open_window(options, |_, cx| {
                        cx.new(|_| {
                            let mut view = DomView::new(Some(verve_webview::white()));
                            let rect = Rect::new(0., 0., 640., 480.);
                            view.show_images(tiles(44));
                            view.show(Arc::new(DisplayList {
                                revision: 1,
                                items: vec![PaintItem::Image {
                                    node: 1,
                                    bounds: rect,
                                    clip: rect,
                                    image: canvas_key(1, 0),
                                    fit: ObjectFit::Fill,
                                    frame: 0,
                                }]
                                .into(),
                                ..Default::default()
                            }));
                            view
                        })
                    })
                    .await
                    .unwrap();
                let hwnd = handle
                    .update(cx, |view, window, _| {
                        assert!(!window.is_visible());
                        assert!(view.memory().contains(&("pages", 0)));
                        let RawWindowHandle::Win32(handle) =
                            HasWindowHandle::window_handle(window).unwrap().as_raw()
                        else {
                            panic!("expected a Win32 window")
                        };
                        handle.hwnd.get()
                    })
                    .unwrap();
                for (command, red) in [
                    (SW_SHOWNOACTIVATE, 44),
                    (SW_HIDE, 44),
                    (SW_SHOWNOACTIVATE, 44),
                    (SW_SHOWMINNOACTIVE, 202),
                    (SW_SHOWNOACTIVATE, 202),
                ] {
                    // SAFETY: 本线程拥有这个测试窗口，窗口句柄仍存活。
                    unsafe {
                        ShowWindow(hwnd as _, command);
                    }
                    let visible = command == SW_SHOWNOACTIVATE;
                    for _ in 0..100 {
                        cx.background_executor()
                            .timer(Duration::from_millis(20))
                            .await;
                        if handle
                            .update(cx, |_, window, _| window.is_visible() == visible)
                            .unwrap()
                        {
                            break;
                        }
                    }
                    // 等待系统触发新场景，测试本身不主动 draw 或刷新可见窗口。
                    cx.background_executor()
                        .timer(Duration::from_millis(180))
                        .await;
                    handle
                        .update(cx, |view, window, cx| {
                            assert_eq!(window.is_visible(), visible);
                            if !visible {
                                assert!(view.memory().contains(&("pages", 0)));
                                if red != 44 {
                                    assert!(view.show_images(tiles(red)));
                                    cx.notify();
                                }
                                return;
                            }
                            let image = window.render_to_image().expect("D3D11 readback");
                            let width = image.size().width.0 as usize;
                            let height = image.size().height.0 as usize;
                            assert!(width > 80 && height > 80);
                            let pixel = image.pixels()[width * (height / 2) + width / 2];
                            assert_eq!(pixel, [24, 80, red, 255]);
                            println!("shown {width}x{height} BGRA {pixel:?}");
                        })
                        .unwrap();
                }
                success.store(true, std::sync::atomic::Ordering::Relaxed);
                cx.update(|app| app.quit());
            })
            .detach();
        });
    assert!(done.load(std::sync::atomic::Ordering::Relaxed));
}
