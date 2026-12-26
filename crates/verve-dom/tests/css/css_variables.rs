//! Custom properties through the cascade: inheritance, `initial`/`inherit`/`unset`, `var()`
//! with fallbacks, values set by script, and what `getComputedStyle` answers for them. The
//! benchmark at the end holds the cascade's cost on a page whose theme has hundreds of them,
//! as an app's stylesheet does.

use crate::common;
use crate::common::{Page, on_page, styled};
use verve_dom::Options;

#[test]
fn svg_stroke_defaults_and_baselines_survive_the_cascade() {
    on_page(|| {
        let mut page = styled(
            "svg { --join: round }",
            r#"<svg><path id="plain"/><g dominant-baseline="central" stroke-linecap="round">
               <text id="label" stroke-linecap="invalid" stroke-linejoin="var(--join)"
                     baseline-shift="-3" clip="rect(0px 2px 4px 6px)">A</text>
               </g></svg>"#,
        );
        for (name, value) in [
            ("stroke-linecap", "butt"),
            ("stroke-linejoin", "miter"),
            ("stroke-miterlimit", "4"),
            ("stroke-dasharray", "none"),
            ("text-anchor", "start"),
            ("dominant-baseline", "auto"),
        ] {
            assert_eq!(common::style(&mut page, "plain", name), value, "{name}");
        }
        for (name, value) in [
            ("stroke-linecap", "round"),
            ("stroke-linejoin", "round"),
            ("dominant-baseline", "central"),
            ("baseline-shift", "-3px"),
            ("clip", "rect(0px, 2px, 4px, 6px)"),
        ] {
            assert_eq!(common::style(&mut page, "label", name), value, "{name}");
        }
    });
}

#[test]
fn svg_presentation_attributes_cascade_and_resolve_custom_properties() {
    on_page(|| {
        let mut page = styled(
            "svg { --width: 5px } .override { stroke-width: 9px; marker-end: none }",
            r#"<svg><g stroke-width="var(--width)" fill="green" marker-end="url(#a)">
               <rect id="inherited"/><rect id="own" stroke-width="3" marker-end="url(#b)"/>
               <rect id="rule" class="override" stroke-width="var(--width)" marker-end="url(#b)"/>
               </g></svg><div id="html" stroke-width="8px"></div>"#,
        );
        assert_eq!(common::style(&mut page, "inherited", "stroke-width"), "5px");
        assert_eq!(
            common::style(&mut page, "inherited", "fill"),
            "rgb(0, 128, 0)"
        );
        assert_eq!(common::style(&mut page, "own", "stroke-width"), "3px");
        assert_eq!(common::style(&mut page, "rule", "stroke-width"), "9px");
        assert!(common::style(&mut page, "inherited", "marker-end").contains("#a"));
        assert!(common::style(&mut page, "own", "marker-end").contains("#b"));
        assert_eq!(common::style(&mut page, "rule", "marker-end"), "none");
        assert_eq!(common::style(&mut page, "html", "stroke-width"), "1px");
        page.eval("document.querySelector('svg').style.setProperty('--width', '7px')");
        assert_eq!(common::style(&mut page, "inherited", "stroke-width"), "7px");
    });
}

#[test]
fn custom_properties_inherit_reset_and_are_read_back() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        let got = page.eval(
            r#"
            (() => {
              const out = [];
              const css = (el, p) => getComputedStyle(el).getPropertyValue(p);
              const host = document.createElement('div');
              host.innerHTML = '<style>' +
                '.root { --size: 3px; --gap: calc(var(--size) * 2); --c: var(--size) solid; color: var(--tint, blue); }' +
                '.mid { --tint: red; }' +
                '.reset { --size: initial; }' +
                '.inh { --tint: inherit; }' +
                '.uns { --tint: unset; }' +
                '.own { --size: 9px; }' +
                '.w { width: var(--size); }' +
                '</style>' +
                '<div class="root" id="r"><div class="mid" id="m"><span id="leaf" class="w"> text <b id="deep">x</b></span>' +
                '<i class="reset w" id="rs"></i><i class="inh" id="ih"></i><i class="uns" id="un"></i><i class="own w" id="ow"></i></div>' +
                '<p id="plain"></p></div>';
              document.body.appendChild(host);
              const $ = (id) => document.getElementById(id);
              out.push('inherit-custom ' + css($('leaf'), '--size') + ',' + css($('deep'), '--size') + ',' + css($('plain'), '--tint') + '|');
              out.push('derived ' + css($('leaf'), '--gap') + ',' + css($('leaf'), '--c'));
              out.push('use ' + css($('leaf'), 'width') + ',' + css($('leaf'), 'color') + ',' + css($('plain'), 'color'));
              out.push('initial ' + JSON.stringify(css($('rs'), '--size')) + ',' + css($('rs'), 'width') + ',' + css($('rs'), '--gap'));
              out.push('inherit ' + css($('ih'), '--tint') + ',' + css($('ih'), 'color'));
              out.push('unset ' + css($('un'), '--tint') + ',' + css($('un'), 'color'));
              out.push('own ' + css($('ow'), '--size') + ',' + css($('ow'), 'width') + ',' + css($('ow'), '--gap'));
              const p = $('plain');
              p.style.setProperty('--x', ' 10px ');
              out.push('set ' + JSON.stringify(p.style.getPropertyValue('--x')) + ',' + JSON.stringify(css(p, '--x')));
              p.style.width = 'var(--x)';
              out.push('inline ' + css(p, 'width'));
              p.style.setProperty('--x', '20px');
              out.push('re ' + css(p, 'width'));
              p.style.removeProperty('--x');
              out.push('gone ' + JSON.stringify(css(p, '--x')) + ',' + css(p, 'width'));
              const kid = document.createElement('u'); p.appendChild(kid);
              p.style.setProperty('--y', '4px'); kid.style.height = 'var(--y, 1px)';
              out.push('kid ' + css(kid, '--y') + ',' + css(kid, 'height'));
              kid.style.setProperty('--y', 'var(--nope, 7px)');
              out.push('kidfb ' + css(kid, '--y') + ',' + css(kid, 'height'));
              p.style.setProperty('--y', '5px');
              out.push('change ' + css(kid, '--y'));
              host.remove();
              return out.join(' ; ');
            })()
            "#,
        );
        let want = [
            "inherit-custom 3px,3px,|",
            "derived calc(3px * 2),3px solid",
            "use 3px,rgb(0, 0, 255),rgb(0, 0, 255)",
            r#"initial "",auto,calc(3px * 2)"#,
            "inherit red,rgb(0, 0, 255)",
            "unset red,rgb(0, 0, 255)",
            "own 9px,9px,calc(3px * 2)",
            r#"set "10px","10px""#,
            "inline 10px",
            "re 20px",
            r#"gone "",auto"#,
            "kid 4px,4px",
            "kidfb 7px,7px",
            "change 7px",
        ]
        .join(" ; ");
        assert_eq!(got, want);
    });
}

/// Reads `property` of `#t` under each of `cases`, a declaration block apiece.
fn computed_under(page: &mut Page, property: &str, cases: &[&str]) -> Vec<String> {
    cases
        .iter()
        .map(|block| {
            page.eval(&format!(
                "(() => {{ const t = document.getElementById('t');
                   t.setAttribute('style', {block:?});
                   return getComputedStyle(t).getPropertyValue({property:?}); }})()"
            ))
        })
        .collect()
}

#[test]
fn a_value_that_a_var_cannot_make_is_unset_and_not_kept() {
    on_page(|| {
        let mut page = styled(
            ":root { --px: px; --n: 20; --len: 7px; --name: --len } p { color: blue }",
            "<p id=t></p>",
        );
        // Two tokens never make one, so `20` and `px` are no length; nor is `25%` a color.
        assert_eq!(
            computed_under(
                &mut page,
                "border-top-left-radius",
                &[
                    "border-top-left-radius: var(--n)var(--px)",
                    "border-top-left-radius: var(--len)",
                    "border-top-left-radius: var(--none, {4px})",
                    "border-top-left-radius: var(var(--name))",
                ],
            ),
            ["0px", "7px", "4px", "7px"]
        );
        assert_eq!(
            computed_under(
                &mut page,
                "background-color",
                &[
                    "background-color: red; background-color: var(--c); --c: 25%",
                    "background-color: red; background-color: var(--c); --c: lime",
                    // Not one that parses, so the declaration before it stands.
                    "background-color: red; background-color: var()",
                ],
            ),
            ["rgba(0, 0, 0, 0)", "rgb(0, 255, 0)", "rgb(255, 0, 0)"]
        );
    });
}

#[test]
fn a_css_wide_keyword_a_var_falls_back_to_is_that_keyword() {
    on_page(|| {
        let mut page = styled(
            "@property --r { syntax: '<color>'; inherits: false; initial-value: lime }
                     div { --i: red; --r: red; display: block; color: blue }
                     @layer a { #t { opacity: 0.25 } }
                     @layer b { #t { opacity: var(--none, revert-layer) } }",
            "<div><p id=t></p></div>",
        );
        assert_eq!(
            computed_under(
                &mut page,
                "color",
                &[
                    "color: red; color: var(--none, inherit)",
                    "color: var(--none, initial)",
                    "color: var(--i, black); --i: var(--none, initial)",
                    "color: var(--i, black); --i: var(--none, inherit)",
                    "color: var(--r); --r: initial",
                    "color: var(--r); --r: unset",
                    "color: var(--r); --r: inherit",
                ],
            ),
            [
                "rgb(0, 0, 255)",
                "rgb(0, 0, 0)",
                "rgb(0, 0, 0)",
                "rgb(255, 0, 0)",
                "rgb(0, 255, 0)",
                "rgb(0, 255, 0)",
                "rgb(255, 0, 0)",
            ]
        );
        assert_eq!(
            computed_under(&mut page, "display", &["display: var(--none, revert)"]),
            ["block"]
        );
        assert_eq!(computed_under(&mut page, "opacity", &[""]), ["0.25"]);
    });
}

#[test]
fn an_empty_custom_property_is_one_space() {
    on_page(|| {
        let mut page = styled("", "<p id=t style='--a:; --b: ; --: 1px'></p>");
        assert_eq!(
            page.eval(
                "(() => { const s = document.getElementById('t').style;
                   const out = [s.length, s.getPropertyValue('--a'), s.getPropertyValue('--b'), s.cssText];
                   s.setProperty('--a', '');
                   s.setProperty('--c', ' ');
                   out.push(s.cssText);
                   return JSON.stringify(out); })()"
            ),
            r#"[2," "," ","--a: ; --b: ;","--b: ; --c: ;"]"#
        );
    });
}

/// A page's theme declares hundreds of custom properties on one element and every node under
/// it inherits them: a layout read after a change must not cost a copy of them per node, per
/// step of the cascade. Held as a ratio against the same page with none, so it does not depend
/// on the machine. Not asserted: timings flake on a busy machine, so it is run on demand and
/// prints the ratio (a node's style still copies the inherited custom properties once, the
/// `Style` map holding them, which is about forty times a page without them).
#[test]
#[ignore = "timing benchmark, run on demand: cargo test -p verve-dom --test css_variables -- --ignored --nocapture"]
fn a_theme_of_many_custom_properties_costs_little_per_node() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        let got = page.eval(
            r#"
            (() => {
              const run = (props) => {
                const host = document.createElement('div');
                let decl = '';
                for (let i = 0; i < props; i++) decl += '--p' + i + ': ' + (i % 3 ? 'var(--p' + (i - 1) + ', 1px) 2px' : i + 'px') + ';';
                host.innerHTML = '<style>.root{' + decl + 'color:red} .a{width:var(--p0,1px)} .b{margin-left:3px}</style>';
                const root = document.createElement('div'); root.className = 'root';
                for (let i = 0; i < 20; i++) {
                  const row = document.createElement('div'); row.className = 'a';
                  for (let j = 0; j < 20; j++) { const c = document.createElement('span'); c.className = 'b'; c.textContent = 'x'; row.append(c); }
                  root.append(row);
                }
                host.append(root); document.body.append(host);
                root.clientWidth;
                const t0 = performance.now();
                for (let r = 0; r < 3; r++) { root.children[r].className = r % 2 ? 'a b' : 'a'; root.clientWidth; }
                const spent = performance.now() - t0;
                const last = getComputedStyle(root.children[3].children[3]).getPropertyValue('--p' + (props - 1));
                host.remove();
                return [spent, last];
              };
              const plain = run(0), themed = run(900);
              return plain[0] + "|" + themed[0] + "|" + themed[1];
            })()
            "#,
        );
        let parts: Vec<&str> = got.split('|').collect();
        let (plain, themed): (f64, f64) = (parts[0].parse().unwrap(), parts[1].parse().unwrap());
        // The last custom property is a chain of fallbacks that comes out as a few lengths.
        assert_eq!(parts[2], "897px 2px 2px");
        eprintln!(
            "custom-property theme: plain {plain:.0} ms, themed {themed:.0} ms, ratio {:.1}",
            themed / plain.max(1.)
        );
    });
}

/// A custom property is substituted where it is declared: a child that redeclares what a parent's
/// property read keeps the parent's computed value of it, and a cycle among a node's own
/// declarations makes only those invalid.
#[test]
fn an_inherited_custom_property_keeps_the_value_computed_on_its_parent() {
    on_page(|| {
        let mut page = common::styled(
            ".p { --b: 1px; --a: 2px; --c: var(--a) } \
             .k { --a: var(--b); --d: var(--a) } \
             .cyc { --x: var(--y); --y: var(--x); --ok: var(--b) } \
             .w { width: var(--c); height: var(--d, 9px) }",
            "<div class=p><div class='k w' id=k></div><div class=cyc id=cy></div></div>",
        );
        let css = |page: &mut Page, id: &str, p: &str| common::style(page, id, p);
        assert_eq!(css(&mut page, "k", "--a"), "1px");
        assert_eq!(css(&mut page, "k", "--c"), "2px");
        assert_eq!(css(&mut page, "k", "--d"), "1px");
        assert_eq!(css(&mut page, "k", "width"), "2px");
        assert_eq!(css(&mut page, "k", "height"), "1px");
        assert_eq!(css(&mut page, "cy", "--x"), "");
        assert_eq!(css(&mut page, "cy", "--y"), "");
        assert_eq!(css(&mut page, "cy", "--ok"), "1px");
        assert_eq!(css(&mut page, "cy", "--c"), "2px");
    });
}

/// Styles share the custom properties they inherit, and copy them only to change one: a child
/// that sets one, a grandchild under it, a sibling that does not, a change made to an ancestor
/// after the first style, and a value an element declares alone and then loses.
#[test]
fn custom_properties_shared_between_styles_stay_apart_when_one_changes() {
    on_page(|| {
        let mut page = common::styled(
            "#r { --a: 1px; --b: var(--a); --c: 3px } #m { --a: 2px } #g { --d: var(--a) } \
             #n { --c: initial } #u { --a: unset } #h { --a: inherit } \
             .w { width: var(--a); height: var(--b) }",
            "<div id=r class=w><div id=m class=w><div id=g class=w></div></div>\
             <div id=s class=w></div><div id=n class=w></div><div id=u></div><div id=h></div></div>",
        );
        let css = |page: &mut Page, id: &str, p: &str| common::style(page, id, p);
        for (id, a, b, c, d) in [
            ("r", "1px", "1px", "3px", ""),
            ("m", "2px", "1px", "3px", ""),
            ("g", "2px", "1px", "3px", "2px"),
            ("s", "1px", "1px", "3px", ""),
            ("n", "1px", "1px", "", ""),
            ("u", "1px", "1px", "3px", ""),
            ("h", "1px", "1px", "3px", ""),
        ] {
            assert_eq!(css(&mut page, id, "--a"), a, "--a of {id}");
            assert_eq!(css(&mut page, id, "--b"), b, "--b of {id}");
            assert_eq!(css(&mut page, id, "--c"), c, "--c of {id}");
            assert_eq!(css(&mut page, id, "--d"), d, "--d of {id}");
        }
        assert_eq!(css(&mut page, "g", "width"), "2px");
        assert_eq!(css(&mut page, "s", "height"), "1px");
        // A custom property changed on the ancestor after the first style.
        page.eval("document.getElementById('r').style.setProperty('--a', '9px')");
        for (id, a, b, width) in [
            ("r", "9px", "9px", "9px"),
            // `--b: var(--a)` is resolved on #r; m and g inherit its computed value, which follows
            // r's new --a (Chromium: 9px), not their own --a.
            ("m", "2px", "9px", "2px"),
            ("g", "2px", "9px", "2px"),
            ("s", "9px", "9px", "9px"),
            ("n", "9px", "9px", "9px"),
            ("u", "9px", "9px", "-"),
            ("h", "9px", "9px", "-"),
        ] {
            assert_eq!(css(&mut page, id, "--a"), a, "--a of {id} after");
            assert_eq!(css(&mut page, id, "--b"), b, "--b of {id} after");
            if width != "-" {
                assert_eq!(css(&mut page, id, "width"), width, "width of {id} after");
            }
        }
        // One an element declares alone, and then loses.
        page.eval("document.getElementById('s').style.setProperty('--own', '5px')");
        assert_eq!(css(&mut page, "s", "--own"), "5px");
        assert_eq!(css(&mut page, "r", "--own"), "");
        page.eval("document.getElementById('s').style.removeProperty('--own')");
        assert_eq!(css(&mut page, "s", "--own"), "");
        page.eval("document.getElementById('r').style.removeProperty('--a')");
        assert_eq!(css(&mut page, "s", "--a"), "1px");
        assert_eq!(css(&mut page, "g", "--d"), "2px");
    });
}

#[test]
fn logical_properties_compete_after_variable_driven_axes_are_computed() {
    on_page(|| {
        let mut page = common::styled(
            "#outer { writing-mode: vertical-lr } \
             #target { --mode: vertical-rl; --axis: var(--mode); --dir: rtl; \
                     writing-mode: var(--axis); direction: var(--dir); \
                     margin-block-start: 3px; margin-right: 7px; margin-inline-start: 5px }",
            "<div id=outer><div id=target></div></div>",
        );
        for (property, expected) in [
            ("margin-block-start", "7px"),
            ("margin-right", "7px"),
            ("margin-left", "0px"),
            ("margin-bottom", "5px"),
        ] {
            assert_eq!(common::style(&mut page, "target", property), expected);
        }
        page.eval("document.getElementById('target').style.setProperty('--mode', 'sideways-lr')");
        for (property, expected) in [
            ("margin-block-start", "3px"),
            ("margin-left", "3px"),
            ("margin-right", "7px"),
            ("margin-top", "5px"),
        ] {
            assert_eq!(common::style(&mut page, "target", property), expected);
        }
    });
}
