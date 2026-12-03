//! What a display list comes to when it is replayed: a flat list of shapes in window coordinates,
//! each cut to one rectangle, with opacity multiplied into the colors, and the hitboxes of the
//! page where they are now.
//!
//! Both painters read it: the GPUI element draws it in a window ([`crate::dom_element`]) and the
//! software painter draws it into a picture ([`crate::screenshot`]). The frames, clips and
//! opacity groups of the list are followed by [`DisplayList::placed`], once per plan, not here;
//! this decides what each item is made of (shadows, backgrounds, a border, the scrollbars).
//!
//! # Where verve-layout stops and the plan starts
//!
//! verve-layout resolves *where*: the items are in paint order, in the space of the frame they are
//! in, and [`DisplayList::placed`] (and [`DisplayList::resolved_hitboxes`],
//! [`DisplayList::resolved_scrollers`]) turns that into window coordinates by following the stack
//! of clips, scroll frames and opacity groups, with the scroll table of the list or the offsets
//! the shell has since. Anything that needs an item's place in the window (the cursor, drag
//! regions, a pop-up's anchor, the inspector's box, the IME's caret) reads [`Placed`]; none follows
//! that stack itself. An item is read directly only for what it says, not where it is (the echo of
//! a typed character rewrites items; the box model reads a border's widths).
//!
//! The plan resolves *what is drawn*: it multiplies opacity into colours, cuts a box into its
//! shadows, fills, tiles and border, adds the scrollbars the scroll table implies, and keeps the
//! boxes of text for the cursor. Its [`Command`]s are what both painters replay; a painter adds
//! only what its backend needs (GPUI's quads and glyphs, tiny-skia's paths and masks).
//!
//! Deviations, all of them v1:
//! - a clip is a rectangle (the rounded corners of an `overflow: hidden` box do not round its
//!   contents);
//! - opacity is applied to each shape, so overlapping shapes of one group blend separately;
//! - a mask group ([`Shape::MaskBegin`] to [`Shape::MaskEnd`]) is made into a picture by the
//!   software painter and drawn once, so the text inside it is not masked (it is drawn over);
//! - a border of several colors is drawn as four plain strips, also on a rounded box (the paint
//!   rule says one quad in the top color);
//! - a gradient of more than two stops is drawn as one quad per pair of stops, and the strips
//!   lose the box's radii;
//! - the outer shadow of a box is drawn whole, not cut out of the box, so it shows through a
//!   translucent one;
//! - `dotted` borders are dashed, and `double`, `groove`, `ridge`, `inset` and `outset` are solid;
//! - an emoji is drawn in its own colours with no opacity: GPUI's `paint_emoji` takes no colour and
//!   `with_element_opacity` is `pub(crate)` in the fork, so one that is partly faded is drawn in
//!   full (one that is fully faded is left out). The fork patch that makes `with_element_opacity`
//!   public lifts it;
//! - a glyph's vertical offset from the shaper (`ShapedGlyph.position.y`, which marks such as
//!   Arabic vowel signs use) is dropped: every glyph sits on the baseline.

use std::sync::Arc;

use verve_dom::{NodeId, Rect};
use verve_layout::{
    BlendMode, BorderLine, ClipPathShape, Composite, DecorationKind, DecorationStyle, DisplayList,
    Fill, FilterOp, ImageKey, PaintItem, Placed, PlacedGlyph, PlacedMask, ResolvedHitbox,
    ResolvedScroller, Rgba, trace,
};

/// The width of the thin scrollbar a scroll container shows, and the gap to its edge.
const THUMB: f32 = 6.;
const GAP: f32 = 2.;
/// The shortest a scrollbar's thumb gets.
const SHORTEST: f32 = 24.;
const THUMB_COLOR: Rgba = [0.3, 0.3, 0.3, 0.55];

/// What a list comes to under a set of scroll offsets.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Plan {
    /// The shapes to draw, in paint order.
    pub commands: Vec<Command>,
    /// The page's hitboxes, in paint order (later covers earlier).
    pub hitboxes: Vec<ResolvedHitbox>,
    /// The runs of text, which take no part in what an event targets: they only say the cursor.
    pub texts: Vec<TextBox>,
}

/// Where a run of text is, for the cursor over it.
#[derive(Clone, Debug, PartialEq)]
pub struct TextBox {
    /// The text node of the run (the element, for the text a pseudo-element generates).
    pub node: NodeId,
    pub bounds: Rect,
    /// How many hitboxes were before the run in paint order: the ones after it cover it.
    pub after: usize,
}

impl Plan {
    /// The run of text a pointer at `(x, y)` is over, if the hitbox `under` (an index of
    /// [`Plan::hitboxes`]) is the topmost one there and nothing painted after the run covers it.
    pub fn text_at(&self, x: f32, y: f32, under: usize) -> Option<&TextBox> {
        (self.texts.iter().rev()).find(|text| text.after > under && text.bounds.contains(x, y))
    }
}

/// One shape to draw.
#[derive(Clone, Debug, PartialEq)]
pub struct Command {
    /// Nothing is drawn outside this, if it is set.
    pub clip: Option<Rect>,
    pub shape: Shape,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Shape {
    /// A `box-shadow` of the box at `bounds`; the shadow's own offset, blur and spread are
    /// applied by the painter.
    Shadow {
        bounds: Rect,
        radii: [f32; 4],
        offset: [f32; 2],
        blur: f32,
        spread: f32,
        color: Rgba,
        inset: bool,
    },
    Fill {
        bounds: Rect,
        radii: [f32; 4],
        paint: Paint,
    },
    /// Shaped text: each glyph in the font that draws it, from `origin` (the left end of the
    /// baseline). `bounds` is where all of it is, for skipping what is out of the window.
    Glyphs {
        origin: [f32; 2],
        size: f32,
        color: Rgba,
        glyphs: Arc<[PlacedGlyph]>,
        bounds: Rect,
    },
    /// An underline, overline or line-through: `bounds` is the line itself.
    Decoration {
        bounds: Rect,
        color: Rgba,
        style: DecorationStyle,
        /// A line through the text, which GPUI draws as a strikethrough.
        through: bool,
    },
    /// A decoded picture, the whole of it drawn into `bounds` and only `visible` of that shown;
    /// `alpha` is the opacity, and the corners of `visible` are rounded by `radii`.
    Picture {
        bounds: Rect,
        visible: Rect,
        radii: [f32; 4],
        image: ImageKey,
        frame: u32,
        alpha: f32,
    },
    /// A live video frame looked up from [`verve_page::VideoFrameTable`] by `node`, drawn into
    /// `bounds` and clipped to `visible` without touching the display list on frame updates.
    Video {
        bounds: Rect,
        visible: Rect,
        radii: [f32; 4],
        node: NodeId,
        alpha: f32,
    },
    /// A text field's caret, `bounds` wide as the caret is: the window blinks it, a screenshot
    /// shows it.
    Caret {
        bounds: Rect,
        color: Rgba,
    },
    /// The shapes up to the matching [`Shape::MaskEnd`] show only where the mask does.
    MaskBegin(Arc<MaskPlan>),
    MaskEnd,
    /// The border of a box that has one color all round, drawn in the box's own edge.
    Border {
        bounds: Rect,
        radii: [f32; 4],
        /// Top, right, bottom, left.
        widths: [f32; 4],
        color: Rgba,
        dashed: bool,
    },
    /// A box fill with distinct horizontal and vertical corner radii (`border-radius: rx / ry`).
    EllipticalFill {
        bounds: Rect,
        radii_x: [f32; 4],
        radii_y: [f32; 4],
        paint: Paint,
    },
    /// Opens / closes a 2D affine transform (`[a, b, c, d, e, f]`) in window coordinates.
    TransformBegin([f32; 6]),
    TransformEnd,
    /// Opens / closes a `mix-blend-mode` compositing scope.
    BlendBegin(BlendMode),
    BlendEnd,
    /// Opens / closes a CSS `filter` offscreen group.
    FilterBegin {
        bounds: Rect,
        filters: Vec<FilterOp>,
    },
    FilterEnd,
    /// Filters the backdrop pixels behind `bounds` (`backdrop-filter`).
    BackdropFilter {
        bounds: Rect,
        radii: [f32; 4],
        filters: Vec<FilterOp>,
    },
    /// Nine-slice CSS `border-image` drawn around `bounds`.
    BorderImage {
        bounds: Rect,
        widths: [f32; 4],
        paint: Paint,
        slice: [f32; 4],
        fill_center: bool,
    },
}

impl Shape {
    /// Where the shape is, for telling a group that moved from one that did not.
    pub(crate) fn place(&self) -> Option<Rect> {
        match self {
            Shape::Shadow { bounds, .. }
            | Shape::Fill { bounds, .. }
            | Shape::EllipticalFill { bounds, .. }
            | Shape::Decoration { bounds, .. }
            | Shape::Picture { bounds, .. }
            | Shape::Video { bounds, .. }
            | Shape::Caret { bounds, .. }
            | Shape::Border { bounds, .. }
            | Shape::BackdropFilter { bounds, .. }
            | Shape::BorderImage { bounds, .. } => Some(*bounds),
            Shape::Glyphs { .. }
            | Shape::MaskBegin(_)
            | Shape::MaskEnd
            | Shape::TransformBegin(_)
            | Shape::TransformEnd
            | Shape::BlendBegin(_)
            | Shape::BlendEnd
            | Shape::FilterBegin { .. }
            | Shape::FilterEnd => None,
        }
    }
}

/// A mask in window coordinates: the shapes that draw each of its layers.
#[derive(Clone, Debug, PartialEq)]
pub struct MaskPlan {
    /// The masked box's border box: nothing shows outside it.
    pub bounds: Rect,
    /// The first layer is on top.
    pub layers: Vec<MaskPlanLayer>,
    /// Optional geometric `clip-path` shape in box-local CSS pixels.
    pub clip_shape: Option<ClipPathShape>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MaskPlanLayer {
    pub commands: Vec<Command>,
    pub composite: Composite,
    pub luminance: bool,
}

/// What a [`Shape::Fill`] is filled with.
#[derive(Clone, Debug, PartialEq)]
pub enum Paint {
    Solid(Rgba),
    /// A gradient of two stops, each a color and its place along the line in `0..=1`; the angle
    /// is CSS's, `0` up and `90` right.
    Linear {
        angle: f32,
        from: (Rgba, f32),
        to: (Rgba, f32),
    },
    /// A gradient the renderer rasterised, stretched over the box; `alpha` is the opacity.
    Raster {
        key: ImageKey,
        alpha: f32,
    },
}

/// The shapes and hitboxes of `list`. `offset_of` answers the offset the shell has scrolled a
/// container to, if it is not the one in the list.
pub fn plan(list: &DisplayList, offset_of: &dyn Fn(NodeId) -> Option<[f32; 2]>) -> Plan {
    let (items, masks) = list.placed_masked(offset_of, None);
    lower(items, &masks, offset_of)
}

/// [`plan`] for a window of the given size (its top left is the origin of the page): the chunks of
/// the list that lie wholly outside it, and so every shape and hitbox in them, are left out.
pub fn plan_within(
    list: &DisplayList,
    offset_of: &dyn Fn(NodeId) -> Option<[f32; 2]>,
    window: Rect,
) -> Plan {
    let (items, masks) = list.placed_masked(offset_of, Some(window));
    lower(items, &masks, offset_of)
}

struct EffectScopes {
    masks: Vec<usize>,
    filter: Option<(Rect, Vec<FilterOp>)>,
    blend: BlendMode,
    transform: Option<[f32; 6]>,
}

impl EffectScopes {
    fn new() -> Self {
        Self {
            masks: Vec::new(),
            filter: None,
            blend: BlendMode::Normal,
            transform: None,
        }
    }
    fn sync(
        &mut self,
        placed: &Placed<'_>,
        all_masks: &[PlacedMask<'_>],
        made: &mut [Option<Arc<MaskPlan>>],
        commands: &mut Vec<Command>,
    ) {
        let mut chain = Vec::new();
        let mut at = placed.mask;
        while let Some(id) = at {
            chain.push(id);
            at = all_masks[id].parent;
        }
        chain.reverse();
        let want_filter = placed.filter.map(|(b, f)| (b, f.to_vec()));
        let shared = self
            .masks
            .iter()
            .zip(&chain)
            .take_while(|(a, b)| a == b)
            .count();
        let masks_changed = shared < self.masks.len() || shared < chain.len();
        let filter_changed = masks_changed || self.filter != want_filter;
        let blend_changed = filter_changed || self.blend != placed.blend_mode;
        let transform_changed = blend_changed || self.transform != placed.transform;
        if transform_changed && self.transform.take().is_some() {
            commands.push(plain_cmd(Shape::TransformEnd));
        }
        if blend_changed && self.blend != BlendMode::Normal {
            commands.push(plain_cmd(Shape::BlendEnd));
            self.blend = BlendMode::Normal;
        }
        if filter_changed && self.filter.take().is_some() {
            commands.push(plain_cmd(Shape::FilterEnd));
        }
        if masks_changed {
            for _ in shared..self.masks.len() {
                commands.push(end_mask());
            }
            self.masks.truncate(shared);
            for &id in &chain[shared..] {
                let plan = made[id].get_or_insert_with(|| Arc::new(mask_plan(&all_masks[id])));
                commands.push(Command {
                    clip: None,
                    shape: Shape::MaskBegin(Arc::clone(plan)),
                });
                self.masks.push(id);
            }
        }
        if let Some((bounds, filters)) = want_filter
            && self.filter.is_none()
        {
            commands.push(plain_cmd(Shape::FilterBegin {
                bounds,
                filters: filters.clone(),
            }));
            self.filter = Some((bounds, filters));
        }
        if placed.blend_mode != BlendMode::Normal && self.blend == BlendMode::Normal {
            commands.push(plain_cmd(Shape::BlendBegin(placed.blend_mode)));
            self.blend = placed.blend_mode;
        }
        if let Some(matrix) = placed.transform
            && self.transform.is_none()
        {
            commands.push(plain_cmd(Shape::TransformBegin(matrix)));
            self.transform = Some(matrix);
        }
    }

    fn close_all(&self, commands: &mut Vec<Command>) {
        if self.transform.is_some() {
            commands.push(plain_cmd(Shape::TransformEnd));
        }
        if self.blend != BlendMode::Normal {
            commands.push(plain_cmd(Shape::BlendEnd));
        }
        if self.filter.is_some() {
            commands.push(plain_cmd(Shape::FilterEnd));
        }
        for _ in &self.masks {
            commands.push(end_mask());
        }
    }
}

fn lower(
    items: Vec<Placed<'_>>,
    masks: &[PlacedMask<'_>],
    offset_of: &dyn Fn(NodeId) -> Option<[f32; 2]>,
) -> Plan {
    let _span = trace::span("shell", "plan");
    let mut out = Plan::default();
    let mut scopes = EffectScopes::new();
    let mut made: Vec<Option<Arc<MaskPlan>>> = vec![None; masks.len()];
    for (at, placed) in items.iter().enumerate() {
        let start = out.commands.len();
        match placed.item {
            PaintItem::Box { .. } => lower_box(placed, &mut out.commands),
            PaintItem::Scroller { .. } => {
                if let Some(scroller) = placed.scroller(offset_of) {
                    lower_scrollbars(&scroller, &mut out.commands);
                }
            }
            PaintItem::Glyphs { .. } => {
                lower_glyphs(placed, &mut out.commands);
                if !is_shadow(&items, at) {
                    out.texts.extend(text_box(placed, out.hitboxes.len()));
                }
            }
            PaintItem::Image { .. } => lower_image(placed, &mut out.commands),
            PaintItem::Video { .. } => lower_video(placed, &mut out.commands),
            PaintItem::Decoration { .. } => lower_decoration(placed, &mut out.commands),
            PaintItem::BackdropFilter {
                bounds,
                radii,
                filters,
            } => {
                let bounds = placed.in_window(*bounds);
                if bounds.width > 0. && bounds.height > 0. && !filters.is_empty() {
                    out.commands.push(Command {
                        clip: placed.clip,
                        shape: Shape::BackdropFilter {
                            bounds,
                            radii: *radii,
                            filters: filters.clone(),
                        },
                    });
                }
            }
            PaintItem::BorderImage { .. } => lower_border_image(placed, &mut out.commands),
            PaintItem::Hitbox { .. } => out.hitboxes.extend(placed.hitbox()),
            PaintItem::Control { .. } => crate::controls::lower(placed, &mut out.commands),
            _ => {}
        }
        if out.commands.len() > start {
            let shapes = out.commands.split_off(start);
            scopes.sync(placed, masks, &mut made, &mut out.commands);
            out.commands.extend(shapes);
        }
    }
    scopes.close_all(&mut out.commands);
    out
}

fn plain_cmd(shape: Shape) -> Command {
    Command { clip: None, shape }
}

fn end_mask() -> Command {
    Command {
        clip: None,
        shape: Shape::MaskEnd,
    }
}

/// The shapes that draw each layer of `placed`, over the masked box where it is in the window.
fn mask_plan(placed: &PlacedMask<'_>) -> MaskPlan {
    let item = placed.item;
    let bounds = Rect::new(
        item.bounds.x - placed.shift[0],
        item.bounds.y - placed.shift[1],
        item.bounds.width,
        item.bounds.height,
    );
    let layers = item
        .layers
        .iter()
        .map(|layer| {
            let mut commands = Vec::new();
            let mut push = |shape| commands.push(Command { clip: None, shape });
            for fill in &layer.fills {
                lower_fill(fill, bounds, [0.; 4], 1., &mut push);
            }
            MaskPlanLayer {
                commands,
                composite: layer.composite,
                luminance: layer.luminance,
            }
        })
        .collect();
    MaskPlan {
        bounds,
        layers,
        clip_shape: item.clip_shape.clone(),
    }
}

pub(crate) fn fade(color: Rgba, opacity: f32) -> Rgba {
    [color[0], color[1], color[2], color[3] * opacity]
}

fn lower_box(placed: &Placed, out: &mut Vec<Command>) {
    let PaintItem::Box {
        bounds,
        radii,
        radii_y,
        background,
        border,
        shadows,
        ..
    } = placed.item
    else {
        return;
    };
    let bounds = placed.in_window(*bounds);
    if bounds.width <= 0. || bounds.height <= 0. {
        return;
    }
    let opacity = placed.opacity;
    let elliptical = radii_y.filter(|ry| ry != radii);
    let mut push = |shape: Shape| {
        let shape = match (elliptical, shape) {
            (
                Some(ry),
                Shape::Fill {
                    bounds,
                    radii,
                    paint,
                },
            ) => Shape::EllipticalFill {
                bounds,
                radii_x: radii,
                radii_y: ry,
                paint,
            },
            (_, other) => other,
        };
        out.push(Command {
            clip: placed.clip,
            shape,
        });
    };
    // The first shadow is on top, so the last is drawn first.
    for shadow in shadows.iter().rev().filter(|shadow| !shadow.inset) {
        push(shadow_of(shadow, bounds, *radii, opacity));
    }
    for fill in background {
        lower_fill(fill, bounds, *radii, opacity, &mut push);
    }
    for shadow in shadows.iter().rev().filter(|shadow| shadow.inset) {
        push(shadow_of(shadow, bounds, *radii, opacity));
    }
    if border.is_visible() {
        lower_border(border, bounds, *radii, opacity, &mut push);
    }
}

fn lower_border_image(placed: &Placed, out: &mut Vec<Command>) {
    let PaintItem::BorderImage {
        bounds,
        widths,
        fill,
        slice,
        fill_center,
        ..
    } = placed.item
    else {
        return;
    };
    let bounds = placed.in_window(*bounds);
    if bounds.width <= 0. || bounds.height <= 0. {
        return;
    }
    let opacity = placed.opacity;
    let paint = match fill {
        Fill::Color(color) => Paint::Solid(fade(*color, opacity)),
        Fill::Raster(key) => Paint::Raster {
            key: *key,
            alpha: opacity,
        },
        Fill::Linear { angle, stops } => match stops.as_slice() {
            [(only, _)] => Paint::Solid(fade(*only, opacity)),
            [(from, a), .., (to, b)] => Paint::Linear {
                angle: *angle,
                from: (fade(*from, opacity), *a),
                to: (fade(*to, opacity), *b),
            },
            [] => return,
        },
        Fill::Picture { image, .. } => Paint::Raster {
            key: *image,
            alpha: opacity,
        },
    };
    out.push(Command {
        clip: placed.clip,
        shape: Shape::BorderImage {
            bounds,
            widths: *widths,
            paint,
            slice: *slice,
            fill_center: *fill_center,
        },
    });
}

fn lower_image(placed: &Placed, out: &mut Vec<Command>) {
    let PaintItem::Image {
        bounds,
        clip,
        image,
        frame,
        ..
    } = placed.item
    else {
        return;
    };
    let visible = placed.in_window(*clip);
    let bounds = placed.in_window(*bounds);
    if visible.width <= 0. || visible.height <= 0. || bounds.width <= 0. || bounds.height <= 0. {
        return;
    }
    out.push(Command {
        clip: placed.clip,
        shape: Shape::Picture {
            bounds,
            visible,
            radii: [0.; 4],
            image: *image,
            frame: *frame,
            alpha: placed.opacity,
        },
    });
}

fn lower_video(placed: &Placed, out: &mut Vec<Command>) {
    let PaintItem::Video {
        node, bounds, clip, ..
    } = placed.item
    else {
        return;
    };
    let visible = placed.in_window(*clip);
    let bounds = placed.in_window(*bounds);
    if visible.width <= 0. || visible.height <= 0. || bounds.width <= 0. || bounds.height <= 0. {
        return;
    }
    out.push(Command {
        clip: placed.clip,
        shape: Shape::Video {
            bounds,
            visible,
            radii: [0.; 4],
            node: *node,
            alpha: placed.opacity,
        },
    });
}

/// The tiles of a background picture of the box at `bounds`.
fn lower_tiles(
    fill: &Fill,
    bounds: Rect,
    radii: [f32; 4],
    opacity: f32,
    push: &mut impl FnMut(Shape),
) {
    let Fill::Picture {
        image,
        area,
        tile,
        step,
        count,
        frame,
    } = fill
    else {
        return;
    };
    let visible = Rect::new(
        bounds.x + area.x,
        bounds.y + area.y,
        area.width,
        area.height,
    );
    // The corners of the box round its background only when the picture covers the whole box,
    // and a tile takes the radius of the corners of the area it touches, not its own.
    let round = if area.width >= bounds.width && area.height >= bounds.height {
        radii
    } else {
        [0.; 4]
    };
    for j in 0..count[1] {
        for i in 0..count[0] {
            let at = Rect::new(
                bounds.x + tile.x + i as f32 * step[0],
                bounds.y + tile.y + j as f32 * step[1],
                tile.width,
                tile.height,
            );
            if let Some(cut) = at.intersection(&visible) {
                push(Shape::Picture {
                    bounds: at,
                    visible,
                    radii: touched_corners(round, cut, visible),
                    image: *image,
                    frame: *frame,
                    alpha: opacity,
                });
            }
        }
    }
}

/// The radii of the corners of `area` that the rectangle `cut` inside it touches, and nothing at
/// the others: a tile in the middle of a rounded box is square.
fn touched_corners(radii: [f32; 4], cut: Rect, area: Rect) -> [f32; 4] {
    const NEAR: f32 = 0.01;
    let left = (cut.x - area.x).abs() < NEAR;
    let top = (cut.y - area.y).abs() < NEAR;
    let right = (cut.x + cut.width - area.x - area.width).abs() < NEAR;
    let bottom = (cut.y + cut.height - area.y - area.height).abs() < NEAR;
    let [top_left, top_right, bottom_right, bottom_left] = radii;
    [
        if left && top { top_left } else { 0. },
        if right && top { top_right } else { 0. },
        if right && bottom { bottom_right } else { 0. },
        if left && bottom { bottom_left } else { 0. },
    ]
}

fn lower_glyphs(placed: &Placed, out: &mut Vec<Command>) {
    let PaintItem::Glyphs {
        origin,
        size,
        color,
        glyphs,
        ..
    } = placed.item
    else {
        return;
    };
    let at = placed.in_window(Rect::new(origin[0], origin[1], 0., 0.));
    let reach = glyphs.last().map_or(0., |glyph| glyph.x) + size * 1.5;
    out.push(Command {
        clip: placed.clip,
        shape: Shape::Glyphs {
            origin: [at.x, at.y],
            size: *size,
            color: fade(*color, placed.opacity),
            glyphs: Arc::clone(glyphs),
            bounds: Rect::new(at.x - size * 0.5, at.y - size * 1.2, reach, size * 1.8),
        },
    });
}

/// The part of the window a run of text covers, for the I-beam: from its start to the end of its
/// glyphs, a line high (Electron 39.8.10, `p32g/cur`: over the words the cursor is the I-beam,
/// past the end of the line it is the arrow). `after` is how many hitboxes came before it.
fn text_box(placed: &Placed, after: usize) -> Option<TextBox> {
    let PaintItem::Glyphs {
        node,
        origin,
        size,
        glyphs,
        ..
    } = placed.item
    else {
        return None;
    };
    let end = glyphs.last()?;
    let at = placed.in_window(Rect::new(origin[0], origin[1], 0., 0.));
    let seen = Rect::new(at.x, at.y - size * 0.95, end.x + size * 0.6, size * 1.25);
    let seen = placed
        .clip
        .map_or(Some(seen), |clip| clip.intersection(&seen))?;
    (seen.width > 0. && seen.height > 0.).then_some(TextBox {
        node: *node,
        bounds: seen,
        after,
    })
}

/// Whether the run of glyphs at `at` is the shadow of the run that follows it (the same text of
/// the same node, with only decorations between): a shadow is drawn, but it is not text a pointer
/// can be over.
fn is_shadow(items: &[Placed], at: usize) -> bool {
    let PaintItem::Glyphs { node, glyphs, .. } = items[at].item else {
        return false;
    };
    let next = (items[at + 1..].iter())
        .map(|placed| placed.item)
        .find(|item| !matches!(item, PaintItem::Decoration { .. }));
    matches!(next, Some(PaintItem::Glyphs { node: n, glyphs: g, .. })
        if n == node && g.len() == glyphs.len() && g.iter().zip(glyphs.iter()).all(|(a, b)| a.byte == b.byte))
}

fn lower_decoration(placed: &Placed, out: &mut Vec<Command>) {
    let PaintItem::Decoration {
        kind,
        bounds,
        color,
        style,
    } = placed.item
    else {
        return;
    };
    out.push(Command {
        clip: placed.clip,
        shape: Shape::Decoration {
            bounds: placed.in_window(*bounds),
            color: fade(*color, placed.opacity),
            style: *style,
            through: *kind == DecorationKind::LineThrough,
        },
    });
}

fn shadow_of(shadow: &verve_layout::Shadow, bounds: Rect, radii: [f32; 4], opacity: f32) -> Shape {
    Shape::Shadow {
        bounds,
        radii,
        offset: shadow.offset,
        blur: shadow.blur,
        spread: shadow.spread,
        color: fade(shadow.color, opacity),
        inset: shadow.inset,
    }
}

fn filled(bounds: Rect, radii: [f32; 4], paint: Paint) -> Shape {
    Shape::Fill {
        bounds,
        radii,
        paint,
    }
}

/// The fills a background layer comes to: one, or the strips of a gradient of more than two stops
/// (which the layout only makes along an axis).
fn lower_fill(
    fill: &Fill,
    bounds: Rect,
    radii: [f32; 4],
    opacity: f32,
    push: &mut impl FnMut(Shape),
) {
    match fill {
        Fill::Color(color) => push(filled(bounds, radii, Paint::Solid(fade(*color, opacity)))),
        Fill::Picture { .. } => lower_tiles(fill, bounds, radii, opacity, push),
        Fill::Raster(key) => push(filled(
            bounds,
            radii,
            Paint::Raster {
                key: *key,
                alpha: opacity,
            },
        )),
        Fill::Linear { angle, stops } => match stops.as_slice() {
            [] => {}
            [(only, _)] => push(filled(bounds, radii, Paint::Solid(fade(*only, opacity)))),
            [(from, at), (to, then)] => push(filled(
                bounds,
                radii,
                Paint::Linear {
                    angle: *angle,
                    from: (fade(*from, opacity), *at),
                    to: (fade(*to, opacity), *then),
                },
            )),
            many => lower_strips(*angle, many, bounds, opacity, push),
        },
    }
}

/// A gradient of several stops along an axis, as one two-stop gradient between each pair of stops
/// and a plain color before the first and after the last.
fn lower_strips(
    angle: f32,
    stops: &[(Rgba, f32)],
    bounds: Rect,
    opacity: f32,
    push: &mut impl FnMut(Shape),
) {
    // Along which axis the line runs, and whether it runs from the low edge to the high one.
    let (across_x, forward) = match angle.rem_euclid(360.).round() as i32 {
        90 => (true, true),
        270 => (true, false),
        0 => (false, false),
        _ => (false, true),
    };
    let length = if across_x {
        bounds.width
    } else {
        bounds.height
    };
    // `from..to` along the line, as a rectangle.
    let band = |from: f32, to: f32| {
        let (low, size) = (from.min(to) * length, (to - from).abs() * length);
        let start = if forward { low } else { length - low - size };
        if across_x {
            Rect::new(bounds.x + start, bounds.y, size, bounds.height)
        } else {
            Rect::new(bounds.x, bounds.y + start, bounds.width, size)
        }
    };
    let clamp = |at: f32| at.clamp(0., 1.);
    let color = |c: Rgba| fade(c, opacity);
    let (first, last) = (stops[0], stops[stops.len() - 1]);
    if clamp(first.1) > 0. {
        let rect = band(0., clamp(first.1));
        push(filled(rect, [0.; 4], Paint::Solid(color(first.0))));
    }
    for pair in stops.windows(2) {
        let ((from, at), (to, then)) = (pair[0], pair[1]);
        let (at, then) = (clamp(at), clamp(then));
        if then > at {
            let paint = Paint::Linear {
                angle,
                from: (color(from), 0.),
                to: (color(to), 1.),
            };
            push(filled(band(at, then), [0.; 4], paint));
        }
    }
    if clamp(last.1) < 1. {
        let rect = band(clamp(last.1), 1.);
        push(filled(rect, [0.; 4], Paint::Solid(color(last.0))));
    }
}

fn shade_border_color(color: Rgba, lighter: bool) -> Rgba {
    if lighter {
        [
            color[0] + (1. - color[0]) * 0.45,
            color[1] + (1. - color[1]) * 0.45,
            color[2] + (1. - color[2]) * 0.45,
            color[3],
        ]
    } else {
        [color[0] * 0.55, color[1] * 0.55, color[2] * 0.55, color[3]]
    }
}

fn lower_double_border(
    bounds: Rect,
    radii: [f32; 4],
    widths_drawn: [f32; 4],
    color: Rgba,
    push: &mut impl FnMut(Shape),
) {
    let outer_w = widths_drawn.map(|w| if w > 0. { (w / 3.).floor().max(1.) } else { 0. });
    push(Shape::Border {
        bounds,
        radii,
        widths: outer_w,
        color,
        dashed: false,
    });
    let inset = [0, 1, 2, 3].map(|i| widths_drawn[i] - outer_w[i]);
    let inner_bounds = Rect::new(
        bounds.x + inset[3],
        bounds.y + inset[0],
        (bounds.width - inset[3] - inset[1]).max(0.),
        (bounds.height - inset[0] - inset[2]).max(0.),
    );
    if inner_bounds.width > 0. && inner_bounds.height > 0. {
        let inner_radii = [
            (radii[0] - inset[0].max(inset[3])).max(0.),
            (radii[1] - inset[0].max(inset[1])).max(0.),
            (radii[2] - inset[2].max(inset[1])).max(0.),
            (radii[3] - inset[2].max(inset[3])).max(0.),
        ];
        push(Shape::Border {
            bounds: inner_bounds,
            radii: inner_radii,
            widths: outer_w,
            color,
            dashed: false,
        });
    }
}

fn lower_border(
    border: &verve_layout::Border,
    bounds: Rect,
    radii: [f32; 4],
    opacity: f32,
    push: &mut impl FnMut(Shape),
) {
    let widths = border.widths;
    let base_colors = border.colors.map(|color| fade(color, opacity));
    let drawn = |side: usize| {
        widths[side] > 0.
            && border.colors[side][3] > 0.
            && !matches!(border.styles[side], BorderLine::None | BorderLine::Hidden)
    };
    let widths_drawn = [0, 1, 2, 3].map(|side| if drawn(side) { widths[side] } else { 0. });
    let Some(first) = (0..4).find(|side| drawn(*side)) else {
        return;
    };
    if (0..4).all(|side| {
        !drawn(side)
            || (base_colors[side] == base_colors[first]
                && border.styles[side] == BorderLine::Double
                && widths_drawn[side] >= 3.)
    }) {
        lower_double_border(bounds, radii, widths_drawn, base_colors[first], push);
        return;
    }
    // 3D beveled borders (inset / outset / groove / ridge): top+left vs bottom+right shade/tint.
    let colors = [0, 1, 2, 3].map(|side| {
        let top_or_left = side == 0 || side == 3;
        match border.styles[side] {
            BorderLine::Inset | BorderLine::Groove => {
                shade_border_color(base_colors[side], !top_or_left)
            }
            BorderLine::Outset | BorderLine::Ridge => {
                shade_border_color(base_colors[side], top_or_left)
            }
            _ => base_colors[side],
        }
    });
    if (0..4).all(|side| !drawn(side) || colors[side] == colors[first]) {
        let dashed = (0..4).any(|side| {
            drawn(side) && matches!(border.styles[side], BorderLine::Dashed | BorderLine::Dotted)
        });
        push(Shape::Border {
            bounds,
            radii,
            widths: widths_drawn,
            color: colors[first],
            dashed,
        });
        return;
    }
    // Several colors: the sides as strips, the top and the bottom taking the corners.
    let [top, right, bottom, left] = widths_drawn;
    let (x, y, w, h) = (bounds.x, bounds.y, bounds.width, bounds.height);
    let mut strip = |side: usize, rect: Rect| {
        push(filled(rect, [0.; 4], Paint::Solid(colors[side])));
    };
    if top > 0. {
        strip(0, Rect::new(x, y, w, top));
    }
    if right > 0. {
        strip(
            1,
            Rect::new(x + w - right, y + top, right, h - top - bottom),
        );
    }
    if bottom > 0. {
        strip(2, Rect::new(x, y + h - bottom, w, bottom));
    }
    if left > 0. {
        strip(3, Rect::new(x, y + top, left, h - top - bottom));
    }
}

/// The thumbs of a scroll container's scrollbars: thin, over the content, at the edges of its
/// viewport, where its scroll offset puts them.
fn lower_scrollbars(scroller: &ResolvedScroller, out: &mut Vec<Command>) {
    if !scroller.scrollbar {
        return;
    }
    let view = scroller.viewport;
    let color = fade(THUMB_COLOR, scroller.opacity);
    for vertical in [true, false] {
        let axis = usize::from(vertical);
        let (port, content) = if vertical {
            (view.height, scroller.content[1])
        } else {
            (view.width, scroller.content[0])
        };
        if scroller.most[axis] <= 0. || content <= 0. {
            continue;
        }
        let length = (port * port / content).clamp(SHORTEST.min(port), port);
        let at = scroller.offset[axis] / scroller.most[axis] * (port - length);
        let bounds = if vertical {
            Rect::new(
                view.x + view.width - THUMB - GAP,
                view.y + at,
                THUMB,
                length,
            )
        } else {
            Rect::new(
                view.x + at,
                view.y + view.height - THUMB - GAP,
                length,
                THUMB,
            )
        };
        out.push(Command {
            clip: scroller.clip,
            shape: filled(bounds, [THUMB / 2.; 4], Paint::Solid(color)),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use verve_layout::{Border, Composite, Cursor, DecorationKind, FontKey, Shadow};

    const RED: Rgba = [1., 0., 0., 1.];
    const BLUE: Rgba = [0., 0., 1., 1.];

    fn boxed(background: Vec<Fill>, border: Border, shadows: Vec<Shadow>) -> PaintItem {
        PaintItem::Box {
            node: 1,
            bounds: Rect::new(10., 20., 100., 50.),
            radii: [4.; 4],
            radii_y: None,
            background,
            border,
            shadows,
        }
    }

    fn list(items: Vec<PaintItem>) -> DisplayList {
        DisplayList {
            revision: 1,
            items: items.into(),
            rasters: Default::default(),
            vectors: Default::default(),
            root: None,
            ..DisplayList::default()
        }
    }

    fn shapes(items: Vec<PaintItem>) -> Vec<Shape> {
        shapes_scrolled(items, [])
    }

    /// The shapes of `items`, with the frames of the list scrolled to `scrolls`.
    fn shapes_scrolled<const N: usize>(
        items: Vec<PaintItem>,
        scrolls: [(NodeId, [f32; 2]); N],
    ) -> Vec<Shape> {
        let list = DisplayList {
            scrolls: scrolls.into_iter().collect(),
            ..list(items)
        };
        plan(&list, &|_| None)
            .commands
            .into_iter()
            .map(|cmd| cmd.shape)
            .collect()
    }

    fn words(node: NodeId, glyphs: &[f32]) -> PaintItem {
        PaintItem::Glyphs {
            node,
            origin: [10., 30.],
            font: FontKey(3),
            size: 10.,
            color: RED,
            glyphs: glyphs
                .iter()
                .enumerate()
                .map(|(byte, x)| PlacedGlyph {
                    id: 7,
                    x: *x,
                    byte: byte as u32,
                    is_emoji: false,
                    font: FontKey(3),
                })
                .collect(),
        }
    }

    #[test]
    fn a_run_of_text_is_a_box_for_the_cursor_that_no_event_is_resolved_to() {
        let hitbox = PaintItem::Hitbox {
            node: 1,
            bounds: Rect::new(0., 0., 200., 50.),
            cursor: Cursor::Pointer,
            app_region: None,
        };
        // The element is node 1 and its words are the text node 2, which is not a hitbox.
        let made = plan(&list(vec![hitbox, words(2, &[0., 6.])]), &|_| None);
        assert_eq!(made.hitboxes.len(), 1);
        assert_eq!(made.hitboxes[0].node, 1);
        let [text] = &made.texts[..] else {
            panic!("{:?}", made.texts)
        };
        assert_eq!((text.node, text.after), (2, 1));
        // From the start of the words to a little past the last glyph, and a line high.
        assert_eq!((text.bounds.x, text.bounds.width), (10., 12.));
        assert!(text.bounds.contains(15., 30.) && !text.bounds.contains(40., 30.));
    }

    #[test]
    fn a_hitbox_painted_after_a_run_covers_it_and_a_shadow_is_not_a_run() {
        let over = |node| PaintItem::Hitbox {
            node,
            bounds: Rect::new(0., 0., 200., 50.),
            cursor: Cursor::Auto,
            app_region: None,
        };
        // Node 1's words, then a box over them (node 3); the words twice is a text shadow.
        let made = plan(
            &list(vec![
                over(1),
                words(2, &[0., 6.]),
                words(2, &[0., 6.]),
                over(3),
            ]),
            &|_| None,
        );
        assert_eq!(made.texts.len(), 1, "the shadow is not a run of text");
        assert_eq!(made.hitboxes.len(), 2);
        assert!(made.text_at(15., 30., 0).is_some());
        assert!(made.text_at(15., 30., 1).is_none(), "covered by node 3");
        // Wrapped lines of one text node are two runs, not a shadow.
        let wrapped = plan(
            &list(vec![over(1), words(2, &[0., 6.]), words(2, &[0., 6., 12.])]),
            &|_| None,
        );
        assert_eq!(wrapped.texts.len(), 2);
    }

    #[test]
    fn a_box_is_its_shadows_then_its_backgrounds_then_its_border() {
        let shadow = |inset| Shadow {
            offset: [1., 2.],
            blur: 3.,
            spread: 0.,
            color: [0., 0., 0., 0.5],
            inset,
        };
        let mut border = Border::NONE;
        border.widths = [1.; 4];
        border.colors = [RED; 4];
        border.styles = [BorderLine::Solid; 4];
        let drawn = shapes(vec![boxed(
            vec![Fill::Color(BLUE)],
            border,
            vec![shadow(true), shadow(false)],
        )]);
        let kinds: Vec<&str> = drawn
            .iter()
            .map(|shape| match shape {
                Shape::Shadow { inset: false, .. } => "drop",
                Shape::Shadow { inset: true, .. } => "inset",
                Shape::Fill { .. } | Shape::EllipticalFill { .. } => "fill",
                Shape::Border { .. } | Shape::BorderImage { .. } => "border",
                Shape::Glyphs { .. } | Shape::Decoration { .. } => "text",
                Shape::Picture { .. } => "picture",
                Shape::Video { .. } => "video",
                Shape::Caret { .. } => "caret",
                Shape::MaskBegin(_) | Shape::MaskEnd => "mask",
                Shape::TransformBegin(_)
                | Shape::TransformEnd
                | Shape::BlendBegin(_)
                | Shape::BlendEnd
                | Shape::FilterBegin { .. }
                | Shape::FilterEnd
                | Shape::BackdropFilter { .. } => "effect",
            })
            .collect();
        assert_eq!(kinds, ["drop", "fill", "inset", "border"]);
    }

    fn masked_box(mask: verve_layout::MaskItem, node: NodeId) -> Vec<PaintItem> {
        vec![
            PaintItem::PushMask(Arc::new(mask)),
            boxed(vec![Fill::Color(BLUE)], Border::NONE, Vec::new()),
            PaintItem::PopMask,
            PaintItem::Hitbox {
                node,
                bounds: Rect::new(0., 0., 10., 10.),
                cursor: Cursor::Auto,
                app_region: None,
            },
        ]
    }

    #[test]
    fn a_mask_group_is_a_pair_of_marks_around_the_shapes_with_its_layers_in_the_window() {
        let mask = verve_layout::MaskItem {
            bounds: Rect::new(5., 6., 30., 20.),
            scrolls: Vec::new(),
            layers: vec![
                verve_layout::MaskLayer {
                    fills: vec![Fill::Color(RED)],
                    composite: Composite::Subtract,
                    luminance: true,
                },
                verve_layout::MaskLayer {
                    fills: Vec::new(),
                    composite: Composite::Add,
                    luminance: false,
                },
            ],
            clip_shape: None,
        };
        let drawn = shapes(masked_box(mask, 1));
        let [Shape::MaskBegin(plan), Shape::Fill { .. }, Shape::MaskEnd] = &drawn[..] else {
            panic!("{drawn:?}");
        };
        assert_eq!(plan.bounds, Rect::new(5., 6., 30., 20.));
        assert_eq!(plan.layers.len(), 2);
        assert_eq!(plan.layers[0].composite, Composite::Subtract);
        assert!(plan.layers[0].luminance);
        assert!(
            matches!(&plan.layers[0].commands[..], [Command { clip: None, shape: Shape::Fill { bounds, .. } }]
                if *bounds == Rect::new(5., 6., 30., 20.))
        );
        assert!(plan.layers[1].commands.is_empty());
        // The pointer still reaches the box: a mask does not change what is hit.
        let made = plan_of(masked_box(
            verve_layout::MaskItem {
                bounds: Rect::new(0., 0., 10., 10.),
                scrolls: Vec::new(),
                layers: Vec::new(),
                clip_shape: None,
            },
            7,
        ));
        assert_eq!(made.hitboxes.len(), 1);
        assert_eq!(made.hitboxes[0].node, 7);
    }

    fn plan_of(items: Vec<PaintItem>) -> Plan {
        plan(&list(items), &|_| None)
    }

    #[test]
    fn a_frame_moves_what_is_in_it_and_opacity_fades_it() {
        let items = vec![
            PaintItem::PushScroll { node: 9 },
            PaintItem::PushOpacity(0.5),
            boxed(vec![Fill::Color(RED)], Border::NONE, Vec::new()),
            PaintItem::PopOpacity,
            PaintItem::PopScroll,
            PaintItem::Scroller {
                node: 9,
                viewport: Rect::new(0., 0., 200., 100.),
                content: [200., 400.],
                scrollbar: true,
            },
        ];
        let drawn = shapes_scrolled(items, [(9, [0., 15.])]);
        assert_eq!(
            drawn[0],
            Shape::Fill {
                bounds: Rect::new(10., 5., 100., 50.),
                radii: [4.; 4],
                paint: Paint::Solid([1., 0., 0., 0.5]),
            }
        );
        // The thumb: a quarter of the track, a fifteenth of the way down the 300 it can scroll.
        let Shape::Fill { bounds, .. } = &drawn[1] else {
            panic!("a scrollbar, got {drawn:?}");
        };
        assert_eq!((bounds.height, bounds.y), (25., 15. / 300. * 75.));
        assert_eq!(drawn.len(), 2, "no horizontal bar: the content fits across");
    }

    #[test]
    fn text_in_a_frame_moves_with_it_and_fades_with_its_group() {
        let glyph = |x| PlacedGlyph {
            id: 7,
            x,
            byte: 0,
            is_emoji: false,
            font: FontKey(3),
        };
        let items = vec![
            PaintItem::PushScroll { node: 9 },
            PaintItem::PushOpacity(0.5),
            PaintItem::Glyphs {
                node: 1,
                origin: [10., 30.],
                font: FontKey(3),
                size: 10.,
                color: RED,
                glyphs: vec![glyph(0.), glyph(6.)].into(),
            },
            PaintItem::Decoration {
                kind: DecorationKind::Underline,
                bounds: Rect::new(10., 32., 12., 1.),
                color: BLUE,
                style: DecorationStyle::Wavy,
            },
            PaintItem::PopOpacity,
            PaintItem::PopScroll,
            PaintItem::Scroller {
                node: 9,
                viewport: Rect::new(0., 0., 200., 100.),
                content: [200., 400.],
                scrollbar: false,
            },
        ];
        let drawn = shapes_scrolled(items, [(9, [0., 15.])]);
        let Shape::Glyphs {
            origin,
            color,
            glyphs,
            bounds,
            ..
        } = &drawn[0]
        else {
            panic!("glyphs first, got {drawn:?}");
        };
        assert_eq!((*origin, *color), ([10., 15.], [1., 0., 0., 0.5]));
        assert_eq!(glyphs.len(), 2);
        assert!(bounds.contains(10., 15.) && bounds.contains(21., 15.));
        assert_eq!(
            drawn[1],
            Shape::Decoration {
                bounds: Rect::new(10., 17., 12., 1.),
                color: [0., 0., 1., 0.5],
                style: DecorationStyle::Wavy,
                through: false,
            }
        );
    }

    #[test]
    fn more_than_two_stops_along_an_axis_are_strips_of_two() {
        let fill = Fill::Linear {
            angle: 90.,
            stops: vec![(RED, 0.), (BLUE, 0.5), (RED, 1.)],
        };
        let drawn = shapes(vec![boxed(vec![fill], Border::NONE, Vec::new())]);
        let bounds: Vec<Rect> = drawn
            .iter()
            .map(|shape| match shape {
                Shape::Fill { bounds, .. } => *bounds,
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(
            bounds,
            [Rect::new(10., 20., 50., 50.), Rect::new(60., 20., 50., 50.)]
        );
    }

    #[test]
    fn a_border_of_four_colors_is_four_strips() {
        let mut border = Border::NONE;
        border.widths = [2.; 4];
        border.colors = [RED, BLUE, RED, BLUE];
        border.styles = [BorderLine::Solid; 4];
        let drawn = shapes(vec![boxed(Vec::new(), border, Vec::new())]);
        assert_eq!(drawn.len(), 4);
        assert!(
            drawn
                .iter()
                .all(|shape| matches!(shape, Shape::Fill { .. }))
        );
    }
}

#[cfg(test)]
mod tile_tests {
    use super::*;

    #[test]
    fn a_tile_is_round_only_at_the_corners_of_the_area_it_touches() {
        let area = Rect::new(0., 0., 100., 100.);
        let radii = [10., 20., 30., 40.];
        let tile = |x, y| touched_corners(radii, Rect::new(x, y, 20., 20.), area);
        assert_eq!(tile(0., 0.), [10., 0., 0., 0.]);
        assert_eq!(tile(80., 0.), [0., 20., 0., 0.]);
        assert_eq!(tile(80., 80.), [0., 0., 30., 0.]);
        assert_eq!(tile(0., 80.), [0., 0., 0., 40.]);
        assert_eq!(tile(40., 40.), [0.; 4]);
        assert_eq!(touched_corners(radii, area, area), radii);
    }
}
