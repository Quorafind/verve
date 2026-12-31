//! Which fonts a `font-family` list names: the generic families, the fallback chain and the
//! faces a page registered with `@font-face`.
//!
//! This is data and rules, no fonts: [`stack`] turns the families a page declared into the list of
//! concrete family names [`crate::TextMeasurer::resolve`] is given, and the measurer takes the
//! first one the system (or a registered face) has. A face the page registered comes first under
//! its own name, even over a system font of the same name or a generic family.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use crate::measure::{FaceDescriptors, FontRequest, Slant};

/// The operating system the family names are those of.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Platform {
    Windows,
    Mac,
    Linux,
}

impl Platform {
    /// The platform this is built for.
    pub const fn current() -> Self {
        if cfg!(windows) {
            Platform::Windows
        } else if cfg!(target_os = "macos") {
            Platform::Mac
        } else {
            Platform::Linux
        }
    }
}

/// The faces a page registered, by family name.
#[derive(Clone, Debug, Default)]
pub struct FontRegistry {
    families: HashMap<String, Vec<FaceDescriptors>>,
    generation: u64,
}

impl FontRegistry {
    /// Notes a face. Answers whether it is new: a face registered twice changes nothing.
    pub fn register(&mut self, family: &str, face: &FaceDescriptors) -> bool {
        let faces = self.families.entry(key(family)).or_default();
        if faces.contains(face) {
            return false;
        }
        faces.push(face.clone());
        self.generation += 1;
        true
    }

    /// Whether any face of `family` is registered.
    pub fn contains(&self, family: &str) -> bool {
        !self.families.is_empty() && self.families.contains_key(&key(family))
    }

    pub(crate) fn source_replaced(&mut self) {
        self.generation += 1;
    }

    /// The version of the active font sources used by the layout caches.
    pub fn generation(&self) -> u64 {
        self.generation
    }
}

/// The faces of one family that CSS's font matching (CSS Fonts 4 §5.2) takes for `request`, by
/// their place in `faces`, the last declared first.
///
/// The width narrows the faces first, then the slant, then the weight, each to the faces nearest
/// the request in the order the standard tries them (see [`stretch_rank`], [`slant_rank`] and
/// [`weight_rank`]); a value inside a face's range is as near as can be. What is left after all
/// three is one face, or one made of several that differ in the characters they draw
/// (`unicode-range`): for a character the last declared that has it is tried first. Empty only
/// when `faces` is.
pub fn matching(faces: &[&FaceDescriptors], request: &FontRequest) -> Vec<usize> {
    let mut left: Vec<usize> = (0..faces.len()).collect();
    let mut narrow = |rank: &dyn Fn(&FaceDescriptors) -> Rank| {
        let best = left
            .iter()
            .map(|&at| rank(faces[at]))
            .min_by(Rank::cmp_by_value);
        if let Some(best) = best {
            left.retain(|&at| rank(faces[at]) == best);
        }
    };
    narrow(&|face| stretch_rank(face.stretch, request.stretch));
    narrow(&|face| slant_rank(face.slant, request.slant));
    narrow(&|face| weight_rank(face.weight, request.weight));
    left.reverse();
    left
}

/// How far a face is from a request in one respect: the group of the standard's order it falls
/// in, then the distance within the group. Smaller is nearer; `(0, 0)` is inside the range.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Rank(u8, f32);

impl Rank {
    const INSIDE: Self = Self(0, 0.);

    fn cmp_by_value(a: &Self, b: &Self) -> std::cmp::Ordering {
        a.0.cmp(&b.0).then(a.1.total_cmp(&b.1))
    }
}

/// The value of `range` nearest `want`: `want` itself when it is inside.
fn nearest(range: [f32; 2], want: f32) -> f32 {
    let lo = range[0].min(range[1]);
    let hi = range[0].max(range[1]);
    if want < lo {
        lo
    } else if want > hi {
        hi
    } else {
        want
    }
}

/// A width: up to 100% the narrower faces come first, nearest first, then the wider; above it,
/// the wider first.
fn stretch_rank(range: [f32; 2], want: f32) -> Rank {
    let near = nearest(range, want);
    let narrower = near < want;
    match (near == want, want <= 100., narrower) {
        (true, ..) => Rank::INSIDE,
        (_, true, true) | (_, false, false) => Rank(1, (want - near).abs()),
        _ => Rank(2, (want - near).abs()),
    }
}

/// A weight: below 400 the lighter faces come first, nearest first, then the heavier; above 500
/// the heavier, then the lighter; from 400 to 500 the faces up to 500 that are not lighter than
/// the request, then the lighter ones, then those above 500.
fn weight_rank(range: [f32; 2], want: f32) -> Rank {
    let near = nearest(range, want);
    let distance = (want - near).abs();
    if near == want {
        Rank::INSIDE
    } else if want < 400. {
        Rank(if near < want { 1 } else { 2 }, distance)
    } else if want > 500. {
        Rank(if near > want { 1 } else { 2 }, distance)
    } else if near > want && near <= 500. {
        Rank(1, distance)
    } else if near < want {
        Rank(2, distance)
    } else {
        Rank(3, distance)
    }
}

/// Normalizes a face's slant range (`lo <= hi`).
fn normalized_slant(slant: Slant) -> Slant {
    match slant {
        Slant::Oblique(a, b) => {
            let (lo, hi) = (a.min(b), a.max(b));
            if lo == 0. && hi == 0. {
                Slant::Normal
            } else {
                Slant::Oblique(lo, hi)
            }
        }
        other => other,
    }
}

/// A slant (CSS Fonts 4 §5.2):
/// - `normal`: upright / ranges covering `0deg`, then positive oblique angles
///   ascending from `0deg`, then `italic`, then negative oblique angles descending from `0deg`.
/// - `italic`: `italic`, then oblique `>= 11deg` ascending from `11deg`, then `0deg < a < 11deg`
///   descending from `11deg`, then `0deg`/`normal`, then `< 0deg` descending from `0deg`.
/// - `oblique` 先匹配同向角度，11 度起优先更陡的字形；零度及反向角度均先于
///   `italic`（CSSWG #9389）。只有斜体的字体族仍按字重选出最后可用的字形。
fn slant_rank(face: Slant, want: Slant) -> Rank {
    let face = normalized_slant(face);
    match want {
        Slant::Normal => match face {
            Slant::Normal => Rank::INSIDE,
            Slant::Oblique(low, high) if low <= 0. && high >= 0. => Rank::INSIDE,
            Slant::Oblique(low, _) if low > 0. => Rank(1, low),
            Slant::Italic => Rank(2, 0.),
            Slant::Oblique(_, high) => Rank(3, -high),
        },
        Slant::Italic => match face {
            Slant::Italic => Rank::INSIDE,
            Slant::Oblique(low, high) if high >= 11. => Rank(1, (low - 11.).max(0.)),
            Slant::Oblique(_, high) if high > 0. => Rank(2, 11. - high),
            Slant::Normal | Slant::Oblique(_, 0.) => Rank(3, 0.),
            Slant::Oblique(_, high) => Rank(4, -high),
        },
        Slant::Oblique(angle, _) => {
            let nearest_angle = match face {
                Slant::Italic => return Rank(4, 0.),
                Slant::Normal => 0.,
                Slant::Oblique(low, high) => nearest([low, high], angle),
            };
            if nearest_angle == angle {
                return Rank::INSIDE;
            }
            let mirrored = if angle < 0. {
                -nearest_angle
            } else {
                nearest_angle
            };
            if mirrored <= 0. {
                return Rank(3, -mirrored);
            }
            let target = angle.abs();
            let preferred = (target >= 11.) == (mirrored > target);
            Rank(if preferred { 1 } else { 2 }, (mirrored - target).abs())
        }
    }
}

fn key(family: &str) -> String {
    family.trim().to_ascii_lowercase()
}

pub use verve_dom::css::font_families as split_families;

/// The concrete names for one generic family on `platform`; `None` for a name that is not one.
/// A browser's default `serif` on every platform is Times New Roman (or the platform's twin).
fn generic(platform: Platform, name: &str) -> Option<&'static [&'static str]> {
    let lower = name.to_ascii_lowercase();
    Some(match (platform, lower.as_str()) {
        (Platform::Windows, "serif" | "ui-serif") => &["Times New Roman"],
        (
            Platform::Windows,
            "sans-serif" | "ui-sans-serif" | "system-ui" | "-apple-system" | "blinkmacsystemfont"
            | "ui-rounded" | "-webkit-standard",
        ) => &["Segoe UI"],
        (Platform::Windows, "monospace" | "ui-monospace") => &["Consolas"],
        (Platform::Windows, "cursive") => &["Comic Sans MS"],
        (Platform::Windows, "fantasy") => &["Impact"],
        (Platform::Windows, "emoji") => &["Segoe UI Emoji"],
        (Platform::Windows, "math") => &["Cambria Math"],
        (Platform::Mac, "serif" | "ui-serif") => &["Times"],
        (Platform::Mac, "sans-serif" | "ui-sans-serif") => &["Helvetica"],
        (
            Platform::Mac,
            "system-ui" | "-apple-system" | "blinkmacsystemfont" | "ui-rounded"
            | "-webkit-standard",
        ) => &[".SystemUIFont"],
        (Platform::Mac, "monospace" | "ui-monospace") => &["Menlo"],
        (Platform::Mac, "cursive") => &["Apple Chancery"],
        (Platform::Mac, "fantasy") => &["Papyrus"],
        (Platform::Mac, "emoji") => &["Apple Color Emoji"],
        (Platform::Mac, "math") => &["STIX Two Math"],
        (Platform::Linux, "serif" | "ui-serif") => &["serif"],
        (
            Platform::Linux,
            "sans-serif" | "ui-sans-serif" | "system-ui" | "-apple-system" | "blinkmacsystemfont"
            | "ui-rounded" | "-webkit-standard",
        ) => &["sans-serif"],
        (Platform::Linux, "monospace" | "ui-monospace") => &["monospace"],
        (Platform::Linux, "cursive") => &["cursive"],
        (Platform::Linux, "fantasy") => &["fantasy"],
        (Platform::Linux, "emoji") => &["Noto Color Emoji"],
        (Platform::Linux, "math") => &["serif"],
        _ => return None,
    })
}

/// The fonts tried for a character the listed families lack, in order: the East Asian font the
/// document's language prefers first, then the others, then the emoji and symbol fonts.
pub fn fallback_chain(platform: Platform, lang: Option<&str>) -> Vec<&'static str> {
    let region = Region::of(lang);
    let (first, rest, tail): (
        &'static str,
        &'static [&'static str],
        &'static [&'static str],
    ) = match platform {
        Platform::Windows => (
            match region {
                Region::Traditional => "Microsoft JhengHei UI",
                Region::Japanese => "Yu Gothic UI",
                Region::Korean => "Malgun Gothic",
                Region::Simplified => "Microsoft YaHei UI",
            },
            &[
                "Microsoft YaHei UI",
                "Yu Gothic UI",
                "Malgun Gothic",
                "Microsoft JhengHei UI",
            ],
            &["Segoe UI Emoji", "Segoe UI Symbol"],
        ),
        Platform::Mac => (
            match region {
                Region::Traditional => "PingFang TC",
                Region::Japanese => "Hiragino Sans",
                Region::Korean => "Apple SD Gothic Neo",
                Region::Simplified => "PingFang SC",
            },
            &["PingFang SC", "Hiragino Sans", "Apple SD Gothic Neo"],
            &["Apple Color Emoji"],
        ),
        Platform::Linux => (
            match region {
                Region::Traditional => "Noto Sans CJK TC",
                Region::Japanese => "Noto Sans CJK JP",
                Region::Korean => "Noto Sans CJK KR",
                Region::Simplified => "Noto Sans CJK SC",
            },
            &["Noto Sans CJK SC", "Noto Sans CJK JP", "Noto Sans CJK KR"],
            &["Noto Color Emoji"],
        ),
    };
    let mut chain = vec![first];
    for name in rest.iter().chain(tail) {
        if !chain.contains(name) {
            chain.push(name);
        }
    }
    chain
}

/// Which East Asian font a `lang` asks for first.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum Region {
    Simplified,
    Traditional,
    Japanese,
    Korean,
}

impl Region {
    fn of(lang: Option<&str>) -> Self {
        let lang = lang.unwrap_or("").to_ascii_lowercase();
        let mut parts = lang.split(['-', '_']);
        match parts.next() {
            Some("ja") => Region::Japanese,
            Some("ko") => Region::Korean,
            Some("zh") => {
                if parts.any(|part| matches!(part, "tw" | "hk" | "mo" | "hant")) {
                    Region::Traditional
                } else {
                    Region::Simplified
                }
            }
            _ => Region::Simplified,
        }
    }
}

/// The names to resolve for a `font-family` list: each declared family (a registered face as it
/// is, a generic family as the platform's names, any other as written), then the standard
/// family for unavailable faces, then the script-specific fallback chain.
pub fn stack(
    platform: Platform,
    declared: &[String],
    lang: Option<&str>,
    registry: &FontRegistry,
) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    let mut push = |name: &str| {
        if !names.iter().any(|known| known.eq_ignore_ascii_case(name)) {
            names.push(name.to_owned());
        }
    };
    for family in declared {
        if registry.contains(family) {
            push(family);
        } else if let Some(mapped) = generic(platform, family) {
            mapped.iter().for_each(|name| push(name));
        } else {
            push(family);
        }
    }
    generic(platform, "serif")
        .into_iter()
        .flatten()
        .for_each(|name| push(name));
    for name in fallback_chain(platform, lang) {
        push(name);
    }
    names
}

/// 只在一轮构树中复用字体族展开结果。借用注册表可确保这些结果不会跨过字体注册。
/// 每次仍根据完整的字体请求解析字体，字形和度量不在此处缓存。
pub(crate) struct FamilyStacks<'a> {
    registry: &'a FontRegistry,
    entries: RefCell<Vec<StackEntry>>,
}

struct StackEntry {
    css: Box<str>,
    lang: Option<Box<str>>,
    names: Rc<Vec<String>>,
}

impl<'a> FamilyStacks<'a> {
    pub(crate) fn new(registry: &'a FontRegistry) -> Self {
        Self {
            registry,
            entries: RefCell::default(),
        }
    }

    pub(crate) fn get(&self, css: &str, lang: Option<&str>) -> Rc<Vec<String>> {
        if let Some(entry) = self
            .entries
            .borrow()
            .iter()
            .find(|e| e.css.as_ref() == css && e.lang.as_deref() == lang)
        {
            return Rc::clone(&entry.names);
        }
        let names = Rc::new(stack(
            Platform::current(),
            &split_families(css),
            lang,
            self.registry,
        ));
        // 不增加长期布局缓存。单次构树也只留下少量常用列表，避免大量特殊字体声明占用内存。
        let mut entries = self.entries.borrow_mut();
        if entries.len() < 8
            && css.len() <= 512
            && lang.is_none_or(|v| v.len() <= 64)
            && names.len() <= 32
        {
            entries.push(StackEntry {
                css: css.into(),
                lang: lang.map(Into::into),
                names: Rc::clone(&names),
            });
        }
        names
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn families(text: &str) -> Vec<String> {
        split_families(text)
    }

    #[test]
    fn family_stacks_reuse_only_matching_css_and_language_during_one_build() {
        let mut registry = FontRegistry::default();
        let css = "system-ui, 'Family, A', serif";
        let first = {
            let lists = FamilyStacks::new(&registry);
            let ja = lists.get(css, Some("ja"));
            assert!(Rc::ptr_eq(&ja, &lists.get(css, Some("ja"))));
            for lang in [None, Some("zh-Hant"), Some("ko"), Some("ja")] {
                let expected = stack(Platform::current(), &families(css), lang, &registry);
                assert_eq!(lists.get(css, lang).as_slice(), expected.as_slice());
            }
            assert!(!Rc::ptr_eq(&ja, &lists.get("system-ui", Some("ja"))));
            let long = "a".repeat(513);
            assert!(!Rc::ptr_eq(
                &lists.get(&long, None),
                &lists.get(&long, None)
            ));
            for n in 0..100 {
                lists.get(&format!("face-{n}"), None);
            }
            assert_eq!(lists.entries.borrow().len(), 8);
            ja
        };
        registry.register("system-ui", &FaceDescriptors::default());
        let next = FamilyStacks::new(&registry).get(css, Some("ja"));
        assert_ne!(first[0], next[0]);
        assert_eq!(next[0], "system-ui");
    }

    #[test]
    fn a_family_list_splits_at_commas_outside_quotes() {
        assert_eq!(
            families(r#""Segoe UI", 'Noto, Sans', monospace"#),
            vec!["Segoe UI", "Noto, Sans", "monospace"]
        );
        assert!(families("").is_empty());
    }

    #[test]
    fn generic_families_become_the_platforms_names() {
        let registry = FontRegistry::default();
        let windows = stack(
            Platform::Windows,
            &families("system-ui, monospace"),
            None,
            &registry,
        );
        assert_eq!(&windows[..2], ["Segoe UI", "Consolas"]);
        let mac = stack(Platform::Mac, &families("monospace"), None, &registry);
        assert_eq!(mac[0], "Menlo");
        let linux = stack(Platform::Linux, &families("sans-serif"), None, &registry);
        assert_eq!(linux[0], "sans-serif");
    }

    #[test]
    fn a_list_with_nothing_declared_is_the_standard_serif() {
        let registry = FontRegistry::default();
        let windows = stack(Platform::Windows, &[], None, &registry);
        assert_eq!(windows[0], "Times New Roman");
    }

    #[test]
    fn unavailable_faces_fall_back_to_the_same_stack_as_an_empty_list() {
        let registry = FontRegistry::default();
        for platform in [Platform::Windows, Platform::Linux, Platform::Mac] {
            let initial = stack(platform, &[], Some("ja"), &registry);
            let pending = stack(
                platform,
                &families("Pending, Missing"),
                Some("ja"),
                &registry,
            );
            assert_eq!(&pending[..2], ["Pending", "Missing"]);
            assert_eq!(&pending[2..], initial);
            let explicit = stack(platform, &families("Pending, serif"), Some("ja"), &registry);
            assert_eq!(&explicit[1..], initial);
        }
    }

    #[test]
    fn the_fallback_chain_follows_the_language() {
        let registry = FontRegistry::default();
        let plain = stack(Platform::Windows, &families("Arial"), None, &registry);
        assert_eq!(
            &plain[..3],
            ["Arial", "Times New Roman", "Microsoft YaHei UI"]
        );
        assert!(plain.contains(&"Segoe UI Emoji".to_owned()));
        let taiwan = stack(
            Platform::Windows,
            &families("Arial"),
            Some("zh-TW"),
            &registry,
        );
        assert_eq!(taiwan[2], "Microsoft JhengHei UI");
        let japan = fallback_chain(Platform::Windows, Some("ja"));
        assert_eq!(japan[0], "Yu Gothic UI");
        assert_eq!(
            fallback_chain(Platform::Mac, Some("zh-Hant"))[0],
            "PingFang TC"
        );
        assert_eq!(
            fallback_chain(Platform::Linux, Some("ko-KR"))[0],
            "Noto Sans CJK KR"
        );
    }

    #[test]
    fn a_name_is_listed_once() {
        let registry = FontRegistry::default();
        let list = stack(
            Platform::Windows,
            &families("Microsoft YaHei UI, sans-serif"),
            None,
            &registry,
        );
        let count = list
            .iter()
            .filter(|name| name.as_str() == "Microsoft YaHei UI")
            .count();
        assert_eq!(count, 1);
    }

    #[test]
    fn a_registered_face_wins_over_a_generic_of_the_same_name() {
        let mut registry = FontRegistry::default();
        let face = FaceDescriptors::default();
        assert!(registry.register("Serif", &face));
        assert!(!registry.register("serif", &face));
        assert_eq!(registry.generation(), 1);
        let list = stack(Platform::Windows, &families("serif"), None, &registry);
        assert_eq!(list[0], "serif");
        assert!(registry.contains("SERIF"));
    }

    fn face(weight: [f32; 2], slant: Slant, stretch: [f32; 2]) -> FaceDescriptors {
        FaceDescriptors {
            weight,
            slant,
            stretch,
            unicode_range: Vec::new(),
        }
    }

    fn request(weight: f32, slant: Slant, stretch: f32) -> FontRequest {
        FontRequest {
            weight,
            slant,
            stretch,
            lang: [0; 4],
        }
    }

    /// The faces `matching` takes, as their places in `faces`.
    fn matched(faces: &[FaceDescriptors], want: FontRequest) -> Vec<usize> {
        matching(&faces.iter().collect::<Vec<_>>(), &want)
    }

    #[test]
    fn the_slant_is_matched_before_the_weight() {
        let n = Slant::Normal;
        let faces = [
            face([400.; 2], n, [100.; 2]),
            face([700.; 2], n, [100.; 2]),
            face([400.; 2], Slant::Italic, [100.; 2]),
        ];
        assert_eq!(matched(&faces, request(700., n, 100.)), [1]);
        assert_eq!(matched(&faces, request(600., n, 100.)), [1]);
        assert_eq!(matched(&faces, request(300., n, 100.)), [0]);
        assert_eq!(matched(&faces, request(700., Slant::Italic, 100.)), [2]);
        assert!(matched(&[], request(400., n, 100.)).is_empty());
    }

    #[test]
    fn a_weight_from_400_to_500_tries_heavier_faces_up_to_500_first() {
        let n = Slant::Normal;
        let at = |weight: f32| face([weight; 2], n, [100.; 2]);
        let faces = [at(300.), at(500.), at(700.)];
        assert_eq!(matched(&faces, request(400., n, 100.)), [1]);
        assert_eq!(matched(&faces, request(450., n, 100.)), [1]);
        assert_eq!(matched(&faces, request(500., n, 100.)), [1]);
        let sparse = [at(300.), at(700.)];
        assert_eq!(matched(&sparse, request(400., n, 100.)), [0]);
        // A weight inside a face's range is that face's.
        let ranged = [
            face([310., 400.], n, [100.; 2]),
            face([300., 400.], n, [100.; 2]),
        ];
        assert_eq!(matched(&ranged, request(250., n, 100.)), [1]);
    }

    #[test]
    fn the_width_is_matched_first_narrower_first_up_to_normal() {
        let n = Slant::Normal;
        let faces = [
            face([700.; 2], n, [100.; 2]),
            face([400.; 2], n, [125.; 2]),
            face([400.; 2], n, [75.; 2]),
        ];
        assert_eq!(matched(&faces, request(400., n, 125.)), [1], "expanded");
        assert_eq!(
            matched(&faces, request(400., n, 100.)),
            [0],
            "the width before the weight"
        );
        assert_eq!(
            matched(&faces, request(400., n, 90.)),
            [2],
            "narrower first"
        );
        assert_eq!(matched(&faces, request(400., n, 110.)), [1], "wider first");
        let ranged = [
            face([400.; 2], n, [120., 130.]),
            face([400.; 2], n, [121., 130.]),
        ];
        assert_eq!(matched(&ranged, request(400., n, 115.)), [0]);
    }

    #[test]
    fn an_oblique_angle_takes_the_steeper_faces_first() {
        let oblique = |low, high| face([400.; 2], Slant::Oblique(low, high), [100.; 2]);
        let faces = [oblique(30., 40.), oblique(31., 40.)];
        assert_eq!(
            matched(&faces, request(400., Slant::Oblique(25., 25.), 100.)),
            [0]
        );
        let mixed = [
            face([400.; 2], Slant::Normal, [100.; 2]),
            face([400.; 2], Slant::Italic, [100.; 2]),
            oblique(5., 5.),
        ];
        assert_eq!(
            matched(&mixed, request(400., Slant::Oblique(20., 20.), 100.)),
            [2]
        );
        assert_eq!(matched(&mixed, request(400., Slant::Italic, 100.)), [1]);
        assert_eq!(
            matched(&mixed[..2], request(400., Slant::Oblique(20., 20.), 100.)),
            [0]
        );
        assert_eq!(
            matched(&mixed[..2], request(400., Slant::Oblique(-20., -20.), 100.)),
            [0]
        );
        assert_eq!(matched(&mixed, request(400., Slant::Normal, 100.)), [0]);
    }

    #[test]
    fn oblique_matches_ranges_in_both_directions_before_italic() {
        let italic = face([400.; 2], Slant::Italic, [100.; 2]);
        let negative = face([400.; 2], Slant::Oblique(-40., -30.), [100.; 2]);
        let positive = face([400.; 2], Slant::Oblique(30., 40.), [100.; 2]);
        let tilted = |angle| request(400., Slant::Oblique(angle, angle), 100.);
        let faces = [negative, italic, positive];
        for angle in [0., 5., 11., 20.] {
            assert_eq!(matched(&faces[..2], tilted(angle)), [0]);
            assert_eq!(matched(&faces[1..], tilted(-angle)), [1]);
        }
        assert_eq!(matched(&faces[1..2], tilted(20.)), [0]);
        assert_eq!(matched(&faces[..2], FontRequest::default()), [1]);
    }

    #[test]
    fn faces_that_differ_only_in_their_characters_are_one_last_declared_first() {
        let n = Slant::Normal;
        let mut latin = face([400.; 2], n, [100.; 2]);
        latin.unicode_range = std::iter::once(0..=0x7F).collect();
        let mut greek = latin.clone();
        greek.unicode_range = std::iter::once(0x370..=0x3FF).collect();
        let bold = face([700.; 2], n, [100.; 2]);
        let faces = [latin, bold, greek];
        assert_eq!(matched(&faces, request(400., n, 100.)), [2, 0]);
    }

    #[test]
    fn css_fonts_4_slant_and_reversed_range_matching_edges() {
        let oblique = |low, high| face([400.; 2], Slant::Oblique(low, high), [100.; 2]);
        // `oblique 0deg` and `normal` both match a range covering 0deg.
        let faces = [
            face([400.; 2], Slant::Italic, [100.; 2]),
            face([400.; 2], Slant::Normal, [100.; 2]),
            oblique(-10., 10.),
        ];
        assert_eq!(
            matched(&faces[..2], request(400., Slant::Oblique(0., 0.), 100.)),
            [1]
        );
        assert_eq!(matched(&faces, request(400., Slant::Normal, 100.)), [2, 1]);
        // `italic` prefers oblique >= 11deg (ascending) over oblique < 11deg.
        let ital_fb = [oblique(10., 10.), oblique(20., 20.)];
        assert_eq!(matched(&ital_fb, request(400., Slant::Italic, 100.)), [1]);
        let shallow = [oblique(20., 20.), face([400.; 2], Slant::Normal, [100.; 2])];
        assert_eq!(
            matched(&shallow, request(400., Slant::Oblique(5., 5.), 100.)),
            [0]
        );
        // Reversed weight/stretch range endpoints are normalized safely.
        let rev = [
            face([700., 300.], Slant::Normal, [125., 75.]),
            face([900.; 2], Slant::Normal, [100.; 2]),
        ];
        assert_eq!(matched(&rev, request(500., Slant::Normal, 100.)), [0]);
    }
}
