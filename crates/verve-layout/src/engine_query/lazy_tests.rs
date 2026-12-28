use crate::{HeadlessMeasurer, LayoutEngine};
use std::sync::Arc;
use verve_dom::ScrollRequest;

#[test]
fn scroll_queries_build_only_requested_tables_and_paint_reuses_placement() {
    std::thread::Builder::new()
        .stack_size(16 << 20)
        .spawn(check_lazy_placement)
        .expect("spawn test thread")
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
}

fn check_lazy_placement() {
    let mut runtime = verve::Runtime::new();
    let document =
        verve_dom::install(&mut runtime, verve_dom::Options::default()).expect("install document");
    runtime
        .eval(
            r#"document.body.innerHTML = `
            <main style="height:60px;overflow:auto;width:140px">
              <div style="position:relative;top:2.25px;transform:translateX(3.5px)">
                <span>some long inline words that wrap to a second line</span>
              </div>
              <section style="height:600px"></section>
            </main>`"#,
        )
        .expect("install scroller");
    let update = document.update();
    let [scroll, item, inline] = {
        let dom = document.dom();
        ["main", "div", "span"].map(|selector| dom.query(dom.document, selector).expect("element"))
    };
    let mut engine = LayoutEngine::new(Arc::new(HeadlessMeasurer));
    engine.update_geometry(&update.snapshot, &update.changes);
    let initial = engine.rect(item).expect("item");
    assert!(!engine.is_placed());
    for top in [32., 45., 0.] {
        engine.apply_scroll_deferred(&ScrollRequest::To {
            node: scroll,
            left: None,
            top: Some(top),
        });
        assert!(!engine.is_placed());
        let current = engine.bounding_rect(item).expect("scrolled item");
        assert_eq!(current.y, initial.y - top);
        assert_eq!(current.x, initial.x);
        let placed = {
            let state = engine.state.as_ref().expect("laid out");
            let located = state.located.get().expect("placed after scroll");
            assert!(located.blocks.get().is_none());
            assert!(located.spans.get().is_none());
            assert!(located.rects.get().is_none());
            Arc::clone(&located.placed)
        };
        assert_eq!(engine.rect(item), Some(current));
        let _ = engine.ensure_display_list();
        let state = engine.state.as_ref().expect("painted");
        if top == 32. {
            assert!(Arc::ptr_eq(&state.painted, &placed));
        }
        let located = state.located.get().expect("retained placement");
        assert!(Arc::ptr_eq(&located.placed, &placed));
        assert!(located.blocks.get().is_none());
        let lines = engine.inline_fragments(inline).expect("inline fragments");
        assert!(lines.len() > 1);
        assert!(located.blocks.get().is_some());
        assert!(located.spans.get().is_some());
        assert!(located.rects.get().is_none());
        let rect = engine.rect(inline).expect("inline union");
        assert_eq!(
            rect,
            lines.into_iter().reduce(|a, b| a.union(&b)).expect("lines")
        );
        assert!(located.rects.get().is_some());
        assert_eq!(
            engine.rects().find(|(id, _)| *id == item),
            Some((item, current))
        );
    }
}
