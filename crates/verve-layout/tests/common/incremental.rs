//! What the incremental tests compare: an engine brought up to date with what changed against
//! one that lays the same document out from nothing, in its display list, its geometry, its
//! wheel and its carets, and the tables of geometry a document keeps from the updates.

#![allow(clippy::unwrap_used)]

use std::collections::HashMap;
use std::sync::Arc;

use verve::Runtime;
use verve_dom::{Changes, Document, NodeId, Options, Rect};
use verve_layout::{HeadlessMeasurer, LayoutEngine, UpdateStats};

pub fn run(runtime: &mut Runtime, source: &str) {
    if let Err(error) = runtime.eval(source) {
        panic!("script failed: {error}\n{source}");
    }
}

pub fn document(runtime: &mut Runtime, html: &str) -> Document {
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

pub fn engine() -> LayoutEngine {
    LayoutEngine::new(Arc::new(HeadlessMeasurer))
}

fn sorted_rects(engine: &LayoutEngine) -> Vec<(NodeId, Rect)> {
    let mut rects: Vec<_> = engine.rects().collect();
    rects.sort_by_key(|(node, _)| *node);
    rects
}

/// What the two engines answer is the same, or says where it is not.
pub fn same(kept: &LayoutEngine, fresh: &LayoutEngine) -> Result<(), String> {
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
pub fn wheel_agrees(kept: &LayoutEngine) -> Result<(), String> {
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
pub fn carets_agree(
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
pub struct Tables {
    pub rects: HashMap<NodeId, Rect>,
    pub extents: HashMap<NodeId, [f32; 2]>,
    pub fragments: HashMap<NodeId, Vec<Rect>>,
}

impl Tables {
    pub fn of(engine: &LayoutEngine) -> Self {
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
    pub fn follow(
        &mut self,
        engine: &mut LayoutEngine,
        stats: UpdateStats,
        changes: &Changes,
    ) -> bool {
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
    pub fn agree(&self, fresh: &LayoutEngine) -> Result<(), String> {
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
