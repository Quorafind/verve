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
    Fill, FilterOp, GlyphOrientation, Glyphs, ImageKey, PaintItem, Placed, PlacedMask,
    ResolvedHitbox, ResolvedScroller, Rgba, ScrollbarWidth, trace,
};

mod scopes;

use scopes::EffectScopes;

/// The width of the thin scrollbar a scroll container shows, and the gap to its edge.
const THUMB: f32 = 6.;
const THIN_THUMB: f32 = 4.;
const GAP: f32 = 2.;
const THIN_GAP: f32 = 1.5;
/// The shortest a scrollbar's thumb gets.
const SHORTEST: f32 = 24.;
const THUMB_COLOR: Rgba = [0.3, 0.3, 0.3, 0.55];
const DARK_THUMB_COLOR: Rgba = [0.72, 0.72, 0.72, 0.55];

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
    /// applied by the painter. `cutout` is `true` for outer shadows under translucent/transparent
    /// boxes so the shadow is punched out inside the box interior.
    Shadow {
        bounds: Rect,
        radii: [f32; 4],
        offset: [f32; 2],
        blur: f32,
        spread: f32,
        color: Rgba,
        inset: bool,
        cutout: bool,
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
        glyphs: Glyphs,
        bounds: Rect,
        orientation: GlyphOrientation,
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
    /// A complex border requiring per-side colors, mitered/rounded corners (including CSS
    /// triangles), dotted strokes, or 3D double-ring (`groove`/`ridge`) rendering.
    StyledBorder {
        bounds: Rect,
        radii: [f32; 4],
        widths: [f32; 4],
        colors: [Rgba; 4],
        styles: [BorderLine; 4],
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
        repeat: [verve_layout::BorderImageRepeat; 2],
    },
    /// Opens / closes a `background-clip: text` group: `fills` are clipped to the glyphs inside.
    TextClipBegin(Arc<TextClipPlan>),
    TextClipEnd,
    /// Opens / closes a rounded clip group (`overflow: hidden` with `border-radius` or
    /// `clip-path: inset(... round ...)`).
    RoundedClipBegin {
        bounds: Rect,
        radii: [f32; 4],
    },
    RoundedClipEnd,
    /// Opens / closes an isolated group-opacity compositing scope (`opacity < 1` with overlaps).
    OpacityBegin(f32),
    OpacityEnd,
}

/// Fills lowered for a `background-clip: text` group, in window coordinates.
#[derive(Clone, Debug, PartialEq)]
pub struct TextClipPlan {
    pub bounds: Rect,
    pub fills: Vec<Command>,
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
            | Shape::StyledBorder { bounds, .. }
            | Shape::BackdropFilter { bounds, .. }
            | Shape::BorderImage { bounds, .. } => Some(*bounds),
            Shape::TextClipBegin(plan) => Some(plan.bounds),
            Shape::RoundedClipBegin { bounds, .. } => Some(*bounds),
            Shape::Glyphs { .. }
            | Shape::MaskBegin(_)
            | Shape::MaskEnd
            | Shape::TransformBegin(_)
            | Shape::TransformEnd
            | Shape::BlendBegin(_)
            | Shape::BlendEnd
            | Shape::FilterBegin { .. }
            | Shape::FilterEnd
            | Shape::TextClipEnd
            | Shape::RoundedClipEnd
            | Shape::OpacityBegin(_)
            | Shape::OpacityEnd => None,
        }
    }

    /// Bounding rectangle for offscreen effect baking and backdrop intersection (includes text).
    pub(crate) fn effect_bounds(&self) -> Option<Rect> {
        match self {
            Shape::Glyphs { bounds, .. }
            | Shape::FilterBegin { bounds, .. }
            | Shape::RoundedClipBegin { bounds, .. } => Some(*bounds),
            Shape::MaskBegin(mask) => Some(mask.bounds),
            Shape::TextClipBegin(plan) => Some(plan.bounds),
            other => other.place(),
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

/// Identifies `PushOpacity` groups that contain at least one surface item (`Box`/`Image`/etc.)
/// overlapping another visual item, so only genuinely overlapping groups pay for offscreen
/// isolated group-opacity compositing.
fn isolated_opacity_groups(items: &[Placed<'_>]) -> verve_dom::fxhash::FxHashSet<usize> {
    let mut isolated = verve_dom::fxhash::FxHashSet::default();
    if !items.iter().any(|p| p.opacity_group.is_some()) {
        return isolated;
    }
    let mut by_group: verve_dom::fxhash::FxHashMap<usize, (bool, Vec<Rect>)> =
        verve_dom::fxhash::FxHashMap::default();
    for placed in items {
        let Some((gid, _)) = placed.opacity_group else {
            continue;
        };
        if isolated.contains(&gid) {
            continue;
        }
        if matches!(
            placed.item,
            PaintItem::Hitbox { .. } | PaintItem::Scroller { .. }
        ) {
            continue;
        }
        let is_surface = matches!(
            placed.item,
            PaintItem::Box(_)
                | PaintItem::Image { .. }
                | PaintItem::Video { .. }
                | PaintItem::BorderImage(_)
                | PaintItem::Control(_)
        );
        let Some(rect) = placed.item.extent().map(|r| placed.in_window(r)) else {
            continue;
        };
        let entry = by_group.entry(gid).or_insert_with(|| (false, Vec::new()));
        entry.0 |= is_surface;
        if entry.0
            && (entry.1.len() >= 32
                || entry
                    .1
                    .iter()
                    .any(|prev| prev.intersection(&rect).is_some()))
        {
            isolated.insert(gid);
        } else {
            entry.1.push(rect);
        }
    }
    isolated
}

fn text_clip_plan(bounds: Rect, fills: &[Fill], opacity: f32) -> TextClipPlan {
    let mut commands = Vec::new();
    let mut push = |shape| commands.push(Command { clip: None, shape });
    for fill in fills {
        lower_fill(fill, bounds, [0.; 4], opacity, &mut push);
    }
    TextClipPlan {
        bounds,
        fills: commands,
    }
}

fn lower(
    items: Vec<Placed<'_>>,
    masks: &[PlacedMask<'_>],
    offset_of: &dyn Fn(NodeId) -> Option<[f32; 2]>,
) -> Plan {
    let _span = trace::span("shell", "plan");
    let mut out = Plan::default();
    out.commands.reserve(items.len());
    let isolated = isolated_opacity_groups(&items);
    let mut scopes = EffectScopes::new();
    let mut made: Vec<Option<Arc<MaskPlan>>> = vec![None; masks.len()];
    let mut item_cmds: Vec<Command> = Vec::new();
    for (at, raw_placed) in items.iter().enumerate() {
        let want_opacity = raw_placed
            .opacity_group
            .filter(|(gid, _)| isolated.contains(gid));
        let mut effective = *raw_placed;
        if let Some((_, group_alpha)) = want_opacity {
            effective.opacity = (effective.opacity / group_alpha).clamp(0., 1.);
        }
        let placed = &effective;
        let group_for_cmd = (!matches!(placed.item, PaintItem::Scroller { .. }))
            .then_some(want_opacity)
            .flatten();
        let fast_plain = scopes.is_plain() && EffectScopes::placed_is_plain(placed, group_for_cmd);
        let dst = if fast_plain {
            &mut out.commands
        } else {
            item_cmds.clear();
            &mut item_cmds
        };
        match placed.item {
            PaintItem::Box(_) => lower_box(placed, dst),
            PaintItem::Scroller { .. } => {
                if let Some(scroller) = raw_placed.scroller(offset_of) {
                    lower_scrollbars(&scroller, dst);
                }
            }
            PaintItem::Glyphs { .. } => {
                lower_glyphs(placed, dst);
                if !is_shadow(&items, at) {
                    out.texts.extend(text_box(placed, out.hitboxes.len()));
                }
            }
            PaintItem::Image { .. } => lower_image(placed, dst),
            PaintItem::Video { .. } => lower_video(placed, dst),
            PaintItem::Decoration { .. } => lower_decoration(placed, dst),
            PaintItem::BackdropFilter {
                bounds,
                radii,
                filters,
            } => {
                let bounds = placed.in_window(*bounds);
                if bounds.width > 0. && bounds.height > 0. && !filters.is_empty() {
                    dst.push(Command {
                        clip: placed.clip,
                        shape: Shape::BackdropFilter {
                            bounds,
                            radii: *radii,
                            filters: filters.clone(),
                        },
                    });
                }
            }
            PaintItem::BorderImage(_) => lower_border_image(placed, dst),
            PaintItem::Hitbox { .. } => out.hitboxes.extend(placed.hitbox()),
            PaintItem::Control(_) => crate::controls::lower(placed, dst),
            _ => {}
        }
        if !fast_plain && !item_cmds.is_empty() {
            scopes.sync(placed, group_for_cmd, masks, &mut made, &mut out.commands);
            out.commands.append(&mut item_cmds);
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
    let PaintItem::Box(item) = placed.item else {
        return;
    };
    let bounds = placed.in_window(item.bounds);
    if bounds.width <= 0. || bounds.height <= 0. {
        return;
    }
    let radii = item.radii;
    let opacity = placed.opacity;
    let elliptical = item.radii_y().filter(|ry| *ry != radii);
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
    let extra_fills = item.extra_fills();
    let shadows = item.shadows();
    let opaque_box = opacity >= 0.999
        && (item.background_color[3] >= 0.999
            || extra_fills.iter().any(|fill| match fill {
                Fill::Color(c) => c[3] >= 0.999,
                Fill::Linear { stops, .. } => {
                    !stops.is_empty() && stops.iter().all(|(c, _)| c[3] >= 0.999)
                }
                _ => false,
            }));
    // The first shadow is on top, so the last is drawn first.
    for shadow in shadows.iter().rev().filter(|shadow| !shadow.inset) {
        push(shadow_of(shadow, bounds, radii, opacity, !opaque_box));
    }
    lower_box_backgrounds(item, bounds, radii, opacity, &mut push);
    for shadow in shadows.iter().rev().filter(|shadow| shadow.inset) {
        push(shadow_of(shadow, bounds, radii, opacity, false));
    }
    let border = item.border();
    if border.is_visible() {
        lower_border(border, bounds, radii, opacity, &mut push);
    }
}

fn lower_box_backgrounds(
    item: &verve_layout::BoxItem,
    bounds: Rect,
    radii: [f32; 4],
    opacity: f32,
    push: &mut impl FnMut(Shape),
) {
    let extra_fills = item.extra_fills();
    let background_blend = item.background_blend();
    let has_bg_blend = background_blend.iter().any(|m| *m != BlendMode::Normal);
    if has_bg_blend {
        push(Shape::OpacityBegin(opacity));
        for (idx, fill) in extra_fills.iter().enumerate() {
            let mode = background_blend
                .get(idx)
                .copied()
                .unwrap_or(BlendMode::Normal);
            if mode != BlendMode::Normal {
                push(Shape::BlendBegin(mode));
            }
            lower_fill(fill, bounds, radii, 1., push);
            if mode != BlendMode::Normal {
                push(Shape::BlendEnd);
            }
        }
        push(Shape::OpacityEnd);
        return;
    }
    if item.background_color[3] > 0. {
        lower_fill(
            &Fill::Color(item.background_color),
            bounds,
            radii,
            opacity,
            push,
        );
    }
    for fill in extra_fills {
        lower_fill(fill, bounds, radii, opacity, push);
    }
}

fn lower_border_image(placed: &Placed, out: &mut Vec<Command>) {
    let PaintItem::BorderImage(item) = placed.item else {
        return;
    };
    let verve_layout::BorderImageItem {
        bounds,
        widths,
        fill,
        slice,
        fill_center,
        repeat,
        ..
    } = &**item;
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
            repeat: *repeat,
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
        fixed,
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
    let (ox, oy) = if *fixed {
        (0., 0.)
    } else {
        (bounds.x, bounds.y)
    };
    for j in 0..count[1] {
        for i in 0..count[0] {
            let at = Rect::new(
                ox + tile.x + i as f32 * step[0],
                oy + tile.y + j as f32 * step[1],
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
        orientation,
        ..
    } = placed.item
    else {
        return;
    };
    let at = placed.in_window(Rect::new(origin[0], origin[1], 0., 0.));
    let reach = glyphs.last().map_or(0., |glyph| glyph.x) + size * 1.5;
    let bounds = match orientation {
        GlyphOrientation::Horizontal => {
            Rect::new(at.x - size * 0.5, at.y - size * 1.2, reach, size * 1.8)
        }
        GlyphOrientation::VerticalUpright | GlyphOrientation::VerticalSideways => {
            Rect::new(at.x - size * 1.2, at.y - size * 0.5, size * 2.4, reach)
        }
        GlyphOrientation::SidewaysLr => Rect::new(
            at.x - size * 1.2,
            at.y - reach,
            size * 2.4,
            reach + size * 0.5,
        ),
    };
    out.push(Command {
        clip: placed.clip,
        shape: Shape::Glyphs {
            origin: [at.x, at.y],
            size: *size,
            color: fade(*color, placed.opacity),
            glyphs: glyphs.clone(),
            bounds,
            orientation: *orientation,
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
        orientation,
        ..
    } = placed.item
    else {
        return None;
    };
    let end = glyphs.last()?;
    let at = placed.in_window(Rect::new(origin[0], origin[1], 0., 0.));
    let seen = match orientation {
        GlyphOrientation::Horizontal => {
            Rect::new(at.x, at.y - size * 0.95, end.x + size * 0.6, size * 1.25)
        }
        GlyphOrientation::VerticalUpright | GlyphOrientation::VerticalSideways => {
            Rect::new(at.x - size * 0.6, at.y, size * 1.2, end.x + size * 0.6)
        }
        GlyphOrientation::SidewaysLr => Rect::new(
            at.x - size * 0.6,
            at.y - (end.x + size * 0.6),
            size * 1.2,
            end.x + size * 0.6,
        ),
    };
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

fn shadow_of(
    shadow: &verve_layout::Shadow,
    bounds: Rect,
    radii: [f32; 4],
    opacity: f32,
    cutout: bool,
) -> Shape {
    Shape::Shadow {
        bounds,
        radii,
        offset: shadow.offset,
        blur: shadow.blur,
        spread: shadow.spread,
        color: fade(shadow.color, opacity),
        inset: shadow.inset,
        cutout,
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
    let has_transparent_side = (0..4).any(|side| {
        widths[side] > 0.
            && border.colors[side][3] <= 0.
            && !matches!(border.styles[side], BorderLine::None | BorderLine::Hidden)
    });
    let simple_style = (0..4).all(|side| {
        !drawn(side)
            || (base_colors[side] == base_colors[first]
                && matches!(border.styles[side], BorderLine::Solid | BorderLine::Dashed)
                && border.styles[side] == border.styles[first])
    });
    if simple_style && !has_transparent_side {
        push(Shape::Border {
            bounds,
            radii,
            widths: widths_drawn,
            color: base_colors[first],
            dashed: border.styles[first] == BorderLine::Dashed,
        });
        return;
    }
    // Complex borders: dotted, multi-color, rounded multi-color, mitered CSS triangles, or 3D
    // (`inset` / `outset` / `groove` / `ridge`) — preserve all 4 widths (including transparent
    // sides so triangles keep accurate miter geometry).
    let miter_widths = [0, 1, 2, 3].map(|side| {
        if widths[side] > 0.
            && !matches!(border.styles[side], BorderLine::None | BorderLine::Hidden)
        {
            widths[side]
        } else {
            0.
        }
    });
    push(Shape::StyledBorder {
        bounds,
        radii,
        widths: miter_widths,
        colors: base_colors,
        styles: border.styles,
    });
}

/// The tracks and thumbs of a scroll container's scrollbars: styled by `scrollbar-width`,
/// `scrollbar-color`, `color-scheme`, and `::-webkit-scrollbar*` pseudo-elements, placed at the
/// edges of its viewport where its scroll offset puts them.
fn lower_scrollbars(scroller: &ResolvedScroller, out: &mut Vec<Command>) {
    let style = scroller.scrollbar_style;
    if !scroller.scrollbar || style.width == ScrollbarWidth::None {
        return;
    }
    let view = scroller.viewport;
    let base_thumb = style.thumb.unwrap_or(if style.dark {
        DARK_THUMB_COLOR
    } else {
        THUMB_COLOR
    });
    let thumb_color = fade(base_thumb, scroller.opacity);
    let track_color = style
        .track
        .filter(|c| c[3] > 0.)
        .map(|c| fade(c, scroller.opacity));
    for vertical in [true, false] {
        let axis = usize::from(vertical);
        if style.hidden_tracks[axis] {
            continue;
        }
        let (port, cross, content) = if vertical {
            (view.height, view.width, scroller.content[1])
        } else {
            (view.width, view.height, scroller.content[0])
        };
        let (least, most) = (scroller.least[axis], scroller.most[axis]);
        if most <= least || content <= 0. || port <= 0. || cross <= 0. {
            continue;
        }
        let custom_thick = if vertical {
            style.custom_width.or(style.custom_height)
        } else {
            style.custom_height.or(style.custom_width)
        };
        let [top, right, bottom, left] = style.gutters;
        let (near_gutter, far_gutter, cross_start) = if vertical {
            (left, right, view.x)
        } else {
            (top, bottom, view.y)
        };
        let classic = near_gutter > 0. || far_gutter > 0.;
        let raw_thick = if classic {
            near_gutter.max(far_gutter)
        } else {
            custom_thick.unwrap_or(match style.width {
                ScrollbarWidth::Thin => THIN_THUMB,
                ScrollbarWidth::Auto | ScrollbarWidth::None => THUMB,
            })
        };
        if raw_thick <= 0. {
            continue;
        }
        let bar_thick = if classic {
            raw_thick
        } else {
            raw_thick.min((cross * 0.5).max(1.))
        };
        let gap = if classic || style.track.is_some() || custom_thick.is_some() {
            0.
        } else if style.width == ScrollbarWidth::Thin {
            THIN_GAP
        } else {
            GAP
        };
        let cross_position =
            if near_gutter > 0. && (far_gutter <= 0. || style.tracks_on_start[axis]) {
                cross_start - bar_thick
            } else if far_gutter > 0. {
                cross_start + cross
            } else {
                cross_start + cross - bar_thick - gap
            };
        if let Some(track) = track_color {
            let track_bounds = if vertical {
                Rect::new(cross_position, view.y, bar_thick, port)
            } else {
                Rect::new(view.x, cross_position, port, bar_thick)
            };
            out.push(Command {
                clip: scroller.clip,
                shape: filled(track_bounds, [0.; 4], Paint::Solid(track)),
            });
        }
        if thumb_color[3] <= 0. {
            continue;
        }
        let length = (port * port / content).clamp(SHORTEST.min(port), port);
        let at = (scroller.offset[axis] - least) / (most - least) * (port - length);
        let inset = if style.track.is_some() && bar_thick >= 8. {
            1.
        } else {
            0.
        };
        let thumb_thick = (bar_thick - 2. * inset).max(1.);
        let bounds = if vertical {
            Rect::new(cross_position + inset, view.y + at, thumb_thick, length)
        } else {
            Rect::new(view.x + at, cross_position + inset, length, thumb_thick)
        };
        let radius = style
            .thumb_radius
            .map_or(thumb_thick / 2., |r| r.clamp(0., thumb_thick / 2.));
        out.push(Command {
            clip: scroller.clip,
            shape: filled(bounds, [radius; 4], Paint::Solid(thumb_color)),
        });
    }
}

#[cfg(test)]
mod tests;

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
