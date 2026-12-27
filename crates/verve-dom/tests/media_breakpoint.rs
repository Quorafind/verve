//! 跨媒体断点后，脚本直接读取的样式与从头级联的结果必须一致。

mod common;

use common::{Page, on_page, styled};

fn check(page: &mut Page, width: f32, read: &str, expected: &str) {
    page.document.set_viewport(&mut page.runtime, width, 600.);
    // 先读取实际可见值，避免 update() 提前刷新缓存而掩盖旧值。
    let actual = page.eval(&format!(
        "(() => {{
            const css = (id, pseudo = '') => getComputedStyle(document.getElementById(id), pseudo);
            return [{read}].join(',');
        }})()"
    ));
    assert_eq!(actual, expected, "viewport width {width}");
    let stale = page.document.restyle_disagreements();
    assert!(stale.is_empty(), "viewport width {width}: {stale:?}");
    page.document.update();
}

#[test]
fn root_alias_updates_through_a_local_override_of_its_source() {
    on_page(|| {
        let mut page = styled(
            ":root { --gap: 12px; --alias: var(--gap) }
             @media (min-width: 800px) { :root { --gap: 24px } }
             body { font-size: var(--gap) }
             .local { --gap: 12px; font-size: 15px }
             .leaf { width: var(--gap); height: var(--alias) }",
            "<section><div class=leaf id=a></div></section>
             <section class=local><div class=leaf id=b></div></section>",
        );
        // 局部覆盖只截断 --gap 和字号。--alias 仍继承根节点已计算的值。
        let read = "css('a').width, css('a').fontSize,
                    css('b').width, css('b').height, css('b').fontSize";
        let narrow = "12px,12px,12px,12px,15px";
        check(&mut page, 799., read, narrow);
        check(&mut page, 800., read, "24px,24px,12px,24px,15px");
        check(&mut page, 799., read, narrow);
    });
}

#[test]
fn newly_defined_and_removed_variables_switch_nested_pseudo_fallbacks() {
    on_page(|| {
        let mut page = styled(
            "@media (min-width: 600px) { :root { --backup: 13px } }
             @media (min-width: 900px) { :root { --primary: 21px } }
             .item::before { content: 'x'; display: block;
                             width: var(--primary, var(--backup, 7px)) }",
            "<section><div><span id=a class=item></span>
             <span id=b class=item style='--backup: 18px'></span></div></section>",
        );
        let read = "css('a', '::before').width, css('b', '::before').width";
        check(&mut page, 500., read, "7px,18px");
        check(&mut page, 700., read, "13px,18px");
        check(&mut page, 950., read, "21px,21px");
        check(&mut page, 700., read, "13px,18px");
        check(&mut page, 500., read, "7px,18px");
    });
}

#[test]
fn revisiting_a_width_keeps_pending_reparenting_and_inline_writes() {
    on_page(|| {
        let mut page = styled(
            ":root { --gap: 10px }
             @media (min-width: 800px) { :root { --gap: 30px } }
             #local { --gap: 17px }
             .leaf { width: var(--gap) }",
            "<section id=local></section><section id=global>
             <div class=leaf id=a></div><div class=leaf id=b></div></section>",
        );
        let read = "css('a').width, css('b').width";
        check(&mut page, 640., read, "10px,10px");
        check(&mut page, 960., read, "30px,30px");
        // 在返回旧宽度前不读取样式，不能直接复用上次相同宽度的整棵树。
        page.eval(
            "document.getElementById('local').append(document.getElementById('a'));
             document.getElementById('b').style.setProperty('--gap', '30px');",
        );
        check(&mut page, 640., read, "17px,30px");
        page.eval(
            "document.getElementById('global').append(document.getElementById('a'));
             document.getElementById('b').style.removeProperty('--gap');",
        );
        check(&mut page, 960., read, "30px,30px");
        check(&mut page, 640., read, "10px,10px");
    });
}

#[test]
fn root_variable_used_only_in_a_container_style_condition() {
    on_page(|| {
        let mut page = styled(
            ":root { --size: 1px }
             @media (min-width: 900px) { :root { --size: 3px } }
             section { container-name: card }
             .leaf { width: 5px }
             @container card style(--size > 2px) { .leaf { width: 10px } }",
            "<section><div><span id=a class=leaf></span></div></section>",
        );
        let read = "css('a').width";
        check(&mut page, 800., read, "5px");
        check(&mut page, 1000., read, "10px");
        check(&mut page, 800., read, "5px");
    });
}

#[test]
fn root_variable_change_preserves_unmatched_container_size_dependencies() {
    on_page(|| {
        let mut page = styled(
            ":root { --theme: narrow }
             @media (min-width: 900px) { :root { --theme: wide } }
             section { container-type: inline-size; width: 50vw }
             .leaf { width: 5px }
             @container (min-width: 450px) { .leaf { width: 10px } }",
            "<section><div><span id=a class=leaf></span><span id=b class=leaf></span></div></section>",
        );
        let read = "css('a').width, css('b').width";
        check(&mut page, 800., read, "5px,5px");
        check(&mut page, 1000., read, "10px,10px");
        check(&mut page, 800., read, "5px,5px");
    });
}

#[test]
fn root_variable_changes_parent_width_inherited_through_a_var_fallback() {
    on_page(|| {
        let mut page = styled(
            ":root { --w: 10px }
             @media (min-width: 900px) { :root { --w: 30px } }
             section { width: var(--w) }
             #child { width: var(--missing, inherit) }",
            "<section><div id=child></div></section>",
        );
        let read = "css('child').width";
        check(&mut page, 800., read, "10px");
        check(&mut page, 1000., read, "30px");
        check(&mut page, 800., read, "10px");
    });
}

#[test]
fn local_media_rule_reaches_children_inheriting_through_a_var_fallback() {
    on_page(|| {
        let mut page = styled(
            "section { width: 10px }
             @media (min-width: 900px) { section { width: 30px } }
             #child { width: var(--missing, inherit) }",
            "<section><div id=child></div></section>",
        );
        let read = "css('child').width";
        check(&mut page, 800., read, "10px");
        check(&mut page, 1000., read, "30px");
        check(&mut page, 800., read, "10px");
    });
}

#[test]
fn local_media_rule_reaches_inline_inherit_fallback_without_stylesheet_readers() {
    on_page(|| {
        // 与样式表中的 inherit 用例分开，防止全局依赖标记掩盖内联读取。
        let mut page = styled(
            "section { width: 10px }
             @media (min-width: 900px) { section { width: 30px } }",
            "<section><div id=child style='width:var(--missing, inherit)'></div></section>",
        );
        let read = "css('child').width";
        check(&mut page, 800., read, "10px");
        check(&mut page, 1000., read, "30px");
        check(&mut page, 800., read, "10px");
    });
}
