//! Generated boxes (`::before`, `::after`) against a layout from nothing: elements whose
//! pseudo-elements come, go and change with a class, an attribute, a text or the pointer. After
//! each edit the engine that was brought up to date has to be the one that lays the page out from
//! nothing, in its display list and in the geometry it answers. The edits are seeded, so a failure
//! names the seed and the step. (The page-wide check of the same kind is `incremental.rs`; its
//! harness is private to it.)
#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use verve::Runtime;
use verve_dom::{Changes, Document, NodeId, Options, Pointer, Rect};
use verve_layout::{HeadlessMeasurer, LayoutEngine, UpdateStats};

mod common;
use common::on_page;

/// Elements for every kind of generated box: an inline-block dot, an inline text, a block bar, an
/// absolute box with insets, a flex container with its pseudo-elements as items, a float, Obsidian's
/// bullet, and a `:hover` that changes the look of a pseudo-element. Each is an item of `#root`.
const PAGE: &str = r##"<style>
body { margin: 0; font: 14px sans-serif }
.dot::after { content: ''; display: inline-block; width: 6px; height: 6px; border-radius: 50%; background: #555 }
.tag::before { content: '#'; color: #888; padding: 0 3px; background: #eee }
.tag::after { content: attr(data-x) }
.blk::before { content: ''; display: block; height: 4px; margin: 2px 0; background: #ddd }
.abs { position: relative; width: 100px; height: 30px }
.abs::after { content: ''; position: absolute; right: 2px; top: 2px; width: 10px; height: 10px; background: #000 }
.fl { display: flex; gap: 4px }
.fl::before { content: ''; width: 8px; height: 8px; background: #444; order: 2 }
.fl::after { content: ''; width: 12px; height: 4px; background: #444 }
.fl2 { float: left; width: 60px }
.fl2::before { content: ''; float: right; width: 10px; height: 10px; background: #a00 }
.hv::after { content: ''; display: inline-block; position: relative; left: 3px; top: 2px; width: 8px; height: 8px; background: #ccc }
.hv:hover::after { background: #c00; box-shadow: 0 0 0 2px #fcc }
.lb { position: relative; display: inline-flex; justify-content: center; align-items: center; color: transparent }
.lb::before { content: '\200B' }
.lb::after { position: absolute; content: '\200B'; width: 0.3em; height: 0.3em; border-radius: 50%; background: #333 }
.lb:hover::after { background: #888; box-shadow: 0 0 0 4px #ddd }
.big { font-size: 24px }
</style>
<div id="root" style="width: 320px">
<div class="dot">one</div>
<div class="tag" data-x="a">two</div>
<div class="blk">three</div>
<div class="abs hv">four</div>
<div class="fl"><span>five</span></div>
<div class="fl2">six six six six six six</div>
<div class="hv">seven</div>
<div>eight <span class="lb"></span> nine <span class="hv">ten</span></div>
</div>"##;

const CLASSES: [&str; 9] = ["dot", "tag", "blk", "abs", "fl", "fl2", "hv", "lb", "big"];

/// A small seeded generator: xorshift64*.
struct Seeded(u64);

impl Seeded {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// One edit.
enum Edit {
    Script(String),
    /// The pointer over the `n`th element of `#root` and what is in it, or over nothing.
    Hover(Option<u64>),
}

fn edit(rng: &mut Seeded) -> Edit {
    let n = rng.below(1000);
    let v = rng.below(200);
    let class = CLASSES[(v % CLASSES.len() as u64) as usize];
    let pick = format!(
        "const all = [...document.querySelectorAll('#root *')]; const e = all[{n} % all.length];"
    );
    let body = match rng.below(9) {
        0 => format!("e.className = '{class}';"),
        1 => format!("e.classList.toggle('{class}');"),
        2 => format!(
            "if (!e.firstElementChild) e.textContent = 'text {v}'.repeat({} + 1);",
            v % 3
        ),
        3 => format!(
            "const x = document.createElement('div'); x.className = '{class}'; x.textContent = 'new {v}'; e.parentNode.insertBefore(x, e);"
        ),
        4 => "if (document.querySelectorAll('#root *').length > 4 && e.id !== 'root') e.remove();"
            .to_owned(),
        5 => format!("e.setAttribute('data-x', 'x{v}'.repeat({} + 1));", v % 3),
        6 => format!("e.style.display = ['', 'block', 'inline-block', 'flex', 'none'][{v} % 5];"),
        7 => format!("e.style.position = ['', 'relative', 'absolute'][{v} % 3];"),
        _ => return Edit::Hover((rng.below(4) != 0).then_some(n)),
    };
    Edit::Script(format!("{{ {pick} {body} }}"))
}

fn engine() -> LayoutEngine {
    LayoutEngine::new(Arc::new(HeadlessMeasurer))
}

fn sorted_rects(engine: &LayoutEngine) -> Vec<(NodeId, Rect)> {
    let mut rects: Vec<_> = engine.rects().collect();
    rects.sort_by_key(|(node, _)| *node);
    rects
}

/// A page and the engine that is kept up to date with it.
struct Kept {
    runtime: Runtime,
    document: Document,
    engine: LayoutEngine,
    /// What a layout from nothing of the page as it is now cost, by `relayout_nodes`.
    from_scratch: usize,
}

impl Kept {
    fn new() -> Self {
        Self::of(PAGE)
    }

    fn of(page: &str) -> Self {
        let mut runtime = Runtime::new();
        let document = verve_dom::install(
            &mut runtime,
            Options {
                viewport: (800., 600.),
                ..Options::default()
            },
        )
        .expect("the document installs");
        let html = serde_json::to_string(page).unwrap();
        runtime
            .eval(&format!("document.body.innerHTML = {html};"))
            .expect("the page is set");
        let mut engine = engine();
        let update = document.update();
        engine.update(&update.snapshot, &update.changes);
        Self {
            runtime,
            document,
            engine,
            from_scratch: 0,
        }
    }

    fn apply(&mut self, edit: &Edit) -> (UpdateStats, String) {
        match edit {
            Edit::Script(script) => (self.edit(script), script.clone()),
            Edit::Hover(n) => {
                let node = n.and_then(|n| {
                    let dom = self.document.dom();
                    let all = dom.query_all(dom.document, "#root *");
                    (!all.is_empty()).then(|| all[(n % all.len() as u64) as usize])
                });
                (self.hover(node), format!("hover {node:?}"))
            }
        }
    }

    /// Runs `script`, brings the engine up to date, and checks it against one made from nothing.
    fn edit(&mut self, script: &str) -> UpdateStats {
        if let Err(error) = self.runtime.eval(script) {
            panic!("script failed: {error}\n{script}");
        }
        self.compare(script)
    }

    /// The pointer over `node` (over nothing when `None`).
    fn hover(&mut self, node: Option<NodeId>) -> UpdateStats {
        self.document
            .hover(&mut self.runtime, node, &Pointer::default());
        self.compare(&format!("hover {node:?}"))
    }

    fn compare(&mut self, script: &str) -> UpdateStats {
        let update = self.document.update();
        let stats = self
            .engine
            .update_with_stats(&update.snapshot, &update.changes);
        let mut fresh = engine();
        self.from_scratch = fresh
            .update_with_stats(&update.snapshot, &Changes::default())
            .relayout_nodes;
        let (a, b) = (self.engine.display_list(), fresh.display_list());
        assert_eq!(
            a.items, b.items,
            "the display lists differ\nscript: {script}"
        );
        assert_eq!(
            sorted_rects(&self.engine),
            sorted_rects(&fresh),
            "the boxes differ\nscript: {script}"
        );
        let sorted = |engine: &LayoutEngine| {
            let mut all: Vec<_> = engine.fragments().collect();
            all.sort_by_key(|(node, _)| *node);
            all
        };
        assert_eq!(
            sorted(&self.engine),
            sorted(&fresh),
            "the fragments differ\nscript: {script}"
        );
        stats
    }
}

#[test]
fn generated_boxes_after_seeded_edits_are_what_a_layout_from_nothing_gives() {
    on_page(|| {
        for seed in 1..=8_u64 {
            let mut rng = Seeded(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let mut page = Kept::new();
            for step in 0..40 {
                let made = edit(&mut rng);
                // `apply` panics with the script when the two engines differ; the test's output
                // says which seed and step it was.
                let (_, script) = page.apply(&made);
                eprintln!("seed {seed}, step {step}: {script}");
            }
        }
    });
}

#[test]
fn a_pseudo_element_that_comes_and_goes_with_a_class_is_what_a_layout_from_nothing_gives() {
    on_page(|| {
        let mut page = Kept::of(
            "<style>.dot::after { content: ''; display: inline-block; width: 6px; height: 6px; background: #555 }
             .blk::before { content: ''; display: block; height: 4px; background: #ddd }
             .abs { position: relative } .abs::after { content: ''; position: absolute; right: 0; top: 0; width: 5px; height: 5px; background: #000 }
             .tag::before { content: 'x ' }</style>
             <div id=a>one</div><div id=b>two</div><p>after</p>",
        );
        for script in [
            "document.getElementById('a').className = 'dot';",
            "document.getElementById('a').className = 'blk';",
            "document.getElementById('b').className = 'abs';",
            "document.getElementById('a').className = 'tag';",
            "document.getElementById('a').className = '';",
            "document.getElementById('b').className = 'dot abs';",
            "document.getElementById('b').remove();",
        ] {
            let _ = page.edit(script);
        }
    });
}

#[test]
fn a_hover_that_changes_a_pseudo_element_s_background_is_a_repaint_and_moves_nothing() {
    on_page(|| {
        let mut page = Kept::of(
            "<style>.lb { position: relative; display: inline-flex; justify-content: center; align-items: center }
             .lb::before { content: '\\200B' }
             .lb::after { position: absolute; content: '\\200B'; width: 0.3em; height: 0.3em; border-radius: 50%; background: #333 }
             .lb:hover::after { background: #888; box-shadow: 0 0 0 4px #ddd }</style>
             <p>text <span class=lb id=a></span> and <span class=lb id=b></span></p><p>after</p>",
        );
        for node in [Some("a"), Some("b"), None, Some("a")] {
            let node = node.map(|id| {
                let dom = page.document.dom();
                dom.query(dom.document, &format!("#{id}")).unwrap()
            });
            let stats = page.hover(node);
            assert_eq!(stats.relayout_nodes, 0, "{stats:?} {node:?}");
            assert!(stats.changed, "the dot is drawn again: {stats:?} {node:?}");
            assert!(!stats.moved, "{stats:?} {node:?}");
        }
    });
}

#[test]
fn a_hover_that_changes_an_inline_pseudo_element_rereads_only_its_block() {
    on_page(|| {
        let mut page = Kept::of(
            "<style>.tag::before { content: '#'; padding: 0 3px; background: #eee }
             .tag:hover::before { background: #fcc }</style>
             <div class=tag id=a>one</div><div class=tag>two</div><p>after</p><p>and after</p>",
        );
        let node = {
            let dom = page.document.dom();
            dom.query(dom.document, "#a").unwrap()
        };
        let stats = page.hover(Some(node));
        assert!(
            stats.relayout_nodes > 0 && stats.relayout_nodes < page.from_scratch,
            "{stats:?} of {}",
            page.from_scratch
        );
    });
}

#[test]
fn a_text_edit_beside_a_pseudo_element_rereads_only_its_block() {
    on_page(|| {
        let mut page = Kept::of(
            "<style>.tag::before { content: '#'; padding: 0 3px; background: #eee }</style>
             <div class=tag id=a>one</div><div class=tag>two</div><p>after</p><p>and after</p>",
        );
        let stats = page.edit("document.getElementById('a').firstChild.data = 'one, longer';");
        assert!(
            stats.relayout_nodes > 0 && stats.relayout_nodes < page.from_scratch,
            "{stats:?} of {}",
            page.from_scratch
        );
    });
}
