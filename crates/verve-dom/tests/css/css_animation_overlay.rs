use super::{box_page, frames, near, number, on_page};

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
