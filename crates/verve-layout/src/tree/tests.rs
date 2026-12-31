use super::*;
use crate::paint_style::Paint;

#[test]
fn dom_rebuild_keeps_an_unchanged_branch_and_rejects_global_inputs() {
    std::thread::Builder::new()
        .stack_size(16 << 20)
        .spawn(|| {
            let mut runtime = verve::Runtime::new();
            let document = verve_dom::install(&mut runtime, verve_dom::Options::default())
                .expect("install document");
            runtime
                .eval(
                    r#"document.body.innerHTML = '<main><div>initial</div></main><aside></aside><article><canvas></canvas></article>';
                        const feed = document.querySelector('main');
                        const c = document.querySelector('canvas');
                        document.querySelector('aside').innerHTML =
                            '<p>static <i style="display:inline-block">atom</i></p>'.repeat(20)"#,
                )
                .unwrap();
            let mut engine = crate::LayoutEngine::new(Arc::new(crate::HeadlessMeasurer));
            let first = document.update();
            engine.update(&first.snapshot, &first.changes);
            for (step, script) in [
                "c.getContext('2d').fillRect(0, 0, 10, 10)",
                "c.getContext('2d').fillRect(1, 1, 8, 8)",
                "document.documentElement.style.fontSize = '22px'",
            ].into_iter().enumerate() {
                runtime.eval(script).unwrap();
                runtime.eval("feed.appendChild(document.createElement('div'))").unwrap();
                let mut update = document.update();
                let (&canvas, frame) = update.snapshot.canvases.iter().next().expect("painted canvas");
                // 模拟帧与 DOM 独立提交，不能靠变化名单碰巧命中画布。
                update.changes.nodes.retain(|&id| id != canvas);
                let stats = engine.update_geometry(&update.snapshot, &update.changes);
                assert!(stats.full, "{stats:?}");
                let tree = &engine.state.as_ref().unwrap().tree;
                let picture = tree.boxes[tree.box_of(canvas).unwrap()].props.picture().unwrap();
                assert_eq!(picture.kind, crate::replaced::ReplacedKind::Picture(
                    crate::images::canvas_key(canvas, frame.generation)
                ));
                if step < 2 {
                    assert!(tree.preserved_boxes >= 20, "{}", tree.preserved_boxes);
                } else {
                    assert_eq!(tree.preserved_boxes, 0);
                }
                let mut fresh = crate::LayoutEngine::new(Arc::new(crate::HeadlessMeasurer));
                fresh.update(&update.snapshot, &verve_dom::Changes::default());
                for (id, rect) in fresh.rects() {
                    assert_eq!(engine.rect(id), Some(rect));
                    assert_eq!(engine.offset_box(id), fresh.offset_box(id));
                }
            }
        })
        .unwrap()
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
}

#[test]
fn box_node_and_props_stay_compact() {
    assert!(
        std::mem::size_of::<BoxNode>() <= 56,
        "BoxNode grew to {} bytes",
        std::mem::size_of::<BoxNode>()
    );
    assert!(
        std::mem::size_of::<Paint>() <= 32,
        "Paint grew to {} bytes",
        std::mem::size_of::<Paint>()
    );
    assert!(
        std::mem::size_of::<BoxProps>() <= 176,
        "BoxProps grew to {} bytes",
        std::mem::size_of::<BoxProps>()
    );
}
