//! Paint-style data types shared by [`super::DisplayList`] and [`super::PaintItem`].

use verve_dom::Rect;

use crate::gradient::Gradient;

use super::Rgba;

/// What a background layer is painted with.
#[derive(Clone, Debug, PartialEq)]
pub enum Fill {
    Color(Rgba),
    /// A linear gradient with two or more stops: the angle in degrees (CSS: `0` points up, `90`
    /// right), each stop a colour and its place along the line in `0..=1`.
    Linear {
        angle: f32,
        stops: Vec<(Rgba, f32)>,
    },
    /// A gradient too complex for the shell to paint as it is: the renderer rasterises it
    /// ([`super::DisplayList::rasters`]) and the picture is stretched over the box.
    Raster(ImageKey),
    /// A `background-image: url()` layer: the tiles of the picture, cut to `area`. Rectangles are
    /// relative to the top left of the box's border box unless `fixed` is true (viewport-relative).
    /// The tile at `(i, j)` is `tile` moved by `(i * step[0], j * step[1])`, for `i` below
    /// `count[0]` and `j` below `count[1]`.
    Picture {
        image: ImageKey,
        area: Rect,
        tile: Rect,
        step: [f32; 2],
        count: [u32; 2],
        frame: u32,
        /// Whether `background-attachment: fixed` anchors tiles to the viewport origin.
        fixed: bool,
    },
}

/// A picture the renderer owns, by number. The top two bits tell the kind: `1x` for a rasterised
/// gradient (the top bit set, the next one arbitrary), `01` for a canvas surface (P35: bits
/// 61–32 are the canvas's slot, bits 31–0 its generation, see `canvas_key`) and `00` for a
/// picture the page loads or an inline SVG (P35), whose other 62 bits are a hash of its address
/// or of its text, so two of them share a picture with a chance of 2^-62.
#[derive(Copy, Clone, Debug, Hash, Eq, PartialEq)]
pub struct ImageKey(pub u64);

/// The text of an SVG picture, for the shell to rasterise at the size it draws it.
#[derive(Clone, Debug, PartialEq)]
pub struct VectorSpec {
    pub key: ImageKey,
    pub source: std::sync::Arc<[u8]>,
}

/// A gradient the renderer rasterises for a [`Fill::Raster`].
#[derive(Clone, Debug, PartialEq)]
pub struct RasterSpec {
    pub key: ImageKey,
    pub gradient: Gradient,
    /// The box it fills, in CSS pixels.
    pub size: [f32; 2],
}

/// The four sides of a border, top first and then clockwise.
#[derive(Clone, Debug, PartialEq)]
pub struct Border {
    pub widths: [f32; 4],
    pub colors: [Rgba; 4],
    pub styles: [BorderLine; 4],
}

impl Border {
    /// A border that is not there.
    pub const NONE: Border = Border {
        widths: [0.; 4],
        colors: [[0.; 4]; 4],
        styles: [BorderLine::None; 4],
    };

    /// Whether any side draws anything.
    pub fn is_visible(&self) -> bool {
        (0..4).any(|side| {
            self.widths[side] > 0.
                && self.colors[side][3] > 0.
                && !matches!(self.styles[side], BorderLine::None | BorderLine::Hidden)
        })
    }
}

/// How a side of a border is drawn: CSS's `border-style`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum BorderLine {
    None,
    Hidden,
    Solid,
    Dashed,
    Dotted,
    Double,
    Groove,
    Ridge,
    Inset,
    Outset,
}

/// One `box-shadow`.
#[derive(Clone, Debug, PartialEq)]
pub struct Shadow {
    pub offset: [f32; 2],
    pub blur: f32,
    pub spread: f32,
    pub color: Rgba,
    pub inset: bool,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum DecorationKind {
    Underline,
    Overline,
    LineThrough,
}

/// How a picture fills its box: CSS's `object-fit`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ObjectFit {
    Fill,
    Contain,
    Cover,
    None,
    ScaleDown,
}

/// A CSS `cursor`, inherited as the style is. A keyword this does not list is `Auto`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Cursor {
    Auto,
    Default,
    None,
    ContextMenu,
    Help,
    Pointer,
    Progress,
    Wait,
    Cell,
    Crosshair,
    Text,
    VerticalText,
    Alias,
    Copy,
    Move,
    NoDrop,
    NotAllowed,
    Grab,
    Grabbing,
    AllScroll,
    ColResize,
    RowResize,
    NResize,
    EResize,
    SResize,
    WResize,
    NeResize,
    NwResize,
    SeResize,
    SwResize,
    EwResize,
    NsResize,
    NeswResize,
    NwseResize,
    ZoomIn,
    ZoomOut,
}

impl Cursor {
    /// The cursor a `cursor` value names: the last of its list, the keyword after any `url()`s.
    pub fn parse(list: &str) -> Cursor {
        let keyword = list.rsplit(',').next().unwrap_or(list).trim();
        match keyword {
            "default" => Cursor::Default,
            "none" => Cursor::None,
            "context-menu" => Cursor::ContextMenu,
            "help" => Cursor::Help,
            "pointer" => Cursor::Pointer,
            "progress" => Cursor::Progress,
            "wait" => Cursor::Wait,
            "cell" => Cursor::Cell,
            "crosshair" => Cursor::Crosshair,
            "text" => Cursor::Text,
            "vertical-text" => Cursor::VerticalText,
            "alias" => Cursor::Alias,
            "copy" => Cursor::Copy,
            "move" => Cursor::Move,
            "no-drop" => Cursor::NoDrop,
            "not-allowed" => Cursor::NotAllowed,
            "grab" => Cursor::Grab,
            "grabbing" => Cursor::Grabbing,
            "all-scroll" => Cursor::AllScroll,
            "col-resize" => Cursor::ColResize,
            "row-resize" => Cursor::RowResize,
            "n-resize" => Cursor::NResize,
            "e-resize" => Cursor::EResize,
            "s-resize" => Cursor::SResize,
            "w-resize" => Cursor::WResize,
            "ne-resize" => Cursor::NeResize,
            "nw-resize" => Cursor::NwResize,
            "se-resize" => Cursor::SeResize,
            "sw-resize" => Cursor::SwResize,
            "ew-resize" => Cursor::EwResize,
            "ns-resize" => Cursor::NsResize,
            "nesw-resize" => Cursor::NeswResize,
            "nwse-resize" => Cursor::NwseResize,
            "zoom-in" => Cursor::ZoomIn,
            "zoom-out" => Cursor::ZoomOut,
            _ => Cursor::Auto,
        }
    }
}

/// `-webkit-app-region`: the parts of a frameless window a person drags it by. P34's
/// `AppRegionKind` is a rectangle and a flag: it is `rect` = the resolved hitbox's bounds and
/// `drag` = `kind == AppRegionKind::Drag`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum AppRegionKind {
    Drag,
    NoDrag,
}

/// How a [`super::PaintItem::Glyphs`] run is oriented on the page (compact 1-byte enum so
/// `PaintItem` stays within its 72-byte size budget).
#[derive(Copy, Clone, Debug, Default, Eq, Hash, PartialEq)]
#[repr(u8)]
pub enum GlyphOrientation {
    /// Horizontal left-to-right baseline (`horizontal-tb`).
    #[default]
    Horizontal = 0,
    /// Vertical top-to-bottom upright glyphs (`vertical-rl` / `vertical-lr` with `mixed` or `upright`).
    VerticalUpright = 1,
    /// Vertical top-to-bottom rotated 90° clockwise (`sideways-rl`, or `vertical-*` with `text-orientation: sideways`).
    VerticalSideways = 2,
    /// Vertical bottom-to-top rotated 90° counter-clockwise (`sideways-lr`).
    SidewaysLr = 3,
}

impl GlyphOrientation {
    /// Whether this glyph run progresses vertically rather than horizontally.
    #[inline]
    pub const fn is_vertical(self) -> bool {
        !matches!(self, Self::Horizontal)
    }
}

/// CSS `scrollbar-width` keyword.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub enum ScrollbarWidth {
    #[default]
    Auto,
    Thin,
    None,
}

/// Resolved visual styling for a scroll container's scrollbars, combining CSS `scrollbar-width`,
/// `scrollbar-color`, `color-scheme`, and `::-webkit-scrollbar*` pseudo-element rules.
#[derive(Copy, Clone, Debug, Default, PartialEq)]
pub struct ScrollbarStyle {
    pub width: ScrollbarWidth,
    /// Explicit vertical bar thickness in CSS px from `::-webkit-scrollbar { width }`.
    pub custom_width: Option<f32>,
    /// Explicit horizontal bar thickness in CSS px from `::-webkit-scrollbar { height }`.
    pub custom_height: Option<f32>,
    /// Thumb color (`scrollbar-color` first color or `::-webkit-scrollbar-thumb`).
    pub thumb: Option<Rgba>,
    /// Track color (`scrollbar-color` second color or `::-webkit-scrollbar-track`).
    pub track: Option<Rgba>,
    /// Optional thumb corner radius in CSS px (`::-webkit-scrollbar-thumb { border-radius }`).
    pub thumb_radius: Option<f32>,
    /// Whether the scroll container uses a dark `color-scheme`.
    pub dark: bool,
    /// Reserved classic scrollbar space on the top, right, bottom, and left of the scrollport.
    pub gutters: [f32; 4],
    /// Whether the horizontal and vertical tracks are at the top and left respectively.
    pub tracks_on_start: [bool; 2],
    /// Which scrolling axes have no visible track.
    pub hidden_tracks: [bool; 2],
}

impl ScrollbarStyle {
    /// Whether this style differs from default light auto scrollbars.
    pub fn is_custom(&self) -> bool {
        self.width != ScrollbarWidth::Auto
            || self.custom_width.is_some()
            || self.custom_height.is_some()
            || self.thumb.is_some()
            || self.track.is_some()
            || self.thumb_radius.is_some()
            || self.dark
            || self.gutters != [0.; 4]
            || self.tracks_on_start != [false; 2]
            || self.hidden_tracks != [false; 2]
    }
}
