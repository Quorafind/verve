//! 单独的集成测试进程启用 timing，只比较页面线程内每次提交前后的累计计数。

use std::sync::Arc;

use verve::Runtime;
use verve::timing::{self, Account, Counter};
use verve_dom::{Options, Snapshot};
use verve_layout::{DisplayList, HeadlessMeasurer, LayoutEngine, PaintItem};
use verve_page::PageLayout;

#[test]
fn measured_container_reflows_without_rebuilding_the_warm_tree() {
    std::thread::Builder::new()
        .stack_size(16 << 20)
        .spawn(check_resize)
        .expect("page thread")
        .join()
        .expect("container resize");
}

fn check_resize() {
    timing::enable(|_| {});
    let mut runtime = Runtime::new();
    let doc = verve_dom::install(
        &mut runtime,
        Options {
            viewport: (400., 300.),
            ..Options::default()
        },
    )
    .expect("install DOM");
    let mut layout = PageLayout::install_with_fonts(&doc, Arc::new(HeadlessMeasurer), false);
    // 视口始终宽于 320px，只有 flex 布局扣除侧栏后的实测内容宽度会穿过断点。
    doc.load_html(
        &mut runtime,
        "https://page.test/",
        r#"<!doctype html><style>
            html, body { margin: 0; overflow: hidden }
            body { display: flex }
            aside { flex: 0 0 96px }
            main { flex: 1 1 0px; min-width: 0; container-type: inline-size }
            #tile { height: 20px; background: red }
            #vertical { position: relative; width: 240px; height: 150px }
            i { position: absolute; writing-mode: horizontal-tb; inset: 0; width: 30px;
                height: 15px; align-self: end; justify-self: start; background: blue }
            @container (min-width: 320px) {
                #tile { height: 48px; background: blue }
                #vertical { writing-mode: vertical-rl }
            }
        </style><aside></aside><main><section><div id="tile"></div></section>
        <section id="vertical"><i></i></section></main>"#,
    );
    doc.ensure_layout();
    let _ = layout.list();
    let tile = {
        let update = doc.update();
        let dom = &update.snapshot.dom;
        dom.query_all(dom.document, "#tile")[0]
    };

    let mut multi_pass = false;
    for width in [414_u16, 415, 416, 417, 416, 415, 400] {
        let before = timing::snapshot();
        doc.set_viewport(&mut runtime, f32::from(width), 300.);
        doc.ensure_layout();
        let (list, _) = layout.list();
        let update = doc.update();
        let after = timing::snapshot();
        let calls = [Account::LayoutFrame, Account::LayoutForced]
            .map(|kind| after.n[kind as usize] - before.n[kind as usize])
            .into_iter()
            .sum::<u64>();
        assert!(calls > 0, "missing provider call at {width}");
        multi_pass |= calls > 1;
        let full = Counter::LayoutFull as usize;
        assert_eq!(
            after.counts[full], before.counts[full],
            "tree rebuilt at {width}"
        );

        let expected = if width >= 416 { "48px" } else { "20px" };
        assert_eq!(
            update.snapshot.style(tile, "height"),
            Some(expected),
            "width {width}"
        );
        assert!(
            doc.restyle_disagreements().is_empty(),
            "stale styles at {width}"
        );
        check_display_list(&update.snapshot, &list, width);
    }
    assert!(
        multi_pass,
        "container feedback never triggered a second layout"
    );
}

fn check_display_list(snapshot: &Snapshot, list: &DisplayList, width: u16) {
    let mut fresh = LayoutEngine::new(Arc::new(HeadlessMeasurer));
    fresh.update(snapshot, &Default::default());
    let reference = fresh.display_list();
    // 子元素自身仍为横排，绝对定位的对齐轴必须跟随包含块切换。
    let dom = &snapshot.dom;
    let parent = dom.query_all(dom.document, "#vertical")[0];
    assert_eq!(
        snapshot.style(parent, "writing-mode") == Some("vertical-rl"),
        width >= 416,
        "container writing mode at {width}"
    );
    let child = dom.query_all(parent, "i")[0];
    let painted = list.items.iter().find_map(|item| match item {
        PaintItem::Box(b) if b.node == child => Some(b.bounds),
        _ => None,
    });
    assert_eq!(
        painted.expect("painted absolute child"),
        fresh.rect(child).expect("cold absolute child"),
        "absolute child bounds at {width}"
    );
    assert!(
        !list.items.is_empty()
            && list.items == reference.items
            && list.root == reference.root
            && list.scrolls == reference.scrolls
            && list.sticky_scrolls == reference.sticky_scrolls
            && list.rasters == reference.rasters
            && list.vectors == reference.vectors,
        "display list mismatch at {width}"
    );
}
