//! `background` and `mask`: a list of layers, each a few parts in any order (CSS Backgrounds 3
//! §2.10, CSS Masking 1 §4.8), read into their longhands and written back from them.

use super::color_value;
use super::serialize::{by_commas, by_slashes, is_position_word, join, parts};

/// Which of the two shorthands.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Layered {
    Background,
    Mask,
}

/// The longhands of `background`, in the order it is written.
pub(crate) const BACKGROUND: &[&str] = &[
    "background-image",
    "background-position",
    "background-size",
    "background-repeat",
    "background-attachment",
    "background-origin",
    "background-clip",
    "background-color",
];

/// The longhands of `mask`, in the order it is written.
pub(crate) const MASK: &[&str] = &[
    "mask-image",
    "mask-position",
    "mask-size",
    "mask-repeat",
    "mask-origin",
    "mask-clip",
    "mask-composite",
    "mask-mode",
];

impl Layered {
    pub(crate) fn longhands(self) -> &'static [&'static str] {
        match self {
            Self::Background => BACKGROUND,
            Self::Mask => MASK,
        }
    }

    /// What each longhand is in a layer that does not say it.
    pub(crate) fn initial(self) -> &'static [&'static str] {
        match self {
            Self::Background => &[
                "none",
                "0% 0%",
                "auto",
                "repeat",
                "scroll",
                "padding-box",
                "border-box",
                "transparent",
            ],
            Self::Mask => &[
                "none",
                "0% 0%",
                "auto",
                "repeat",
                "border-box",
                "border-box",
                "add",
                "match-source",
            ],
        }
    }
}

/// One layer: each part as written, empty when it is not there.
#[derive(Default)]
struct Layer {
    image: String,
    position: Vec<String>,
    size: Vec<String>,
    repeat: Vec<String>,
    attachment: String,
    origin: String,
    clip: String,
    composite: String,
    mode: String,
    color: String,
}

/// Whether a word after the `/` is one of a size.
fn is_size(word: &str) -> bool {
    matches!(word, "auto" | "cover" | "contain")
        || word.contains('(')
        || word.starts_with(|c: char| c.is_ascii_digit() || matches!(c, '.' | '-' | '+'))
}

impl Layer {
    fn read(kind: Layered, words: &[String]) -> Self {
        let mask = kind == Layered::Mask;
        let mut layer = Self::default();
        for (after_slash, words) in by_slashes(words).into_iter().enumerate() {
            let mut sizing = after_slash == 1;
            for word in words {
                let lower = word.to_ascii_lowercase();
                match lower.as_str() {
                    _ if sizing && is_size(&lower) => {
                        sizing = layer.size.is_empty() && !matches!(&*lower, "cover" | "contain");
                        layer.size.push(word.clone());
                        continue;
                    }
                    "repeat" | "repeat-x" | "repeat-y" | "no-repeat" | "space" | "round" => {
                        layer.repeat.push(lower);
                    }
                    "scroll" | "fixed" | "local" if !mask => layer.attachment = lower,
                    "border-box" | "padding-box" | "content-box" | "fill-box" | "stroke-box"
                    | "view-box" => {
                        // The first box is both until there is a second.
                        if layer.origin.is_empty() {
                            layer.origin.clone_from(&lower);
                            if layer.clip.is_empty() {
                                layer.clip = lower;
                            }
                        } else {
                            layer.clip = lower;
                        }
                    }
                    // Only the clip takes these, whatever the order.
                    "text" | "border-area" if !mask => layer.clip = lower,
                    "no-clip" if mask => layer.clip = lower,
                    "add" | "subtract" | "intersect" | "exclude" | "source-over" | "source-in"
                    | "source-out" | "xor" | "destination-out"
                        if mask =>
                    {
                        layer.composite = lower;
                    }
                    "alpha" | "luminance" | "match-source" if mask => layer.mode = lower,
                    "none" => layer.image = lower,
                    _ if !mask && color_value::parse(word).is_some() => {
                        layer.color.clone_from(word);
                    }
                    _ if is_position_word(&lower) => layer.position.push(word.clone()),
                    _ => layer.image.clone_from(word),
                }
                sizing = false;
            }
        }
        layer
    }

    fn part(&self, longhand: &str) -> String {
        match longhand {
            "background-image" | "mask-image" => self.image.clone(),
            "background-position" | "mask-position" => join(&self.position),
            "background-size" | "mask-size" => join(&self.size),
            "background-repeat" | "mask-repeat" => join(&self.repeat),
            "background-attachment" => self.attachment.clone(),
            "background-origin" | "mask-origin" => self.origin.clone(),
            "background-clip" | "mask-clip" => self.clip.clone(),
            "mask-composite" => self.composite.clone(),
            "mask-mode" => self.mode.clone(),
            _ => self.color.clone(),
        }
    }
}

/// The longhands a value of the shorthand sets, each a list as long as it has layers; the colour,
/// which only the last layer has, is one.
pub(crate) fn expand(kind: Layered, value: &str) -> Vec<(&'static str, String)> {
    let words = parts(value);
    let layers: Vec<Layer> = by_commas(&words)
        .into_iter()
        .map(|layer| Layer::read(kind, layer))
        .collect();
    kind.longhands()
        .iter()
        .zip(kind.initial())
        .map(|(longhand, initial)| {
            let part = |layer: &Layer| {
                let part = layer.part(longhand);
                if part.is_empty() {
                    (*initial).to_owned()
                } else {
                    part
                }
            };
            let value = if *longhand == "background-color" {
                layers.last().map(part).unwrap_or_default()
            } else {
                layers.iter().map(part).collect::<Vec<_>>().join(", ")
            };
            (*longhand, value)
        })
        .collect()
}

/// The layers of each longhand, as many for every one: `None` when they are not as long as each
/// other, which no value of the shorthand is.
fn lists(kind: Layered, val: &mut dyn FnMut(&str) -> String) -> Option<Vec<Vec<String>>> {
    let lists: Vec<Vec<String>> = kind
        .longhands()
        .iter()
        .map(|longhand| {
            let words = parts(&val(longhand));
            by_commas(&words).into_iter().map(join).collect()
        })
        .collect();
    let count = lists.first()?.len();
    lists
        .iter()
        .zip(kind.longhands())
        .all(|(list, name)| {
            list.iter().all(|value| !value.is_empty())
                && (list.len() == count || *name == "background-color" && list.len() == 1)
        })
        .then_some(lists)
}

/// The shorthand written from its longhands' values, what is initial left out (CSSOM §6.7.2).
pub(crate) fn serialize(kind: Layered, val: &mut dyn FnMut(&str) -> String) -> Option<String> {
    let lists = lists(kind, val)?;
    let count = lists[0].len();
    let layers: Vec<String> = (0..count)
        .map(|at| {
            let last = at + 1 == count;
            let of = |name: &str| {
                let index = kind.longhands().iter().position(|l| *l == name);
                let index = index.unwrap_or_default();
                let value = lists[index].get(if name == "background-color" { 0 } else { at });
                let value = value.cloned().unwrap_or_default();
                let initial = value.eq_ignore_ascii_case(kind.initial()[index]);
                (value, initial)
            };
            written(kind, last, &of)
        })
        .collect();
    Some(layers.join(", "))
}

/// One layer written: `of` answers a longhand's value in it, and whether that is initial.
fn written(kind: Layered, last: bool, of: &dyn Fn(&str) -> (String, bool)) -> String {
    let name = |part: &str| match kind {
        Layered::Background => format!("background-{part}"),
        Layered::Mask => format!("mask-{part}"),
    };
    let mut out: Vec<String> = Vec::new();
    let mut say = |(value, initial): (String, bool)| {
        if !initial {
            out.push(value);
        }
    };
    say(of(&name("image")));
    let (position, placed) = of(&name("position"));
    let (size, sized) = of(&name("size"));
    say(if sized {
        (position, placed)
    } else {
        (format!("{position} / {size}"), false)
    });
    say(of(&name("repeat")));
    if kind == Layered::Background {
        say(of("background-attachment"));
    }
    let (origin, first) = of(&name("origin"));
    let (clip, second) = of(&name("clip"));
    if origin == clip {
        // One box is both, and says so unless both start as it.
        say((origin, first && second));
    } else if first && matches!(clip.as_str(), "text" | "border-area" | "no-clip") {
        say((clip, false));
    } else if !(first && second) {
        say((origin, false));
        say((clip, false));
    }
    if kind == Layered::Mask {
        say(of("mask-composite"));
        say(of("mask-mode"));
    } else if last {
        say(of("background-color"));
    }
    if out.is_empty() {
        "none".to_owned()
    } else {
        out.join(" ")
    }
}

/// `background` as `getComputedStyle` writes it: every part of every layer, the colour first
/// (`rgba(0, 0, 0, 0) none repeat scroll 0% 0% / auto padding-box border-box`).
pub(crate) fn computed_background(val: &mut dyn FnMut(&str) -> String) -> Option<String> {
    let lists = lists(Layered::Background, val)?;
    let layers: Vec<String> = (0..lists[0].len())
        .map(|at| {
            let [image, position, size, repeat, attachment, origin, clip] =
                [0, 1, 2, 3, 4, 5, 6].map(|index: usize| lists[index][at].as_str());
            format!("{image} {repeat} {attachment} {position} / {size} {origin} {clip}")
        })
        .collect();
    Some(format!("{} {}", lists[7][0], layers.join(", ")))
}

/// `background-position`'s two longhands: each layer's place on the horizontal axis and on the
/// vertical one (`right 10px top` is `right 10px` and `top`).
pub(crate) fn axes(value: &str) -> (String, String) {
    let words = parts(value);
    let (mut across, mut down) = (Vec::new(), Vec::new());
    for layer in by_commas(&words) {
        let (x, y) = split_position(layer);
        across.push(x);
        down.push(y);
    }
    (across.join(", "), down.join(", "))
}

fn split_position(words: &[String]) -> (String, String) {
    let lower: Vec<String> = words.iter().map(|w| w.to_ascii_lowercase()).collect();
    let horizontal = |word: &str| matches!(word, "left" | "right" | "x-start" | "x-end");
    let vertical = |word: &str| matches!(word, "top" | "bottom" | "y-start" | "y-end");
    let edge = |word: &str| horizontal(word) || vertical(word);
    let center = || "center".to_owned();
    match lower.as_slice() {
        [] => (center(), center()),
        [one] if vertical(one) => (center(), one.clone()),
        [one] => (
            words[0].clone(),
            if one.is_empty() {
                one.clone()
            } else {
                center()
            },
        ),
        [a, b] => {
            if vertical(a) || horizontal(b) {
                (words[1].clone(), words[0].clone())
            } else {
                (words[0].clone(), words[1].clone())
            }
        }
        _ => {
            // An edge takes the offset that follows it.
            let mut groups: Vec<Vec<String>> = Vec::new();
            for (word, lower) in words.iter().zip(&lower) {
                match groups.last_mut() {
                    Some(group) if !edge(lower) && lower != "center" => group.push(word.clone()),
                    _ => groups.push(vec![word.clone()]),
                }
            }
            let first = join(groups.first().map_or(&[], Vec::as_slice));
            let second = join(groups.get(1).map_or(&[], Vec::as_slice));
            if vertical(&lower[0]) || groups.get(1).is_some_and(|g| horizontal(&g[0])) {
                (second, first)
            } else {
                (first, second)
            }
        }
    }
}

/// `background-position` put together from its longhands' layers.
pub(crate) fn position_of_axes(x: &str, y: &str) -> String {
    let (x, y) = (parts(x), parts(y));
    let (across, down) = (by_commas(&x), by_commas(&y));
    let layers: Vec<String> = (0..across.len().max(down.len()))
        .map(|at| {
            let (x, y) = (across[at % across.len()], down[at % down.len()]);
            if x.len() < 2 && y.len() < 2 {
                return format!("{} {}", join(x), join(y));
            }
            // With an offset from an edge on one axis the other must name its edge too.
            let from = |axis: &[String], start: &str| {
                let one = join(axis);
                match one.to_ascii_lowercase().as_str() {
                    _ if axis.len() > 1 => one,
                    "center" => format!("{start} 50%"),
                    "left" | "right" | "top" | "bottom" => format!("{one} 0px"),
                    _ => format!("{start} {one}"),
                }
            };
            format!("{} {}", from(x, "left"), from(y, "top"))
        })
        .collect();
    layers.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn written_back(kind: Layered, value: &str) -> String {
        let longhands = expand(kind, value);
        let mut val = |name: &str| {
            let found = longhands.iter().find(|(longhand, _)| *longhand == name);
            found.map(|(_, value)| value.clone()).unwrap_or_default()
        };
        serialize(kind, &mut val).unwrap_or_default()
    }

    #[test]
    fn a_layered_shorthand_is_written_without_what_goes_without_saying() {
        for (value, expected) in [
            ("red", "red"),
            ("none", "none"),
            ("no-repeat url(a.png)", "url(a.png) no-repeat"),
            ("url(a.png) 0% 0% / 10px", "url(a.png) 0% 0% / 10px"),
            ("url(a.png) fixed, blue", "url(a.png) fixed, blue"),
            ("padding-box border-box", "none"),
            ("text red", "text red"),
            ("content-box", "content-box"),
        ] {
            assert_eq!(
                written_back(Layered::Background, value),
                expected,
                "{value}"
            );
        }
        for (value, expected) in [
            ("border-box", "none"),
            ("url(a.png) no-clip", "url(a.png) no-clip"),
            (
                "center/cover url(a.png) exclude",
                "url(a.png) center / cover exclude",
            ),
        ] {
            assert_eq!(written_back(Layered::Mask, value), expected, "{value}");
        }
    }

    #[test]
    fn a_position_splits_into_its_axes_and_joins_again() {
        for (value, x, y, joined) in [
            ("10px", "10px", "center", "10px center"),
            ("top", "center", "top", "center top"),
            ("top left", "left", "top", "left top"),
            (
                "right 10px top 5%",
                "right 10px",
                "top 5%",
                "right 10px top 5%",
            ),
            (
                "bottom 10px center",
                "center",
                "bottom 10px",
                "left 50% bottom 10px",
            ),
        ] {
            assert_eq!(axes(value), (x.to_owned(), y.to_owned()), "{value}");
            assert_eq!(position_of_axes(x, y), joined, "{value}");
        }
    }
}
