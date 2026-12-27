//! 离线测量真实 PageLayout 的字体单位、容器尺寸反馈和绘制列表生成。
//! cargo run --release -p verve-page --example provider_bench -- [fragment.html] [--sweep] [--verify]
//! 使用 HeadlessMeasurer，不加载网络字体、不运行网站脚本或宿主合成。
//! layout 是全部布局提供器调用耗时；style 含其余样式、反馈、快照与发布更新开销。

use std::sync::Arc;
use std::time::Instant;

use verve::Runtime;
use verve::boa_engine::{JsString, JsValue};
use verve::timing::{self, Account, Counter};
use verve_dom::{Document, Options, css::profile};
use verve_layout::{HeadlessMeasurer, LayoutEngine};
use verve_page::PageLayout;

#[path = "../../verve-layout/examples/support/viewport.rs"]
mod viewport;
use viewport::Size;

struct Page {
    runtime: Runtime,
    doc: Document,
    layout: PageLayout,
}

struct Step {
    ms: [f64; 5],
    full: bool,
    calls: u64,
    rebuilds: u64,
    nodes: u64,
    visited: usize,
}

impl Page {
    fn new(html: &str, initial: Option<Size>) -> Self {
        let mut runtime = Runtime::new();
        let doc = verve_dom::install(&mut runtime, Options::default()).expect("install");
        let layout = PageLayout::install_with_fonts(&doc, Arc::new(HeadlessMeasurer), false);
        if let Some((w, h)) = initial {
            doc.set_viewport(&mut runtime, w, h);
        }
        let install = runtime
            .eval("html => { document.body.innerHTML = html; }")
            .expect("install function");
        runtime
            .call(
                &install,
                &JsValue::undefined(),
                &[JsString::from(html).into()],
            )
            .expect("fragment");
        let mut page = Self {
            runtime,
            doc,
            layout,
        };
        if let Some(size) = initial {
            page.step(size);
        }
        page
    }

    fn step(&mut self, size: Size) -> Step {
        let _span = verve_layout::trace::span("layout", "provider.step");
        timing::reset();
        let start = Instant::now();
        self.doc.set_viewport(&mut self.runtime, size.0, size.1);
        let sent = Instant::now();
        self.doc.ensure_layout();
        let laid = Instant::now();
        let (list, _) = self.layout.list();
        let painted = Instant::now();
        // ensure_layout 已消费更新并合并两遍变化，最后再取，不能提前调用 update。
        let update = self.doc.update();
        let end = Instant::now();
        let acc = timing::snapshot();
        assert_eq!(update.snapshot.viewport, size);
        assert!(!list.items.is_empty(), "empty display list at {size:?}");
        // 同一次 ensure_layout 可能回调两次。uses() 还包含几何查询，不能用来计数。
        let layout_total = |values: &[u64]| {
            values[Account::LayoutFrame as usize] + values[Account::LayoutForced as usize]
        };
        let layout = layout_total(&acc.us) as f64 / 1000.;
        let event = (sent - start).as_secs_f64() * 1000.;
        let list = (painted - laid).as_secs_f64() * 1000.;
        let total = (end - start).as_secs_f64() * 1000.;
        Step {
            ms: [event, total - event - list - layout, layout, list, total],
            full: update.changes.restyled_all,
            calls: layout_total(&acc.n),
            rebuilds: acc.counts[Counter::LayoutFull as usize],
            nodes: acc.counts[Counter::LayoutNodes as usize],
            visited: acc.full_style.visited + acc.incremental_style.visited,
        }
    }

    fn verify(&mut self, label: &str, nodes: u64) {
        assert!(
            self.doc.restyle_disagreements().is_empty(),
            "stale styles at {label}"
        );
        let snapshot = self.doc.snapshot();
        let mut fresh = LayoutEngine::new(Arc::new(HeadlessMeasurer));
        fresh.update(&snapshot, &Default::default());
        let a = self.layout.list().0;
        let b = fresh.display_list();
        assert!(
            a.items == b.items
                && a.root == b.root
                && a.scrolls == b.scrolls
                && a.sticky_scrolls == b.sticky_scrolls
                && a.rasters == b.rasters
                && a.vectors == b.vectors,
            "display list mismatch at {label}"
        );
        println!(
            "{label} containers={} boxes={nodes} ok",
            snapshot.styles.has_containers()
        );
    }
}

fn report(name: &str, rows: &mut [Step]) {
    let full = rows.iter().filter(|r| r.full).count();
    let rebuilt = rows.iter().filter(|r| r.rebuilds > 0).count();
    let twice = rows.iter().filter(|r| r.calls > 1).count();
    eprintln!(
        "{name} layout_calls={} multi_pass_steps={twice}/32 rebuilds={} visited={}",
        rows.iter().map(|r| r.calls).sum::<u64>(),
        rows.iter().map(|r| r.rebuilds).sum::<u64>(),
        rows.iter().map(|r| r.visited).sum::<usize>()
    );
    print!("{name:<11}");
    for (i, phase) in ["event", "style", "layout", "list", "total"]
        .iter()
        .enumerate()
    {
        rows.sort_unstable_by(|a, b| a.ms[i].total_cmp(&b.ms[i]));
        print!("  {phase} {:.2}/{:.2}", rows[15].ms[i], rows[30].ms[i]);
    }
    rows.sort_unstable_by_key(|r| r.nodes);
    println!(
        " ms (p50/p95)  full={full}/32 layout_full={rebuilt}/32 relayout_nodes={}/{}",
        rows[15].nodes, rows[30].nodes
    );
}

fn sweep(html: &str, route: &[Size], verify: bool) {
    let steps = viewport::steps(route);
    // 与 viewport_bench 一致，逐元素插桩只在单独的计数或验证轮开启。
    let times: Vec<_> = if verify {
        Vec::new()
    } else {
        let mut page = Page::new(html, Some(route[0]));
        steps.clone().map(|(_, _, size)| page.step(size)).collect()
    };
    let mut page = Page::new(html, Some(route[0]));
    for (i, (leg, (x, y), (w, h))) in steps.enumerate() {
        let label = format!("{leg} {x}x{y}->{w}x{h} CSS px");
        profile::enable(true);
        let counted = page.step((w, h));
        profile::enable(false);
        let (_, elements) = profile::take();
        let full = counted.full;
        if verify {
            page.verify(
                &format!("{label} full={full} elements={elements}"),
                counted.nodes,
            );
        } else {
            let step = &times[i];
            assert_eq!(full, step.full, "inconsistent cascade at {label}");
            let [event, style, layout, list, total] = step.ms;
            println!(
                "{label}  event {event:.3}  style {style:.3}  layout {layout:.3}  list {list:.3}  total {total:.3} ms  full={full} elements={elements} layout_full={} relayout_nodes={}",
                step.rebuilds > 0,
                step.nodes
            );
            eprintln!(
                "{label} layout_calls={} rebuilds={} visited={}",
                step.calls, step.rebuilds, step.visited
            );
        }
    }
}

fn measure(html: &str, sweep_sizes: bool, verify: bool) {
    timing::enable(|_| {});
    if sweep_sizes {
        for route in viewport::ROUTES {
            sweep(html, route, verify);
        }
        return;
    }
    let mut page = Page::new(html, None);
    if verify {
        for (w, h) in viewport::VERIFY {
            let step = page.step((w, h));
            page.verify(
                &format!("{w}x{h} full={} visited={}", step.full, step.visited),
                step.nodes,
            );
        }
        return;
    }
    for name in viewport::SCENES {
        let mut samples: Vec<_> = viewport::sizes(name).map(|size| page.step(size)).collect();
        report(name, &mut samples[2..]);
    }
}

fn main() {
    viewport::run(false, |html, verify, _, sweep| measure(html, sweep, verify));
}
