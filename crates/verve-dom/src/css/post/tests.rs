use super::*;
use crate::css::sheet::takes;

#[test]
fn math_detaches_shared_properties_only_for_changed_values() {
    let setting = Setting {
        env: &Environment {
            width: 800.,
            ..Environment::default()
        },
        fonts: &SharedFontTable::default(),
        root: None,
        root_sizes: (16., 20.),
        container: (None, None),
        root_vertical: false,
        viewport_gutter: [0.; 2],
        sibling_pos: (1, 1),
    };
    let mut memo = Memo::default();
    let mut resolve = |style: &mut Style| {
        let mut axes = Axes::default();
        compute_math(
            style,
            &Style::new(),
            true,
            setting.metrics(16., 20.),
            &setting,
            &mut memo,
            &mut axes,
        );
        axes
    };
    let mut base = Style::new();
    base.insert("display".into(), "block".into());
    base.insert("left".into(), "8px".into());
    base.share_own();
    let mut unchanged = base.clone();
    resolve(&mut unchanged);
    assert!(std::ptr::eq(base.own(), unchanged.own()));

    base.insert("top".into(), "2ch".into());
    base.share_own();
    let mut font_only = base.clone();
    resolve(&mut font_only);
    assert!(font_only.own()["top"].ends_with("em"));
    assert_eq!(base.own()["top"], "2ch");

    base.insert("left".into(), "calc(10vw + 1px)".into());
    base.share_own();
    let before = base.content_hash();
    for _ in 0..2 {
        let mut changed = base.clone();
        assert_eq!(resolve(&mut changed), Axes::WIDTH);
        assert_eq!(changed.own()["left"], "81px");
        assert!(changed.own()["top"].ends_with("em"));
        assert_ne!(changed.content_hash(), before);
        assert_eq!(base.own()["left"], "calc(10vw + 1px)");
        assert_eq!(base.own()["top"], "2ch");
    }
}

#[test]
fn scrollbar_color_grammar_accepts_auto_and_pair() {
    assert!(takes("scrollbar-color", "auto"));
    assert!(takes("scrollbar-color", "red blue"));
    assert!(takes("scrollbar-color", "#888 #222"));
    assert!(takes(
        "scrollbar-color",
        "rgb(10, 20, 30) rgba(0, 0, 0, 0.2)"
    ));
    assert!(!takes("scrollbar-color", "red"));
    assert!(!takes("scrollbar-color", "red green blue"));
}

#[test]
fn scrollbar_color_normalizes_colors_and_light_dark() {
    let mut style = Style::new();
    style.insert("color-scheme".into(), "dark".into());
    style.insert("color".into(), "rgb(10, 20, 30)".into());
    style.insert(
        "scrollbar-color".into(),
        "light-dark(#444, #aaa) currentcolor".into(),
    );
    let inherited = Style::new();
    let mut memo = Memo::default();
    let mut used_scheme = false;
    normalize_colors(&mut style, &inherited, false, &mut memo, &mut used_scheme);
    assert!(used_scheme);
    assert_eq!(
        style.get("scrollbar-color").map(String::as_str),
        Some("rgb(170, 170, 170) rgb(10, 20, 30)")
    );
}

#[test]
fn light_dark_image_resolves_for_light_and_dark_schemes() {
    assert!(takes(
        "background-image",
        "light-dark(url(light.png), url(dark.png))"
    ));
    assert!(takes(
        "background-image",
        "light-dark(linear-gradient(white, gray), linear-gradient(black, navy))"
    ));
    assert!(takes(
        "mask-image",
        "light-dark(url(a.svg), linear-gradient(black, transparent))"
    ));

    let expr =
        "light-dark(linear-gradient(to right, #fff, #eee), linear-gradient(to right, #111, #222))";
    let mut light = Style::new();
    light.insert("color-scheme".into(), "light".into());
    light.insert("background-image".into(), expr.into());
    let mut dark = Style::new();
    dark.insert("color-scheme".into(), "dark".into());
    dark.insert("background-image".into(), expr.into());
    let inherited = Style::new();
    let mut memo = Memo::default();
    let mut used = false;
    normalize_colors(&mut light, &inherited, false, &mut memo, &mut used);
    assert!(used);
    assert_eq!(
        light.get("background-image").map(String::as_str),
        Some("linear-gradient(to right, #fff, #eee)")
    );
    used = false;
    normalize_colors(&mut dark, &inherited, false, &mut memo, &mut used);
    assert!(used);
    assert_eq!(
        dark.get("background-image").map(String::as_str),
        Some("linear-gradient(to right, #111, #222)")
    );

    // `light dark` follows environment `env_dark`.
    let mut auto = Style::new();
    auto.insert("color-scheme".into(), "light dark".into());
    auto.insert(
        "background-image".into(),
        "light-dark(url(\"light,1.png\"), url(\"dark,2.png\"))".into(),
    );
    normalize_colors(&mut auto, &inherited, true, &mut memo, &mut used);
    assert_eq!(
        auto.get("background-image").map(String::as_str),
        Some("url(\"dark,2.png\")")
    );
}
