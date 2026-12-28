//! 系统材质位于窗口之后。悬浮侧栏位于网页之上，需在同一窗口内采样模糊。

use std::sync::LazyLock;

use rune::{Color, Cx, El, Pixels, el};
use verve_browser::shell::layout::WindowLayout;
use verve_browser::shell::theme::GlassSurface;

use super::browser::Browser;

pub(super) fn tint(surface: GlassSurface, translucent: bool) -> El {
    let alpha = if translucent { surface.opacity } else { 1. };
    el().absolute(0., 0.).w_full().h_full().linear_gradient(
        GlassSurface::ANGLE.to_radians(),
        [
            (0., Color::srgb(surface.start).alpha(alpha)),
            (1., Color::srgb(surface.end).alpha(alpha)),
        ],
    )
}

pub(super) fn grain(surface: GlassSurface) -> El {
    static NOISE: LazyLock<Pixels> = LazyLock::new(|| {
        Pixels::from_rgba(
            GlassSurface::TILE,
            GlassSurface::TILE,
            GlassSurface::grain_pixels(),
        )
    });
    el().pixels_tile(&NOISE, [GlassSurface::TILE as f32; 2])
        .opacity(surface.grain_opacity)
}

pub(super) fn desktop(
    root: El,
    s: &Browser,
    cx: &mut Cx<Browser>,
    surface: GlassSurface,
    layout: WindowLayout,
) -> El {
    let accessible = !cx.system_reduced_transparency() && !cx.system_increased_contrast();
    #[cfg(target_os = "macos")]
    let (root, native) = if accessible && s.gpu.get() {
        // NSVisualEffectView 替换元素填色，空间色层因此独立放在其上。
        (
            root.fill(Color::srgb(surface.start))
                .system_material(rune::SystemMaterial::Sidebar),
            true,
        )
    } else {
        (root, false)
    };
    #[cfg(not(target_os = "macos"))]
    let native = cx.window_backdrop().is_active() && (!cfg!(windows) || s.window_active);
    let mut root = root.child(tint(surface, accessible && native));
    if accessible && surface.grain_opacity > 0. {
        for [x, y, width, height] in GlassSurface::grain_regions_for(cx.window_size(), layout) {
            root = root.child(grain(surface).absolute(x, y).size(width, height));
        }
    }
    root
}

pub(super) fn overlay_root() -> El {
    // Rune 淡入会将整棵子树隔离到透明层，导致面板初始帧采样不到下方的网页。
    el().key("sidebar-overlay")
        .transition(rune::Transition::none())
        .absolute(0., 0.)
        .w_full()
        .h_full()
}

pub(super) fn floating<S: 'static>(root: El, cx: &Cx<S>, surface: GlassSurface) -> El {
    let root = root.transition(rune::Transition::none());
    if cx.system_reduced_transparency() || cx.system_increased_contrast() {
        return root.child(tint(surface, false));
    }
    let mut root = root.backdrop_blur(16.).child(tint(surface, true));
    if surface.grain_opacity > 0. {
        root = root.child(grain(surface).absolute(0., 0.).w_full().h_full());
    }
    root
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Runtime, render::KIND_BACKDROP_BLUR};
    use verve_browser::shell::theme::BrowserTheme;
    use verve_browser::workspace::{Glass, SpaceColor};

    #[test]
    fn menu_samples_the_window_from_the_first_frame_and_during_edits() {
        let mut rt = Runtime::new(
            None::<f32>,
            |alpha, _| {
                let root = el().size(320., 240.).fill(Color::BLACK);
                let Some(alpha) = *alpha else { return root };
                let panel = el()
                    .key("space-theme-panel")
                    .transition(rune::Transition::none())
                    .absolute(40., 20.)
                    .size(200., 160.)
                    .backdrop_blur(14.)
                    .fill(Color::WHITE.alpha(alpha));
                root.child(overlay_root().child(panel))
            },
            (320., 240.),
            Env::new(false, 1.),
        );
        rt.frame(0.);
        for alpha in [0.85, 0.8, 0.7, 0.9] {
            rt.update(|s, _| *s = Some(alpha));
            rt.frame(1. / 60.);
            let record = rt
                .instances
                .iter()
                .position(|i| i.params[1] == KIND_BACKDROP_BLUR)
                .unwrap();
            assert!(
                rt.instances[..record]
                    .iter()
                    .all(|i| i.params[1] != rune::render::KIND_LAYER)
            );
            assert_eq!(rt.instances[record].fill[3], 1.);
        }
    }

    #[test]
    fn floating_sidebar_follows_live_transparency_and_contrast_settings() {
        let surface = BrowserTheme::for_glass(SpaceColor::Iris, Glass::default(), false).glass;
        let mut rt = Runtime::new(
            surface,
            |surface, cx| floating(el().size(240., 360.), cx, *surface),
            (240., 360.),
            Env::new(false, 1.),
        );
        for (reduce, contrast, expected) in [
            (false, false, 1),
            (true, false, 0),
            (false, true, 0),
            (false, false, 1),
        ] {
            rt.set_system_reduced_transparency(reduce);
            rt.set_system_increased_contrast(contrast);
            rt.frame(0.);
            assert_eq!(
                rt.instances
                    .iter()
                    .filter(|i| i.params[1] == KIND_BACKDROP_BLUR)
                    .count(),
                expected,
            );
        }
    }
}
