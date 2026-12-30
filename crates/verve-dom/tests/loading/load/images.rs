use super::{Destination, Held, LOG, Options, Page, held_page};

/// 先把图片请求送到加载器，再允许页面完成。这样即使没有接入布局引擎，
/// 也能区分“请求仍在途中但不阻塞 load”和“图片根本没有发起请求”。
fn pending_image_page(loading: &str) -> (Page, Held) {
    let html = format!(
        "{LOG}<script>window.addEventListener('load', () => __log.push('load'))</script>\
         <img id='first' loading='{loading}' src='slow.svg'>\
         <script async src='gate.js'></script>"
    );
    let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='8' height='8'></svg>";
    let (mut page, held) = held_page(
        &[("slow.svg", svg), ("gate.js", "__log.push('gate')")],
        &html,
    );
    for _ in 0..20 {
        page.document.pump_loads(&mut page.runtime);
        page.document.update();
        page.document.route_load_requests(&mut page.runtime);
        if held.queue.borrow().len() == 2 && page.eval("document.readyState") == "interactive" {
            break;
        }
    }
    assert_eq!(page.eval("document.readyState"), "interactive");
    assert!(
        held.queue
            .borrow()
            .iter()
            .any(|(r, _)| r.destination == Destination::Image && r.url.path() == "/slow.svg")
    );
    assert!(page.log().is_empty());
    (page, held)
}

fn check_pending_image_load(mut page: Page, held: Held, blocks: bool) {
    // 在释放脚本前处理追加的图片、背景或属性变化。共用 URL 只能发起一次请求。
    page.document.update();
    page.document.route_load_requests(&mut page.runtime);
    assert_eq!(held.release("gate.js"), 1);
    for _ in 0..20 {
        if !page.document.pump_loads(&mut page.runtime) {
            break;
        }
    }
    assert_eq!(held.queue.borrow().len(), 1);
    if blocks {
        assert_eq!(page.log(), ["gate"]);
    } else {
        assert_eq!(page.log(), ["gate", "load"]);
    }
    assert_eq!(held.release("slow.svg"), 1);
    page.finish_loading();
    assert_eq!(page.log(), ["gate", "load"]);
    assert_eq!(
        page.eval("document.getElementById('first').naturalWidth"),
        "8"
    );
}

#[test]
fn lazy_image_in_flight_does_not_block_window_load() {
    let (page, held) = pending_image_page("lazy");
    check_pending_image_load(page, held, false);
}

#[test]
fn eager_image_in_flight_blocks_window_load() {
    let (page, held) = pending_image_page("eager");
    check_pending_image_load(page, held, true);
}

#[test]
fn lazy_image_sharing_an_eager_request_blocks_window_load_in_either_order() {
    for (first, second) in [("lazy", "eager"), ("eager", "lazy")] {
        let (mut page, held) = pending_image_page(first);
        page.eval(&format!(
            "const next = document.createElement('img'); next.loading = '{second}';\
             next.src = 'slow.svg'; document.body.appendChild(next);"
        ));
        check_pending_image_load(page, held, true);
    }
}

#[test]
fn lazy_image_shared_with_a_css_background_blocks_window_load() {
    let (mut page, held) = pending_image_page("lazy");
    page.eval("document.body.style.backgroundImage = 'url(slow.svg)'");
    check_pending_image_load(page, held, true);
}

#[test]
fn lazy_image_changed_to_eager_in_flight_blocks_window_load() {
    let (mut page, held) = pending_image_page("lazy");
    page.eval("document.getElementById('first').loading = 'eager'");
    check_pending_image_load(page, held, true);
}

#[test]
fn lazy_image_attached_to_a_preload_receives_its_bytes_after_window_load() {
    let html = format!(
        "{LOG}<script>window.addEventListener('load', () => __log.push('load'))</script>\
         <script src='first.js'></script>\
         <link rel='preload' as='image' href='slow.svg'>\
         <img id='first' loading='lazy' src='slow.svg'>\
         <script async src='gate.js'></script>"
    );
    let (mut page, held) = held_page(
        &[
            ("first.js", ""),
            (
                "slow.svg",
                "<svg xmlns='http://www.w3.org/2000/svg' width='8' height='8'></svg>",
            ),
            ("gate.js", "__log.push('gate')"),
        ],
        &html,
    );
    // 解析器还未创建 img，此时唯一的图片请求只能来自预扫描。
    assert_eq!(
        page.eval("document.getElementById('first') === null"),
        "true"
    );
    assert!(held.queue.borrow().iter().any(|(request, _)| {
        request.destination == Destination::Image && request.url.path() == "/slow.svg"
    }));
    assert_eq!(held.release("first.js"), 1);
    for _ in 0..20 {
        page.document.pump_loads(&mut page.runtime);
        if page.eval("document.readyState") == "interactive" {
            break;
        }
    }
    assert_eq!(page.eval("document.readyState"), "interactive");
    check_pending_image_load(page, held, false);
}

#[test]
fn image_taken_by_the_host_before_navigation_does_not_block_the_new_document() {
    let mut page = Page::new(Options::default());
    page.eval("window.oldImage = new Image(); oldImage.src = 'app://page/old.svg'");
    assert_eq!(page.image_requests(), ["app://page/old.svg"]);

    // 这份响应由宿主负责，不会进入新文档的加载器收件箱。
    page.document.load_html(
        &mut page.runtime,
        "app://page/new.html",
        "<script>window.addEventListener('load', () => window.loaded = true)</script>",
    );
    page.finish_loading();
    assert_eq!(page.eval("document.readyState"), "complete");
    assert_eq!(page.eval("window.loaded"), "true");
}

#[test]
fn eager_image_created_during_dom_content_loaded_delays_window_load() {
    let html = format!(
        "{LOG}<script>
         document.addEventListener('DOMContentLoaded', () => {{
             __log.push('dcl');
             window.photo = new Image();
             photo.src = 'during.svg';
         }});
         window.addEventListener('load', () => __log.push('load'));
         </script>"
    );
    let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='8' height='8'></svg>";
    let (mut page, held) = held_page(&[("during.svg", svg)], &html);
    for _ in 0..20 {
        if !page.document.pump_loads(&mut page.runtime) {
            break;
        }
    }
    assert_eq!(page.log(), ["dcl"]);
    assert_eq!(page.eval("document.readyState"), "interactive");
    assert_eq!(held.release("during.svg"), 1);
    page.finish_loading();
    assert_eq!(page.eval("photo.naturalWidth"), "8");
    assert_eq!(page.log(), ["dcl", "load"]);
}

#[test]
fn changing_the_only_eager_source_leaves_a_shared_lazy_request_nonblocking() {
    let (mut page, held) = pending_image_page("lazy");
    page.eval(
        "window.eagerPhoto = new Image();
         document.body.appendChild(eagerPhoto);
         eagerPhoto.src = 'slow.svg';",
    );
    page.document.update();
    page.document.route_load_requests(&mut page.runtime);
    assert_eq!(held.queue.borrow().len(), 2);
    page.eval(&format!("eagerPhoto.src = '{}'", crate::common::PNG_1X1));
    assert_eq!(page.eval("eagerPhoto.naturalWidth"), "1");
    check_pending_image_load(page, held, false);
}
