//! Mask groups drawn into pictures (P45).
//!
//! GPUI has no offscreen layers, so a group the plan marks with [`Shape::MaskBegin`] and
//! [`Shape::MaskEnd`] is drawn by the software painter into a picture of the masked box: the
//! group's shapes, then each mask layer on a picture of its own, turned into coverage (alpha, or
//! luminance for `mask-mode: luminance`), combined with `mask-composite`, and multiplied into the
//! group. The window draws that picture (and the text of the group over it, unmasked: the
//! software painter has no fonts); a screenshot lays it on its own picture.

use std::sync::Arc;

use tiny_skia::Pixmap;
use verve_dom::Rect;
use verve_layout::{Composite, DisplayList, ImageTable};

use crate::plan::{Command, MaskPlan, MaskPlanLayer, Shape};
use crate::screenshot::Painter;

/// The most pixels a side of a masked picture has.
const MOST_SIDE: u32 = 4096;

/// A masked group as pixels: premultiplied, with its top left at `(x, y)` in device pixels.
pub(crate) struct Baked {
    pub pixmap: Pixmap,
    pub x: i32,
    pub y: i32,
}

/// The device pixels `bounds` covers at `scale`: left, top, width and height.
pub(crate) fn device_rect(bounds: Rect, scale: f32) -> Option<(i32, i32, u32, u32)> {
    let left = (bounds.x * scale).floor();
    let top = (bounds.y * scale).floor();
    let right = ((bounds.x + bounds.width) * scale).ceil();
    let bottom = ((bounds.y + bounds.height) * scale).ceil();
    let (width, height) = (right - left, bottom - top);
    (width >= 1. && height >= 1. && width <= MOST_SIDE as f32 && height <= MOST_SIDE as f32)
        .then_some((left as i32, top as i32, width as u32, height as u32))
}

/// The group's shapes, cut to the mask. `None` when nothing of it shows (a mask with no layers,
/// or a box of no size).
pub(crate) fn bake(
    list: &DisplayList,
    images: &ImageTable,
    group: &[Command],
    mask: &MaskPlan,
    scale: f32,
) -> Option<Baked> {
    let (x, y, width, height) = device_rect(mask.bounds, scale)?;
    if mask.layers.is_empty() {
        return None;
    }
    let mut covered = Painter::over(Pixmap::new(width, height)?, list, images);
    covered.run(&moved_all(group, (x, y), scale));
    // Bottom layer first: each layer above combines with what is under it.
    let mut under: Option<Vec<f32>> = None;
    for layer in mask.layers.iter().rev() {
        let mut painter = Painter::over(Pixmap::new(width, height)?, list, images);
        painter.run(&moved_all(&layer.commands, (x, y), scale));
        let coverage = coverage(&painter.picture, layer.luminance);
        under = Some(match under {
            None => coverage,
            Some(below) => coverage
                .into_iter()
                .zip(below)
                .map(|(above, below)| combine(layer.composite, above, below))
                .collect(),
        });
    }
    let coverage = under?;
    for (pixel, shown) in covered.picture.data_mut().chunks_exact_mut(4).zip(coverage) {
        for byte in pixel {
            *byte = (f32::from(*byte) * shown).round() as u8;
        }
    }
    Some(Baked {
        pixmap: covered.picture,
        x,
        y,
    })
}

/// How much of each pixel a layer's picture lets through.
fn coverage(picture: &Pixmap, luminance: bool) -> Vec<f32> {
    picture
        .data()
        .chunks_exact(4)
        .map(|pixel| {
            let [r, g, b, a] = [0, 1, 2, 3].map(|at| f32::from(pixel[at]) / 255.);
            // The colour is premultiplied, which is what the alpha scales a luminance by.
            if luminance {
                0.2125 * r + 0.7154 * g + 0.0721 * b
            } else {
                a
            }
        })
        .collect()
}

/// A layer's coverage `above` over what the layers `below` come to.
fn combine(how: Composite, above: f32, below: f32) -> f32 {
    match how {
        Composite::Add => above + below * (1. - above),
        Composite::Subtract => above * (1. - below),
        Composite::Intersect => above * below,
        Composite::Exclude => above * (1. - below) + below * (1. - above),
        Composite::DestinationOut => below * (1. - above),
    }
}

/// `commands` with their places moved to a picture whose top left is `(x, y)` device pixels at
/// `scale`. Text is left out: the software painter does not draw it.
fn moved_all(commands: &[Command], origin: (i32, i32), scale: f32) -> Vec<Command> {
    commands
        .iter()
        .filter_map(|command| moved(command, origin, scale))
        .collect()
}

fn moved(command: &Command, (x, y): (i32, i32), k: f32) -> Option<Command> {
    let to = Move {
        x: x as f32,
        y: y as f32,
        k,
    };
    Some(Command {
        clip: command.clip.as_ref().map(|clip| to.rect(clip)),
        shape: to.shape(&command.shape)?,
    })
}

/// A move to a picture's top left, then a scale.
struct Move {
    x: f32,
    y: f32,
    k: f32,
}

impl Move {
    fn rect(&self, r: &Rect) -> Rect {
        Rect::new(
            r.x * self.k - self.x,
            r.y * self.k - self.y,
            r.width * self.k,
            r.height * self.k,
        )
    }

    fn radii(&self, r: &[f32; 4]) -> [f32; 4] {
        r.map(|radius| radius * self.k)
    }

    fn mask(&self, plan: &MaskPlan) -> MaskPlan {
        let origin = (self.x as i32, self.y as i32);
        MaskPlan {
            bounds: self.rect(&plan.bounds),
            layers: (plan.layers.iter())
                .map(|layer| MaskPlanLayer {
                    commands: moved_all(&layer.commands, origin, self.k),
                    composite: layer.composite,
                    luminance: layer.luminance,
                })
                .collect(),
        }
    }

    fn shape(&self, shape: &Shape) -> Option<Shape> {
        let k = self.k;
        Some(match shape {
            Shape::Glyphs { .. } => return None,
            Shape::Shadow {
                bounds,
                radii,
                offset,
                blur,
                spread,
                color,
                inset,
            } => Shape::Shadow {
                bounds: self.rect(bounds),
                radii: self.radii(radii),
                offset: offset.map(|v| v * k),
                blur: blur * k,
                spread: spread * k,
                color: *color,
                inset: *inset,
            },
            Shape::Fill {
                bounds,
                radii,
                paint,
            } => Shape::Fill {
                bounds: self.rect(bounds),
                radii: self.radii(radii),
                paint: paint.clone(),
            },
            Shape::Decoration {
                bounds,
                color,
                wavy,
                through,
            } => Shape::Decoration {
                bounds: self.rect(bounds),
                color: *color,
                wavy: *wavy,
                through: *through,
            },
            Shape::Picture {
                bounds,
                visible,
                radii,
                image,
                frame,
                alpha,
            } => Shape::Picture {
                bounds: self.rect(bounds),
                visible: self.rect(visible),
                radii: self.radii(radii),
                image: *image,
                frame: *frame,
                alpha: *alpha,
            },
            Shape::Caret { bounds, color } => Shape::Caret {
                bounds: self.rect(bounds),
                color: *color,
            },
            Shape::Border {
                bounds,
                radii,
                widths,
                color,
                dashed,
            } => Shape::Border {
                bounds: self.rect(bounds),
                radii: self.radii(radii),
                widths: widths.map(|w| w * k),
                color: *color,
                dashed: *dashed,
            },
            Shape::MaskBegin(plan) => Shape::MaskBegin(Arc::new(self.mask(plan))),
            Shape::MaskEnd => Shape::MaskEnd,
        })
    }
}

/// The commands of the group that begins at `commands[0]` (a [`Shape::MaskBegin`]): how many there
/// are before its end, which is the next [`Shape::MaskEnd`] at the same depth. A group that is
/// not closed runs to the end.
pub(crate) fn group_len(commands: &[Command]) -> usize {
    let mut depth = 0_usize;
    for (at, command) in commands.iter().enumerate() {
        match command.shape {
            Shape::MaskBegin(_) => depth += 1,
            Shape::MaskEnd => {
                depth -= 1;
                if depth == 0 {
                    return at;
                }
            }
            _ => {}
        }
    }
    commands.len()
}
