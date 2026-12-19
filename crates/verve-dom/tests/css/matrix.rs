//! Modern CSS capability matrix & regression probes (`@layer`, `@container`, CSS Nesting,
//! `:has()`/`:is()`/`:where()`, `color-mix()` & CSS variables, `calc()`/`min()`/`max()`/`clamp()`,
//! logical properties, `<details>` hidden-content isolation, and unsupported at-rule degradation).

use crate::common::{on_page, style, styled};

#[test]
fn at_layer_cascade_priority_and_unlayered_override() {
    on_page(|| {
        let mut page = styled(
            r#"
            @layer reset, theme, overrides;
            @layer overrides { .item { margin-top: 12px; padding-top: 4px !important; } }
            @layer reset { #a.item { margin-top: 2px; padding-top: 10px !important; } }
            @layer theme {
                .item { margin-top: 8px; }
                @layer sub { #a.item { margin-top: 99px; } }
            }
            .unlayered { margin-top: 24px; }
            "#,
            r#"<div id="a" class="item">A</div><div id="b" class="item unlayered">B</div>"#,
        );
        // Later layer (`overrides`) wins over higher-specificity earlier layers (`reset`, `theme.sub`).
        assert_eq!(style(&mut page, "a", "margin-top"), "12px");
        // `!important` reverses layer priority so earlier `reset` beats `overrides`.
        assert_eq!(style(&mut page, "a", "padding-top"), "10px");
        // Unlayered author rule beats all normal layered rules.
        assert_eq!(style(&mut page, "b", "margin-top"), "24px");
        assert_eq!(page.console(), "");
    });
}

#[test]
fn at_container_named_size_queries_and_cqw_units() {
    on_page(|| {
        let mut page = styled(
            r#"
            .shell { container-type: inline-size; container-name: card; width: 420px; }
            .narrow { container-type: inline-size; container-name: card; width: 200px; }
            .probe { margin-top: 4px; width: 50cqw; }
            @container card (min-width: 300px) {
                .probe { margin-top: 20px; }
            }
            @container card (max-width: 250px) {
                .probe { margin-left: 15px; }
            }
            "#,
            r#"
            <div id="w" class="shell"><div id="p1" class="probe">wide</div></div>
            <div id="n" class="narrow"><div id="p2" class="probe">narrow</div></div>
            "#,
        );
        assert_eq!(style(&mut page, "p1", "margin-top"), "20px");
        assert_eq!(style(&mut page, "p1", "margin-left"), "0px");
        assert_eq!(style(&mut page, "p1", "width"), "210px");

        assert_eq!(style(&mut page, "p2", "margin-top"), "4px");
        assert_eq!(style(&mut page, "p2", "margin-left"), "15px");
        assert_eq!(style(&mut page, "p2", "width"), "100px");

        // Dynamically shrinking the container re-evaluates `@container` rules.
        page.eval("document.getElementById('w').style.width = '180px';");
        assert_eq!(style(&mut page, "p1", "margin-top"), "4px");
        assert_eq!(style(&mut page, "p1", "margin-left"), "15px");
    });
}

#[test]
fn css_nesting_explicit_ampersand_implicit_descendant_and_nested_at_rules() {
    on_page(|| {
        let mut page = styled(
            r#"
            .card {
                margin-top: 6px;
                & .title { padding-left: 10px; }
                .subtitle { padding-left: 14px; }
                &[data-active="1"] { margin-top: 18px; }
                @media (min-width: 1px) {
                    & .title { margin-bottom: 9px; }
                }
            }
            "#,
            r#"
            <div id="c1" class="card">
                <span id="t1" class="title">T</span>
                <span id="s1" class="subtitle">S</span>
            </div>
            <div id="c2" class="card" data-active="1">Active</div>
            "#,
        );
        assert_eq!(style(&mut page, "c1", "margin-top"), "6px");
        assert_eq!(style(&mut page, "c2", "margin-top"), "18px");
        assert_eq!(style(&mut page, "t1", "padding-left"), "10px");
        assert_eq!(style(&mut page, "t1", "margin-bottom"), "9px");
        assert_eq!(style(&mut page, "s1", "padding-left"), "14px");
    });
}

#[test]
fn has_is_where_pseudo_class_combinations_and_specificity() {
    on_page(|| {
        let mut page = styled(
            r#"
            :where(#x.box) { margin-top: 30px; }
            div { margin-top: 8px; }
            :is(#y, .low) { padding-left: 22px; }
            .box { padding-left: 5px; }
            .row { margin-bottom: 2px; }
            .row:has(> .badge) { margin-bottom: 16px; }
            .row:has(+ .divider) { margin-right: 12px; }
            "#,
            r#"
            <div id="x" class="box">zero specificity where</div>
            <div id="y" class="box">high specificity is</div>
            <div id="r1" class="row"><span class="badge">!</span></div>
            <div class="divider"></div>
            <div id="r2" class="row">plain</div>
            "#,
        );
        // `:where(#x.box)` has 0 specificity, so element selector `div` overrides it.
        assert_eq!(style(&mut page, "x", "margin-top"), "8px");
        // `:is(#y, .low)` takes the highest specificity (`#y`), beating `.box`.
        assert_eq!(style(&mut page, "y", "padding-left"), "22px");
        // `:has()` matches both child and adjacent-sibling relations.
        assert_eq!(style(&mut page, "r1", "margin-bottom"), "16px");
        assert_eq!(style(&mut page, "r1", "margin-right"), "12px");
        assert_eq!(style(&mut page, "r2", "margin-bottom"), "2px");
        assert_eq!(style(&mut page, "r2", "margin-right"), "0px");

        // Removing the child badge updates `:has()` match dynamically.
        page.eval("document.querySelector('#r1 .badge').remove();");
        assert_eq!(style(&mut page, "r1", "margin-bottom"), "2px");
    });
}

#[test]
fn color_mix_custom_properties_inheritance_and_fallbacks() {
    on_page(|| {
        let mut page = styled(
            r#"
            :root { --accent: rgb(255, 0, 0); --pad: 12px; }
            .wrap { --local: 20px; }
            #child {
                padding-top: var(--pad);
                padding-bottom: var(--missing, var(--local, 4px));
                padding-left: var(--unset-a, var(--unset-b, 7px));
                color: color-mix(in srgb, var(--accent) 50%, rgb(0, 0, 255));
                background-color: color-mix(in srgb, rgb(0, 255, 0) 25%, rgb(0, 0, 0));
            }
            "#,
            r#"<div class="wrap"><div id="child">mix</div></div>"#,
        );
        assert_eq!(style(&mut page, "child", "padding-top"), "12px");
        assert_eq!(style(&mut page, "child", "padding-bottom"), "20px");
        assert_eq!(style(&mut page, "child", "padding-left"), "7px");
        // CSS Color 4 serializes `color-mix(in srgb, ...)` as `color(srgb r g b)`.
        assert_eq!(style(&mut page, "child", "color"), "color(srgb 0.5 0 0.5)");
        assert_eq!(
            style(&mut page, "child", "background-color"),
            "color(srgb 0 0.25 0)"
        );

        // Updating inherited custom property updates dependent `color-mix()` value.
        page.eval("document.documentElement.style.setProperty('--accent', 'rgb(0, 255, 0)');");
        assert_eq!(style(&mut page, "child", "color"), "color(srgb 0 0.5 0.5)");
    });
}

#[test]
fn calc_min_max_clamp_math_functions() {
    on_page(|| {
        let mut page = styled(
            r#"
            :root { font-size: 16px; }
            #m {
                width: calc(2rem + 18px);
                height: min(120px, 5rem, 90px);
                margin-top: max(10px, 2rem, 18px);
                padding-left: clamp(10px, 4px, 50px);
                padding-right: clamp(10px, 24px, 50px);
                padding-bottom: clamp(10px, 80px, 50px);
            }
            "#,
            r#"<div id="m">math</div>"#,
        );
        assert_eq!(style(&mut page, "m", "width"), "50px");
        assert_eq!(style(&mut page, "m", "height"), "80px");
        assert_eq!(style(&mut page, "m", "margin-top"), "32px");
        assert_eq!(style(&mut page, "m", "padding-left"), "10px");
        assert_eq!(style(&mut page, "m", "padding-right"), "24px");
        assert_eq!(style(&mut page, "m", "padding-bottom"), "50px");
    });
}

#[test]
fn logical_properties_resolve_across_ltr_and_rtl() {
    on_page(|| {
        let mut page = styled(
            r#"
            .box {
                position: relative;
                margin-inline: 10px 25px;
                padding-block: 6px 14px;
                inset-inline: 4px 12px;
                border-inline-start: 3px solid rgb(0, 0, 0);
            }
            "#,
            r#"
            <div dir="ltr"><div id="ltr" class="box">L</div></div>
            <div dir="rtl"><div id="rtl" class="box">R</div></div>
            "#,
        );
        assert_eq!(style(&mut page, "ltr", "margin-left"), "10px");
        assert_eq!(style(&mut page, "ltr", "margin-right"), "25px");
        assert_eq!(style(&mut page, "ltr", "padding-top"), "6px");
        assert_eq!(style(&mut page, "ltr", "padding-bottom"), "14px");
        assert_eq!(style(&mut page, "ltr", "left"), "4px");
        assert_eq!(style(&mut page, "ltr", "right"), "12px");
        assert_eq!(style(&mut page, "ltr", "border-left-width"), "3px");
        assert_eq!(style(&mut page, "ltr", "border-right-width"), "0px");

        // In RTL, inline-start maps to physical right and inline-end to physical left.
        assert_eq!(style(&mut page, "rtl", "margin-right"), "10px");
        assert_eq!(style(&mut page, "rtl", "margin-left"), "25px");
        assert_eq!(style(&mut page, "rtl", "right"), "4px");
        assert_eq!(style(&mut page, "rtl", "left"), "12px");
        assert_eq!(style(&mut page, "rtl", "border-right-width"), "3px");
        assert_eq!(style(&mut page, "rtl", "border-left-width"), "0px");
    });
}

#[test]
fn closed_details_isolates_hidden_content_and_toggles_open_state() {
    on_page(|| {
        let mut page = styled(
            r#"
            details { margin-top: 4px; }
            details:open { margin-top: 20px; }
            details:not([open]) .secret { opacity: 0; }
            details[open] .secret { opacity: 1; }
            "#,
            r#"
            <details id="d">
                <summary id="sum">Toggle</summary>
                <p id="body" class="secret">Hidden body text</p>
            </details>
            "#,
        );
        assert_eq!(style(&mut page, "d", "margin-top"), "4px");
        assert_eq!(
            style(&mut page, "sum", "list-style-type"),
            "disclosure-closed"
        );
        assert_eq!(style(&mut page, "body", "opacity"), "0");
        // Closed `<details>` suppresses non-summary descendant text in `innerText`.
        let closed_text = page.eval("document.getElementById('d').innerText.trim()");
        assert_eq!(closed_text, "Toggle");

        // Opening `<details>` activates `:open`, updates disclosure marker, and exposes content.
        page.eval("document.getElementById('d').open = true;");
        assert_eq!(style(&mut page, "d", "margin-top"), "20px");
        assert_eq!(
            style(&mut page, "sum", "list-style-type"),
            "disclosure-open"
        );
        assert_eq!(style(&mut page, "body", "opacity"), "1");
        let open_text = page.eval("document.getElementById('d').innerText");
        assert!(
            open_text.contains("Hidden body text"),
            "open details should expose body text, got: {open_text:?}"
        );
    });
}

#[test]
fn unsupported_at_rules_and_feature_probes_degrade_safely() {
    on_page(|| {
        let mut page = styled(
            r#"
            @position-try --flip-block { top: 40px; }
            @counter-style thumbs { system: cyclic; symbols: "👍"; }
            @view-transition { navigation: auto; }
            #after { margin-top: 14px; }
            "#,
            r#"<div id="after">ok</div>"#,
        );
        // Unimplemented at-rules are skipped cleanly without breaking subsequent rules or logging errors.
        assert_eq!(style(&mut page, "after", "margin-top"), "14px");
        assert_eq!(page.console(), "");

        // `CSS.supports` reports supported modern CSS features and rejects invalid properties/values.
        let probe = page.eval(
            r#"JSON.stringify({
                grid: CSS.supports('display', 'grid'),
                vars: CSS.supports('--token', '10px'),
                has: CSS.supports('selector(:has(> span))'),
                bogusProp: CSS.supports('not-a-real-css-prop', '1px'),
                bogusVal: CSS.supports('display', 'definitely-invalid-display')
            })"#,
        );
        assert_eq!(
            probe,
            r#"{"grid":true,"vars":true,"has":true,"bogusProp":false,"bogusVal":false}"#
        );
    });
}
