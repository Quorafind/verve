//! A page's boxes: laid out on the page's own thread, where its scripts run, so a script that
//! changes the document and reads its geometry on the next line is answered from the new layout.
//!
//! [`PageLayout`] is the layout provider of the page's document ([`Document::set_layout_provider`])
//! and the owner of the [`LayoutEngine`], which also keeps the display list the shell draws and
//! does the scrolling scripts ask for.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use web_time::Instant;

use verve::Runtime;
use verve_dom::{
    BoxAnswer, BoxQuery, Document, FontData, FontUnits, Layout, ListRows, NodeId, Request,
    ScrollRequest,
};
use verve_layout::{DisplayList, Glides, LayoutEngine, TextMeasurer};

use crate::MemoryFields;

/// What the document is told of the boxes after `update`.
fn lay_out(engine: &mut LayoutEngine, update: &verve_dom::Update) -> Layout {
    // 首次建树和深睡后首次重建共用此路径，包括可见性回调中的同步几何读取。
    static TRACE: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        std::env::var_os("VERVE_TRACE_RECLAIM").is_some_and(|v| v == "1")
    });
    let started = (*TRACE && !engine.holds_layout()).then(Instant::now);
    let stats = engine.update_geometry(&update.snapshot, &update.changes);
    if let Some(started) = started {
        use std::io::Write;
        let elapsed = started.elapsed().as_micros();
        let time = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_micros();
        let line = format!(
            "verve_geometry pid={} time_us={time} elapsed_us={elapsed} full={} nodes={} shaped={}\n",
            std::process::id(),
            stats.full,
            stats.relayout_nodes,
            stats.shaped_runs
        );
        let _ = std::io::stderr().write_all(line.as_bytes());
    }
    if verve::timing::enabled() {
        use verve::timing::{Counter, count};
        count(Counter::LayoutNodes, stats.relayout_nodes);
        count(Counter::LayoutFull, usize::from(stats.full));
        count(Counter::ShapedRuns, stats.shaped_runs);
    }
    // An update that moved no box (a hover, a repaint) leaves the document's state as is; box,
    // fragment and scroll-extent queries read directly from the engine through `BoxQueryProvider`.
    if !stats.moved && !update.changes.is_empty() {
        let _ = engine.take_edits();
        return Layout {
            kept: true,
            ..Layout::default()
        };
    }
    let container_sizes = if update.snapshot.styles.has_containers() {
        engine.size_container_rects()
    } else {
        Vec::new()
    };
    Layout {
        scroll_offsets: engine.scroll_offsets().into_iter().collect(),
        deferred_tables: true,
        container_sizes,
        ..Layout::default()
    }
}

/// The layout of one page.
pub struct PageLayout {
    pub(crate) engine: Rc<RefCell<LayoutEngine>>,
    /// The revision of the display list the shell was last given.
    published: u64,
    /// The field that had the focus when the page was last published.
    focus: Option<NodeId>,
    /// How far a one-line field was scrolled when it lost the focus, by field.
    parked: HashMap<NodeId, f32>,
    /// The containers a mouse wheel is easing along a curve.
    glides: Glides,
    /// How many times the document has been laid out or asked where its boxes are.
    uses: Rc<Cell<u64>>,
}

impl PageLayout {
    /// What the page's layout engine holds, for memory telemetry.
    pub fn memory(&self) -> MemoryFields {
        self.engine.borrow().memory()
    }

    /// Releases the layout tree, display list, and shaping/style caches for a hibernated
    /// background tab, marking the document stale so returning to foreground rebuilds cleanly.
    pub fn hibernate(&mut self, document: &Document) {
        self.glides = Glides::default();
        self.published = 0;
        self.engine.borrow_mut().release_caches();
        document.forget_layout();
    }

    /// Whether the engine holds a laid-out tree (false after [`PageLayout::hibernate`] until
    /// the document is laid out again, by a script reading geometry, say).
    pub fn holds_layout(&self) -> bool {
        self.engine.borrow().holds_layout()
    }

    /// A count that moves whenever the document is laid out or asked for its boxes' geometry:
    /// a host compares two readings to tell whether the layout was used in between.
    pub fn uses(&self) -> u64 {
        self.uses.get()
    }

    /// Lays `document` out from now on, measuring text with `measurer` and registering loaded
    /// `@font-face` binaries into `measurer`.
    pub fn install(document: &Document, measurer: Arc<dyn TextMeasurer>) -> Self {
        Self::install_with_fonts(document, measurer, true)
    }

    /// Lays `document` out from now on, measuring text with `measurer`.
    ///
    /// When `allow_remote_fonts` is `false`, loaded `@font-face` payloads are not added to the
    /// process-wide font registry (useful for multi-tab browsers until per-page font unloading is
    /// supported).
    pub fn install_with_fonts(
        document: &Document,
        measurer: Arc<dyn TextMeasurer>,
        allow_remote_fonts: bool,
    ) -> Self {
        let engine = Rc::new(RefCell::new(LayoutEngine::new(Arc::clone(&measurer))));
        let uses = Rc::new(Cell::new(0u64));
        let provider = Rc::clone(&engine);
        let laid_out = Rc::clone(&uses);
        document.set_layout_provider(Some(Box::new(move |update| {
            laid_out.set(laid_out.get().wrapping_add(1));
            lay_out(&mut provider.borrow_mut(), update)
        })));
        // Per-node geometry, rect, fragment and scroll-extent queries read directly from the
        // engine on demand without copying whole-tree tables into `verve-dom`.
        let queries = Rc::clone(&engine);
        let asked = Rc::clone(&uses);
        document.set_box_query_provider(Some(Box::new(move |query| {
            asked.set(asked.get().wrapping_add(1));
            let engine = queries.borrow();
            match query {
                BoxQuery::Client(node) => BoxAnswer::Rect(engine.client_box(node)),
                BoxQuery::Offset(node) => BoxAnswer::Offset(engine.offset_box(node)),
                BoxQuery::Rect(node) => BoxAnswer::Rect(engine.rect(node)),
                BoxQuery::BoundingRect(node) => BoxAnswer::Rect(engine.bounding_rect(node)),
                BoxQuery::Fragments(node) => BoxAnswer::Fragments(engine.inline_fragments(node)),
                BoxQuery::ScrollExtent(node) => BoxAnswer::Extent(engine.scroll_extent(node)),
                BoxQuery::Content(node) => BoxAnswer::Rect(engine.content_rect(node)),
                BoxQuery::ResolvedStyle(node) => {
                    BoxAnswer::ResolvedStyle(engine.resolved_layout(node))
                }
            }
        })));
        document.set_style_offset_parent(true);
        let units = Rc::clone(&engine);
        document.set_font_unit_provider(Some(Box::new(move |query| {
            units.try_borrow().map_or_else(
                |_| FontUnits::of_size(query.size),
                |engine| engine.font_units(query),
            )
        })));
        let svgs = Rc::clone(&engine);
        document.set_svg_provider(Some(Box::new(move |node| svgs.borrow_mut().svg_box(node))));
        // A range's boxes come from the same lines. The provider is asked after the layout is up
        // to date, and is not called while the engine is being updated.
        let ranges = Rc::clone(&engine);
        document.set_range_provider(Some(Box::new(move |start, end| {
            ranges.borrow().range_rects(start, end)
        })));
        let positions = Rc::clone(&engine);
        document.set_position_provider(Some(Box::new(move |x, y| {
            positions.borrow().text_position_at(x, y)
        })));
        let hits = Rc::clone(&engine);
        document.set_hit_provider(Some(Box::new(move |x, y| {
            hits.borrow_mut().hit_test_mut(x, y)
        })));
        let fields = Rc::clone(&engine);
        document.set_field_position_provider(Some(Box::new(move |field, x, y| {
            fields.borrow().field_offset_at(field, x, y)
        })));
        let lines = Rc::clone(&engine);
        document.set_line_provider(Some(Box::new(move |within, from, step, x| {
            lines.borrow().line_step(within, from, step, x)
        })));
        let lists = Rc::clone(&engine);
        document.set_list_row_provider(Some(Box::new(move |select| {
            let (top, pitch, height) = lists.borrow().list_rows(select)?;
            Some(ListRows { top, pitch, height })
        })));
        if allow_remote_fonts {
            // The bytes of a font the page declared go to the measurer; the layout then takes the
            // face by its family, and the document is laid out again.
            let fonts = Rc::clone(&engine);
            document.set_font_provider(Some(Box::new(move |font: FontData| {
                let FontData {
                    family,
                    face,
                    bytes,
                } = font;
                if !measurer.add_face(&family, &face, bytes) {
                    return false;
                }
                fonts.borrow_mut().register_font(&family, &face);
                true
            })));
        }
        Self {
            engine,
            published: 0,
            focus: None,
            parked: HashMap::new(),
            glides: Glides::default(),
            uses,
        }
    }

    /// Shows the document's selection as it is now: the display list has it from here on.
    pub fn show_selection(&self, runtime: &mut Runtime, document: &Document) {
        let selection = document.selection_boundaries(runtime);
        self.engine.borrow_mut().set_selection(selection);
    }

    /// The display list of the document as it is laid out now, and whether it is not the one the
    /// shell was last given.
    pub fn list(&mut self) -> (Arc<DisplayList>, bool) {
        let list = self.engine.borrow_mut().ensure_display_list();
        let new = list.revision != self.published;
        self.published = list.revision;
        (list, new)
    }

    /// Does the `scrolls` that scripts asked for: `Reveal` (immediate or smooth via [`Glides`]),
    /// smooth `scrollTo`/`scrollBy` (including `scroll-behavior: smooth`), and cancelling any
    /// running glide when an immediate `To`/`By` takes over that container.
    pub fn reveal(
        &mut self,
        runtime: &mut Runtime,
        document: &Document,
        scrolls: Vec<ScrollRequest>,
    ) {
        for scroll in scrolls {
            match scroll {
                ScrollRequest::To { node, .. } | ScrollRequest::By { node, .. } => {
                    self.glides.end(node);
                }
                ScrollRequest::SmoothTo { node, left, top } => {
                    document.ensure_layout();
                    self.settle_glides();
                    let here = self.engine.borrow().scroll_offset(node);
                    let base = self.glides.target(node).unwrap_or(here);
                    let wanted = [left.unwrap_or(base[0]), top.unwrap_or(base[1])];
                    if let Some((here, to)) = self.engine.borrow().clamped_scroll(node, wanted)
                        && (to != here || self.glides.target(node).is_some())
                    {
                        self.glides.aim(node, here, to, Instant::now());
                    }
                }
                ScrollRequest::SmoothBy { node, left, top } => {
                    document.ensure_layout();
                    self.settle_glides();
                    let here = self.engine.borrow().scroll_offset(node);
                    let base = self.glides.target(node).unwrap_or(here);
                    let wanted = [base[0] + left, base[1] + top];
                    if let Some((here, to)) = self.engine.borrow().clamped_scroll(node, wanted)
                        && (to != here || self.glides.target(node).is_some())
                    {
                        self.glides.aim(node, here, to, Instant::now());
                    }
                }
                ScrollRequest::Reveal {
                    node,
                    block,
                    inline,
                    smooth,
                } => {
                    document.ensure_layout();
                    self.settle_glides();
                    let plan = self.engine.borrow().plan_reveal(node, block, inline);
                    for (container, here, to, css_smooth) in plan {
                        if to == here {
                            continue;
                        }
                        if smooth || css_smooth {
                            self.glides.aim(container, here, to, Instant::now());
                        } else {
                            self.glides.end(container);
                            let step = ScrollRequest::To {
                                node: container,
                                left: Some(to[0]),
                                top: Some(to[1]),
                            };
                            self.scroll(runtime, document, &step);
                        }
                    }
                }
            }
        }
    }

    /// The wheel turned by `(dx, dy)` at `(x, y)`: the nearest container under the point that can
    /// move that way scrolls, and the next one out when it cannot.
    pub fn wheel(&self, runtime: &mut Runtime, document: &Document, at: [f32; 2], by: [f32; 2]) {
        document.ensure_layout();
        let target =
            self.engine
                .borrow_mut()
                .ensure_display_list()
                .wheel(at[0], at[1], by, &|_| None);
        if let Some((node, _)) = target {
            let request = ScrollRequest::By {
                node,
                left: by[0],
                top: by[1],
            };
            self.scroll(runtime, document, &request);
        }
    }

    /// [`PageLayout::wheel`] for a mouse wheel: the container eases to where the notch takes it
    /// along a curve ([`Glides`]) that began when the shell saw the notch (`stamp`), a step a
    /// frame ([`PageLayout::glide`]).
    pub fn wheel_smoothly(
        &mut self,
        document: &Document,
        at: [f32; 2],
        by: [f32; 2],
        stamp: Instant,
    ) {
        document.ensure_layout();
        self.settle_glides();
        let held = &self.glides;
        let list = self.engine.borrow_mut().ensure_display_list();
        let Some((node, to)) = list.wheel(at[0], at[1], by, &|node| held.target(node)) else {
            return;
        };
        let here = self.engine.borrow().scroll_offset(node);
        self.glides.aim(node, here, to, stamp);
    }

    /// Moves each container that glides to where its curve has it at `now`.
    pub fn glide(&mut self, runtime: &mut Runtime, document: &Document, now: Instant) {
        document.ensure_layout();
        self.settle_glides();
        for (node, [left, top]) in self.glides.step(now) {
            document.ensure_layout();
            let to = ScrollRequest::To {
                node,
                left: Some(left),
                top: Some(top),
            };
            let moved = self.engine.borrow_mut().apply_scroll_deferred(&to);
            // Where it is before the page hears of it: a `scroll` handler that scrolls it again is
            // another scroll, and ends the glide at the next step.
            let at = self.engine.borrow().scroll_offset(node);
            self.glides.landed(node, at);
            if !moved.is_empty() {
                self.settle_scroll(runtime, document, moved);
            }
        }
    }

    /// A container that was scrolled by anything but its glide (a script, a reveal, a touchpad's
    /// wheel, the layout clamping it) is not gliding any more.
    fn settle_glides(&mut self) {
        let engine = self.engine.borrow();
        self.glides.settle(|node| engine.scroll_offset(node));
    }

    /// The containers that glide, which want a frame at a time.
    pub fn gliding(&self) -> Vec<NodeId> {
        self.glides.nodes().collect()
    }

    /// 空闲调度只需判断是否仍有滚动，避免为每次轮询分配节点列表。
    pub(crate) fn has_glides(&self) -> bool {
        self.glides.nodes().next().is_some()
    }

    /// 让一处匹配进入视野，立即到位。
    pub(crate) fn reveal_match(
        &mut self,
        runtime: &mut Runtime,
        document: &Document,
        found: &verve_layout::TextMatch,
    ) {
        self.settle_glides();
        let plan = self.engine.borrow().plan_reveal_match(found);
        for (node, _, [left, top]) in plan {
            self.glides.end(node);
            let step = ScrollRequest::To {
                node,
                left: Some(left),
                top: Some(top),
            };
            self.scroll(runtime, document, &step);
        }
    }

    fn scroll(&self, runtime: &mut Runtime, document: &Document, request: &ScrollRequest) {
        document.ensure_layout();
        let moved = self.engine.borrow_mut().apply_scroll_deferred(request);
        self.settle_scroll(runtime, document, moved);
    }

    /// Tells the document that a scroll moved boxes.
    fn settle_scroll(
        &self,
        runtime: &mut Runtime,
        document: &Document,
        moved: Vec<(NodeId, [f32; 2])>,
    ) {
        // The offsets are the document's first: a read that asks the engine again (an observer's
        // callback) must not put the boxes back where they were.
        document.invalidate_layout();
        document.set_scroll_offsets(runtime, moved);
        document.deliver_layout(runtime);
    }

    /// An `<input>` that loses the focus is scrolled back to its start and gets its scroll back
    /// when it has the focus again; a `<textarea>` keeps its scroll.
    pub fn follow_focus(&mut self, runtime: &mut Runtime, document: &Document) {
        let now = document.focused();
        let before = std::mem::replace(&mut self.focus, now);
        if before == now {
            return;
        }
        let one_line =
            |node: NodeId| document.dom().get(node).and_then(|n| n.tag()) == Some("input");
        let mut moved = Vec::new();
        if let Some(old) = before.filter(|old| one_line(*old)) {
            let from = self.engine.borrow().scroll_offset(old)[0];
            if from != 0. {
                self.parked.insert(old, from);
                let to_start = ScrollRequest::To {
                    node: old,
                    left: Some(0.),
                    top: None,
                };
                moved.extend(self.engine.borrow_mut().apply_scroll(&to_start));
            }
        }
        if let Some(back) = now.and_then(|new| Some((new, self.parked.remove(&new)?))) {
            let request = ScrollRequest::To {
                node: back.0,
                left: Some(back.1),
                top: None,
            };
            moved.extend(self.engine.borrow_mut().apply_scroll(&request));
        }
        if !moved.is_empty() {
            self.settle_scroll(runtime, document, moved);
        }
    }

    /// Scrolls the focused text field, if there is one, until its caret shows: after a key, text,
    /// composition or press that may have moved it.
    pub fn follow_caret(&self, runtime: &mut Runtime, document: &Document) {
        let Some(field) = document.focused() else {
            return;
        };
        document.ensure_layout();
        let moved = self.engine.borrow_mut().reveal_caret(field);
        if !moved.is_empty() {
            self.settle_scroll(runtime, document, moved);
        }
    }
}

/// The scrolls among `requests`, and the requests that are not scrolls.
pub fn split_scrolls(requests: Vec<Request>) -> (Vec<ScrollRequest>, Vec<Request>) {
    let mut scrolls = Vec::new();
    let mut rest = Vec::new();
    for request in requests {
        match request {
            Request::Scroll(scroll) => scrolls.push(scroll),
            other => rest.push(other),
        }
    }
    (scrolls, rest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use verve_dom::Options;
    use verve_layout::HeadlessMeasurer;

    fn on_page(f: impl FnOnce() + Send + 'static) {
        const STACK: usize = 64 << 20;
        std::thread::Builder::new()
            .stack_size(STACK)
            .spawn(move || {
                verve::set_thread_stack(STACK);
                f()
            })
            .expect("a thread")
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
    }

    fn page() -> (Runtime, Document, PageLayout) {
        let rows: String = (0..40)
            .map(|n| format!("<div style='height: 30px'>row {n}</div>"))
            .collect();
        page_of(&format!(
            "<div id=s style='height: 120px; width: 300px; overflow: auto'>{rows}</div>"
        ))
    }

    fn page_of(html: &str) -> (Runtime, Document, PageLayout) {
        let mut runtime = Runtime::new();
        let document = verve_dom::install(
            &mut runtime,
            Options {
                viewport: (800., 600.),
                ..Options::default()
            },
        )
        .expect("the document installs");
        let script =
            format!("document.body.style.margin = '0'; document.body.innerHTML = {html:?};");
        runtime.eval(&script).expect("the page is made");
        let layout = PageLayout::install(&document, Arc::new(HeadlessMeasurer));
        document.ensure_layout();
        (runtime, document, layout)
    }

    const READ: &str = concat!(
        "JSON.stringify([...document.body.querySelectorAll('*')].map((e) => { ",
        "const r = e.getBoundingClientRect(); ",
        "return [e.id, r.x, r.y, r.width, r.height, e.getClientRects().length, ",
        "e.scrollWidth, e.scrollHeight]; }))"
    );

    #[test]
    fn cold_rebuild_keeps_transparent_borders_in_geometry_and_rechecks_widths() {
        on_page(|| {
            let (mut runtime, document, mut layout) = page_of(concat!(
                "<div id=x style='box-sizing:content-box;width:100px;height:30px;font-size:20px;",
                "border-top:thin solid red;border-right:9px hidden blue;",
                "border-bottom:6px none;border-left:0.5em solid transparent'></div>"
            ));
            let rect = |runtime: &mut Runtime| {
                let value = runtime
                    .eval("(() => { const r=document.getElementById('x').getBoundingClientRect(); return [r.width,r.height].join(',') })()")
                    .unwrap();
                verve::native::text_of(&value, runtime.context()).unwrap()
            };
            assert_eq!(rect(&mut runtime), "110,31");
            let original = layout.list().0;
            layout.hibernate(&document);
            assert!(!layout.holds_layout());
            assert_eq!(rect(&mut runtime), "110,31");
            assert!(layout.list().0.items == original.items);
            layout.hibernate(&document);
            runtime
                .eval("document.getElementById('x').style.fontSize = '24px'")
                .unwrap();
            assert_eq!(rect(&mut runtime), "112,31");
        });
    }

    #[test]
    fn what_a_script_reads_after_an_edit_in_place_is_what_a_page_made_of_the_markup_reads() {
        on_page(|| {
            let html = concat!(
                "<style>.h:hover { background: #def }</style>",
                "<div id=a style='height: 20px'>one</div>",
                "<div id=b>two <span id=sp>three</span> ",
                "<span id=bd style='display: inline-block; width: 20px; height: 10px'>x</span> four</div>",
                "<div id=sc style='height: 40px; overflow: auto'><div id=h class=h style='height: 200px'>row</div></div>",
                "<div id=c>last</div><div id=d>tail</div>"
            );
            let (mut runtime, document, mut layout) = page_of(html);
            let text = |runtime: &mut Runtime, script: &str| {
                let value = runtime.eval(script).expect("the script runs");
                verve::native::text_of(&value, runtime.context()).expect("a string")
            };
            let edits = [
                "document.getElementById('a').firstChild.data = 'one two three'",
                "document.getElementById('sp').textContent = 'a longer word'",
                "document.getElementById('sp').style.display = 'none'",
                "document.getElementById('sp').style.display = ''",
                "document.getElementById('b').firstChild.data = 'much longer text before it '",
                "document.getElementById('b').firstChild.data = 'wrapped text '.repeat(80)",
                "document.getElementById('b').firstChild.data = 'short'",
                "document.getElementById('c').textContent = 'the end'",
            ];
            for (step, edit) in edits.into_iter().enumerate() {
                text(&mut runtime, &format!("{edit}; ''"));
                document.ensure_layout();
                layout.list();
                if step <= 4 {
                    let stats = layout.engine.borrow().stats();
                    assert!(
                        stats.edited,
                        "step {step} was not in place: {edit}: {stats:?}"
                    );
                }
                let got = text(&mut runtime, READ);
                let markup = text(&mut runtime, "document.body.innerHTML");
                let (mut other, _document, _layout) = page_of(&markup);
                let top = text(
                    &mut runtime,
                    "String(document.getElementById('sc').scrollTop)",
                );
                text(
                    &mut other,
                    &format!("document.getElementById('sc').scrollTop = {top}; ''"),
                );
                let want = text(&mut other, READ);
                assert_eq!(got, want, "after step {step}: {edit}");
                if step == 2 {
                    let row = {
                        let dom = document.dom();
                        dom.query(dom.document, "#h").expect("the row")
                    };
                    document.hover(&mut runtime, Some(row), &verve_dom::Pointer::default());
                    layout.wheel(&mut runtime, &document, [10., 50.], [0., 60.]);
                    document.ensure_layout();
                    layout.list();
                }
            }
        });
    }

    #[test]
    fn a_wheel_places_nothing_until_a_script_asks_where_a_box_is() {
        on_page(|| {
            let (mut runtime, document, mut layout) = page();
            layout.list();
            layout.wheel(&mut runtime, &document, [10., 10.], [0., 60.]);
            document.ensure_layout();
            layout.list();
            assert!(!layout.engine.borrow().is_placed());
            runtime
                .eval("if (document.getElementById('s').scrollTop !== 60) throw new Error('scrollTop');")
                .expect("the container is at 60");
            assert!(
                !layout.engine.borrow().is_placed(),
                "a scrollTop read places nothing"
            );
            layout.wheel(&mut runtime, &document, [10., 10.], [0., -30.]);
            document.ensure_layout();
            assert!(!layout.engine.borrow().is_placed());
            layout.wheel(&mut runtime, &document, [10., 10.], [0., 30.]);
            document.ensure_layout();
            runtime
                .eval("{ const t = document.getElementById('s').children[3].getBoundingClientRect().top; if (t !== 30) throw new Error('top ' + t); }")
                .expect("the fourth row is at 30 after 60 of scroll");
            assert!(layout.engine.borrow().is_placed());
            runtime
                .eval("if (document.getElementById('s').scrollTop !== 60) throw new Error('scrollTop');")
                .expect("the container is at 60");
        });
    }

    fn top(runtime: &mut Runtime) -> f32 {
        let value = runtime.eval("String(document.getElementById('s').scrollTop)");
        let text = verve::native::text_of(&value.expect("a value"), runtime.context());
        text.expect("a string").parse::<f32>().expect("a number")
    }

    #[test]
    fn a_mouse_wheel_eases_in_and_a_notch_on_the_way_adds_to_the_target() {
        on_page(|| {
            let (mut runtime, document, mut layout) = page();
            layout.list();
            let t0 = Instant::now();
            let at = |ms: u64| t0 + Duration::from_millis(ms);
            layout.wheel_smoothly(&document, [10., 10.], [0., 100.], t0);
            assert_eq!(top(&mut runtime), 0., "the first step is a frame's");
            assert_eq!(layout.gliding().len(), 1);
            layout.glide(&mut runtime, &document, at(16));
            let first = top(&mut runtime);
            assert!(first > 0. && first < 20., "{first}");
            layout.glide(&mut runtime, &document, at(80));
            let middle = top(&mut runtime);
            assert!(middle > first && middle < 100., "{middle}");
            layout.wheel_smoothly(&document, [10., 10.], [0., 100.], at(70));
            let mut last = middle;
            for ms in [82, 86, 94, 110, 140] {
                layout.glide(&mut runtime, &document, at(ms));
                let now = top(&mut runtime);
                assert!(now >= last, "{ms} ms: {now} after {last}");
                last = now;
            }
            layout.glide(&mut runtime, &document, at(5000));
            assert_eq!(top(&mut runtime), 200.);
            assert!(layout.gliding().is_empty());
        });
    }

    #[test]
    fn a_scroll_of_something_else_ends_the_glide_and_stays() {
        on_page(|| {
            let (mut runtime, document, mut layout) = page();
            layout.list();
            let t0 = Instant::now();
            let at = |ms: u64| t0 + Duration::from_millis(ms);
            for (n, other) in [
                "document.getElementById('s').scrollTop = 0;",
                "document.getElementById('s').children[25].scrollIntoView();",
                "document.getElementById('s').scrollLeft = 0; document.getElementById('s').scrollTop = 7;",
                "",
            ]
            .into_iter()
            .enumerate()
            {
                layout.wheel_smoothly(&document, [10., 10.], [0., 300.], at(n as u64 * 1000));
                layout.glide(&mut runtime, &document, at(n as u64 * 1000 + 40));
                assert!(top(&mut runtime) > 0.);
                let after = if other.is_empty() {
                    layout.wheel(&mut runtime, &document, [10., 10.], [0., 10.]);
                    document.ensure_layout();
                    top(&mut runtime)
                } else {
                    runtime.eval(other).expect("the script runs");
                    let (scrolls, _) = split_scrolls(document.take_requests());
                    layout.reveal(&mut runtime, &document, scrolls);
                    document.ensure_layout();
                    top(&mut runtime)
                };
                layout.glide(&mut runtime, &document, at(n as u64 * 1000 + 80));
                assert!(layout.gliding().is_empty(), "{other}");
                assert_eq!(top(&mut runtime), after, "{other}");
                layout.glide(&mut runtime, &document, at(n as u64 * 1000 + 500));
                assert_eq!(top(&mut runtime), after, "{other}");
                runtime
                    .eval("document.getElementById('s').scrollTop = 0;")
                    .expect("back to the top");
            }
        });
    }

    #[test]
    fn the_caret_of_an_editor_after_a_wheel_is_asked_without_placing_the_page() {
        on_page(|| {
            let (mut runtime, document, mut layout) = page();
            runtime
                .eval(
                    "const row = document.getElementById('s').children[20]; row.contentEditable = 'true'; row.focus(); getSelection().collapse(row.firstChild, 2);",
                )
                .expect("the caret is in a row");
            document.ensure_layout();
            layout.list();
            layout.wheel(&mut runtime, &document, [10., 10.], [0., 60.]);
            document.ensure_layout();
            assert!(!layout.engine.borrow().is_placed());
            let caret = document.caret_rect().expect("a caret");
            assert!(
                !layout.engine.borrow().is_placed(),
                "the caret placed the page"
            );
            assert!(
                (539.5..570.).contains(&caret.y) && caret.x > 0.,
                "the caret is at {caret:?}"
            );
            runtime
                .eval("{ const t = document.getElementById('s').children[20].getBoundingClientRect().top; if (t !== 540) throw new Error('top ' + t); }")
                .expect("the row is at 540");
        });
    }

    #[test]
    fn svg_get_bbox_and_inner_client_rect_resolve_on_demand_without_building_display_list() {
        on_page(|| {
            let (mut runtime, _document, mut layout) = page_of(
                "<div id='box' style='width:100px;height:40px'></div><svg id='s' width='80' height='50' viewBox='0 0 80 50'><rect id='r' x='4' y='6' width='20' height='12' fill='red'/></svg>",
            );
            let h = runtime
                .eval("String(document.getElementById('box').clientHeight)")
                .expect("clientHeight");
            assert_eq!(
                verve::native::text_of(&h, runtime.context()).expect("str"),
                "40"
            );
            assert!(!layout.engine.borrow().has_display_list());
            assert!(!layout.engine.borrow().has_drawings());

            let out = runtime
                .eval(
                    "(() => { const r = document.getElementById('r'); const b = r.getBBox(); const c = r.getBoundingClientRect(); return [b.x, b.y, b.width, b.height, c.x, c.y, c.width, c.height].join(' '); })()",
                )
                .expect("svg geometry");
            assert_eq!(
                verve::native::text_of(&out, runtime.context()).expect("str"),
                "4 6 20 12 4 46 20 12"
            );
            assert!(layout.engine.borrow().has_drawings());
            assert!(!layout.engine.borrow().has_display_list());

            let (list, changed) = layout.list();
            assert!(changed);
            assert!(!list.items.is_empty());
            assert!(layout.engine.borrow().has_display_list());
        });
    }

    #[test]
    fn smooth_scroll_to_css_scroll_behavior_and_smooth_reveal_glide_to_target() {
        on_page(|| {
            let (mut runtime, document, mut layout) = page();
            layout.list();

            // 1. Explicit `scrollTo({ top, behavior: 'smooth' })` glides rather than teleporting.
            runtime
                .eval("document.getElementById('s').scrollTo({ top: 200, behavior: 'smooth' });")
                .expect("smooth scrollTo");
            let (scrolls, _) = split_scrolls(document.take_requests());
            layout.reveal(&mut runtime, &document, scrolls);
            assert_eq!(top(&mut runtime), 0., "smooth scrollTo must not teleport");
            assert_eq!(layout.gliding().len(), 1);
            let now = Instant::now();
            layout.glide(&mut runtime, &document, now + Duration::from_millis(60));
            let mid = top(&mut runtime);
            assert!(mid > 0. && mid < 200., "mid-glide offset: {mid}");
            layout.glide(&mut runtime, &document, now + Duration::from_secs(3));
            assert_eq!(top(&mut runtime), 200.);
            assert!(layout.gliding().is_empty());

            // 2. CSS `scroll-behavior: smooth` makes plain `scrollTo(0, 80)` smooth too.
            runtime
                .eval("const s = document.getElementById('s'); s.style.scrollBehavior = 'smooth'; s.scrollTo(0, 80);")
                .expect("css scroll-behavior smooth");
            let (scrolls, _) = split_scrolls(document.take_requests());
            layout.reveal(&mut runtime, &document, scrolls);
            assert_eq!(top(&mut runtime), 200., "CSS smooth scrollTo must glide");
            assert_eq!(layout.gliding().len(), 1);
            let t2 = Instant::now();
            layout.glide(&mut runtime, &document, t2 + Duration::from_secs(3));
            assert_eq!(top(&mut runtime), 80.);

            // 3. Explicit `behavior: 'instant'` overrides CSS `scroll-behavior: smooth`.
            runtime
                .eval("document.getElementById('s').scrollTo({ top: 10, behavior: 'instant' });")
                .expect("instant overrides css smooth");
            let (scrolls, _) = split_scrolls(document.take_requests());
            layout.reveal(&mut runtime, &document, scrolls);
            assert!(layout.gliding().is_empty());
            assert_eq!(top(&mut runtime), 10.);

            // 4. `scrollIntoView({ behavior: 'smooth' })` glides into view.
            runtime
                .eval("document.getElementById('s').style.scrollBehavior = 'auto'; document.getElementById('s').children[20].scrollIntoView({ behavior: 'smooth', block: 'start' });")
                .expect("smooth scrollIntoView");
            let (scrolls, _) = split_scrolls(document.take_requests());
            layout.reveal(&mut runtime, &document, scrolls);
            assert_eq!(
                top(&mut runtime),
                10.,
                "smooth scrollIntoView starts gliding"
            );
            assert_eq!(layout.gliding().len(), 1);
            let t3 = Instant::now();
            layout.glide(&mut runtime, &document, t3 + Duration::from_secs(3));
            assert_eq!(top(&mut runtime), 600.);
            assert!(layout.gliding().is_empty());
        });
    }
}
