//! Rune 与 GPUI 共用浏览器图标，颜色由各自的控件主题提供。

use std::sync::OnceLock;

use rune::{Color, El, OwnedIcon};
use verve_browser::shell::icons::ChromeIcon;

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
