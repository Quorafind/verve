//! 两个原生窗口都使用设计稿里的 SVG。静态 SVG 光栅器不会执行 SMIL，
//! 因此按加载图标原有的路径关键帧采样，同步插值红点的位置和半径。
use std::collections::VecDeque;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use super::theme::mix;

const APP: &str = include_str!("../../../../assets/verve-icons/verve-shape-squircle.svg");
const MARK: &str = include_str!("../../../../assets/verve-icons/verve-mark-only.svg");
const LOADING: &str = include_str!("../../../../assets/verve-icons/verve-loading.svg");
/// 侧栏最大为 22 个逻辑像素，保留三倍分辨率。
pub const SIDE: u32 = 66;
pub const FRAME_TIME: Duration = Duration::from_millis(25);
pub const FRAME_COUNT: usize = 48;

/// 颜色为 0xRRGGBB。内置页和原生窗口共用同一份配色，图标的几何与动效始终来自原稿。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BrandPalette {
    pub top: u32,
    pub bottom: u32,
    pub ink: u32,
    pub dot: u32,
    pub(crate) mark: u32,
    pub(crate) mark_dot: u32,
}

impl BrandPalette {
    /// 原稿的底色、笔画和红点作为一组保留。透明小标仍需适配实际承载它的背景。
    pub(super) fn with_original_icon(self) -> Self {
        Self {
            top: 0xddf84a,
            bottom: 0xb9e51c,
            ink: 0x24124d,
            dot: 0xff4b33,
            ..self
        }
    }

    pub fn new(background: u32, accent: u32) -> Self {
        const VIOLET: u32 = 0x24124d;
        const CORAL: u32 = 0xffc5ba;
        const RED: u32 = 0x98200e;
        let brightness = |rgb: u32| {
            let [_, r, g, b] = rgb.to_be_bytes();
            (299 * u32::from(r) + 587 * u32::from(g) + 114 * u32::from(b)) / 1000
        };
        let dark = brightness(background) < 128;
        // 页面背景可能和外框明暗相反，避免将极浅的空间色叠在白色面板上。
        let accent = match (dark, brightness(accent)) {
            (true, 0..=140) => mix(accent, 0xffffff, 60),
            (false, 128..) => mix(accent, VIOLET, 68),
            _ => accent,
        };
        if dark {
            Self {
                top: mix(accent, 0xffffff, 18),
                bottom: mix(accent, background, 5),
                ink: VIOLET,
                dot: RED,
                mark: accent,
                mark_dot: CORAL,
            }
        } else {
            Self {
                top: mix(accent, background, 3),
                bottom: mix(accent, VIOLET, 34),
                ink: 0xffffff,
                dot: CORAL,
                mark: accent,
                mark_dot: RED,
            }
        }
    }

    pub fn app_svg(self) -> String {
        self.apply(APP)
    }

    pub fn apply(self, svg: &str) -> String {
        svg.replace("#DDF84A", &format!("#{:06x}", self.top))
            .replace("#B9E51C", &format!("#{:06x}", self.bottom))
            .replace("#24124D", &format!("#{:06x}", self.ink))
            .replace("#FF4B33", &format!("#{:06x}", self.dot))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Logo {
    App,
    Mark,
    Loading,
}

impl Logo {
    pub fn for_load(loading: bool, reduced: bool) -> Self {
        if loading && !reduced {
            Self::Loading
        } else {
            Self::App
        }
    }

    /// 返回非预乘 BGRA。由宿主缓存原生图片，避免绘制过程中重复解析或转换。
    pub fn bgra(self, palette: BrandPalette, index: usize) -> Vec<u8> {
        let svg = match self {
            Self::App => palette.app_svg(),
            Self::Mark => BrandPalette {
                ink: palette.mark,
                dot: palette.mark_dot,
                ..palette
            }
            .apply(MARK),
            Self::Loading => palette.apply(&FRAMES[index % FRAME_COUNT]),
        };
        verve_layout::rasterize_svg(svg.as_bytes(), SIDE, SIDE).expect("valid bundled Verve icon")
    }
}

// 两种宿主的图片句柄都可廉价克隆。仅保留最近四套原生图片，限制连续换色的显存占用。
type Images<T> = [Option<T>; FRAME_COUNT + 2];
pub struct LogoCache<T>(Mutex<VecDeque<(BrandPalette, Images<T>)>>);

impl<T: Clone> Default for LogoCache<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Clone> LogoCache<T> {
    pub const fn new() -> Self {
        Self(Mutex::new(VecDeque::new()))
    }

    pub fn get(
        &self,
        palette: BrandPalette,
        logo: Logo,
        frame: usize,
        create: impl FnOnce() -> T,
    ) -> T {
        let mut sets = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(index) = sets.iter().position(|(p, _)| *p == palette) {
            if index != 0
                && let Some(set) = sets.remove(index)
            {
                sets.push_front(set);
            }
        } else {
            sets.truncate(3);
            sets.push_front((palette, [const { None }; FRAME_COUNT + 2]));
        }
        let index = match logo {
            Logo::App => 0,
            Logo::Mark => 1,
            Logo::Loading => 2 + frame % FRAME_COUNT,
        };
        sets[0].1[index].get_or_insert_with(create).clone()
    }
}

static FRAMES: LazyLock<Vec<String>> = LazyLock::new(|| {
    let doc = roxmltree::Document::parse(LOADING).expect("valid loading SVG");
    let mut edits = Vec::new();
    for track in doc
        .descendants()
        .filter(|node| node.has_tag_name("animate"))
    {
        let attr = track
            .attribute("attributeName")
            .expect("loading SVG track must name an attribute");
        let target = track
            .parent_element()
            .and_then(|node| node.attribute_node(attr))
            .expect("loading SVG track must target its parent attribute");
        let times: Vec<f32> = track
            .attribute("keyTimes")
            .expect("loading SVG track must have key times")
            .split(';')
            .map(|s| s.parse().expect("numeric loading SVG key time"))
            .collect();
        let values: Vec<&str> = track
            .attribute("values")
            .expect("loading SVG track must have key values")
            .split(';')
            .collect();
        assert_eq!(times.len(), values.len());
        let samples: Vec<String> = if attr == "d" {
            // 最后一个点是循环起点，丢掉重复帧。
            assert_eq!(values.len(), FRAME_COUNT + 1);
            values[..FRAME_COUNT]
                .iter()
                .map(|v| (*v).to_owned())
                .collect()
        } else {
            let numbers: Vec<f32> = values
                .iter()
                .map(|s| s.parse().expect("numeric loading SVG key value"))
                .collect();
            (0..FRAME_COUNT)
                .map(|i| {
                    let t = i as f32 / FRAME_COUNT as f32;
                    let b = times.partition_point(|&key| key <= t);
                    let a = b - 1;
                    let mix = (t - times[a]) / (times[b] - times[a]);
                    (numbers[a] + mix * (numbers[b] - numbers[a])).to_string()
                })
                .collect()
        };
        edits.push((target.range_value(), Some(samples)));
        edits.push((track.range(), None));
    }
    // 每帧只存静态片段和当前采样，避免 48 份字符串各自保留整套动画的容量。
    edits.sort_by_key(|(range, _)| range.start);
    let fixed = LOADING.len() - edits.iter().map(|(range, _)| range.len()).sum::<usize>();
    (0..FRAME_COUNT)
        .map(|i| {
            let extra: usize = edits
                .iter()
                .filter_map(|(_, v)| v.as_ref())
                .map(|v| v[i].len())
                .sum();
            let mut frame = String::with_capacity(fixed + extra);
            let mut start = 0;
            for (range, samples) in &edits {
                frame.push_str(&LOADING[start..range.start]);
                if let Some(values) = samples {
                    frame.push_str(&values[i]);
                }
                start = range.end;
            }
            frame.push_str(&LOADING[start..]);
            frame
        })
        .collect()
});

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::theme::BrowserTheme;
    use crate::workspace::SpaceColor;

    #[test]
    fn loader_uses_the_supplied_motion_and_loops_without_an_extra_hold() {
        let doc = roxmltree::Document::parse(LOADING).unwrap();
        let duration = FRAME_TIME * FRAME_COUNT as u32;
        for track in doc
            .descendants()
            .filter(|node| node.has_tag_name("animate"))
        {
            assert_eq!(
                track.attribute("dur").unwrap(),
                format!("{}s", duration.as_secs_f32())
            );
            if track.attribute("attributeName") == Some("d") {
                for (i, time) in track.attribute("keyTimes").unwrap().split(';').enumerate() {
                    assert!(
                        (time.parse::<f32>().unwrap() - i as f32 / FRAME_COUNT as f32).abs()
                            < 0.00001
                    );
                }
            }
        }
        assert!(FRAMES.iter().all(|s| !s.contains("<animate")));
        assert_eq!(FRAMES.len(), FRAME_COUNT);
        assert!(FRAMES.iter().all(|s| s.capacity() <= 2 * s.len()));
        let palette = BrowserTheme::new(false).brand();
        let start = Logo::Loading.bgra(palette, 0);
        assert_eq!(Logo::Loading.bgra(palette, FRAME_COUNT), start);
        assert_ne!(Logo::Loading.bgra(palette, 16), start);
        assert_eq!(Logo::for_load(true, true), Logo::App);
        assert_eq!(Logo::for_load(false, false), Logo::App);
    }

    #[test]
    fn default_icons_match_the_supplied_artwork_in_both_appearances() {
        for (kind, frame, svg) in [
            (Logo::App, 0, APP),
            (Logo::Loading, 0, FRAMES[0].as_str()),
            (Logo::Loading, 16, FRAMES[16].as_str()),
        ] {
            let original = verve_layout::rasterize_svg(svg.as_bytes(), SIDE, SIDE)
                .expect("bundled artwork must rasterize");
            for dark in [false, true] {
                let plain = BrowserTheme::new(dark);
                for theme in [plain, plain.tinted(SpaceColor::Iris, dark)] {
                    assert!(
                        kind.bgra(theme.brand(), frame) == original,
                        "{kind:?} frame {frame} dark={dark}"
                    );
                }
            }
        }
    }

    #[test]
    fn marks_have_matching_silhouettes_and_the_icon_is_transparent_at_corners() {
        let light = Logo::Mark.bgra(BrowserTheme::new(false).brand(), 0);
        let dark = Logo::Mark.bgra(BrowserTheme::new(true).brand(), 0);
        assert_ne!(light, dark);
        assert!(
            light
                .iter()
                .skip(3)
                .step_by(4)
                .eq(dark.iter().skip(3).step_by(4))
        );
        let palette = BrowserTheme::new(true).brand();
        let app = Logo::App.bgra(palette, 0);
        assert_eq!(app[3], 0);
        let [b, g, r, _] = palette.dot.to_le_bytes();
        assert!(app.as_chunks::<4>().0.contains(&[b, g, r, 255]));
    }

    fn contrast(a: u32, b: u32) -> f32 {
        let luminance = |rgb: u32| {
            let [_, r, g, b] = rgb.to_be_bytes().map(|channel| {
                let v = f32::from(channel) / 255.;
                if v <= 0.04045 {
                    v / 12.92
                } else {
                    ((v + 0.055) / 1.055).powf(2.4)
                }
            });
            0.2126 * r + 0.7152 * g + 0.0722 * b + 0.05
        };
        let (a, b) = (luminance(a), luminance(b));
        a.max(b) / a.min(b)
    }

    #[test]
    fn space_colors_are_distinct_and_readable_in_each_appearance() {
        let mut gradients = std::collections::HashSet::new();
        for dark in [false, true] {
            for color in SpaceColor::ALL {
                let theme = BrowserTheme::new(dark).tinted(color, dark);
                let palette = theme.brand();
                assert_eq!(palette.mark, theme.accent);
                // 默认图标按原稿像素验证；自选空间的渐变仍须根据背景调整对比度。
                if color != SpaceColor::Iris {
                    assert!(gradients.insert((palette.top, palette.bottom)));
                    for stop in [palette.top, palette.bottom] {
                        assert!(contrast(stop, theme.chrome) >= 3.);
                        assert!(contrast(stop, palette.ink) >= 4.5);
                        assert!(contrast(stop, palette.dot) >= 3.);
                    }
                }
                for background in [theme.chrome, theme.tab_active, theme.tab_hover] {
                    assert!(contrast(background, palette.mark) >= 3.);
                    assert!(contrast(background, palette.mark_dot) >= 3.);
                }
                for kind in [Logo::App, Logo::Mark, Logo::Loading] {
                    let pixels = kind.bgra(palette, 0);
                    let ink = if kind == Logo::Mark {
                        palette.mark
                    } else {
                        palette.ink
                    };
                    let [b, g, r, _] = ink.to_le_bytes();
                    assert!(pixels.as_chunks::<4>().0.contains(&[b, g, r, 255]));
                }
            }
        }
    }

    #[test]
    fn cache_separates_palettes_and_wraps_only_loading_frames() {
        let cache = LogoCache::new();
        let palettes = SpaceColor::ALL.map(|c| BrowserTheme::new(false).tinted(c, false).brand());
        let add = |p| cache.get(p, Logo::Loading, 0, || p);
        for p in palettes {
            assert_eq!(add(p), p);
        }
        assert_eq!(cache.0.lock().unwrap().len(), 4);
        let last = palettes[5];
        assert_eq!(
            cache.get(last, Logo::Loading, FRAME_COUNT, || unreachable!()),
            last
        );
        assert_eq!(cache.get(last, Logo::App, 0, || palettes[2]), palettes[2]);
        assert_eq!(cache.get(last, Logo::Mark, 0, || palettes[3]), palettes[3]);
    }
}
