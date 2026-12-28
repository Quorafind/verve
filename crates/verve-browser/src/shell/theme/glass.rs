//! 两个窗口后端共用的空间材质。系统负责窗口外模糊，浏览器只绘制色层和静态颗粒。

use super::mix;
use crate::shell::layout::{FRAME_PAD, TOP_FRAME_HEIGHT, WindowLayout};
use crate::workspace::Glass;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GlassSurface {
    pub start: u32,
    pub end: u32,
    pub opacity: f32,
    pub grain_opacity: f32,
}

impl GlassSurface {
    /// CSS 角度，从窗口左上方的冷色过渡到右下方的暖色。
    pub const ANGLE: f32 = 145.;
    pub const TILE: u32 = 192;

    pub(super) fn solid(color: u32) -> Self {
        Self {
            start: color,
            end: color,
            opacity: 1.,
            grain_opacity: 0.,
        }
    }

    pub(super) fn new(accent: u32, glass: Glass, dark: bool) -> Self {
        let level = u32::from(glass.intensity.min(100));
        let (base, cool, warm, strength) = if dark {
            (0x1a1b22, 0x171a21, 0x221c20, 18)
        } else {
            (0xf7f8fb, 0xf8fdfe, 0xfff2ed, 30)
        };
        // 先展开冷暖色差，再增加空间色浓度。强度为零时两端均为中性色。
        let tint = |color, amount| {
            let base = mix(base, color, (level * 2).min(100));
            mix(base, accent, (amount * level + 50) / 100)
        };
        Self {
            start: tint(cool, strength),
            end: tint(warm, strength * 3 / 10),
            opacity: if dark { 0.88 } else { 0.82 } + level as f32 * 0.0008,
            grain_opacity: f32::from(glass.grain.min(100)) * 0.0014,
        }
    }

    /// 灰阶图 RGBA 与 BGRA 字节相同。由后端缓存图像句柄，拖动滑块只改变透明度。
    pub fn grain_pixels() -> Vec<u8> {
        let mut state = 0x7652_7665_u32;
        let mut pixels = vec![0; (Self::TILE * Self::TILE * 4) as usize];
        for pixel in pixels.as_chunks_mut::<4>().0 {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            let luma = (state >> 24) as u8;
            *pixel = [luma, luma, luma, 255];
        }
        pixels
    }

    /// 仅平铺外框可见区域，避免为网页和工具面板重复采样。各条带互不叠加。
    pub fn grain_regions_for(
        (width, height): (f32, f32),
        layout: WindowLayout,
    ) -> impl Iterator<Item = [f32; 4]> {
        let left = (layout.sidebar.unwrap_or_default() + FRAME_PAD).min(width);
        let top = (TOP_FRAME_HEIGHT + layout.top_extra).min(height);
        let right = (width - layout.right_sidebar.unwrap_or_default() - FRAME_PAD).max(left);
        let bottom = (height - FRAME_PAD).max(top);
        [
            [0., 0., left, height],
            [left, 0., width - left, top],
            [right, top, width - right, height - top],
            [left, bottom, right - left, height - bottom],
        ]
        .into_iter()
        .filter(move |[_, _, w, h]| !layout.fullscreen && *w > 0. && *h > 0.)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::theme::BrowserTheme;
    use crate::workspace::SpaceColor;

    #[test]
    fn text_stays_readable_over_opposing_backdrops() {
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
        for dark in [false, true] {
            let backdrop = if dark { 0xffffff } else { 0 };
            for color in SpaceColor::ALL {
                for intensity in 0..=100 {
                    let glass = Glass {
                        intensity,
                        grain: 0,
                    };
                    let theme = BrowserTheme::for_glass(color, glass, dark);
                    let alpha = (theme.glass.opacity * 100.).round() as u32;
                    for stop in [theme.glass.start, theme.glass.end] {
                        let bg = luminance(mix(backdrop, stop, alpha));
                        for ink in [theme.text, theme.muted] {
                            let fg = luminance(ink);
                            assert!(
                                bg.max(fg) / bg.min(fg) >= 4.5,
                                "{color:?} {intensity} {dark}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn glass_changes_only_chrome_and_has_a_neutral_endpoint() {
        for dark in [false, true] {
            let plain = BrowserTheme::new(dark);
            for color in SpaceColor::ALL {
                let theme = |intensity, grain| {
                    BrowserTheme::for_glass(color, Glass { intensity, grain }, dark)
                };
                let off = theme(0, 0).glass;
                assert_eq!(off.start, off.end);
                assert_eq!(off.grain_opacity, 0.);
                let vivid = theme(100, 100);
                assert_ne!(vivid.glass.start, vivid.glass.end);
                assert_eq!(vivid.glass, theme(255, 255).glass);
                assert_eq!((vivid.page, vivid.text), (plain.page, plain.text));
                assert!((0.8..1.).contains(&vivid.glass.opacity));
                assert_eq!(vivid.chrome, theme(100, 0).chrome);
            }
        }
    }

    #[test]
    fn grain_is_stable_and_does_not_cover_the_viewport() {
        let pixels = GlassSurface::grain_pixels();
        assert_eq!(pixels.len(), (GlassSurface::TILE.pow(2) * 4) as usize);
        assert_eq!(pixels, GlassSurface::grain_pixels());
        assert!(pixels.as_chunks::<4>().0.iter().any(|p| p[0] < 16));
        assert!(pixels.as_chunks::<4>().0.iter().any(|p| p[0] > 240));
        for (width, height, sidebar, right, top) in [
            (1200., 800., 240., 0., 0.),
            (1200., 800., 240., 210., 80.),
            (500., 400., 0., 225., 40.),
            (500., 400., 0., 0., 0.),
            (10., 8., 20., 20., 80.),
        ] {
            let layout = WindowLayout {
                sidebar: Some(sidebar),
                right_sidebar: Some(right),
                top_extra: top,
                ..Default::default()
            };
            let area: f32 = GlassSurface::grain_regions_for((width, height), layout)
                .map(|[x, y, w, h]| {
                    assert!(x >= 0. && y >= 0. && x + w <= width && y + h <= height);
                    w * h
                })
                .sum();
            let inner = (width - sidebar - right - 2. * FRAME_PAD).max(0.)
                * (height - TOP_FRAME_HEIGHT - top - FRAME_PAD).max(0.);
            assert_eq!(area, width * height - inner);
        }
    }
}
