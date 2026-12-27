//! 先读增量页面，再在目标视口创建独立文档。对照页从未使用旧视口和旧规则索引。

mod common;

use common::{Page, on_page};
use verve_dom::Options;

fn page_at(css: &str, body: &str, viewport: (f32, f32)) -> Page {
    let mut page = Page::new(Options {
        viewport,
        ..Options::default()
    });
    let css = serde_json::to_string(css).expect("CSS string");
    let body = serde_json::to_string(body).expect("body string");
    page.eval(&format!(
        "document.head.innerHTML = '<style>' + {css} + '</style>';
         document.body.innerHTML = {body};"
    ));
    page
}

fn compare(page: &mut Page, fresh: &mut Page, read: &str, expected: &str) {
    let script = format!(
        "(() => {{
            const css = (id, part = '') => getComputedStyle(document.getElementById(id), part);
            return [{read}].join(',');
        }})()"
    );
    let incremental = page.eval(&script);
    let rebuilt = fresh.eval(&script);
    assert_eq!(rebuilt, expected, "cold cascade: {read}");
    assert_eq!(incremental, rebuilt, "incremental cascade: {read}");
    let stale = page.document.restyle_disagreements();
    assert!(stale.is_empty(), "other stale styles: {stale:?}");
    page.document.update();
}

fn resize(page: &mut Page, (w, h): (f32, f32)) {
    page.document.set_viewport(&mut page.runtime, w, h);
}

#[test]
fn deferred_notifications_union_disjoint_width_and_height_subjects() {
    on_page(|| {
        let css = "
            #a { width: 1px } #b { height: 2px } #c { left: 3px; position:relative }
            @media (min-width:700px) { #a { width:11px } }
            @media (min-height:600px) { #b { height:22px } }
            @media (min-width:900px) { #c { left:33px } }";
        let body = "<section><div id=a></div><div id=b></div></section><aside id=c></aside>";
        let mut page = page_at(css, body, (640., 500.));
        page.document.update();
        for (batch, expected) in [
            ([(720., 500.), (720., 620.), (920., 620.)], "11px,22px,33px"),
            ([(810., 620.), (650., 620.), (650., 580.)], "1px,2px,3px"),
            ([(920., 620.), (810., 620.), (810., 550.)], "11px,2px,3px"),
        ] {
            for size in batch {
                resize(&mut page, size);
            }
            compare(
                &mut page,
                &mut page_at(css, body, batch[2]),
                "css('a').width, css('b').height, css('c').left",
                expected,
            );
        }
    });
}

#[test]
fn same_value_inline_changes_install_and_remove_inherit_across_generations() {
    on_page(|| {
        let css = "section { width:21px }
                   @media (min-width:800px) { section { width:47px } }
                   #leaf { width:inherit }";
        let body = "<section><div id=mid style='width:21px'><div id=leaf></div></div></section>";
        let mut page = page_at(css, body, (650., 600.));
        page.document.update();
        // 两次写入均不改变当时的计算值，只改变下次父属性变化时的依赖。
        for (value, width, expected) in [
            ("inherit", 900., "47px,47px"),
            ("47px", 650., "47px,47px"),
            ("inherit", 650., "21px,21px"),
        ] {
            page.eval(&format!(
                "document.getElementById('mid').style.width='{value}'"
            ));
            page.document.update();
            resize(&mut page, (width, 600.));
            let current = body.replace("width:21px", &format!("width:{value}"));
            compare(
                &mut page,
                &mut page_at(css, &current, (width, 600.)),
                "css('mid').width, css('leaf').width",
                expected,
            );
        }
    });
}

#[test]
fn overriding_one_axis_keeps_the_other_background_position_inherited() {
    on_page(|| {
        let css = "
            section { background-position:1px 2px }
            @media (min-width:800px) { section { background-position:3px 4px } }
            #x { background-position:inherit; background-position-x:7px }
            #y { background-position:inherit; background-position-y:8px }";
        let body = "<section><div id=x></div><div id=y></div></section>";
        let mut page = page_at(css, body, (650., 600.));
        for (width, expected) in [
            (650., "7px 2px,1px 8px"),
            (900., "7px 4px,3px 8px"),
            (650., "7px 2px,1px 8px"),
        ] {
            resize(&mut page, (width, 600.));
            compare(
                &mut page,
                &mut page_at(css, body, (width, 600.)),
                "css('x').backgroundPosition, css('y').backgroundPosition",
                expected,
            );
        }
    });
}

#[test]
fn reparented_logical_inherit_follows_the_new_physical_side() {
    on_page(|| {
        let css = "
            #a { margin:0 22px 0 11px } #b { margin:0 44px 0 33px }
            @media (min-width:800px) { #b { margin-right:55px } }
            #child { margin-inline-start:inherit; margin-inline-end:0 }";
        let child = "<div id=child dir=rtl></div>";
        let before = format!("<div id=a>{child}</div><div id=b></div>");
        let after = format!("<div id=a></div><div id=b>{child}</div>");
        let mut page = page_at(css, &before, (640., 600.));
        page.document.update();
        page.eval("document.getElementById('b').append(document.getElementById('child'))");
        for (width, expected) in [(640., "0px,44px"), (900., "0px,55px"), (720., "0px,44px")] {
            resize(&mut page, (width, 600.));
            compare(
                &mut page,
                &mut page_at(css, &after, (width, 600.)),
                "css('child').marginLeft, css('child').marginRight",
                expected,
            );
        }
    });
}

#[test]
fn moving_a_query_subject_switches_named_containers_during_a_breakpoint() {
    on_page(|| {
        let css = "
            :root { --gap: 4px }
            @media (min-width:800px) { :root { --gap: 9px } }
            section { container-name: card; container-type:inline-size }
            #a { width: 250px } #b { width: 50vw }
            #item { width:1px; height:var(--gap) }
            @container card (min-width:400px) { #item { width:41px } }";
        let item = "<div><span id=item></span></div>";
        let before = format!("<section id=a>{item}</section><section id=b></section>");
        let after = format!("<section id=a></section><section id=b>{item}</section>");
        let mut page = page_at(css, &before, (900., 600.));
        page.document.update();
        resize(&mut page, (700., 600.));
        page.eval(
            "document.getElementById('b').append(document.getElementById('item').parentNode)",
        );
        for (width, expected) in [(900., "41px,9px"), (720., "1px,4px"), (800., "41px,9px")] {
            resize(&mut page, (width, 600.));
            compare(
                &mut page,
                &mut page_at(css, &after, (width, 600.)),
                "css('item').width, css('item').height",
                expected,
            );
        }
    });
}

#[test]
fn layer_rollback_restores_the_parent_dependency_alongside_the_value() {
    on_page(|| {
        let css = "
            section { width:21px }
            @media (min-width:800px) { section { width:47px } }
            @layer base { #child { width:inherit } }
            @layer theme { #child { width:17px } #child { width:revert-layer } }";
        let body = "<section><div id=child></div></section>";
        let mut page = page_at(css, body, (640., 600.));
        for (width, expected) in [(640., "21px"), (880., "47px"), (700., "21px")] {
            resize(&mut page, (width, 600.));
            compare(
                &mut page,
                &mut page_at(css, body, (width, 600.)),
                "css('child').width",
                expected,
            );
        }
    });
}

#[test]
fn renaming_a_style_container_reaches_through_unchanged_wrappers() {
    on_page(|| {
        let css = "
            section { --size: 3px }
            #child { width: 5px }
            @container card style(--size > 2px) { #child { width: 10px } }";
        let body = |name| {
            format!(
                "<section style='container-name:{name}'><div><div id=child></div></div></section>"
            )
        };
        let viewport = (720., 600.);
        let mut page = page_at(css, &body("other"), viewport);
        page.document.update();
        for (name, expected) in [("card", "10px"), ("other", "5px")] {
            // 只有名称变化，不伴随容器尺寸或自定义属性变化。
            page.eval(&format!(
                "document.querySelector('section').style.setProperty('container-name','{name}')"
            ));
            compare(
                &mut page,
                &mut page_at(css, &body(name), viewport),
                "css('child').width",
                expected,
            );
        }
    });
}
