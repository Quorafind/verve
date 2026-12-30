//! 只读本地内联片段。区分没有变化的恢复和深睡后第一次样式失效。
//! 不导航、不执行站点脚本。用固定字宽复测字体选择和排版，不代表平台光栅化时间。
use std::sync::Arc;
use std::time::Instant;

use verve::Runtime;
use verve_dom::Options;
use verve_layout::{HeadlessMeasurer, LayoutEngine};

fn measure(html: &str, change: bool) {
    let mut runtime = Runtime::new();
    let doc = verve_dom::install(&mut runtime, Options::default()).expect("install");
    doc.set_viewport(&mut runtime, 884., 561.);
    let body = serde_json::to_string(html).expect("HTML");
    runtime
        .eval(&format!(
            "document.body.innerHTML = {body};
             const probe = document.createElement('span');
             probe.style.display = 'none'; document.body.appendChild(probe); void 0"
        ))
        .expect("fragment");
    let mut engine = LayoutEngine::new(Arc::new(HeadlessMeasurer));
    let initial = {
        let update = doc.update();
        engine.update(&update.snapshot, &update.changes);
        engine.display_list()
    };
    for i in 0..10 {
        doc.set_visibility(&mut runtime, true);
        doc.forget_layout();
        engine.release_caches();
        doc.release_transient_caches(&mut runtime);
        assert!(!engine.holds_layout());

        let start = Instant::now();
        if change {
            // 只改隐藏节点的类，触发索引重建，但最终几何和清单应保持不变。
            runtime
                .eval(
                    "document.body.lastElementChild.classList.toggle('verve-resume-probe'); void 0",
                )
                .expect("class");
        }
        doc.set_visibility(&mut runtime, false);
        let update = doc.update();
        let styled = Instant::now();
        let stats = engine.update_geometry(&update.snapshot, &update.changes);
        let laid = Instant::now();
        let list = engine.ensure_display_list();
        let end = Instant::now();
        assert!(stats.full && stats.relayout_nodes > 0);
        assert!(list.items == initial.items && list.root == initial.root);
        if i >= 2 {
            println!(
                "edit={} style_us={} layout_us={} list_us={} total_us={} nodes={} shaped={}",
                u8::from(change),
                (styled - start).as_micros(),
                (laid - styled).as_micros(),
                (end - laid).as_micros(),
                (end - start).as_micros(),
                stats.relayout_nodes,
                stats.shaped_runs
            );
        }
    }
}

fn main() {
    let file = std::env::args_os().nth(1).expect("local fragment path");
    let html = std::fs::read_to_string(file).expect("UTF-8 fragment");
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(move || {
            measure(&html, false);
            measure(&html, true);
        })
        .expect("thread")
        .join()
        .expect("resume");
}
