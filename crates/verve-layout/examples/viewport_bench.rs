//! 持续改变视口，分开测量通知脚本、样式更新、排版和绘制列表生成。
//! cargo run --release -p verve-layout --example viewport_bench -- [local-fragment.html] [--mutate|--sweep] [--verify] [--trace new.json]
//! 可选输入是内联 CSS 的本地 HTML 片段。只设置 innerHTML，不导航或加载外部资源。
//! --mutate 固定视口，单独测量一个已布局元素的类名、背景色和最小高度变更。
//! --sweep 按 CSS px 逐步报告首次到达和原路返回，计时后另建页面统计级联元素数。
//! 计时含基准脚本调用，不运行站点脚本。--verify 独立校验，配合 --sweep 时检查每一步。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use verve::Runtime;
use verve_dom::css::profile;
use verve_dom::{Document, NodeId, Options, Rect};
use verve_layout::{HeadlessMeasurer, LayoutEngine, UpdateStats};

#[path = "support/viewport.rs"]
mod viewport;

fn sample(
    runtime: &mut Runtime,
    doc: &Document,
    engine: &mut LayoutEngine,
    (w, h): (f32, f32),
    script: Option<&str>,
) -> ([f64; 5], bool) {
    let start = Instant::now();
    if let Some(script) = script {
        runtime.eval(script).expect("apply DOM mutation");
    } else {
        doc.set_viewport(runtime, w, h);
    }
    let sent = Instant::now();
    let update = doc.update();
    let styled = Instant::now();
    engine.update_geometry(&update.snapshot, &update.changes);
    let laid = Instant::now();
    engine.ensure_display_list();
    let painted = Instant::now();
    assert_eq!(update.snapshot.viewport, (w, h));
    let times = [
        sent - start,
        styled - sent,
        laid - styled,
        painted - laid,
        painted - start,
    ]
    .map(|duration| duration.as_secs_f64() * 1000.);
    (times, update.changes.restyled_all)
}

/// 在校验模式单列级联阶段，便于区分匹配和计算值的开销。阶段可以嵌套。
fn report_cascade(width: f32, height: f32, full: bool) -> (usize, usize) {
    let timing = verve::timing::snapshot();
    let pass = if full {
        timing.full_style
    } else {
        timing.incremental_style
    };
    let (phases, elements) = profile::take();
    let [candidates, matched] = profile::take_counts();
    eprint!(
        "{width}x{height} candidates={candidates} matched={matched} refresh={} diff={} animation={}",
        pass.refresh_us, pass.diff_us, pass.animations_us,
    );
    for (phase, elapsed) in profile::PHASES.iter().zip(phases) {
        eprint!(" {phase:?}={}", elapsed.as_micros());
    }
    eprintln!(" us");
    (pass.visited, elements)
}

fn verify_sample(doc: &Document, engine: &LayoutEngine, label: &str) {
    let update = doc.update();
    let missed = doc.restyle_disagreements();
    assert!(
        missed.is_empty(),
        "stale styles at {label} ({} nodes)",
        missed.len()
    );
    let mut fresh = LayoutEngine::new(Arc::new(HeadlessMeasurer));
    fresh.update(&update.snapshot, &Default::default());
    let rects = |layout: &LayoutEngine| layout.rects().collect::<HashMap<_, _>>();
    assert!(
        rects(&fresh) == rects(engine),
        "geometry mismatch at {label}"
    );
    let a = fresh.display_list();
    let b = engine.display_list();
    assert!(
        a.items == b.items
            && a.scrolls == b.scrolls
            && a.sticky_scrolls == b.sticky_scrolls
            && a.root == b.root
            && a.vectors == b.vectors
            && a.rasters == b.rasters,
        "display list mismatch at {label}"
    );
    println!(
        "{label} containers={} boxes={} ok",
        update.snapshot.styles.has_containers(),
        engine.stats().relayout_nodes
    );
}

fn report_samples(
    name: &str,
    samples: &mut [[f64; 5]],
    full_count: usize,
    layout: Option<&mut [UpdateStats]>,
) {
    print!("{name:<11}");
    for (i, phase) in ["event", "style", "layout", "list", "total"]
        .iter()
        .enumerate()
    {
        samples.sort_by(|a, b| a[i].total_cmp(&b[i]));
        print!("  {phase} {:.2}/{:.2}", samples[15][i], samples[30][i]);
    }
    print!(" ms (p50/p95)  full={full_count}/32");
    if let Some(stats) = layout {
        let rebuilt = stats.iter().filter(|step| step.full).count();
        stats.sort_unstable_by_key(|step| step.relayout_nodes);
        print!(
            " layout_full={rebuilt}/32 relayout_nodes={}/{}",
            stats[15].relayout_nodes, stats[30].relayout_nodes
        );
    }
    println!();
}

const MUTATION_VIEWPORT: (f32, f32) = (960., 660.);
const MARKER: &str = "verve-bench-uncharted-7f2a";

/// 只在预热时选择一次目标。保留属性原文，区分不存在与空字符串。
fn mutation_target(runtime: &mut Runtime, doc: &Document, engine: &LayoutEngine) -> (NodeId, Rect) {
    let snapshot = doc.update().snapshot;
    let dom = &snapshot.dom;
    for selector in ["article", "p", "button", "section, div, main"] {
        for (index, id) in dom
            .query_all(dom.document, selector)
            .into_iter()
            .enumerate()
        {
            let Some(rect) = engine.rect(id) else {
                continue;
            };
            if rect.width <= 0.
                || rect.height <= 0.
                || rect.x >= MUTATION_VIEWPORT.0
                || rect.y >= MUTATION_VIEWPORT.1
                || rect.x + rect.width <= 0.
                || rect.y + rect.height <= 0.
                || !dom.is_shown(id)
                || matches!(
                    snapshot.style(id, "visibility"),
                    Some("hidden" | "collapse")
                )
                || snapshot.style(id, "display") == Some("inline")
                || dom.get(id).is_some_and(|node| node.has_class(MARKER))
            {
                continue;
            }
            // 脚本未执行时，有布局的表单可能被透明的入场动画容器完全隐藏。
            // 跳过它们，避免把没有任何绘制变化的操作计作成功的重绘。
            if std::iter::successors(Some(id), |node| dom.get(*node)?.parent()).any(|node| {
                snapshot
                    .style(node, "opacity")
                    .and_then(|v| v.parse::<f32>().ok())
                    == Some(0.)
            }) {
                continue;
            }
            eprintln!("mutation target {selector} #{index}");
            let height = rect.height.ceil() + 32.;
            runtime.eval(&format!(r"
                const mutateBench = (() => {{
                    const target = document.querySelectorAll('{selector}')[{index}];
                    const originalClass = target.getAttribute('class');
                    const originalStyle = target.getAttribute('style');
                    const restore = (name, value) => value === null
                        ? target.removeAttribute(name) : target.setAttribute(name, value);
                    return (kind, on) => {{
                        if (kind === 'class') {{
                            if (on) target.classList.add('{MARKER}');
                            else restore('class', originalClass);
                        }} else if (!on) restore('style', originalStyle);
                        else if (kind === 'paint') target.style.setProperty('background-color', 'rgb(17, 139, 211)', 'important');
                        else target.style.setProperty('min-height', '{height}px', 'important');
                    }};
                }})();"
            )).expect("prepare mutation target");
            return (id, rect);
        }
    }
    panic!("--mutate needs a rendered article, paragraph, button or block element");
}

fn measure_mutations(
    runtime: &mut Runtime,
    doc: &Document,
    engine: &mut LayoutEngine,
    verify: bool,
) {
    sample(runtime, doc, engine, MUTATION_VIEWPORT, None);
    let (id, original) = mutation_target(runtime, doc, engine);
    for name in ["class", "paint", "geometry"] {
        let mut samples = Vec::with_capacity(32);
        let mut full_count = 0;
        let scripts = [
            format!("mutateBench('{name}', true)"),
            format!("mutateBench('{name}', false)"),
        ];
        // 只在改变和恢复的首轮检查效果，计时轮不持有旧绘制列表。
        let mut baseline = Some(engine.display_list());
        for i in 0..if verify { 2 } else { 34 } {
            let (values, full) = sample(
                runtime,
                doc,
                engine,
                MUTATION_VIEWPORT,
                Some(&scripts[i % 2]),
            );
            if i >= 2 {
                samples.push(values);
                full_count += usize::from(full);
                continue;
            }
            let on = i == 0;
            let rect = engine.rect(id).expect("mutation target disappeared");
            if name == "class" {
                assert_eq!(doc.dom().get(id).expect("target").has_class(MARKER), on);
            }
            if on && name == "geometry" {
                assert!(
                    rect.height > original.height,
                    "min-height did not increase target height"
                );
            } else {
                assert_eq!(rect, original, "{name} changed target geometry");
            }
            let same = baseline.as_ref().expect("baseline").items == engine.display_list().items;
            if verify {
                let action = if on { "apply" } else { "restore" };
                verify_sample(doc, engine, &format!("{name} {action} full={full}"));
            }
            assert_eq!(
                same,
                !on || name == "class",
                "unexpected display list for {name}, on={on}"
            );
            if !on {
                baseline = None;
            }
        }
        if !verify {
            report_samples(name, &mut samples, full_count, None);
        }
    }
}

fn page(html: &str, initial: Option<(f32, f32)>) -> (Runtime, Document, LayoutEngine) {
    let mut runtime = Runtime::new();
    let doc = verve_dom::install(&mut runtime, Options::default()).expect("install");
    // 安装样式表前设定起点，避免默认视口先激活本应在途中首次命中的规则。
    if let Some((w, h)) = initial {
        doc.set_viewport(&mut runtime, w, h);
    }
    let body = serde_json::to_string(html).expect("HTML");
    runtime
        .eval(&format!("document.body.innerHTML = {body}; void 0"))
        .expect("local fragment");
    (runtime, doc, LayoutEngine::new(Arc::new(HeadlessMeasurer)))
}

/// 每条路线独立起步，只提交起点一次。去程尺寸互异，回程才命中已经访问过的尺寸。
fn sweep(html: &str, route: &[(f32, f32)], verify: bool) {
    let steps = viewport::steps(route);
    let start = || {
        let (runtime, doc, mut engine) = page(html, Some(route[0]));
        let initial = doc.update();
        engine.update(&initial.snapshot, &initial.changes);
        (runtime, doc, engine)
    };
    // profile::enable 会给每个级联阶段插入时钟读取，不能与耗时采样混用。
    let mut times = Vec::new();
    if !verify {
        let (mut runtime, doc, mut engine) = start();
        for (_, _, size) in steps.clone() {
            let (ms, full) = sample(&mut runtime, &doc, &mut engine, size, None);
            times.push((ms, full, engine.stats()));
        }
    }
    let (mut runtime, doc, mut engine) = start();
    for (i, (leg, (x, y), (w, h))) in steps.enumerate() {
        profile::enable(true);
        let (_, full) = sample(&mut runtime, &doc, &mut engine, (w, h), None);
        profile::enable(false);
        let (_, elements) = profile::take();
        let label = format!("{leg} {x}x{y}->{w}x{h} CSS px");
        if verify {
            verify_sample(
                &doc,
                &engine,
                &format!("{label} full={full} elements={elements}"),
            );
        } else {
            let ([event, style, layout, list, total], timed_full, stats) = times[i];
            assert_eq!(full, timed_full, "inconsistent cascade: {label}");
            println!(
                "{label}  event {event:.3}  style {style:.3}  layout {layout:.3}  list {list:.3}  total {total:.3} ms  full={full} elements={elements} layout_full={} relayout_nodes={}",
                stats.full, stats.relayout_nodes
            );
        }
    }
}

fn measure(html: &str, verify: bool, mutate: bool, sweep_sizes: bool) {
    if sweep_sizes {
        for route in viewport::ROUTES {
            sweep(html, route, verify);
        }
        return;
    }
    let (mut runtime, doc, mut engine) = page(html, None);
    if mutate {
        measure_mutations(&mut runtime, &doc, &mut engine, verify);
        return;
    }
    if verify {
        // 正确性对照在独立模式运行，避免全量级联影响计时。
        verve::timing::enable(|_| {});
        for (w, h) in viewport::VERIFY {
            verve::timing::reset();
            profile::enable(true);
            let (_, full) = sample(&mut runtime, &doc, &mut engine, (w, h), None);
            profile::enable(false);
            let (visited, elements) = report_cascade(w, h, full);
            let label = format!("{w}x{h} full={full} visited={visited} elements={elements}");
            verify_sample(&doc, &engine, &label);
        }
        return;
    }
    for name in viewport::SCENES {
        let mut samples = Vec::new();
        let mut layout = Vec::with_capacity(32);
        let mut full_count = 0;
        for (i, (w, h)) in viewport::sizes(name).enumerate() {
            let (values, full) = sample(&mut runtime, &doc, &mut engine, (w, h), None);
            if i >= 2 {
                samples.push(values);
                layout.push(engine.stats());
                full_count += usize::from(full);
            }
        }
        report_samples(name, &mut samples, full_count, Some(&mut layout));
    }
}

fn main() {
    viewport::run(true, measure);
}
