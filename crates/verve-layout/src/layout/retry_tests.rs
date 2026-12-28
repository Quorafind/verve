//! 约束和实际几何不一定相等。用已经排好的真实页面复查重试条件。
use super::{resolve_multicol, scale_ratio_heights};
use crate::{HeadlessMeasurer, LayoutEngine};
use std::sync::Arc;

#[test]
fn clamped_ratio_and_column_placements_retry_only_when_inputs_change() {
    std::thread::Builder::new()
        .stack_size(16 << 20)
        .spawn(check_retries)
        .expect("spawn test thread")
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
}

fn check_retries() {
    let mut runtime = verve::Runtime::new();
    let document =
        verve_dom::install(&mut runtime, verve_dom::Options::default()).expect("install document");
    runtime
        .eval(
            r#"document.body.innerHTML = `
            <canvas style="display:block;width:120px;max-height:20px"></canvas>
            <main style="width:320px;column-count:2;column-gap:20px">
                <header style="column-span:all;height:20px"></header>
                <div style="height:30px"></div><div style="height:30px"></div>
            </main>`"#,
        )
        .expect("install ratio and column boxes");
    let mut engine = LayoutEngine::new(Arc::new(HeadlessMeasurer));
    for (width, height, columns) in [(120, 20, 2), (30, 15, 1), (120, 20, 2)] {
        runtime
            .eval(&format!(
                "document.querySelector('canvas').style.width = '{width}px';
                 document.querySelector('main').style.setProperty('column-count', '{columns}');"
            ))
            .expect("adjust the actual constraints");
        let update = document.update();
        engine.update(&update.snapshot, &update.changes);
        let mut fresh = LayoutEngine::new(Arc::new(HeadlessMeasurer));
        fresh.update(&update.snapshot, &verve_dom::Changes::default());
        assert_eq!(engine.rects().count(), fresh.rects().count());
        for (id, rect) in fresh.rects() {
            assert_eq!(engine.rect(id), Some(rect));
        }
        let state = engine.state.as_mut().expect("layout");
        let index = |tag: &str| {
            state
                .tree
                .boxes
                .iter()
                .position(|b| update.snapshot.dom.get(b.node).and_then(|n| n.tag()) == Some(tag))
                .expect("box")
        };
        let canvas = index("canvas");
        let first = index("div");
        assert_eq!(state.laid.size[canvas], [width as f32, height as f32]);
        assert_eq!(state.laid.size[index("header")][0], 320.);
        assert_eq!(
            state.laid.size[first][0],
            if columns == 2 { 150. } else { 320. }
        );
        // 120px 宽时比例约束为 60px，但实际高度被 max-height 限定为 20px。
        // 再看一遍不应让同一个约束使整棵树失效。
        assert!(!scale_ratio_heights(&mut state.tree, &state.laid));
        assert!(!resolve_multicol(&mut state.tree, &state.laid));
    }
}
