//! The incremental engine against the whole one: after each of many edits, the engine that was
//! brought up to date with what changed has to be the engine that lays the document out from
//! nothing, in its display list and in the geometry it answers. The edits are seeded, so a
//! failure names the seed and the step that reproduce it.
#![allow(clippy::unwrap_used)]

use std::collections::HashMap;
use std::sync::Arc;

use verve::Runtime;
use verve_dom::{Changes, Document, NodeId, Options, Pointer, Rect};
use verve_layout::{HeadlessMeasurer, LayoutEngine, UpdateStats};

mod common;
use common::on_page;

/// A page with a scroll container of rows, nested boxes, a flex row and rules that reach
/// descendants, next siblings and the element itself.
const PAGE: &str = r##"
<style>
  body { margin: 0; font: 14px sans-serif }
  #scroller { height: 120px; width: 300px; overflow: auto }
  .row { height: 30px; display: flex; gap: 4px }
  .hot { background: #f80 }
  .hot > span { color: #c00 }
  .hot + div { margin-top: 4px }
  .card { position: relative; padding: 4px; border: 1px solid #888; margin: 2px }
  .wide { width: 200px }
  .row:hover { background: #def }
  #scroller > .row:hover { box-shadow: 0 0 4px #888 }
  .leaf:hover { background: #ffe; cursor: pointer }
  .card:hover { outline: 2px solid blue }
  td:hover { color: #c00 }
  .wide:hover { border-color: red }
  .dim { opacity: .5; color: gray }
  .err { outline: 2px solid red; color: #c00 }
</style>
<div id="app">
  <a id="big" href="#x" style="display: block; height: 300px; padding-top: 250px; box-sizing: border-box; cursor: pointer"><div style="height: 20px; background: #ddd"></div></a>
  <canvas id="cv" width="20" height="20"></canvas>
  <div hidden id="sprite"><svg><symbol id="ic" viewBox="0 0 10 10"><path id="icp" d="M0 0h10v10z" fill="red"/></symbol></svg></div>
  <svg width="20" height="20"><use href="#ic"/></svg>
  <div id="scroller">
    ROWS
  </div>
  <div id="plain" style="height: 60px; width: 200px; overflow: auto"><div style="height: 200px; width: 400px">plain</div></div>
  <div id="stuck" style="height: 60px; width: 200px; overflow: auto"><div style="position: sticky; top: 0; background: #eee">head</div><div style="height: 200px">body</div></div>
  <div class="card"><span class="leaf">a</span><div class="card"><span class="leaf">b</span></div></div>
  <div class="card"><span class="leaf">c</span><span>d</span></div>
  <div class="row"><div class="card">e</div><div class="card"><span class="leaf">f</span></div></div>
  MORE
  <div class="card" style="position: absolute; left: 20px; top: 300px">g</div>
</div>
BODYMORE
"##;

/// What the page has besides: shapes that the reread, the atoms and `settle` each have their own
/// way with. A wrapping inline-block, a block inside a fixed-width one, percent padding, an
/// absolute box that follows its ghost, an image with a ratio, a table, line clamps.
const MORE: &str = r##"
  <div style="width: 200px"><span id="ib" class="leaf" style="display: inline-block">one two three four five six seven eight nine ten eleven twelve</span> tail</div>
  <div>a <span style="display: inline-block; width: 100px; vertical-align: top"><p class="leaf" style="margin: 0">x</p></span> b</div>
  <div id="next">next</div>
  <div style="width: 220px"><span class="leaf">beside</span> <span style="display: inline-block; padding: 0 4px">badge <span class="leaf">in</span></span> <img style="width: 12px; height: 12px" alt=""> and <span style="display: inline-flex">flex</span> more</div>
  <div style="width: 200px"><div style="padding: 5%; border: 1px solid #aaa"><span class="leaf">percent padding</span></div></div>
  <div style="position: relative; width: 150px"><div><span class="leaf">wrapper</span><div style="position: absolute">ghost</div></div></div>
  <img style="width: 80px; aspect-ratio: 2 / 1" alt="ratio">
  <table><tr><td>one</td><td>two <span class="leaf">three</span></td></tr><tr><td class="leaf">four</td><td>five</td></tr></table>
  <div style="display: -webkit-box; -webkit-line-clamp: 2; -webkit-box-orient: vertical; overflow: hidden; width: 120px"><span class="leaf">some words that wrap on and on and on over three or four lines</span></div>
  <div style="width: 150px; overflow: hidden; text-overflow: ellipsis; white-space: nowrap"><span class="leaf">clipped with an ellipsis at the end</span></div>
  <div style="width: 120px; height: 300px"><p class="leaf">edit me</p><div><span class="leaf">before<div>block</div>after</span></div></div>
  <div style="width: 160px"><p class="err">Required</p><div class="dim">Saving</div><p>tail</p></div>
"##;

/// Floats, a float cleared and one beside a block that avoids it: with one, no block of the page
/// is reread, so the seeded edits run over the page with and without them.
const FLOATS: &str = r##"
  <div id="flo"><div style="float: left; width: 50px; height: 100px; background: red"></div></div>
  <div id="after" class="leaf" style="clear: both; height: 20px; background: blue"></div>
  <div style="float: left; width: 100px; height: 60px; background: #ccc"></div>
  <div><div id="bfc" class="leaf" style="overflow: hidden; background: #eee">beside the float</div></div>
"##;

fn page(floats: bool) -> String {
    let rows: String = (0..20)
        .map(|n| {
            format!(r#"<div class="row"><span class="leaf">row {n}</span><span>x</span></div>"#)
        })
        .collect();
    let more = format!("{MORE}{}", if floats { FLOATS } else { "" });
    PAGE.replace("ROWS", &rows)
        .replace("BODYMORE", MORE)
        .replace("MORE", &more)
}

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

/// A selection over an element's contents, a caret in it, or none.
fn selection_script(v: u64) -> String {
    format!(
        "const s = getSelection(); s.removeAllRanges(); if ({v} % 3) {{ const r = document.createRange(); r.selectNodeContents(e); if ({v} % 3 == 2) r.collapse(true); s.addRange(r); }}"
    )
}

/// The script that picks the `n`th element of `#app`, or of the shapes that are children of the
/// body (blocks that are chunks of their own, the ones an edit in place can paint alone), as `e`.
fn pick_script(n: u64) -> String {
    format!(
        "const E = [...document.querySelectorAll('#app div, #app span, #app p, #app td')]; \
         for (const top of document.body.children) if (top.tagName === 'DIV' && top.id !== 'app') E.push(top, ...top.querySelectorAll('div, span, p, td')); \
         const e = E[{n} % E.length];"
    )
}

/// A change of looks that takes an outline or a group of opacity away (or puts it on), in the same
/// update as a change of the text of the block.
fn toggled_with_text(v: u64, class: &str) -> String {
    format!(
        "e.classList.toggle('{class}'); const t = [...e.childNodes].find((n) => n.nodeType === 3); if (t) t.nodeValue = 'text {v}'.repeat({} + 1);",
        v % 3
    )
}

/// The shorthands a `:hover` rule says: they add longhands the style did not have.
fn shorthand_edit(v: u64) -> String {
    let background = match v % 4 {
        0 => format!("rgb({v}, 90, 40)"),
        1 => "linear-gradient(red, blue)".to_owned(),
        2 => format!("rgb({v}, 20, 20) no-repeat"),
        _ => String::new(),
    };
    let line = if v.is_multiple_of(3) {
        ""
    } else {
        "2px solid #36c"
    };
    match v % 2 {
        0 => format!("e.style.background = '{background}';"),
        _ if v % 4 == 1 => format!("e.style.borderColor = '{line}';"),
        _ => format!("e.style.outline = '{line}';"),
    }
}

/// One edit of the page, as a script: it picks the `n`th element of `#app` and changes it.
fn edit(rng: &mut Seeded) -> String {
    let n = rng.below(1000);
    let v = rng.below(200);
    let pick = pick_script(n);
    let body = match rng.below(31) {
        0 => format!("e.style.backgroundColor = 'rgb({v}, {}, 90)';", 255 - v),
        1 => format!(
            "e.style.boxShadow = '{}';",
            if v.is_multiple_of(2) {
                ""
            } else {
                "0 0 6px rgba(0,0,0,.4)"
            }
        ),
        2 => format!(
            "e.style.opacity = '{}';",
            if v.is_multiple_of(3) { "1" } else { "0.5" }
        ),
        3 => format!(
            "e.style.outline = '{}';",
            if v.is_multiple_of(2) {
                ""
            } else {
                "2px solid red"
            }
        ),
        4 => format!("e.style.cursor = '{}';", ["pointer", "default"][(v % 2) as usize]),
        5 => format!("e.style.width = '{}px';", 40 + v),
        6 => format!(
            "e.style.display = '{}';",
            if v.is_multiple_of(4) { "none" } else { "" }
        ),
        7 => format!(
            "if (e.classList.contains('leaf')) e.textContent = 'text {v}'.repeat({} + 1);",
            v % 5
        ),
        8 => "const keep = ['app', 'scroller', 'cv', 'sprite'].map((id) => document.getElementById(id)); if (!keep.some((k) => !k || e.contains(k))) e.remove();".to_owned(),
        9 => format!(
            "const c = document.createElement('div'); c.className = 'card'; c.textContent = 'new {v}'; e.appendChild(c);"
        ),
        10 => format!("e.style.setProperty('--x', '{v}');"),
        11 => "e.classList.toggle('hot');".to_owned(),
        12 => format!(
            "const k = document.getElementById(['scroller', 'plain', 'stuck'][{} % 3]); if (k) {{ k.scrollTop = {v}; k.scrollLeft = {}; }}",
            n,
            v / 2
        ),
        13 => "e.classList.toggle('wide');".to_owned(),
        14 => format!("e.style.borderColor = 'rgb(0, {v}, 0)';"),
        // A drawing on a canvas, a change to what a `<use>` copies from a hidden sprite, and a
        // sprite that is put in or taken out.
        15 => format!(
            "const c = document.getElementById('cv'); if (c) {{ const g = c.getContext('2d'); g.fillStyle = 'rgb({v}, 0, 0)'; g.fillRect(0, 0, 10, 10); }}"
        ),
        16 => format!(
            "const p = document.getElementById('icp'); if (p) p.setAttribute('fill', 'rgb(0, {v}, 0)');"
        ),
        17 => "const s = document.getElementById('sprite'); if (s) s.innerHTML = s.innerHTML ? '' : '<svg><symbol id=\"ic\" viewBox=\"0 0 10 10\"><path id=\"icp\" d=\"M0 0h10v10z\" fill=\"blue\"/></symbol></svg>';"
            .to_owned(),
        // Text and structure, as a framework writes them: a text node's data, a child inserted
        // before another, one moved to the front of its parent, the colour or the font of
        // something inline, a span put into a block and taken out again.
        19 => format!(
            "const t = [...e.childNodes].find((n) => n.nodeType === 3); if (t) t.nodeValue = 'value {v}'.repeat({} + 1);",
            v % 4
        ),
        20 => format!(
            "const s = document.createElement('span'); s.className = 'leaf'; s.textContent = 'in {v}'; e.insertBefore(s, e.firstChild);"
        ),
        21 => "const keep = ['app', 'scroller', 'cv', 'sprite'].map((id) => document.getElementById(id)); const p = e.parentNode; if (p && p !== document.body && !keep.some((k) => !k || e.contains(k))) p.insertBefore(e, p.firstChild);".to_owned(),
        22 => format!("e.style.color = 'rgb({v}, 40, {})';", 255 - v),
        23 => format!("e.style.fontSize = '{}px';", 10 + v % 10),
        24 => "const w = [...e.children].find((c) => c.tagName === 'SPAN'); if (w) w.remove();".to_owned(),
        25 => format!("e.appendChild(document.createTextNode(' tail {v}'));"),
        26 => selection_script(v),
        27 | 28 => shorthand_edit(v),
        29 => toggled_with_text(v, "err"),
        30 => toggled_with_text(v, "dim"),
        _ => format!("e.style.borderRadius = '{}px';", v % 12),
    };
    format!("{{ {pick} {body} }}")
}

fn run(runtime: &mut Runtime, source: &str) {
    if let Err(error) = runtime.eval(source) {
        panic!("script failed: {error}\n{source}");
    }
}

fn document(runtime: &mut Runtime, html: &str) -> Document {
    let document = verve_dom::install(
        runtime,
        Options {
            viewport: (800., 600.),
            ..Options::default()
        },
    )
    .expect("the document installs");
    let html = serde_json::to_string(html).unwrap();
    run(runtime, &format!("document.body.innerHTML = {html};"));
    document
}

fn engine() -> LayoutEngine {
    LayoutEngine::new(Arc::new(HeadlessMeasurer))
}

fn sorted_rects(engine: &LayoutEngine) -> Vec<(NodeId, Rect)> {
    let mut rects: Vec<_> = engine.rects().collect();
    rects.sort_by_key(|(node, _)| *node);
    rects
}

/// What the two engines answer is the same, or says where it is not.
fn same(kept: &LayoutEngine, fresh: &LayoutEngine) -> Result<(), String> {
    let (a, b) = (kept.display_list(), fresh.display_list());
    if a.items != b.items {
        let at = a.items.iter().zip(b.items.iter()).position(|(x, y)| x != y);
        return Err(format!(
            "the display lists differ: {} and {} items, first difference at {at:?}: {:?} against {:?}",
            a.items.len(),
            b.items.len(),
            at.map(|i| &a.items[i]),
            at.map(|i| &b.items[i]),
        ));
    }
    if (a.rasters != b.rasters) || (a.vectors != b.vectors) || (a.root != b.root) {
        return Err("rasters, vectors or root differ".to_owned());
    }
    if a.scrolls != b.scrolls {
        return Err(format!(
            "the scroll tables differ: {:?} and {:?}",
            a.scrolls, b.scrolls
        ));
    }
    let chunks = a.chunks();
    let mut next = 0;
    for chunk in chunks {
        if chunk.range.start != next || chunk.range.is_empty() {
            return Err(format!(
                "the chunks are not a partition at {next}: {chunk:?}"
            ));
        }
        next = chunk.range.end;
    }
    if next != a.items.len() {
        return Err(format!(
            "the chunks end at {next} of {} items",
            a.items.len()
        ));
    }
    if sorted_rects(kept) != sorted_rects(fresh) {
        return Err("the boxes differ".to_owned());
    }
    if kept.scroll_offsets() != fresh.scroll_offsets() {
        return Err("the scroll offsets differ".to_owned());
    }
    let sorted = |engine: &LayoutEngine| {
        let mut all: Vec<_> = engine.fragments().collect();
        all.sort_by_key(|(node, _)| *node);
        all
    };
    if sorted(kept) != sorted(fresh) {
        return Err("the fragments differ".to_owned());
    }
    Ok(())
}

/// The wheel of a list that has its chunks (which a walk over the point leaves out) is the wheel
/// of the same list walked whole.
fn wheel_agrees(kept: &LayoutEngine) -> Result<(), String> {
    let list = kept.display_list();
    let whole = verve_layout::DisplayList {
        chunks: Default::default(),
        ..(*list).clone()
    };
    for x in [10., 150., 400., 790.] {
        for y in [10., 100., 200., 300., 500., 599.] {
            for by in [[0., 60.], [0., -60.], [30., 0.], [0., 5000.]] {
                let (a, b) = (
                    list.wheel(x, y, by, &|_| None),
                    whole.wheel(x, y, by, &|_| None),
                );
                if a != b {
                    return Err(format!(
                        "a wheel at ({x}, {y}) by {by:?}: {a:?} against {b:?}"
                    ));
                }
            }
        }
    }
    Ok(())
}

/// A caret in each text of the page is where a layout from nothing puts it.
fn carets_agree(
    document: &Document,
    kept: &LayoutEngine,
    fresh: &LayoutEngine,
) -> Result<(), String> {
    let dom = document.dom();
    for node in dom.subtree(dom.body) {
        if !dom.get(node).is_some_and(|found| found.is_text()) {
            continue;
        }
        for at in [0, 1, 4] {
            let (a, b) = (
                kept.range_rects((node, at), (node, at)),
                fresh.range_rects((node, at), (node, at)),
            );
            if a != b {
                return Err(format!("a caret at ({node}, {at}): {a:?} against {b:?}"));
            }
        }
    }
    Ok(())
}

/// The tables of geometry the document keeps, as the renderer's layout provider keeps them: made
/// whole from the engine after an update that moved boxes, patched with what the update says it
/// edited, and left alone by one that moved nothing.
#[derive(Debug, PartialEq)]
struct Tables {
    rects: HashMap<NodeId, Rect>,
    extents: HashMap<NodeId, [f32; 2]>,
    fragments: HashMap<NodeId, Vec<Rect>>,
}

impl Tables {
    fn of(engine: &LayoutEngine) -> Self {
        let rects: HashMap<NodeId, Rect> = engine.rects().collect();
        let extents = rects
            .keys()
            .filter_map(|&node| Some((node, engine.scroll_extent(node)?)))
            .collect();
        Self {
            rects,
            extents,
            fragments: engine.fragments().collect(),
        }
    }

    /// What the provider does with the update `stats` describes (a copy of its rule: the
    /// `verve-electron` test checks the provider itself). Answers whether any rect was patched.
    fn follow(&mut self, engine: &mut LayoutEngine, stats: UpdateStats, changes: &Changes) -> bool {
        if stats.moved || changes.is_empty() {
            *self = Self::of(engine);
            return false;
        }
        let edits = engine.take_edits();
        for node in &edits.gone {
            self.rects.remove(node);
            self.extents.remove(node);
            self.fragments.remove(node);
        }
        let moved = !edits.rects.is_empty();
        self.rects.extend(edits.rects);
        self.extents.extend(edits.scroll_extents);
        self.fragments.extend(edits.fragments);
        moved
    }

    /// Whether they are the tables a layout from nothing gives.
    fn agree(&self, fresh: &LayoutEngine) -> Result<(), String> {
        let whole = Self::of(fresh);
        for (what, a, b) in [
            (
                "rects",
                format!("{:?}", sorted(&self.rects)),
                format!("{:?}", sorted(&whole.rects)),
            ),
            (
                "extents",
                format!("{:?}", sorted(&self.extents)),
                format!("{:?}", sorted(&whole.extents)),
            ),
            (
                "fragments",
                format!("{:?}", sorted(&self.fragments)),
                format!("{:?}", sorted(&whole.fragments)),
            ),
        ] {
            if a != b {
                return Err(format!("the patched {what} differ: {a} against {b}"));
            }
        }
        Ok(())
    }
}

fn sorted<T: Clone>(table: &HashMap<NodeId, T>) -> Vec<(NodeId, T)> {
    let mut all: Vec<_> = table
        .iter()
        .map(|(node, value)| (*node, value.clone()))
        .collect();
    all.sort_by_key(|(node, _)| *node);
    all
}

/// A page and the engine that is kept up to date with it.
struct Kept {
    runtime: Runtime,
    document: Document,
    engine: LayoutEngine,
    /// The tables of geometry as the document would keep them.
    tables: Tables,
    /// What the last `edit` cost a layout from scratch of the same page, by `relayout_nodes`.
    from_scratch: usize,
}

impl Kept {
    fn new() -> Self {
        Self::of(&page(false))
    }

    /// The engine of a page of `html` (the body's content).
    fn of(html: &str) -> Self {
        let mut runtime = Runtime::new();
        let document = document(&mut runtime, html);
        let mut engine = engine();
        let update = document.update();
        engine.update(&update.snapshot, &update.changes);
        Self {
            runtime,
            document,
            tables: Tables::of(&engine),
            engine,
            from_scratch: 0,
        }
    }

    /// Where the first element `selector` matches is, in the engine kept.
    fn top_of(&self, selector: &str) -> f32 {
        let dom = self.document.dom();
        let node = dom.query(dom.document, selector).unwrap();
        self.engine.rect(node).unwrap().y
    }

    /// The scroll container `#scroller`.
    fn scroller(&self) -> NodeId {
        let dom = self.document.dom();
        dom.query(dom.document, "#scroller").unwrap()
    }

    /// Runs `script` and brings the engine up to date; what it did, and whether it is what a
    /// layout from scratch gives.
    fn edit(&mut self, script: &str) -> UpdateStats {
        run(&mut self.runtime, script);
        self.compare(script)
    }

    /// The pointer is over the first element `selector` matches (over nothing when empty).
    fn hover(&mut self, selector: &str) -> UpdateStats {
        let node = {
            let dom = self.document.dom();
            (!selector.is_empty()).then(|| dom.query(dom.document, selector).unwrap())
        };
        self.document
            .hover(&mut self.runtime, node, &Pointer::default());
        self.compare(&format!("hover {selector}"))
    }

    /// Brings the engine up to date with what `script` did, and checks it against a fresh one.
    fn compare(&mut self, script: &str) -> UpdateStats {
        let update = self.document.update();
        let stats = self
            .engine
            .update_with_stats(&update.snapshot, &update.changes);
        self.tables.follow(&mut self.engine, stats, &update.changes);
        let selection = self.document.selection_boundaries(&mut self.runtime);
        self.engine.set_selection(selection);
        let mut fresh = engine();
        self.from_scratch = fresh
            .update_with_stats(&update.snapshot, &Changes::default())
            .relayout_nodes;
        fresh.set_selection(selection);
        if let Err(why) = same(&self.engine, &fresh)
            .and_then(|()| wheel_agrees(&self.engine))
            .and_then(|()| self.tables.agree(&fresh))
        {
            panic!(
                "{why}
script: {script}"
            );
        }
        stats
    }
}

#[test]
fn a_background_change_repaints_without_laying_out() {
    on_page(|| {
        let mut page = Kept::new();
        let stats = page.edit("document.querySelector('.card').style.backgroundColor = 'red';");
        assert!(stats.changed);
        assert_eq!(stats.relayout_nodes, 0);
    });
}

/// The pointer moving from row to row repaints the chunks of the two rows, places nothing and
/// moves no box; a `:hover` rule that changes more (an outline, a colour) is still what a layout
/// from nothing gives.
#[test]
fn a_hover_repaints_the_chunks_of_the_rows_and_moves_nothing() {
    on_page(|| {
        let mut page = Kept::new();
        page.edit("const r = document.querySelectorAll('#scroller .row'); r[3].id = 'r3'; r[5].id = 'r5';");
        let first = page.hover("#r3");
        assert_eq!(first.relayout_nodes, 0);
        assert_eq!(first.rebuilt_chunks, 1);
        assert!(!first.moved);
        let next = page.hover("#r5");
        assert_eq!(next.relayout_nodes, 0);
        assert_eq!(next.rebuilt_chunks, 2, "the row left and the row entered");
        assert!(!next.moved);
        for selector in [".card", "td", "#r3 .leaf", "#r5", "#scroller", ""] {
            page.hover(selector);
        }
    });
}

/// Children of a scroll container that paint in another order than the boxes come in (flex
/// `order`): the chunks of two hovered ones are made again in the list's order.
#[test]
fn a_hover_between_boxes_painted_out_of_order_is_what_a_layout_from_nothing_gives() {
    on_page(|| {
        let mut page = small(
            r##"<style>.i { height: 30px } .i:hover { background: #def }</style>
<div style="display: flex; flex-direction: column; height: 60px; overflow: auto">
<div class="i" id="a" style="order: 3">a</div><div class="i" id="b" style="order: 1">b</div><div class="i" id="c" style="order: 2">c</div></div>"##,
        );
        for selector in ["#a", "#b", "#c", "#a", ""] {
            page.hover(selector);
        }
    });
}

/// A box that clips with rounded corners cuts its text and descendants by them: they are in
/// other chunks, so a change of the radii is not a repaint of the box's own.
#[test]
fn a_change_of_the_corners_of_a_box_that_clips_is_what_a_layout_from_nothing_gives() {
    on_page(|| {
        let mut page = small(
            r##"<style>.k { height: 40px; overflow: hidden; background: #eee } .k:hover { border-radius: 20px }</style>
<div style="height: 60px; overflow: auto"><div class="k" id="k"><div style="height: 30px; background: red">inside</div></div><div style="height: 200px">tall</div></div>"##,
        );
        page.hover("#k");
        page.edit("document.getElementById('k').style.borderRadius = '8px';");
        page.hover("");
    });
}

/// A hover under a scroll that happened since: the boxes are the ones the scroll put them in.
#[test]
fn a_hover_after_a_scroll_is_what_a_layout_from_nothing_gives() {
    on_page(|| {
        let mut page = Kept::new();
        page.edit("document.querySelectorAll('#scroller .row')[10].id = 'r10';");
        page.hover("#scroller .row");
        page.edit("document.getElementById('scroller').scrollTop = 150;");
        let stats = page.hover("#r10");
        assert_eq!(stats.relayout_nodes, 0);
        page.edit("document.getElementById('scroller').scrollTop = 20;");
        page.hover("#scroller .leaf");
    });
}

/// The first hover after a scroll paints the chunks of the rows from the places the last layout
/// gave them (a scroll of frames moves none of them), so it places nothing, and the list is the
/// one a layout from nothing gives.
#[test]
fn the_first_hover_after_a_scroll_places_nothing() {
    on_page(|| {
        // A sticky box places the boxes again for every scroll.
        let mut page = Kept::of(&page(false).replace("position: sticky; top: 0;", ""));
        page.edit("document.querySelectorAll('#scroller .row')[10].id = 'r10';");
        for (n, top) in [150., 20., 70.].into_iter().enumerate() {
            scrolled(
                &mut page,
                &format!("document.getElementById('scroller').scrollTop = {top};"),
            );
            assert!(!page.engine.is_placed(), "the scroll placed the page");
            let selector = ["#r10", "#scroller .leaf", "#r10"][n];
            let node = {
                let dom = page.document.dom();
                dom.query(dom.document, selector).unwrap()
            };
            page.document
                .hover(&mut page.runtime, Some(node), &Pointer::default());
            let update = page.document.update();
            let stats = page
                .engine
                .update_with_stats(&update.snapshot, &update.changes);
            assert!(stats.changed && !stats.moved, "step {n}: {stats:?}");
            assert_eq!(stats.relayout_nodes, 0, "step {n}");
            assert!(stats.rebuilt_chunks >= 1, "step {n}: {stats:?}");
            assert!(
                !page.engine.is_placed(),
                "the first hover after the scroll {n} placed the page"
            );
            // A layout from nothing: an engine that has laid out the snapshot before the hover
            // would take the empty `Changes` for "nothing changed" and miss it.
            let mut fresh = engine();
            fresh.update_with_stats(&update.snapshot, &Changes::default());
            same(&page.engine, &fresh).unwrap_or_else(|why| panic!("step {n}: {why}"));
        }
    });
}

/// Runs `script` and brings the engine up to date as the renderer does, without asking where
/// any box is: what the update did, a layout from nothing of the same document, and the tables
/// patched as the document's are.
fn stepped(page: &mut Kept, script: &str) -> (UpdateStats, LayoutEngine) {
    run(&mut page.runtime, script);
    let update = page.document.update();
    let stats = page
        .engine
        .update_with_stats(&update.snapshot, &update.changes);
    page.tables.follow(&mut page.engine, stats, &update.changes);
    let mut fresh = engine();
    fresh.update(&update.snapshot, &Changes::default());
    (stats, fresh)
}

/// A text edit that moves no box lays the block out in place: nothing is placed, only the chunk
/// of the text of that block is made again, and the tables are told of the inline elements whose
/// lines changed and of nothing else.
#[test]
fn a_text_edit_that_moves_nothing_places_nothing_and_paints_its_block_alone() {
    on_page(|| {
        let mut page = small(
            r##"<div id="a" style="height: 20px">one two</div>
<div id="b" style="height: 20px">three <span id="s" class="leaf">four</span></div>
<div id="c" style="height: 20px">five</div><div id="d">tail</div>"##,
        );
        let (stats, fresh) = stepped(
            &mut page,
            "document.getElementById('a').firstChild.data = 'one two three';",
        );
        assert!(stats.edited && !stats.moved && stats.changed, "{stats:?}");
        assert!(stats.relayout_nodes > 0 && stats.relayout_nodes < fresh.stats().relayout_nodes);
        assert_eq!(stats.rebuilt_chunks, 1, "the text of the block");
        assert!(!page.engine.is_placed(), "the edit placed the page");
        same(&page.engine, &fresh).unwrap();
        page.tables.agree(&fresh).unwrap();
        // An inline element in the block: its rect and its fragments are patched.
        let (stats, fresh) = stepped(
            &mut page,
            "document.getElementById('s').textContent = 'four and more';",
        );
        assert!(stats.edited && !stats.moved, "{stats:?}");
        assert!(!page.engine.is_placed(), "the edit placed the page");
        let span = {
            let dom = page.document.dom();
            dom.query(dom.document, "#s").unwrap()
        };
        assert!(
            page.tables.fragments.contains_key(&span),
            "the span has fragments"
        );
        same(&page.engine, &fresh).unwrap();
        page.tables.agree(&fresh).unwrap();
        // The element goes: nothing is left of it in the tables.
        let (stats, fresh) = stepped(
            &mut page,
            "document.getElementById('s').style.display = 'none';",
        );
        assert!(stats.edited, "{stats:?}");
        same(&page.engine, &fresh).unwrap();
        page.tables.agree(&fresh).unwrap();
    });
}

/// A line that gets longer moves the atoms after it; a few boxes moved is still an edit in place,
/// and what is not is the whole layout.
#[test]
fn a_text_edit_that_moves_atoms_is_laid_out_in_place_and_one_that_moves_a_lot_is_not() {
    on_page(|| {
        let mut page = small(
            r##"<div id="p" style="width: 300px"><span id="t">text</span> <span style="display: inline-block; width: 20px; height: 10px; background: red">badge <span>in</span></span> <span style="display: inline-flex">flex</span> after</div>
<div id="q">next</div><div id="r">last</div>"##,
        );
        let (stats, fresh) = stepped(
            &mut page,
            "document.getElementById('t').textContent = 'much longer text';",
        );
        assert!(stats.edited && !stats.moved, "{stats:?}");
        same(&page.engine, &fresh).unwrap();
        page.tables.agree(&fresh).unwrap();
        // A line that wraps makes the block taller and moves what is below it: laid out whole.
        let (stats, fresh) = stepped(
            &mut page,
            "document.getElementById('t').textContent = 'text '.repeat(40);",
        );
        assert!(stats.moved && !stats.edited, "{stats:?}");
        same(&page.engine, &fresh).unwrap();
        page.tables.agree(&fresh).unwrap();
    });
}

/// What the old looks of a block put outside the chunks of its text (an outline at the end of the
/// stacking context, a group of opacity) goes with them: a block that loses one in the update that
/// changes its text is a layout from nothing.
#[test]
fn a_block_that_loses_an_outline_or_a_group_of_opacity_with_its_text_is_laid_out_whole() {
    on_page(|| {
        let mut page = small(
            r##"<style>.err { color: #c00; outline: 2px solid #c00 } .pending { opacity: .5; color: gray }</style>
<p id="h" class="err" style="margin: 0">Required</p><div style="height: 20px">tail</div>
<div id="t"><p>Status:</p><p id="g" class="pending" style="margin: 0">Saving</p></div><div id="e">end</div><div>last</div>"##,
        );
        for script in [
            "document.getElementById('h').className = '';",
            "document.getElementById('h').className = 'err'; document.getElementById('h').firstChild.data = 'Required field';",
            "{ const g = document.getElementById('g'); g.className = ''; g.firstChild.data = 'Saved'; }",
            "{ const g = document.getElementById('g'); g.className = 'pending'; g.firstChild.data = 'Saving again'; }",
            // The same looks, a new text, in a block that paints in its chunks alone: in place.
            "document.getElementById('e').firstChild.data = 'the end';",
        ] {
            let (stats, fresh) = stepped(&mut page, script);
            same(&page.engine, &fresh).unwrap_or_else(|why| panic!("{why}\nscript: {script}"));
            page.tables.agree(&fresh).unwrap();
            if script.contains("the end") {
                assert!(stats.edited, "{stats:?}");
            } else {
                assert!(!stats.edited, "{script}: {stats:?}");
            }
        }
    });
}

/// An inline element around a block has lines in the anonymous blocks on both sides of it: an edit
/// of one of them tells the tables of all the lines or of none.
#[test]
fn an_edit_beside_an_inline_element_around_a_block_leaves_all_its_lines() {
    on_page(|| {
        let mut page = small(
            r##"<div id="c" style="height: 300px; width: 100px">
<p id="a">edit me</p>
<div><span id="s">before<div id="b">block</div>after</span></div></div><div>below</div>"##,
        );
        for script in [
            "document.getElementById('a').firstChild.data = 'edit me '.repeat(30);",
            "document.getElementById('b').firstChild.data = 'block '.repeat(12);",
            "document.getElementById('a').firstChild.data = 'edit';",
        ] {
            let (_, fresh) = stepped(&mut page, script);
            same(&page.engine, &fresh).unwrap_or_else(|why| panic!("{why}\nscript: {script}"));
            page.tables.agree(&fresh).unwrap();
        }
        let span = {
            let dom = page.document.dom();
            dom.query(dom.document, "#s").unwrap()
        };
        assert!(
            page.tables.fragments[&span].len() >= 2,
            "the lines of both sides"
        );
    });
}

#[test]
fn a_background_change_rebuilds_the_one_chunk_it_is_in() {
    on_page(|| {
        let mut page = Kept::new();
        let stats = page
            .edit("document.querySelectorAll('#scroller .row')[3].style.backgroundColor = 'red';");
        assert_eq!(stats.relayout_nodes, 0);
        assert_eq!(stats.rebuilt_chunks, 1);
        assert!(stats.reused_chunks > stats.rebuilt_chunks);
    });
}

#[test]
fn a_scroll_lays_nothing_out_and_rebuilds_no_chunk() {
    on_page(|| {
        let mut page = Kept::new();
        let stats = page.edit("document.getElementById('scroller').scrollTop = 40;");
        assert!(stats.changed);
        assert_eq!(stats.relayout_nodes, 0);
        assert_eq!(stats.rebuilt_chunks, 0, "{stats:?}");
        assert!(stats.reused_chunks > 10, "{stats:?}");
        // The boxes were not placed again for it, and still say where they are.
        let after = page.edit("document.getElementById('scroller').scrollTop = 70;");
        assert_eq!(after.rebuilt_chunks, 0, "{after:?}");
        assert_eq!(page.engine.scroll_offset(page.scroller()), [0., 70.]);
    });
}

/// The list a scroll makes is the one before it with another table of offsets: it does not copy
/// the items, the chunks or the specs.
#[test]
fn a_scroll_shares_the_items_of_the_list_it_comes_from() {
    on_page(|| {
        // A page with a sticky box places its boxes again for every scroll: this has none.
        let mut page = Kept::of(&page(false).replace("position: sticky; top: 0;", ""));
        let before = page.engine.display_list();
        page.edit("document.getElementById('scroller').scrollTop = 40;");
        let after = page.engine.display_list();
        assert_ne!(before.revision, after.revision);
        assert!(Arc::ptr_eq(&before.items, &after.items));
        assert!(Arc::ptr_eq(&before.chunks, &after.chunks));
        assert!(Arc::ptr_eq(&before.rasters, &after.rasters));
        assert!(Arc::ptr_eq(&before.vectors, &after.vectors));
        assert_ne!(before.scrolls, after.scrolls);
    });
}

/// A selection is no reason to place and paint again for a scroll: its rects are relative to
/// their block (a caret in an editor is a selection too).
#[test]
fn a_scroll_with_a_selection_rebuilds_no_chunk() {
    on_page(|| {
        let mut page = Kept::new();
        page.edit(
            "{ const r = document.createRange(); r.selectNodeContents(document.querySelectorAll('#scroller .leaf')[4]); getSelection().addRange(r); }",
        );
        let stats = page.edit("document.getElementById('scroller').scrollTop = 40;");
        assert!(stats.changed);
        assert_eq!(stats.rebuilt_chunks, 0, "{stats:?}");
        // The same with the selection inside the scroll container's own rows, and a caret.
        page.edit(
            "{ const r = document.createRange(); r.setStart(document.querySelectorAll('#scroller .leaf')[2].firstChild, 2); r.collapse(true); const s = getSelection(); s.removeAllRanges(); s.addRange(r); }",
        );
        let stats = page.edit("document.getElementById('scroller').scrollTop = 70;");
        assert_eq!(stats.rebuilt_chunks, 0, "{stats:?}");
    });
}

#[test]
fn a_scroll_that_moves_a_sticky_box_is_painted_again() {
    on_page(|| {
        let mut page = Kept::new();
        let stats = page.edit("document.getElementById('stuck').scrollTop = 30;");
        assert!(stats.changed);
        assert!(stats.rebuilt_chunks > 0, "{stats:?}");
        // A box that scrolls without being a frame has its offset in its items too.
        let stats = page.edit(
            "const c = document.getElementById('plain'); c.style.overflow = 'hidden'; c.scrollTop = 20;",
        );
        assert!(stats.changed);
    });
}

#[test]
fn a_scroll_asked_for_again_changes_nothing() {
    on_page(|| {
        let mut page = Kept::new();
        page.edit("document.getElementById('plain').scrollLeft = 20;");
        let stats = page.edit("document.getElementById('plain').scrollLeft = 20;");
        assert!(!stats.changed);
    });
}

#[test]
fn a_change_of_text_keeps_the_chunks_of_the_other_rows() {
    on_page(|| {
        let mut page = Kept::new();
        let stats =
            page.edit("document.querySelectorAll('#scroller .leaf')[5].textContent = 'changed';");
        assert!(stats.relayout_nodes > 0);
        assert!(stats.reused_chunks > stats.rebuilt_chunks, "{stats:?}");
    });
}

#[test]
fn a_change_of_text_rereads_only_the_block_it_is_in() {
    on_page(|| {
        let mut page = Kept::new();
        // The data of a text node, in a block of a scroll container.
        let stats = page.edit(
            "document.querySelectorAll('#scroller .leaf')[5].firstChild.nodeValue = 'changed';",
        );
        assert!(stats.changed);
        assert!(
            (1..12).contains(&stats.relayout_nodes),
            "the block and what it is in: {stats:?}"
        );
        assert!(stats.reused_chunks > stats.rebuilt_chunks, "{stats:?}");
        // The one new text is shaped and nothing else is.
        assert!((1..=2).contains(&stats.shaped_runs), "{stats:?}");
        // The same, written as textContent, which makes a new text node.
        let stats = page.edit(
            "document.querySelectorAll('#scroller .leaf')[7].textContent = 'a longer text than before';",
        );
        assert!((1..12).contains(&stats.relayout_nodes), "{stats:?}");
    });
}

#[test]
fn the_colour_of_inline_text_rereads_the_block_that_holds_it() {
    on_page(|| {
        let mut page = Kept::new();
        let stats = page.edit("document.querySelectorAll('#app > .card')[1].querySelector('.leaf').style.color = 'red';");
        assert!(stats.changed);
        assert!(
            (1..12).contains(&stats.relayout_nodes),
            "the block and what it is in: {stats:?}"
        );
    });
}

#[test]
fn an_inline_element_put_in_and_taken_out_of_a_block_is_what_a_layout_from_nothing_gives() {
    on_page(|| {
        let mut page = Kept::new();
        let stats = page.edit(
            "const s = document.createElement('span'); s.id = 'extra'; s.textContent = 'more'; document.querySelectorAll('#app > .card')[1].append(s);",
        );
        assert!((1..12).contains(&stats.relayout_nodes), "{stats:?}");
        let stats = page.edit("document.getElementById('extra').remove();");
        assert!((1..12).contains(&stats.relayout_nodes), "{stats:?}");
        // A block put in the same place is another layout: a box that did not exist.
        let stats = page.edit(
            "const d = document.createElement('div'); d.textContent = 'block'; document.querySelectorAll('#app > .card')[1].append(d);",
        );
        assert!(stats.relayout_nodes > 12, "{stats:?}");
    });
}

/// The pointer on the border of a scroller whose scroller item is in a chunk of its own, with a
/// layer after it: the wheel scrolls the scroller, as a walk of the whole list says.
#[test]
fn a_wheel_on_the_border_of_a_scroller_scrolls_it() {
    on_page(|| {
        let page = small(
            r##"<div id="a" style="height: 100px; overflow: auto; border-top: 20px solid #888"><div style="height: 1000px"></div></div>
<p>after</p>
<div style="height: 2000px"></div>
<div style="position: relative">layer</div>"##,
        );
        wheel_agrees(&page.engine).unwrap();
        let list = page.engine.display_list();
        let a = {
            let dom = page.document.dom();
            dom.query(dom.document, "#a").unwrap()
        };
        let hit = list.wheel(100., 10., [0., 60.], &|_| None);
        assert_eq!(hit.map(|(node, _)| node), Some(a));
    });
}

/// The first text node under the first element `selector` matches.
fn text_in(page: &Kept, selector: &str) -> NodeId {
    let dom = page.document.dom();
    let node = dom.query(dom.document, selector).unwrap();
    dom.subtree(node)
        .into_iter()
        .find(|n| dom.get(*n).is_some_and(|found| found.is_text()))
        .unwrap()
}

/// What a script that scrolls does to the kept engine: brought up to date, the boxes not placed
/// for it (nobody asked where one is).
fn scrolled(page: &mut Kept, script: &str) -> LayoutEngine {
    run(&mut page.runtime, script);
    let update = page.document.update();
    page.engine.update(&update.snapshot, &update.changes);
    let mut fresh = engine();
    fresh.update(&update.snapshot, &Changes::default());
    fresh
}

/// A caret is where a layout from nothing puts it, after the boxes above it scrolled, and what
/// asks for it does not place the page: it is the block's lines and how far the boxes above it
/// are scrolled. A sticky box on the way is the exception, which asks the whole layout.
#[test]
fn a_caret_after_a_scroll_is_where_a_layout_from_nothing_puts_it() {
    on_page(|| {
        // A page with a sticky box places its boxes again for every scroll, so this has none.
        let unstuck = page(false).replace("position: sticky; top: 0;", "");
        let mut page = Kept::of(&unstuck);
        let carets = [
            (text_in(&page, "#scroller .row:nth-child(6) .leaf"), 2),
            (text_in(&page, "#scroller .row:nth-child(2) .leaf"), 0),
            (text_in(&page, "#plain div"), 3),
            (text_in(&page, "#next"), 1),
        ];
        for (n, top) in [45., 70., 1000., 0., 29.5].into_iter().enumerate() {
            let fresh = scrolled(
                &mut page,
                &format!(
                    "document.getElementById('scroller').scrollTop = {top}; 
                     document.getElementById('plain').scrollTop = {}; 
                     document.getElementById('plain').scrollLeft = {}; 
                     window.scrollTo(0, {});",
                    top / 2.,
                    top / 3.,
                    if n % 2 == 0 { 0. } else { 30. }
                ),
            );
            for &(node, at) in &carets {
                let got = page.engine.range_rects((node, at), (node, at));
                assert!(
                    !page.engine.is_placed(),
                    "the caret at step {n} placed the page"
                );
                assert_eq!(got.len(), 1, "step {n}");
                assert_eq!(got, fresh.range_rects((node, at), (node, at)), "step {n}");
            }
        }
        // A caret in a sticky box asks the whole layout, and is right too.
        let mut page = Kept::new();
        let head = text_in(&page, "#stuck div");
        let fresh = scrolled(
            &mut page,
            "document.getElementById('stuck').scrollTop = 40;",
        );
        assert_eq!(
            page.engine.range_rects((head, 2), (head, 2)),
            fresh.range_rects((head, 2), (head, 2))
        );
    });
}

/// The text of an `inline-flex`, of an `inline-block` with a block in it (what Enter in a
/// `contenteditable` makes) and of a slot's content is in a block of its own, not the paragraph's:
/// a caret there is a box, where the text is.
#[test]
fn a_caret_in_an_atom_or_a_slot_is_a_box_inside_it() {
    on_page(|| {
        let mut page = small(
            r##"<p>Tags: <span id="chip" style="display: inline-flex">chip text</span></p>
<p>Note: <span id="blk" style="display: inline-block">line one<div>line two</div></span></p>
<x-tag id="t">slotted</x-tag>"##,
        );
        run(
            &mut page.runtime,
            "document.getElementById('t').attachShadow({ mode: 'open' }).innerHTML = '<span style=\"display: inline-block\"><slot></slot></span>';",
        );
        let update = page.document.update();
        page.engine.update(&update.snapshot, &update.changes);
        for (selector, at) in [("#chip", 2), ("#blk", 2), ("#t", 3)] {
            let text = text_in(&page, selector);
            let got = page.engine.range_rects((text, at), (text, at));
            assert_eq!(got.len(), 1, "{selector}: {got:?}");
            let host = {
                let dom = page.document.dom();
                dom.query(dom.document, selector).unwrap()
            };
            if let Some(host) = page.engine.rect(host) {
                let caret = got[0];
                assert!(
                    caret.x >= host.x - 1.
                        && caret.x <= host.x + host.width + 1.
                        && caret.y >= host.y - 1.
                        && caret.y <= host.y + host.height + 1.,
                    "{selector}: the caret {caret:?} is not in {host:?}"
                );
            }
        }
    });
}

/// Scroll containers inside each other, a `transform`, an absolute box and a fixed one: the caret
/// is composed with every offset above it.
#[test]
fn a_caret_composes_with_nested_scrolls_translations_and_positions() {
    on_page(|| {
        let mut page = Kept::of(
            r##"<style>body { margin: 0; font: 14px sans-serif }</style>
<div id="outer" style="height: 100px; width: 200px; overflow: auto; position: relative">
  <div style="height: 300px; width: 400px">
    <div id="inner" style="height: 50px; width: 100px; overflow: auto; transform: translate(7px, 3px); margin: 20px 0 0 10px"><div style="height: 200px; width: 300px">inner text</div></div>
    <div id="abs" style="position: absolute; top: 140px; left: 5px">abs text</div>
    <p id="p" style="margin-top: 60px">p text</p>
  </div>
</div>
<div style="position: fixed; top: 130px; left: 10px; transform: translate(2px, 2px)"><span id="fixed">fixed text</span></div>
<div style="height: 900px"></div>"##,
        );
        let carets = [
            (text_in(&page, "#inner div"), 4),
            (text_in(&page, "#abs"), 2),
            (text_in(&page, "#p"), 1),
            (text_in(&page, "#fixed"), 3),
        ];
        for (n, (outer, inner, page_top)) in [
            (30., 10., 0.),
            (80., 60., 40.),
            (500., 500., 500.),
            (0., 0., 0.),
            (17.5, 33., 11.),
        ]
        .into_iter()
        .enumerate()
        {
            let fresh = scrolled(
                &mut page,
                &format!(
                    "document.getElementById('outer').scrollTop = {outer}; 
                     document.getElementById('inner').scrollTop = {inner}; 
                     document.getElementById('inner').scrollLeft = {inner}; 
                     window.scrollTo(0, {page_top});"
                ),
            );
            for &(node, at) in &carets {
                let got = page.engine.range_rects((node, at), (node, at));
                assert!(
                    !page.engine.is_placed(),
                    "the caret at step {n} placed the page"
                );
                assert_eq!(got.len(), 1, "step {n}");
                assert_eq!(got, fresh.range_rects((node, at), (node, at)), "step {n}");
            }
        }
    });
}

/// The page the review's cases are made on: no margin, a font that is the same everywhere.
fn small(body: &str) -> Kept {
    Kept::of(&format!(
        "<style>body {{ margin: 0; font: 14px sans-serif }}</style>{body}"
    ))
}

/// Atoms that no edit touched are not sized again, and are what a layout from nothing gives: edits
/// in the block beside them, then one inside an atom, then another beside them.
#[test]
fn an_edit_beside_atoms_leaves_them_as_a_layout_from_nothing_has_them() {
    on_page(|| {
        let mut page = small(
            r##"<div style="width: 220px"><span id="t" class="leaf">text</span>
<span style="display: inline-block">badge one two three four five six</span>
<span style="display: inline-block; width: 50%"><span id="in" class="leaf">percent</span></span>
<img style="width: 20px; height: 10px" alt="">
<span style="display: inline-flex"><span>flex</span><span>box</span></span> tail</div>"##,
        );
        for script in [
            "document.getElementById('t').textContent = 'a much longer text that wraps the line over';",
            "document.getElementById('t').textContent = 'short';",
            "document.getElementById('in').textContent = 'percent atom grows to wrap over lines';",
            "document.getElementById('t').textContent = 'beside again';",
        ] {
            let stats = page.edit(script);
            // Only the edit inside an atom is made again from nothing: the others read the one
            // block, which does not lay its atoms out again.
            if script.contains("'in'") {
                assert_eq!(stats.relayout_nodes, page.from_scratch, "{script}");
            } else {
                assert!(stats.relayout_nodes < page.from_scratch, "{script}");
            }
        }
    });
}

/// A block as wide as its content, with an atom of a percentage width: the atom settles in rounds
/// from the width it had, so a longer text is a layout from nothing.
#[test]
fn a_percent_atom_in_a_block_as_wide_as_its_content_is_what_a_layout_from_nothing_has() {
    on_page(|| {
        let badge = r#"<span style="display: inline-block; width: 50%">badge</span>"#;
        // The block itself, and one that takes its width from a box that is as wide as its content.
        for holder in [
            format!(r#"<div style="display: flex"><div id="h">label {badge}</div></div>"#),
            format!(r#"<div style="display: flex"><div><p id="h">label {badge}</p></div></div>"#),
            format!(r#"<table><tr><td><p id="h">label {badge}</p></td></tr></table>"#),
            format!(
                r#"<div style="position: absolute"><div><p id="h">label {badge}</p></div></div>"#
            ),
        ] {
            let mut page = small(&format!("{holder}<div>next</div>"));
            for script in [
                "document.getElementById('h').firstChild.data = 'label with some more words than before, about fifty pixels more ';",
                "document.getElementById('h').firstChild.data = 'label';",
            ] {
                let stats = page.edit(script);
                assert!(
                    !stats.edited && stats.relayout_nodes == page.from_scratch,
                    "{holder}: {stats:?}"
                );
            }
        }
    });
}

/// An atomic inline that came or went, or moved, in a block that holds some: the block is not
/// the one that was read, and what is laid out is what a layout from nothing gives.
#[test]
fn atoms_that_came_went_or_moved_are_what_a_layout_from_nothing_has() {
    on_page(|| {
        let mut page = small(
            r##"<div id="d" style="width: 220px"><span id="t" class="leaf">text</span>
<span id="a" style="display: inline-block">badge one two</span> <img id="i" style="width: 20px; height: 10px" alt=""> tail</div>"##,
        );
        for script in [
            "document.getElementById('t').insertAdjacentHTML('afterend', '<span style=\"display: inline-block\">new atom</span>');",
            "document.getElementById('i').remove();",
            "const d = document.getElementById('d'); d.insertBefore(document.getElementById('a'), d.firstChild);",
            "document.getElementById('a').style.display = 'inline';",
            "document.getElementById('a').style.display = 'inline-block';",
            "document.getElementById('t').textContent = 'beside the atoms once more';",
        ] {
            page.edit(script);
        }
    });
}

/// A wrapping inline-block, and an edit somewhere else: the atom is sized again to the room its
/// block has, not kept at the width it was last measured at.
#[test]
fn an_edit_elsewhere_keeps_a_wrapping_inline_block_at_the_width_of_its_room() {
    on_page(|| {
        let mut page = small(
            r#"<div style="width: 200px"><span id="ib" style="display: inline-block">one two three four five six seven eight nine ten eleven twelve</span></div><p id="p">x</p>"#,
        );
        page.edit("document.getElementById('p').firstChild.data = 'y';");
        page.edit("document.getElementById('p').firstChild.data = 'a longer text than before';");
    });
}

/// A block in an inline-block that is edited: the line the atom is in has to take the new size.
#[test]
fn a_block_inside_an_inline_block_that_grows_moves_what_follows_the_line() {
    on_page(|| {
        let mut page = small(
            r#"<div>a <span style="display: inline-block; width: 100px; vertical-align: top"><p id="p" style="margin: 0">x</p></span> b</div><div id="next">next</div>"#,
        );
        let before = page.top_of("#next");
        page.edit(
            "document.getElementById('p').firstChild.data = 'several words that wrap inside a hundred pixels';",
        );
        // The line the atom is in took its new height (a reread of the block alone would leave
        // what follows the line where it was), and `edit` proved all of it equal to a fresh layout.
        assert!(page.top_of("#next") > before + 20., "{before}");
    });
}

/// A float in a block that no edit touches is still there, and clears what clears it, when a block
/// above it grows.
#[test]
fn a_float_in_an_untouched_block_still_clears_after_an_edit_above_it() {
    on_page(|| {
        let mut page = small(
            r#"<p id="p">one line</p><div><div style="float: left; width: 50px; height: 100px; background: red"></div></div><div id="after" style="clear: both; height: 20px; background: blue"></div>"#,
        );
        let stats =
            page.edit("document.getElementById('p').firstChild.data = 'word '.repeat(300);");
        // A page with a float still clears accurately via `float_bfc_nodes` re-dirtying without
        // falling back to a full BoxTree rebuild (`page.edit` verifies exact equality with fresh).
        assert!(!stats.full, "{stats:?}");
        assert!(
            stats.relayout_nodes > 0 && stats.relayout_nodes < page.from_scratch,
            "{stats:?}"
        );
    });
}

/// A block that avoids a float keeps no slot beside it that it had when the float was elsewhere.
#[test]
fn a_block_beside_a_float_takes_its_place_again_when_the_float_moves_down() {
    on_page(|| {
        let mut page = small(
            r#"<div style="float: left; width: 100px; height: 300px; background: red"></div><p id="p">one line</p><div><div id="bfc" style="overflow: hidden; background: #eee">beside the float</div></div>"#,
        );
        page.edit("document.getElementById('p').firstChild.data = 'word '.repeat(600);");
        page.edit("document.getElementById('p').firstChild.data = 'one line';");
    });
}

#[test]
fn a_change_of_width_lays_out_again() {
    on_page(|| {
        let mut page = Kept::new();
        let stats = page.edit("document.querySelector('.card').style.width = '90px';");
        assert!(stats.changed);
        assert!(stats.relayout_nodes > 0);
        // Everything is laid out again, and every run of text it holds was shaped before.
        assert_eq!(stats.shaped_runs, 0, "{stats:?}");
        assert!(stats.cache_hits > 0, "{stats:?}");
    });
}

#[test]
fn a_custom_property_changes_nothing_that_is_on_show() {
    on_page(|| {
        let mut page = Kept::new();
        let stats = page.edit("document.querySelector('.card').style.setProperty('--x', '1');");
        assert!(!stats.changed);
        assert_eq!(stats.relayout_nodes, 0);
    });
}

#[test]
fn a_change_inside_a_hidden_box_changes_nothing_that_is_on_show() {
    on_page(|| {
        let mut page = Kept::new();
        page.edit("document.querySelector('.card').style.display = 'none';");
        let stats =
            page.edit("document.querySelector('.card .leaf').style.backgroundColor = 'red';");
        assert!(!stats.changed);
        assert_eq!(stats.relayout_nodes, 0);
    });
}

#[test]
fn after_random_edits_the_kept_engine_is_the_fresh_one() {
    on_page(|| {
        let mut repainted = 0;
        let mut skipped = 0;
        // The steps laid out in place, with boxes that moved and without (the pages with floats
        // are all whole layouts, so they are not counted).
        let (mut in_place_moving, mut in_place_still) = (0, 0);
        for (seed, floats) in (1..=8_u64).flat_map(|seed| [(seed, false), (seed, true)]) {
            let mut runtime = Runtime::new();
            let document = document(&mut runtime, &page(floats));
            let mut kept = engine();
            let update = document.update();
            kept.update(&update.snapshot, &update.changes);
            let mut tables = Tables::of(&kept);
            let mut rng = Seeded(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            for step in 0..60 {
                let script: String = (0..=rng.below(3)).map(|_| edit(&mut rng)).collect();
                run(&mut runtime, &script);
                // The pointer moves over some element of the page now and then, or leaves it.
                if rng.below(3) == 0 {
                    let all: Vec<NodeId> = {
                        let dom = document.dom();
                        dom.subtree(dom.body)
                            .into_iter()
                            .filter(|node| dom.get(*node).is_some_and(|found| found.is_element()))
                            .collect()
                    };
                    let over = rng.below(all.len() as u64 + 1) as usize;
                    document.hover(&mut runtime, all.get(over).copied(), &Pointer::default());
                }
                let update = document.update();
                let stats: UpdateStats = kept.update_with_stats(&update.snapshot, &update.changes);
                let patched = tables.follow(&mut kept, stats, &update.changes);
                if stats.edited && !floats {
                    in_place_moving += usize::from(patched);
                    in_place_still += usize::from(!patched);
                }
                // As the page does after each update: the engine is told what is selected.
                let selection = document.selection_boundaries(&mut runtime);
                kept.set_selection(selection);
                if stats.relayout_nodes == 0 && stats.changed {
                    repainted += 1;
                }
                if stats.relayout_nodes == 0 && !stats.changed {
                    skipped += 1;
                }
                let mut fresh = engine();
                fresh.update(&update.snapshot, &Changes::default());
                fresh.set_selection(selection);
                if let Err(why) = carets_agree(&document, &kept, &fresh) {
                    panic!(
                        "seed {seed}, floats {floats}, step {step}: {why}
script: {script}"
                    );
                }
                if let Err(why) = same(&kept, &fresh)
                    .and_then(|()| wheel_agrees(&kept))
                    .and_then(|()| tables.agree(&fresh))
                {
                    panic!("seed {seed}, floats {floats}, step {step}: {why}\nscript: {script}");
                }
            }
        }
        // The test is no use if every edit took the whole layout.
        assert!(repainted > 0, "no edit was a repaint");
        assert!(skipped > 0, "no edit was skipped");
        assert!(in_place_still > 0, "no edit was laid out in place");
        assert!(
            in_place_moving > 0,
            "no edit that moved boxes was laid out in place"
        );
    });
}

#[test]
fn what_is_placed_within_a_window_is_all_that_can_be_seen_in_it() {
    on_page(|| {
        let page = Kept::new();
        let list = page.engine.display_list();
        let window = Rect::new(0., 0., 800., 100.);
        let all = list.placed(&|_| None);
        let within = list.placed_within(&|_| None, window);
        assert!(
            within.len() < all.len(),
            "{} of {}",
            within.len(),
            all.len()
        );
        // A box that paints nothing where the window is, whose hitbox is: the pointer is over it.
        let big = {
            let dom = page.document.dom();
            dom.query(dom.document, "#big").unwrap()
        };
        assert!(
            within.iter().any(|placed| matches!(
                placed.item,
                verve_layout::PaintItem::Hitbox { node, .. } if *node == big
            )),
            "the hitbox of a box that takes the pointer in the window was left out"
        );
        let kept = |placed: &verve_layout::Placed| {
            within
                .iter()
                .any(|other| std::ptr::eq(other.item, placed.item))
        };
        for placed in &all {
            let Some(extent) = placed.item.extent() else {
                continue;
            };
            let at = placed.in_window(extent);
            let seen = at.intersection(&window).is_some()
                && placed
                    .clip
                    .is_none_or(|clip| at.intersection(&clip).is_some());
            assert!(
                !seen || kept(placed),
                "left out though it shows: {:?}",
                placed.item
            );
        }
    });
}

/// A caret highlights nothing: moving it, or setting it, leaves the list as it is; a selection
/// that highlights text changes it, and so does taking that away.
#[test]
fn a_caret_moves_without_changing_the_list() {
    on_page(|| {
        let mut page = small(r##"<div id="a">one two three</div>"##);
        let text = text_in(&page, "#a");
        let before = page.engine.display_list();
        assert!(!page.engine.set_selection(Some(((text, 1), (text, 1)))));
        assert!(!page.engine.set_selection(Some(((text, 4), (text, 4)))));
        assert!(!page.engine.set_selection(None));
        assert!(Arc::ptr_eq(&before, &page.engine.display_list()));
        assert!(page.engine.set_selection(Some(((text, 0), (text, 3)))));
        assert!(page.engine.display_list().items.len() > before.items.len());
        assert!(page.engine.set_selection(Some(((text, 4), (text, 4)))));
        assert_eq!(page.engine.display_list().items, before.items);
    });
}
