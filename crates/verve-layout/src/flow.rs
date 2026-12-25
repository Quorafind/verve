//! Reading the children of a block into boxes and runs of inline content.
//!
//! A block's children are text, inline elements, atomic inlines (`inline-block`, `<img>`), block
//! boxes, and boxes taken out of the flow (floats and absolute boxes). When there are no block
//! boxes the block's own taffy node lays its lines out. When there are, each run of inline content
//! between them goes into an *anonymous* box of its own, as CSS says; in a flex or grid container
//! each such run is an item. A run that is nothing but collapsible white space makes no box.

use std::rc::Rc;
use std::sync::Arc;

use verve_dom::NodeId;
use verve_dom::css::PseudoElement;

use crate::fonts::Platform;
use crate::grid::Areas;
use crate::inline::style::{self, Env, TextDecoration};
use crate::inline::{Collector, Parts, Plan, has_content};
use crate::marker::{self, Look};
use crate::props::{BoxProps, Display, ParentFlow, Position, effective_display, is_float_keyword};
use crate::tree::{BoxNode, Builder};

/// Whether the owning container blockifies direct children and its grid container orientation.
#[derive(Clone, Copy)]
struct ContainerMode {
    flex: bool,
    grid: ParentFlow,
}

impl ContainerMode {
    const PLAIN: Self = Self {
        flex: false,
        grid: ParentFlow::Other,
    };

    fn of(display: Display, vertical: bool) -> Self {
        Self {
            flex: display.is_flex_or_grid(),
            grid: ParentFlow::from_box(display, vertical),
        }
    }
}

/// One thing in the content of a block, before its boxes are made.
pub(crate) enum Step {
    /// Text, the start or end of an inline element, a break, generated text.
    Inline(Plan),
    /// An atomic inline: a box that sits in a line.
    Atomic(NodeId, Rc<BoxProps>),
    /// A box of its own in the flow.
    Block(NodeId, Rc<BoxProps>),
    /// A float or an out-of-flow box.
    Aside(NodeId, Rc<BoxProps>),
    /// An internal table box (`table-cell`, `table-row`, etc.) outside an explicit `<table>`.
    TablePart(NodeId),
}

impl Builder<'_> {
    /// Makes the boxes for what is in `node`, which is the box `owner`, and appends them to `out`.
    pub(crate) fn build_content(
        &mut self,
        node: NodeId,
        owner: usize,
        areas: Option<&Areas>,
        out: &mut Vec<usize>,
    ) {
        let display = self.boxes[owner].props.display;
        let mode = ContainerMode::of(display, self.boxes[owner].props.is_vertical_writing_mode());
        let mut steps = Vec::new();
        // A drawing and a canvas have no boxes inside: what they show is a picture.
        let item = display == Display::ListItem;
        if !crate::replaced::has_no_inner_boxes(self.snapshot, node) {
            if item {
                self.inside_marker(node, &mut steps);
            }
            self.generated(node, PseudoElement::Before, (mode, areas), &mut steps);
            self.flatten(node, mode, areas, &mut steps);
            self.generated(node, PseudoElement::After, (mode, areas), &mut steps);
            if item {
                self.empty_item(node, &mut steps);
            }
        } else {
            // These controls have boxes made by `::before` and `::after` (Electron 39.8.10: a
            // progress bar, a meter, a check box, a radio button, a range; not a select, a
            // text field or a text area), round what they draw themselves.
            use crate::controls::Sort;
            let boxy = matches!(
                crate::controls::sort_of(self.snapshot, node),
                Some(Sort::Checkbox | Sort::Radio | Sort::Range | Sort::Progress | Sort::Meter)
            );
            if boxy {
                self.generated(node, PseudoElement::Before, (mode, areas), &mut steps);
            }
            if let Some((text, style)) =
                crate::controls::shown_text(self.snapshot, &*self.measurer, node)
                && !text.is_empty()
            {
                // A control shows its value as text of its own box.
                steps.push(Step::Inline(Plan::Generated {
                    owner: node,
                    text,
                    style,
                }));
            }
            if boxy {
                self.generated(node, PseudoElement::After, (mode, areas), &mut steps);
            }
        }
        let legend = steps
            .iter()
            .position(|step| matches!(step, Step::Block(_, props) if props.rendered_legend));
        if let Some(Step::Block(legend, props)) = legend.map(|at| steps.remove(at)) {
            self.make_box(legend, props, Some(owner), out);
        }
        self.assemble(owner, node, steps, mode.flex, out);
    }

    /// The inline content the block `node` holds now, read again, when its box (with `props`) is
    /// the one that lays the lines out, as `Builder::build_content` makes them. `None` when the
    /// content is not that any more or the box is not a plain one: a block, an atomic inline or
    /// a box taken out of the flow among the children, nothing left to draw, a control, a
    /// flex or grid container or a table. `atoms` are the atomic inlines the block has, by node and
    /// box, in order: the content has to be those and no others.
    pub(crate) fn reread_inline(
        &mut self,
        node: NodeId,
        props: &BoxProps,
        atoms: &[(NodeId, usize)],
    ) -> Option<Parts> {
        if props.display.is_flex_or_grid()
            || props.display == Display::Table
            || props.draws_itself
            || crate::replaced::has_no_inner_boxes(self.snapshot, node)
        {
            return None;
        }
        let areas = props.grid_areas().cloned();
        let mut steps = Vec::new();
        let item = props.display == Display::ListItem;
        if item {
            self.inside_marker(node, &mut steps);
        }
        self.generated(
            node,
            PseudoElement::Before,
            (ContainerMode::PLAIN, areas.as_ref()),
            &mut steps,
        );
        self.flatten(node, ContainerMode::PLAIN, areas.as_ref(), &mut steps);
        self.generated(
            node,
            PseudoElement::After,
            (ContainerMode::PLAIN, areas.as_ref()),
            &mut steps,
        );
        if item {
            self.empty_item(node, &mut steps);
        }
        if !steps
            .iter()
            .all(|step| matches!(step, Step::Inline(_) | Step::Atomic(..)))
        {
            return None;
        }
        if !self.has_content(&steps) && props.intrinsic == [None; 2] {
            return None;
        }
        // The atomic inlines are the boxes the block has, which no edit of its content made or
        // took: the same ones in the same order, or the block is made again from nothing.
        let mut have = atoms.iter();
        let mut matched = true;
        let parts = self.collect_lines(
            node,
            steps,
            |_, node, _| match have.next() {
                Some(&(atom, index)) if atom == node => Some(index),
                _ => {
                    matched = false;
                    None
                }
            },
            |_| props.clips(),
        );
        (matched && have.next().is_none()).then_some(parts)
    }

    /// The lines of the block `owner_node` from `steps`: what `fill` and `reread_inline` both make.
    /// `atomic` makes the box of an atomic inline and answers its index; `clips` says, once the
    /// boxes are made, whether the block clips what overflows it.
    fn collect_lines(
        &mut self,
        owner_node: NodeId,
        steps: Vec<Step>,
        mut atomic: impl FnMut(&mut Self, NodeId, Rc<BoxProps>) -> Option<usize>,
        clips: impl FnOnce(&Self) -> bool,
    ) -> Parts {
        let snapshot = self.snapshot;
        let measurer = self.measurer.clone();
        let env = Env {
            measurer: &*measurer,
            snapshot,
            root_font_size: self.root_font_size,
            platform: Platform::current(),
            registry: self.fonts,
        };
        let _tag = verve::alloc_tag::scope(verve::alloc_tag::IFC);
        let inherited = propagated_cached(&env, owner_node, &mut self.decor_cache);
        let mut collector = Collector::new(&env, owner_node, inherited, self.cache);
        for step in steps {
            match step {
                Step::Inline(plan) => collector.plan(&plan, self.cache),
                Step::Atomic(node, props) => {
                    if let Some(box_index) = atomic(self, node, props) {
                        collector.plan(&Plan::Atomic { node, box_index }, self.cache);
                    }
                }
                Step::Block(..) | Step::Aside(..) | Step::TablePart(_) => {}
            }
        }
        let clamp_box = snapshot
            .style(owner_node, "display")
            .is_some_and(|display| display.trim().starts_with("-webkit-"))
            || snapshot
                .style(owner_node, "line-clamp")
                .is_some_and(|v| !v.trim().eq_ignore_ascii_case("none"));
        collector.finish(clips(self), clamp_box)
    }

    /// The steps for the children of `node`: transparent elements are opened up, inline elements
    /// become a start and an end around their content.
    fn flatten(
        &mut self,
        node: NodeId,
        mode: ContainerMode,
        areas: Option<&Areas>,
        steps: &mut Vec<Step>,
    ) {
        let snapshot = self.snapshot;
        if verve_dom::dom::is_pseudo_node(node) {
            self.generated_text(node, steps);
            return;
        }
        for child in snapshot.dom.flat_children(node) {
            self.child_steps(child, node, (mode, areas), steps);
        }
    }

    /// The steps for `child`, a node of the content of `parent`.
    fn child_steps(
        &mut self,
        child: NodeId,
        parent: NodeId,
        (mode, areas): (ContainerMode, Option<&Areas>),
        steps: &mut Vec<Step>,
    ) {
        let found = self.snapshot.dom.get(child);
        if found.is_some_and(|found| found.is_text()) {
            steps.push(Step::Inline(Plan::Text {
                node: child,
                parent,
            }));
        } else if found.is_some_and(|found| found.is_element())
            || verve_dom::dom::is_pseudo_node(child)
        {
            self.element(child, mode, areas, steps);
        }
    }

    /// Makes the boxes for `nodes`, siblings in the content of a table, in the anonymous cell
    /// `owner`.
    pub(crate) fn build_loose(&mut self, nodes: &[NodeId], owner: usize, out: &mut Vec<usize>) {
        let vertical = self.boxes[owner].props.is_vertical_writing_mode();
        let mode = ContainerMode::of(Display::Block, vertical);
        let parent_of = |node| match self.snapshot.pseudo_source(node) {
            Some((source, _)) => Some(source),
            None => self.snapshot.dom.flat_parent(node),
        };
        let mut steps = Vec::new();
        let mut owner_node = self.boxes[owner].node;
        for (at, &node) in nodes.iter().enumerate() {
            let parent = parent_of(node).unwrap_or(owner_node);
            if at == 0 {
                owner_node = parent;
            }
            self.child_steps(node, parent, (mode, None), &mut steps);
        }
        self.assemble(owner, owner_node, steps, false, out);
    }

    fn element(
        &mut self,
        child: NodeId,
        mode: ContainerMode,
        areas: Option<&Areas>,
        steps: &mut Vec<Step>,
    ) {
        let display = effective_display(self.snapshot, child, mode.flex);
        if !mode.flex && display.is_table_internal() {
            let style = self.snapshot.node_style(child);
            let position = Position::parse(
                style
                    .and_then(|s| s.get("position"))
                    .map_or("static", String::as_str),
            );
            let float = !position.is_out_of_flow()
                && is_float_keyword(
                    style
                        .and_then(|s| s.get("float"))
                        .map_or("none", String::as_str),
                );
            if !position.is_out_of_flow() && !float {
                steps.push(Step::TablePart(child));
                return;
            }
        }
        if display == Display::Inline {
            self.inline_element(child, mode, areas, steps);
        } else if display == Display::Contents {
            // It makes no box, but its `::before` and `::after` are made, in its parent's content.
            if !crate::replaced::has_no_inner_boxes(self.snapshot, child) {
                self.generated(child, PseudoElement::Before, (mode, areas), steps);
                self.flatten(child, mode, areas, steps);
                self.generated(child, PseudoElement::After, (mode, areas), steps);
            }
        } else if display.is_transparent() {
            self.flatten(child, mode, areas, steps);
        } else if display.has_box() {
            let (grid, cb_areas) = self.grid_context_for(child, mode.grid, areas);
            let props = self.read_box_props(child, cb_areas.as_ref(), mode.flex, grid);
            self.unsupported += props.unsupported;
            let out_of_flow = props.position.is_out_of_flow() || props.float;
            let atomic = matches!(
                props.display,
                Display::InlineBlock | Display::InlineFlex | Display::InlineGrid
            );
            steps.push(match (out_of_flow, atomic) {
                (true, _) => Step::Aside(child, props),
                (false, true) => Step::Atomic(child, props),
                (false, false) => Step::Block(child, props),
            });
        }
    }

    fn inline_element(
        &mut self,
        node: NodeId,
        mode: ContainerMode,
        areas: Option<&Areas>,
        steps: &mut Vec<Step>,
    ) {
        let tag = self.snapshot.dom.get(node).and_then(|n| n.tag());
        match tag {
            Some("br") => steps.push(Step::Inline(Plan::Break)),
            Some("wbr") => steps.push(Step::Inline(Plan::WordBreak)),
            _ if crate::replaced::has_no_inner_boxes(self.snapshot, node) => {}
            _ => {
                steps.push(Step::Inline(Plan::Open(node)));
                self.generated(node, PseudoElement::Before, (mode, areas), steps);
                self.flatten(node, mode, areas, steps);
                self.generated(node, PseudoElement::After, (mode, areas), steps);
                steps.push(Step::Inline(Plan::Close));
            }
        }
    }

    /// The marker of the list item `node` when it is `inside`: the first thing in the item's first
    /// line, text or a bullet. An `outside` marker is no part of the lines, but a line is as high
    /// as its markers' fonts make it (see `marker.rs`): it puts a zero-width strut in its style.
    fn inside_marker(&self, node: NodeId, steps: &mut Vec<Step>) {
        let Some(read) = marker::read(self.snapshot, node) else {
            return;
        };
        if !read.inside {
            steps.push(Step::Inline(Plan::Strut {
                owner: node,
                style: read.style,
            }));
            return;
        }
        steps.push(Step::Inline(match read.look {
            Look::Text { text, .. } => Plan::Generated {
                owner: node,
                text,
                style: read.style,
            },
            Look::Symbol(symbol) => Plan::Bullet {
                owner: node,
                symbol,
                style: read.style,
            },
        }));
    }

    /// A list item with nothing in it but an `outside` marker still has a line of its own, as it
    /// does in Chromium: a zero-width space gives it one.
    fn empty_item(&self, node: NodeId, steps: &mut Vec<Step>) {
        let inline_only = steps
            .iter()
            .all(|step| matches!(step, Step::Inline(_) | Step::Atomic(..)));
        if !inline_only || self.has_content(steps) {
            return;
        }
        let Some(style) = self.snapshot.styles.style(node) else {
            return;
        };
        if marker::read(self.snapshot, node).is_some_and(|read| !read.inside) {
            steps.push(Step::Inline(Plan::Generated {
                owner: node,
                text: "\u{200B}".to_owned(),
                style: Arc::new(style.clone()),
            }));
        }
    }

    /// The box `::before` or `::after` of `node` makes, if it makes one: a box like an element's,
    /// of the id `verve_dom::dom::pseudo_node` gives it, whose style is the pseudo-element's and
    /// whose content is what `content` generates. It is the first or the last child of `node`'s
    /// content, inline, atomic, in the flow or out of it as its own `display` and `position` say.
    fn generated(
        &mut self,
        node: NodeId,
        part: PseudoElement,
        (mode, areas): (ContainerMode, Option<&Areas>),
        steps: &mut Vec<Step>,
    ) {
        if !self.snapshot.pseudo.contains_key(&(node, part)) {
            return;
        }
        if let Some(made) = verve_dom::dom::pseudo_node(node, part) {
            self.element(made, mode, areas, steps);
        }
    }

    /// The text the generated box `node` shows: what `content` makes of it, in its own style.
    fn generated_text(&mut self, node: NodeId, steps: &mut Vec<Step>) {
        let Some(key) = self.snapshot.pseudo_source(node) else {
            return;
        };
        let Some(pseudo) = self.snapshot.pseudo.get(&key) else {
            return;
        };
        let text =
            marker::resolve_content_quotes(&pseudo.content, &pseudo.style, &mut self.quote_depth);
        if !text.is_empty() {
            steps.push(Step::Inline(Plan::Generated {
                owner: node,
                text,
                style: pseudo.style.clone(),
            }));
        }
    }

    /// Makes the boxes of the steps, cutting the inline content into runs at the block boxes.
    fn assemble(
        &mut self,
        owner: usize,
        owner_node: NodeId,
        steps: Vec<Step>,
        flex: bool,
        out: &mut Vec<usize>,
    ) {
        let inline_only = steps
            .iter()
            .all(|step| matches!(step, Step::Inline(_) | Step::Atomic(..)));
        if inline_only && !flex {
            // The block itself holds the lines. A control holds them even with no text, to
            // measure by and to stand on a baseline.
            if self.has_content(&steps) || self.boxes[owner].props.intrinsic != [None; 2] {
                self.fill(owner, owner_node, steps, out);
            }
            return;
        }
        let mut run: Vec<Step> = Vec::new();
        let mut deferred: Vec<Step> = Vec::new();
        let mut open: Vec<NodeId> = Vec::new();
        let mut table_parts: Vec<NodeId> = Vec::new();
        for step in steps {
            if let Step::TablePart(node) = step {
                if table_parts.is_empty() {
                    run.extend(open.iter().map(|_| Step::Inline(Plan::Pause)));
                    let before = std::mem::take(&mut run);
                    self.flush(
                        owner,
                        owner_node,
                        (before, std::mem::take(&mut deferred)),
                        out,
                    );
                } else if !self.has_content(&run) {
                    run.clear();
                }
                table_parts.push(node);
                continue;
            }
            if !table_parts.is_empty() {
                let whitespace_only = matches!(&step, Step::Inline(plan) if !has_content(self.snapshot, std::slice::from_ref(plan)));
                if whitespace_only {
                    run.push(step);
                    continue;
                }
                self.flush_anonymous_table(owner, std::mem::take(&mut table_parts), out);
                run.extend(open.iter().map(|n| Step::Inline(Plan::Resume(*n))));
            }
            match step {
                Step::Inline(Plan::Open(node)) => {
                    open.push(node);
                    run.push(Step::Inline(Plan::Open(node)));
                }
                Step::Inline(Plan::Close) => {
                    open.pop();
                    run.push(Step::Inline(Plan::Close));
                }
                Step::Inline(_) | Step::Atomic(..) => run.push(step),
                Step::Aside(..) if self.has_content(&run) => deferred.push(step),
                Step::Aside(node, props) => self.make_box(node, props, Some(owner), out),
                Step::Block(node, props) => {
                    // The inline elements that are open end before the block and begin again
                    // after it.
                    run.extend(open.iter().map(|_| Step::Inline(Plan::Pause)));
                    let before = std::mem::take(&mut run);
                    self.flush(
                        owner,
                        owner_node,
                        (before, std::mem::take(&mut deferred)),
                        out,
                    );
                    self.make_box(node, props, Some(owner), out);
                    run.extend(open.iter().map(|n| Step::Inline(Plan::Resume(*n))));
                }
                Step::TablePart(_) => unreachable!(),
            }
        }
        if !table_parts.is_empty() {
            self.flush_anonymous_table(owner, table_parts, out);
            run.clear();
        }
        self.flush(owner, owner_node, (run, deferred), out);
    }

    fn flush_anonymous_table(&mut self, owner: usize, nodes: Vec<NodeId>, out: &mut Vec<usize>) {
        let holder = self.anonymous_table_box(owner);
        self.containers.push((holder, false, false));
        let mut children = Vec::new();
        self.populate_anonymous_table(&nodes, holder, &mut children);
        self.containers.pop();
        self.box_children[holder] = children;
        out.push(holder);
    }

    fn anonymous_table_box(&mut self, owner: usize) -> usize {
        let index = self.boxes.len();
        let node = self.boxes[owner].node;
        self.boxes.push(BoxNode::new(
            node,
            Rc::new(BoxProps::anonymous_table()),
            Some(owner),
            Some(owner),
            [false; 2],
            true,
            None,
        ));
        self.box_children.push(Vec::new());
        index
    }

    /// Whether a run of steps makes lines.
    fn has_content(&self, run: &[Step]) -> bool {
        run.iter().any(|step| match step {
            Step::Atomic(..) => true,
            Step::Inline(plan) => has_content(self.snapshot, std::slice::from_ref(plan)),
            _ => false,
        })
    }

    /// Puts a run in an anonymous box of its own, followed by the boxes that waited for it. A
    /// float that waited is moved before the box when the lines say it fits beside them (see
    /// `layout::hoist_floats`).
    fn flush(
        &mut self,
        owner: usize,
        owner_node: NodeId,
        (run, deferred): (Vec<Step>, Vec<Step>),
        out: &mut Vec<usize>,
    ) {
        if self.has_content(&run) {
            let holder = self.anonymous_box(owner);
            let mut children = Vec::new();
            self.fill(holder, owner_node, run, &mut children);
            self.box_children[holder] = children;
            out.push(holder);
        }
        for step in deferred {
            if let Step::Aside(node, props) = step {
                self.make_box(node, props, Some(owner), out);
            }
        }
    }

    fn anonymous_box(&mut self, owner: usize) -> usize {
        let index = self.boxes.len();
        let node = self.boxes[owner].node;
        let props = BoxProps::anonymous_in(&self.boxes[owner].props);
        self.boxes.push(BoxNode::new(
            node,
            props,
            Some(owner),
            Some(owner),
            [false; 2],
            true,
            None,
        ));
        self.box_children.push(Vec::new());
        index
    }

    /// Makes the atomic inlines of a run, as children of `holder`, and collects the run into the
    /// inline content `holder` lays out. `owner_node` is the element whose style the run's text
    /// takes when nothing nearer says otherwise.
    fn fill(
        &mut self,
        holder: usize,
        owner_node: NodeId,
        steps: Vec<Step>,
        children: &mut Vec<usize>,
    ) {
        let parts = self.collect_lines(
            owner_node,
            steps,
            |builder, node, props| {
                let mut made = Vec::new();
                builder.make_box(node, props, Some(holder), &mut made);
                let &index = made.first()?;
                builder.boxes[index].atomic = true;
                children.push(index);
                Some(index)
            },
            |builder| builder.boxes[holder].props.clips() || builder.owner_clips(holder),
        );
        self.ifcs.push((holder, parts));
    }

    /// Whether the block an anonymous box is in clips its overflow.
    fn owner_clips(&self, holder: usize) -> bool {
        self.boxes[holder]
            .parent()
            .is_some_and(|parent| self.boxes[holder].anonymous && self.boxes[parent].props.clips())
    }
}

/// The decorations of the ancestors of `node` that are drawn through its text: `text-decoration`
/// goes on down through blocks, and stops at an atomic inline, a float and an absolute box.
/// Memoized by ancestor node so sibling blocks avoid repeated parent-chain walks.
fn propagated_cached(
    env: &Env,
    node: NodeId,
    cache: &mut verve_dom::fxhash::FxHashMap<NodeId, Arc<[TextDecoration]>>,
) -> Vec<TextDecoration> {
    let snapshot = env.snapshot;
    let Some(parent) = snapshot.parent_of(node) else {
        return Vec::new();
    };
    let is_element = snapshot
        .dom
        .get(parent)
        .is_some_and(|found| found.is_element());
    if !is_element || blocks_decoration(env, node) {
        return Vec::new();
    }
    let slice = propagated_through(env, parent, cache);
    if slice.is_empty() {
        Vec::new()
    } else {
        slice.to_vec()
    }
}

/// Decorations contributed by `node` and its qualifying ancestors (for children of `node`).
fn propagated_through(
    env: &Env,
    node: NodeId,
    cache: &mut verve_dom::fxhash::FxHashMap<NodeId, Arc<[TextDecoration]>>,
) -> Arc<[TextDecoration]> {
    if let Some(cached) = cache.get(&node) {
        return Arc::clone(cached);
    }
    let snapshot = env.snapshot;
    let parent_decs = match snapshot.parent_of(node) {
        Some(parent)
            if snapshot
                .dom
                .get(parent)
                .is_some_and(|found| found.is_element())
                && !blocks_decoration(env, node) =>
        {
            propagated_through(env, parent, cache)
        }
        _ => Arc::from([]),
    };
    let own = style::decorations_of(env, node);
    let result: Arc<[TextDecoration]> = if own.is_empty() {
        parent_decs
    } else if parent_decs.is_empty() {
        Arc::from(own)
    } else {
        let mut combined = Vec::with_capacity(parent_decs.len() + own.len());
        combined.extend_from_slice(&parent_decs);
        combined.extend(own);
        Arc::from(combined)
    };
    cache.insert(node, Arc::clone(&result));
    result
}

/// Whether the decorations of an element's parent stop at the element.
fn blocks_decoration(env: &Env, node: NodeId) -> bool {
    let snapshot = env.snapshot;
    let display = snapshot.style(node, "display").unwrap_or("").trim();
    let floats = is_float_keyword(snapshot.style(node, "float").unwrap_or("none"));
    let out_of_flow = matches!(
        snapshot.style(node, "position").unwrap_or("static").trim(),
        "absolute" | "fixed"
    );
    display.starts_with("inline-") || floats || out_of_flow
}
