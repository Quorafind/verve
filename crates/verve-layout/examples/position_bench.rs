//! 固定视口，连续移动一个元素的单个坐标。
//! cargo run --release -p verve-layout --example position_bench -- [--verify]

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use verve::Runtime;
use verve_dom::{Document, NodeId, Options};
use verve_layout::{HeadlessMeasurer, LayoutEngine};

const VIEWPORT: (f32, f32) = (960., 660.);
const SAMPLES: usize = 32;

fn fixture(kind: &str) -> String {
    let target = if kind == "svg" {
        r#"<svg width="240" height="120" viewBox="0 0 240 120">
            <rect id="target" x="0" y="0" width="180" height="72" fill="indigo"/>
        </svg>"#
    } else {
        r#"<article id="target"><header><b>Preview</b></header><div>Moving <em>card</em></div></article>"#
    };
    let position = match kind {
        "absolute" => "position:absolute;left:0;top:0",
        "relative" => "position:relative;left:0;top:0",
        "translate" => "translate:0px 0px",
        "transform" => "transform:translate(0px,0px)",
        _ => "",
    };
    let siblings = "<div>Item</div>".repeat(400);
    format!(
        r"<style>
        body {{margin:0;font:14px sans-serif}}
        article {{width:180px;height:72px;color:white;background:indigo;{position}}}
        body > div {{display:inline-block;width:48px;height:22px;background:#eee}}
        </style>{target}<section style='height:96px'></section>{siblings}"
    )
}

fn movement(kind: &str, axis: &str, distance: usize) -> String {
    let (x, y) = if axis == "x" {
        (distance, 0)
    } else {
        (0, distance)
    };
    match kind {
        "absolute" | "relative" => {
            let property = if axis == "x" { "left" } else { "top" };
            format!("target.style.{property} = '{distance}px'")
        }
        "translate" => format!("target.style.setProperty('translate','{x}px {y}px')"),
        "transform" => format!("target.style.transform = 'translate({x}px,{y}px)'"),
        "svg" => format!("target.setAttribute('{axis}','{distance}')"),
        _ => unreachable!(),
    }
}

fn verify(doc: &Document, engine: &LayoutEngine, label: &str) {
    assert!(
        doc.restyle_disagreements().is_empty(),
        "stale style: {label}"
    );
    let mut fresh = LayoutEngine::new(Arc::new(HeadlessMeasurer));
    fresh.update(&doc.snapshot(), &Default::default());
    let rects = |layout: &LayoutEngine| layout.rects().collect::<HashMap<_, _>>();
    assert!(rects(engine) == rects(&fresh), "stale geometry: {label}");
    let a = engine.display_list();
    let b = fresh.display_list();
    assert!(
        a.items == b.items
            && a.scrolls == b.scrolls
            && a.root == b.root
            && a.vectors == b.vectors
            && a.rasters == b.rasters,
        "stale display list: {label}"
    );
}

fn report(label: &str, samples: &mut [[f64; 5]], full: usize, nodes: &mut [usize]) {
    print!("{label:<12}");
    for (i, phase) in ["event", "style", "layout", "list", "total"]
        .iter()
        .enumerate()
    {
        samples.sort_unstable_by(|a, b| a[i].total_cmp(&b[i]));
        print!("  {phase} {:.3}/{:.3}", samples[15][i], samples[30][i]);
    }
    nodes.sort_unstable();
    println!(
        " ms (p50/p95)  full={full}/{SAMPLES} relayout_nodes={}/{}",
        nodes[15], nodes[30]
    );
}

fn measure_axis(
    runtime: &mut Runtime,
    doc: &Document,
    engine: &mut LayoutEngine,
    target: NodeId,
    kind: &str,
    axis: &str,
    check: bool,
) {
    let label = format!("{kind}.{axis}");
    let origin = engine.rect(target).expect("missing target");
    assert!(origin.width > 0. && origin.height > 0.);
    let mut samples = Vec::with_capacity(SAMPLES);
    let mut nodes = Vec::with_capacity(SAMPLES);
    let mut full = 0;
    // 预热先移动再还原。计时沿单轴往返，每步都改变坐标，结束时回到原点。
    let measured = (1..=16).chain((0..16).rev());
    let steps = [5, 0]
        .into_iter()
        .chain(measured.take(if check { 0 } else { SAMPLES }));
    for (i, distance) in steps.enumerate() {
        let script = movement(kind, axis, distance);
        let start = Instant::now();
        runtime.eval(&script).expect("move target");
        let sent = Instant::now();
        let update = doc.update();
        let styled = Instant::now();
        engine.update_geometry(&update.snapshot, &update.changes);
        let laid = Instant::now();
        engine.ensure_display_list();
        let painted = Instant::now();
        if i >= 2 {
            let stats = engine.stats();
            full += usize::from(stats.full);
            nodes.push(stats.relayout_nodes);
            samples.push(
                [
                    sent - start,
                    styled - sent,
                    laid - styled,
                    painted - laid,
                    painted - start,
                ]
                .map(|d| d.as_secs_f64() * 1000.),
            );
        }
        // 查询几何可能触发延迟定位，不在计时序列中间读取。
        if i < 2 || i == SAMPLES + 1 {
            let mut expected = origin;
            if axis == "x" {
                expected.x += distance as f32;
            } else {
                expected.y += distance as f32;
            }
            assert_eq!(engine.rect(target), Some(expected), "{label} step {i}");
        }
        if check {
            verify(doc, engine, &label);
        }
    }
    if check {
        println!("{label} move and restore ok");
    } else {
        report(&label, &mut samples, full, &mut nodes);
    }
}

fn measure(kind: &str, check: bool) {
    let mut runtime = Runtime::new();
    let doc = verve_dom::install(&mut runtime, Options::default()).expect("install");
    doc.set_viewport(&mut runtime, VIEWPORT.0, VIEWPORT.1);
    let body = serde_json::to_string(&fixture(kind)).expect("fixture");
    runtime
        .eval(&format!(
            "document.body.innerHTML = {body}; const target = document.getElementById('target');"
        ))
        .expect("create scene");
    let mut engine = LayoutEngine::new(Arc::new(HeadlessMeasurer));
    let target = {
        let update = doc.update();
        engine.update(&update.snapshot, &update.changes);
        let dom = &update.snapshot.dom;
        dom.query_all(dom.document, "#target")[0]
    };
    for axis in ["x", "y"] {
        measure_axis(&mut runtime, &doc, &mut engine, target, kind, axis, check);
    }
}

fn main() {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let check = match args.as_slice() {
        [] => false,
        [arg] if arg == "--verify" => true,
        _ => panic!("usage: position_bench [--verify]"),
    };
    const STACK: usize = 64 << 20;
    std::thread::Builder::new()
        .stack_size(STACK)
        .spawn(move || {
            verve::set_thread_stack(STACK);
            for kind in ["absolute", "relative", "translate", "transform", "svg"] {
                measure(kind, check);
            }
        })
        .expect("page thread")
        .join()
        .expect("benchmark");
}
