//! The layers of `background-image`: gradients, and pictures from `url()` placed by
//! `background-size`, `-position`, `-repeat`, `-origin` and `-clip`.
//!
//! A picture layer becomes a [`Fill::Picture`] once the box has its final size: the tiles are
//! worked out here (see [`crate::replaced`]) and the shell draws them as they are.

use verve_dom::canvas::is_ratio_only_svg;
use verve_dom::canvas::sources::{resolve_against, url_of_layer_for};
use verve_dom::css::Style;
use verve_dom::{Rect, Snapshot};

use crate::display_list::{Fill, ImageKey, Rgba};
use crate::effects::BlendMode;
use crate::gradient::{self, Gradient};
use crate::images::key_for_url;
use crate::replaced::{self, MOST_TILES, Pos, Repeat, Size};
use crate::value::{Units, split_outside};

/// One layer of `background-image`.
#[derive(Clone, Debug)]
pub(crate) enum Layer {
    Gradient(Gradient),
    Picture(Box<BgPicture>),
}

/// Which edge of the box a background is placed in or cut to.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum Edge {
    Border,
    Padding,
    Content,
}

impl Edge {
    fn of(word: &str) -> Edge {
        match word.trim() {
            "padding-box" => Edge::Padding,
            "content-box" => Edge::Content,
            _ => Edge::Border,
        }
    }
}

/// A `url()` layer whose picture has arrived.
#[derive(Clone, Debug)]
pub(crate) struct BgPicture {
    key: ImageKey,
    natural: [f32; 2],
    /// A drawing with a ratio and no size of its own: `auto` is as big as fits the area.
    ratio_only: bool,
    size: Size,
    position: [Pos; 2],
    repeat: [Repeat; 2],
    origin: Edge,
    clip: Edge,
    fixed: bool,
}

/// The `index`th entry of a comma list, which repeats to cover as many layers as there are.
pub(crate) fn nth<'a>(from: &[&'a str], index: usize, default: &'a str) -> &'a str {
    if from.is_empty() {
        default
    } else {
        from[index % from.len()]
    }
}

/// Static property names for `background-*` or `mask-*` layers, avoiding per-box `format!`.
pub(crate) struct PrefixProps {
    pub image: &'static str,
    pub size: &'static str,
    pub position: &'static str,
    pub repeat: &'static str,
    pub origin: &'static str,
    pub clip: &'static str,
    pub attachment: Option<&'static str>,
}

pub(crate) const BACKGROUND_PROPS: PrefixProps = PrefixProps {
    image: "background-image",
    size: "background-size",
    position: "background-position",
    repeat: "background-repeat",
    origin: "background-origin",
    clip: "background-clip",
    attachment: Some("background-attachment"),
};

pub(crate) const MASK_PROPS: PrefixProps = PrefixProps {
    image: "mask-image",
    size: "mask-size",
    position: "mask-position",
    repeat: "mask-repeat",
    origin: "mask-origin",
    clip: "mask-clip",
    attachment: None,
};

fn has_layer_syntax(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes
        .windows(9)
        .any(|w| w.eq_ignore_ascii_case(b"gradient("))
        || bytes.windows(4).any(|w| w.eq_ignore_ascii_case(b"url("))
        || bytes
            .windows(10)
            .any(|w| w.eq_ignore_ascii_case(b"image-set("))
}

/// The layers of `background-image` from a resolved `style` (first on top) along with their
/// aligned `background-blend-mode` list (empty when every layer is `Normal`).
pub(crate) fn read_layers(
    snapshot: &Snapshot,
    style: Option<&Style>,
    color: Rgba,
    units: &Units,
) -> (Vec<Layer>, Vec<BlendMode>) {
    let indexed = read_prefixed(
        snapshot,
        style,
        color,
        units,
        &BACKGROUND_PROPS,
        "padding-box",
    );
    if indexed.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let raw_blends: Vec<BlendMode> = style
        .and_then(|s| s.get("background-blend-mode"))
        .map(|v| {
            split_outside(v, ',')
                .into_iter()
                .map(BlendMode::parse)
                .collect()
        })
        .unwrap_or_default();
    let has_blend = raw_blends.iter().any(|m| *m != BlendMode::Normal);
    let mut layers = Vec::with_capacity(indexed.len());
    let mut blends = if has_blend {
        Vec::with_capacity(indexed.len())
    } else {
        Vec::new()
    };
    for (index, layer) in indexed {
        layers.push(layer);
        if has_blend {
            let mode = raw_blends[index % raw_blends.len()];
            blends.push(mode);
        }
    }
    if blends.iter().all(|m| *m == BlendMode::Normal) {
        blends.clear();
    }
    (layers, blends)
}

/// The layers of `<prefix>-image` (`background` or `mask`), the first on top, each with its place
/// in the list: a layer that is left out leaves the others where they were. `origin` is the
/// initial `<prefix>-origin`.
pub(crate) fn read_prefixed(
    snapshot: &Snapshot,
    style: Option<&Style>,
    color: Rgba,
    units: &Units,
    props: &PrefixProps,
    origin: &str,
) -> Vec<(usize, Layer)> {
    let Some(style) = style else {
        return Vec::new();
    };
    let Some(value) = style.get(props.image).map(String::as_str) else {
        return Vec::new();
    };
    if !has_layer_syntax(value) {
        return Vec::new();
    }
    let list = |property: &str| -> Vec<&str> {
        style
            .get(property)
            .map(|value| split_outside(value, ','))
            .unwrap_or_default()
    };
    let (sizes, positions, repeats) = (list(props.size), list(props.position), list(props.repeat));
    let (origins, clips) = (list(props.origin), list(props.clip));
    let attachments = props.attachment.map(list).unwrap_or_default();
    let at = nth;
    let dpr = snapshot.device_pixel_ratio;
    let mut layers = Vec::new();
    for (index, layer) in split_outside(value, ',').into_iter().enumerate() {
        if let Some(gradient) = gradient::parse(layer, color, units) {
            layers.push((index, Layer::Gradient(gradient)));
            continue;
        }
        let Some(url) =
            url_of_layer_for(layer, dpr).and_then(|raw| resolve_against(&snapshot.base_url, &raw))
        else {
            continue;
        };
        let Some(image) = snapshot.images.get(&url) else {
            continue;
        };
        let natural = [image.natural.0 as f32, image.natural.1 as f32];
        let fixed = at(&attachments, index, "scroll")
            .trim()
            .eq_ignore_ascii_case("fixed");
        layers.push((
            index,
            Layer::Picture(Box::new(BgPicture {
                key: key_for_url(&url),
                natural,
                ratio_only: is_ratio_only_svg(&image.bytes),
                size: replaced::size(at(&sizes, index, "auto"), units),
                position: replaced::position(at(&positions, index, "0% 0%"), units)
                    .unwrap_or([Pos::START; 2]),
                repeat: replaced::repeat(at(&repeats, index, "repeat")),
                origin: Edge::of(at(&origins, index, origin)),
                clip: Edge::of(at(&clips, index, "border-box")),
                fixed,
            })),
        ));
    }
    layers
}

impl BgPicture {
    /// Intrinsic pixel dimensions of the underlying image.
    pub(crate) fn natural(&self) -> [f32; 2] {
        self.natural
    }

    /// A simple single-tile stretched picture helper (used by `border-image`).
    pub(crate) fn simple(key: ImageKey, natural: [f32; 2]) -> Self {
        Self {
            key,
            natural,
            ratio_only: false,
            size: Size::Lengths(
                crate::value::Dim::Percent(1.),
                crate::value::Dim::Percent(1.),
            ),
            position: [Pos::START; 2],
            repeat: [Repeat::Single; 2],
            origin: Edge::Border,
            clip: Edge::Border,
            fixed: false,
        }
    }

    /// The tiles of this layer in a box of `size`, with borders and paddings `[top, right, bottom,
    /// left]` as given. `None` when nothing of the layer shows.
    pub(crate) fn fill(
        &self,
        size: [f32; 2],
        border: [f32; 4],
        padding: [f32; 4],
        viewport: (f32, f32),
    ) -> Option<Fill> {
        let inset = |edge: Edge| -> [f32; 4] {
            match edge {
                Edge::Border => [0.; 4],
                Edge::Padding => border,
                Edge::Content => std::array::from_fn(|side| border[side] + padding[side]),
            }
        };
        let within = |edge: Edge| {
            let i = inset(edge);
            Rect::new(i[3], i[0], size[0] - i[1] - i[3], size[1] - i[0] - i[2])
        };
        let clip = within(self.clip);
        let origin = if self.fixed {
            Rect::new(0., 0., viewport.0, viewport.1)
        } else {
            within(self.origin)
        };
        if clip.width <= 0. || clip.height <= 0. || origin.width <= 0. || origin.height <= 0. {
            return None;
        }
        let area = [origin.width, origin.height];
        let natural = if self.ratio_only {
            replaced::scaled_to(self.natural, area, f32::min)
        } else {
            self.natural
        };
        let tile = replaced::tile_size(self.size, natural, area);
        let cover_x = if self.fixed {
            (0., origin.width)
        } else {
            (clip.x, clip.width)
        };
        let cover_y = if self.fixed {
            (0., origin.height)
        } else {
            (clip.y, clip.height)
        };
        let x = replaced::run(
            self.repeat[0],
            tile[0],
            (origin.x, origin.width),
            self.position[0],
            cover_x,
        );
        let y = replaced::run(
            self.repeat[1],
            tile[1],
            (origin.y, origin.height),
            self.position[1],
            cover_y,
        );
        if x.count == 0 || y.count == 0 {
            return None;
        }
        // A layer cut into more tiles than this shows the first of them only.
        let across = x.count.min(MOST_TILES);
        let down = y.count.min((MOST_TILES / across).max(1));
        Some(Fill::Picture {
            image: self.key,
            area: clip,
            tile: Rect::new(x.start, y.start, x.size, y.size),
            step: [x.step, y.step],
            count: [across, down],
            frame: 0,
            fixed: self.fixed,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layer(size: Size, repeat: [Repeat; 2], position: [Pos; 2]) -> BgPicture {
        BgPicture {
            key: ImageKey(7),
            natural: [20., 10.],
            ratio_only: false,
            size,
            position,
            repeat,
            origin: Edge::Padding,
            clip: Edge::Border,
            fixed: false,
        }
    }

    #[test]
    fn a_repeating_layer_covers_the_border_box_from_the_padding_box() {
        let auto = Size::Lengths(crate::value::Dim::Auto, crate::value::Dim::Auto);
        let picture = layer(auto, [Repeat::Tile; 2], [Pos::START; 2]);
        let fill = picture
            .fill([100., 50.], [2.; 4], [0.; 4], (100., 50.))
            .expect("a fill");
        let Fill::Picture {
            area, tile, count, ..
        } = fill
        else {
            panic!("a picture");
        };
        assert_eq!(area, Rect::new(0., 0., 100., 50.));
        // The first tile starts in the padding box, and one more starts before it to cover the border.
        assert_eq!((tile.x, tile.y), (-18., -8.));
        assert_eq!(count, [6, 6]);
    }

    #[test]
    fn a_layer_that_does_not_repeat_is_one_tile_where_it_is_placed() {
        let auto = Size::Lengths(crate::value::Dim::Auto, crate::value::Dim::Auto);
        let picture = layer(auto, [Repeat::Single; 2], [Pos::CENTER; 2]);
        let Some(Fill::Picture { tile, count, .. }) =
            picture.fill([100., 50.], [0.; 4], [0.; 4], (100., 50.))
        else {
            panic!("a picture");
        };
        assert_eq!(tile, Rect::new(40., 20., 20., 10.));
        assert_eq!(count, [1, 1]);
    }
}
