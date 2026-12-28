use super::{box_page, frames, near, number, on_page};

#[test]
fn overlay_respects_child_effects_and_same_frame_script_changes() {
    on_page(|| {
        let mut page = box_page(
            "@keyframes parent { from { color: rgb(0, 0, 0); opacity: 0 }
                                 to { color: rgb(100, 0, 0); opacity: 1 } }
             @keyframes local { from { color: rgb(0, 0, 0) } to { color: rgb(0, 100, 0) } }
             @keyframes badge { from { opacity: 0.2 } to { opacity: 0.6 } }
             #box { color: rgb(0, 0, 0); opacity: 0; animation: parent 100ms linear both }
             #box::before { content: ''; animation: badge 100ms linear both }
             #local { opacity: inherit; animation: local 100ms linear both }",
            "<div id=box><span id=plain></span><div id=local><i id=leaf></i></div></div>",
        );
        let host = page.find("#box");
        let plain = page.find("#plain");
        let local = page.find("#local");
        let leaf = page.find("#leaf");
        frames(&mut page, &[0., 50.]);
        let check = |page: &super::Page, color: &str| {
            let snap = page.document.snapshot();
            assert_eq!(snap.style(host, "color"), Some(color));
            assert_eq!(snap.style(plain, "color"), Some(color));
            assert_eq!(snap.style(local, "color"), Some("rgb(0, 50, 0)"));
            assert_eq!(snap.style(leaf, "color"), Some("rgb(0, 50, 0)"));
            assert_eq!(snap.style(local, "opacity"), Some("0.5"));
            let badge = &snap.pseudo[&(host, verve_dom::css::PseudoElement::Before)];
            assert_eq!(badge.style.get("opacity").map(String::as_str), Some("0.4"));
        };
        check(&page, "rgb(50, 0, 0)");
        // 时钟未推进，脚本修改后也必须重新采样。取消后露出原有 CSS 动画。
        page.eval(
            "const tint = box.animate([{color: 'rgb(0, 0, 0)'}, {color: 'rgb(0, 0, 100)'}],
                                      {duration: 100, fill: 'both'});
             tint.currentTime = 25;",
        );
        check(&page, "rgb(0, 0, 25)");
        page.eval("tint.currentTime = 75");
        check(&page, "rgb(0, 0, 75)");
        page.eval("tint.cancel()");
        check(&page, "rgb(50, 0, 0)");
    });
}

#[test]
fn web_animations_composite_overlay_and_cssom_shorthand_regressions() {
    on_page(|| {
        let mut page = box_page(
            "#box { opacity: 0.25; transform: translateX(10px); margin-left: 20px; }",
            "<div id=box></div>",
        );
        page.eval(
            "const a = box.animate([{ opacity: 0.25 }, { opacity: 0.75 }], { duration: 1000, fill: 'both', composite: 'add' });
             a.currentTime = 500;
             window.addedOpacity = getComputedStyle(box).opacity;
             a.cancel();",
        );
        assert_eq!(page.eval("window.addedOpacity"), "0.75");

        page.eval(
            "const b = box.animate([{ transform: 'translateX(0px)' }, { transform: 'translateX(100px)' }], { duration: 1000, fill: 'both' });
             b.currentTime = 500;
             window.tx = getComputedStyle(box).transform;
             b.cancel();",
        );
        assert_eq!(page.eval("window.tx"), "translateX(50px)");

        assert_eq!(
            page.eval(
                "(() => {
                    const d = document.createElement('div');
                    d.style.setProperty('margin', '4px 8px');
                    const m = d.getAttribute('style') + '|' + d.style.marginTop + '|' + d.style.marginRight;
                    d.style.font = '12px sans-serif';
                    const f1 = d.style.font;
                    d.style.fontOpticalSizing = 'none';
                    const f2 = d.style.font;
                    return m + '|' + f1 + '|' + f2;
                })()"
            ),
            "margin: 4px 8px;|4px|8px|12px sans-serif|"
        );
    });
}

#[test]
fn keyframes_in_units_of_the_viewport_follow_the_window() {
    on_page(|| {
        let mut page = box_page(
            "@keyframes grow { from { width: 10vw } to { width: calc(20vw + 10px) } }
             #box { animation: grow 100ms linear both }",
            "<div id=box></div>",
        );
        page.document.set_viewport(&mut page.runtime, 1000., 700.);
        page.document.update();
        frames(&mut page, &[0., 50.]);
        near(
            number(&mut page, "parseFloat(getComputedStyle(box).width)"),
            155.,
        );
        page.document.set_viewport(&mut page.runtime, 500., 700.);
        page.document.update();
        frames(&mut page, &[50.]);
        near(
            number(&mut page, "parseFloat(getComputedStyle(box).width)"),
            80.,
        );
    });
}
