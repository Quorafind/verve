//! Box layout for Verve's pages, on the renderer's own thread.
//!
//! A [`LayoutEngine`] takes the document's `Snapshot`, builds the boxes taffy lays out (block flow
//! with floats, flexbox, grid; absolute, fixed and sticky positioning; `display: contents`), and
//! answers what a script and a drawer ask: where every element is, how far a box scrolls, what is
//! under a point, and the [`DisplayList`] to paint. Nothing here knows GPUI; text is measured
//! through [`TextMeasurer`].

mod atoms;
mod background;
mod cache;
mod calc_expr;
mod chunks;
mod controls;
mod display_list;
mod edit;
mod effects;
mod engine;
mod engine_helpers;
mod engine_paint;
mod engine_query;
mod fieldset;
mod find;
mod flow;
pub mod fonts;
mod geometry;
mod gradient;
mod grid;
mod hit_test;
mod images;
mod impact;
mod incremental;
mod incremental_images;
mod incremental_svg;
mod inline;
mod layout;
mod layout_tree;
mod marker;
mod mask;
mod measure;
mod paint;
mod paint_items;
mod paint_style;
mod place;
mod props;
mod props_anchor;
mod replaced;
mod shadow;
mod shapes;
mod shaping;
mod sizing;
mod smooth;
mod subgrid;
mod subtree;
mod svg;
mod table;
pub mod trace;
mod transform;
mod tree;
mod value;

pub use controls::{
    BULLET, ControlKind, ControlLook, DateKind, MediaBarState, PLACEHOLDER, SelectOption,
};
pub use display_list::{
    AppRegionKind, Border, BorderImageItem, BorderLine, BoxItem, BoxItemExtras, Chunk, ChunkId,
    ControlItem, Cursor, DecorationKind, DisplayList, Fill, FilterItem, GlyphOrientation, ImageKey,
    ObjectFit, PaintItem, PaintItems, Placed, PlacedMask, RasterSpec, ResolvedHitbox,
    ResolvedScroller, Rgba, ScrollbarStyle, ScrollbarWidth, Shadow, TransformItem, VectorSpec,
    glyph_hit_rect,
};
pub use edit::Edits;
pub use effects::{BlendMode, BorderImageRepeat, ClipPathShape, FilterOp};
pub use engine::LayoutEngine;
pub use find::{MAX_MATCHES, TextMatch};
pub use fonts::{FontRegistry, Platform};
pub use gradient::{
    ColorStop, EllipseSize, Extent, Gradient, GradientPosition, LinearDirection, RadialShape,
    gradient_line, is_gradient,
};
#[cfg(feature = "renderer-process")]
pub use images::BgraSurface;
pub use images::{ImageFrames, ImageTable, VectorImage, canvas_key, canvas_slot, key_for_url};
pub use impact::Impact;
pub use incremental::UpdateStats;
pub use inline::{
    DecorationStyle, Fragment, InlineLayout, LineBox, SpanBox, SpanPaint, Stop, TextDecoration,
    TextFragment, TextPaint, TextShadow,
};
pub use marker::{Bullet, Symbol};
pub use mask::{Composite, MaskItem, MaskLayer};
pub use measure::{
    FaceDescriptors, FontKey, FontMetrics, FontRequest, GlyphBuf, GlyphHalt, Glyphs,
    HeadlessMeasurer, PlacedGlyph, ShapedRun, Slant, TextMeasurer,
};
pub use paint_style::canvas_color;
pub use smooth::{Glides, Smooth};
#[cfg(feature = "svg-images")]
pub use svg::apply_svg_filter_png;
#[cfg(feature = "svg")]
pub use svg::{rasterize as rasterize_svg, rasterize_svg_alpha};
pub use transform::Affine2D;
