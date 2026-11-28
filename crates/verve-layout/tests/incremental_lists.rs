//! List markers against a layout from nothing: lists whose items are put in, taken out and moved,
//! whose numbering attributes, type, position and direction change, and whose text is edited. After
//! each edit the engine that was brought up to date has to be the one that lays the page out from
//! nothing, in its display list and in the geometry it answers. The edits are seeded, so a failure
//! names the seed and the step. (The page-wide check of the same kind is `incremental.rs`; its
//! harness is private to it.)
#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use verve::Runtime;
use verve_dom::{Changes, Document, NodeId, Options, Rect};
use verve_layout::{HeadlessMeasurer, LayoutEngine, UpdateStats};

mod common;
use common::on_page;

/// Lists: an ordered one with a nested list and a `value`, an `inside` one with an empty item, a
/// string marker, a reversed one. Every item has a marker, and its number depends on the others.
const LISTS: &str = r##"<style>body { margin: 0; font: 14px sans-serif }</style>
<div style="width: 240px">
<ol id="items"><li class="leaf">first</li><li>second<ul><li>nested</li><li>again</li></ul></li><li value="7">third</li></ol>
<ul id="dots" style="list-style-position: inside"><li class="leaf">in</li><li></li></ul>
<ul id="str" style="list-style-type: '- '"><li>a</li><li>b</li></ul>
<ol id="rev" reversed><li>x</li><li>y</li></ol></div>"##;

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

/// One edit of the lists: items put in, taken out and moved, their text, a list's type, position,
/// direction and numbering attributes.
fn list_edit(rng: &mut Seeded) -> String {
    let n = rng.below(1000);
    let v = rng.below(200);
    let pick = format!(
        "const L = [...document.querySelectorAll('ol, ul')]; const l = L[{n} % L.length]; \
         const items = [...l.children].filter((c) => c.tagName === 'LI'); \
         const i = items.length ? items[{v} % items.length] : null;"
    );
    let body = match rng.below(10) {
        0 => format!(
            "const x = document.createElement('li'); x.textContent = 'new {v}'; l.insertBefore(x, i);"
        ),
        1 => "if (i && items.length > 1) i.remove();".to_owned(),
        2 => "if (i) l.insertBefore(i, l.firstChild);".to_owned(),
        3 => "if (i) l.appendChild(i);".to_owned(),
        4 => format!(
            "if (i && !i.firstElementChild) i.textContent = 'text {v}'.repeat({} + 1);",
            v % 4
        ),
        5 => format!(
            "l.style.listStyleType = [\"decimal\", \"lower-roman\", \"square\", \"none\", \"upper-alpha\", \"'* '\", \"circle\"][{v} % 7];"
        ),
        6 => format!(
            "l.style.listStylePosition = '{}';",
            ["inside", "outside"][(v % 2) as usize]
        ),
        7 => format!(
            "l.setAttribute('start', String({v} % 6)); if ({v} % 2) l.setAttribute('reversed', ''); else l.removeAttribute('reversed');"
        ),
        8 => format!("if (i) i.setAttribute('value', String({v} % 9));"),
        _ => format!(
            "l.style.direction = '{}';",
            ["rtl", "ltr"][(v % 2) as usize]
        ),
    };
    format!("{{ {pick} {body} }}")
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
        Self::of(LISTS)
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

    /// Runs `script`, brings the engine up to date, and checks it against one made from nothing.
    fn edit(&mut self, script: &str) -> UpdateStats {
        if let Err(error) = self.runtime.eval(script) {
            panic!("script failed: {error}\n{script}");
        }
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
fn list_markers_after_seeded_edits_are_what_a_layout_from_nothing_gives() {
    on_page(|| {
        for seed in 1..=8_u64 {
            let mut rng = Seeded(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let mut page = Kept::new();
            for step in 0..40 {
                let script = list_edit(&mut rng);
                // `edit` panics with the script when the two engines differ; the test's output
                // says which seed and step it was.
                eprintln!("seed {seed}, step {step}: {script}");
                let _ = page.edit(&script);
            }
        }
    });
}

#[test]
fn a_text_edit_in_a_list_item_keeps_its_marker_and_rereads_only_its_block() {
    on_page(|| {
        let mut page = Kept::new();
        let stats = page.edit(
            "document.querySelector('#items > li').textContent = 'first, longer than it was';",
        );
        assert!(
            stats.relayout_nodes > 0 && stats.relayout_nodes < page.from_scratch,
            "{stats:?} of {}",
            page.from_scratch
        );
        // The same for an item whose marker is a fragment of its line.
        let stats = page.edit("document.querySelector('#dots > li').textContent = 'inside text';");
        assert!(
            stats.relayout_nodes > 0 && stats.relayout_nodes < page.from_scratch,
            "{stats:?} of {}",
            page.from_scratch
        );
    });
}

#[test]
fn an_item_put_in_taken_out_or_moved_renumbers_as_a_layout_from_nothing_does() {
    on_page(|| {
        let mut page = Kept::new();
        for script in [
            "{ const l = document.getElementById('items'); const x = document.createElement('li'); x.textContent = 'new'; l.prepend(x); }",
            "document.querySelector('#items > li:nth-child(2)').remove();",
            "{ const l = document.getElementById('items'); l.appendChild(l.firstElementChild); }",
            "document.getElementById('items').setAttribute('start', '5');",
            "document.getElementById('items').style.listStyleType = 'lower-roman';",
            "document.getElementById('items').style.listStylePosition = 'inside';",
            "document.getElementById('rev').removeAttribute('reversed');",
        ] {
            let _ = page.edit(script);
        }
    });
}

#[test]
fn an_item_with_no_marker_that_changes_what_it_inherits_is_no_full_layout() {
    on_page(|| {
        // `list-style: none` (Tailwind's preflight) has nothing to show: a colour on the item is
        // the item's own reread, not a layout of the page.
        let mut page = Kept::of(
            "<style>ul { list-style: none } li.hot { color: red }</style>
             <ul><li>a</li><li>b</li><li>c</li></ul><p>after</p>",
        );
        let stats = page.edit("document.querySelector('li').className = 'hot';");
        assert!(
            stats.relayout_nodes < page.from_scratch,
            "{stats:?} of {}",
            page.from_scratch
        );
    });
}

#[test]
fn a_marker_that_only_changes_its_colour_is_a_repaint() {
    on_page(|| {
        let mut page = Kept::of(
            "<style>.hot::marker { color: red }</style>
             <ul><li>a</li><li>b</li></ul><ol><li>c</li><li>d</li></ol>",
        );
        for script in [
            "document.querySelector('ul > li').className = 'hot';",
            "document.querySelector('ol > li').className = 'hot';",
            "document.querySelector('ul > li').className = '';",
        ] {
            let stats = page.edit(script);
            assert_eq!(stats.relayout_nodes, 0, "{stats:?} {script}");
            assert!(
                stats.changed,
                "the marker is drawn again: {stats:?} {script}"
            );
        }
    });
}
