//! Rune 与 GPUI 共用浏览器图标，颜色由各自的控件主题提供。

use std::sync::OnceLock;

use rune::{Color, El, ImageFilter, OwnedIcon, Pixels, Tx, WakeKey, el};
use std::time::Duration;
use verve_browser::shell::brand::{BrandPalette, FRAME_COUNT, FRAME_TIME, Logo, LogoCache, SIDE};
use verve_browser::shell::components::Component;
use verve_browser::shell::icons::ChromeIcon;
use verve_browser::shell::sidebar::{QUICK_LINKS, QuickLink};

use super::browser::Browser;

/// 静态标识和已显示过的动画帧沿用同一份 Rune 图片。首次加载仅栅格化当前帧。
pub(super) fn logo(kind: Logo, palette: BrandPalette, frame: usize, size: f32) -> El {
    static IMAGES: LogoCache<Pixels> = LogoCache::new();
    let pixels = IMAGES.get(palette, kind, frame, || {
        pixels_from_bgra(kind.bgra(palette, frame), SIDE)
    });
    image(&pixels, size)
}

pub(super) fn quick_link(index: usize, size: f32) -> El {
    static IMAGES: [OnceLock<Pixels>; QUICK_LINKS.len()] =
        [const { OnceLock::new() }; QUICK_LINKS.len()];
    let pixels =
        IMAGES[index].get_or_init(|| pixels_from_bgra(QUICK_LINKS[index].bgra(), QuickLink::SIDE));
    image(pixels, size)
}

fn pixels_from_bgra(mut bytes: Vec<u8>, side: u32) -> Pixels {
    for pixel in bytes.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    Pixels::from_rgba(side, side, bytes)
}

fn image(pixels: &Pixels, size: f32) -> El {
    el().size(size, size)
        .pixels(pixels)
        .image_filter(ImageFilter::Linear)
}

#[derive(Default)]
pub(super) struct Loader {
    start: Option<f64>,
    pub(super) frame: usize,
}

impl Browser {
    pub(super) fn poll_loader(&mut self, tx: &mut Tx) -> bool {
        const WAKE: WakeKey = WakeKey::new(u64::from_be_bytes(*b"loadicon"));
        if self.fullscreen
            || !self.window_active
            || self.workspace.reduce_motion
            || !self.current().session.is_loading()
            || (!self.component_visible(Component::Navigation)
                && (self.editing
                    || (!self.is_little()
                        && !self.workspace.components.is_visible(Component::Address))))
        {
            let active = self.loader.start.is_some();
            self.loader = Loader::default();
            return active;
        }
        // 使用 Rune 帧时钟，脚本快进与真实窗口都按设计稿的时长播放。
        let now = tx.clock();
        let elapsed = (now - *self.loader.start.get_or_insert(now)).max(0.);
        let ticks = elapsed / FRAME_TIME.as_secs_f64();
        let frame = ticks as usize % FRAME_COUNT;
        let next = (ticks.floor() + 1.) * FRAME_TIME.as_secs_f64();
        tx.wake_after_key(WAKE, Duration::from_secs_f64((next - elapsed).max(0.)));
        std::mem::replace(&mut self.loader.frame, frame) != frame
    }
}

fn source(name: ChromeIcon) -> &'static OwnedIcon {
    // Rune 按图标实例标识缓存栅格结果，换颜色、换尺寸或重建视图时沿用同一实例。
    static ICONS: [OnceLock<OwnedIcon>; ChromeIcon::ALL.len()] =
        [const { OnceLock::new() }; ChromeIcon::ALL.len()];
    ICONS[name as usize].get_or_init(|| {
        let svg = std::str::from_utf8(name.svg_bytes()).expect("built-in SVG is UTF-8");
        // 共享源以黑色描边作遮罩。Rune 会保留显式颜色，需将其转换为主题色。
        let body = svg.replace(r##"stroke="#000""##, r#"stroke="currentColor""#);
        OwnedIcon::svg(format!("{name:?}"), body)
    })
}

pub(super) fn icon(name: ChromeIcon, size: f32, color: Color) -> El {
    rune::icon(source(name), size).color(color)
}

#[test]
fn chrome_icons_parse_as_tintable_rune_icons() {
    for name in ChromeIcon::ALL {
        let image = source(name);
        rune::admit_icon_svg(image.body()).unwrap_or_else(|error| panic!("{name:?}: {error:?}"));
        assert!(image.view_box().is_some(), "{name:?}");
        assert!(
            image.body().contains(r#"stroke="currentColor""#),
            "{name:?}"
        );
        assert_eq!(image.id(), source(name).id());
    }
}
