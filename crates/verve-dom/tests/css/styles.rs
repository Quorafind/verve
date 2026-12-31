//! Styles: a `<style>` element's rules and inline styles cascading into computed style, with
//! `var()`, inheritance, `!important`, `:hover` from the input interface, `@media` following
//! the viewport — as the drawer reads them in a snapshot, and as `getComputedStyle` answers.

use crate::common::{Page, on_page};
use verve_dom::{LoadError, LoadRequest, LoadResult, Loader, Options, Pointer, Rect};

struct ScopeImportLoader;

impl Loader for ScopeImportLoader {
    fn fetch(&self, request: LoadRequest, done: Box<dyn FnOnce(LoadResult)>) {
        let (mime, body) = match request.url.path() {
            "/index.html" => (
                "text/html",
                b"<!doctype html><head><style id=head-sheet>@import url('/head.css') scope((html)) supports(display: grid) layer(theme);</style><script>window.headSaw = getComputedStyle(document.documentElement).getPropertyValue('--loaded').trim()</script></head><body><div id=implicit><style>@import url('/implicit.css') scope();</style><i class=x></i></div><i class=x id=outside></i></body>".to_vec(),
            ),
            "/head.css" => ("text/css", b"html { --loaded: yes; }".to_vec()),
            "/implicit.css" => ("text/css", b".x { --scoped: yes; }".to_vec()),
            _ => {
                done(LoadResult {
                    status: 404,
                    url: request.url,
                    mime: None,
                    headers: Vec::new(),
                    body: Err(LoadError {
                        code: -6,
                        description: "ERR_FILE_NOT_FOUND".into(),
                    }),
                });
                return;
            }
        };
        done(LoadResult {
            status: 200,
            url: request.url,
            mime: Some(mime.to_owned()),
            headers: Vec::new(),
            body: Ok(body),
        });
    }

    fn handles(&self, scheme: &str) -> bool {
        scheme == "app"
    }
}

#[test]
fn important_is_a_pair_of_tokens_in_sheets_and_inline_styles() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        assert_eq!(
            page.eval(
                r#"
                (() => {
                    const sheet = document.createElement('style');
                    sheet.textContent = `
                        p { color: lime ! ImPoRtAnT; --size: 17px !/**/important; }
                        #target { color: red; --size: 5px; width: var(--size) }
                    `;
                    document.head.append(sheet);
                    const target = document.createElement('p');
                    target.id = 'target';
                    document.body.append(target);
                    target.style.cssText = 'height: 9px !\t/**/IMPORTANT; height: 4px';
                    const computed = getComputedStyle(target);
                    const rule = sheet.sheet.cssRules[0].style;
                    return [computed.color, computed.width, computed.height,
                        rule.getPropertyPriority('color'), rule.getPropertyPriority('--size'),
                        target.style.getPropertyPriority('height')].join('|');
                })()
                "#
            ),
            "rgb(0, 255, 0)|17px|9px|important|important|important"
        );
    });
}

#[test]
fn priority_is_not_part_of_a_cssom_property_value() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        assert_eq!(
            page.eval(
                r#"
                (() => {
                    const style = document.createElement('div').style;
                    style.color = 'red';
                    style.color = 'lime ! important';
                    style.setProperty('--size', '10px');
                    style.setProperty('--size', '5px ! important');
                    style.setProperty('--size', '7px ! important extra');
                    style.setProperty('--size', '8px !');
                    style.setProperty('--cdo', '<!--');
                    style.content = '"!important"';
                    style.cssText += ' --escaped: a\\!important; --nested: fn(! important);';
                    return [style.color, style.getPropertyValue('--size'), style.content,
                        style.getPropertyPriority('--escaped'), style.getPropertyPriority('--nested'),
                        style.getPropertyValue('--escaped'), style.getPropertyValue('--nested'),
                        style.getPropertyValue('--cdo')].join('|');
                })()
                "#
            ),
            r#"red|10px|"!important"|||a\!important|fn(! important)|<!--"#
        );
    });
}

#[test]
fn adopted_stylesheet_list_keeps_its_identity_and_observes_mutations() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        assert_eq!(
            page.eval(
                r#"
                (() => {
                    const target = document.createElement('div');
                    target.id = 'adopted-target';
                    document.body.append(target);
                    const red = new CSSStyleSheet();
                    red.replaceSync('#adopted-target { color: red }');
                    const blue = new CSSStyleSheet();
                    blue.replaceSync('#adopted-target { color: blue }');
                    const sheets = document.adoptedStyleSheets;
                    document.adoptedStyleSheets = [red];
                    const same = sheets === document.adoptedStyleSheets;
                    const initial = getComputedStyle(target).color;
                    sheets.push(blue);
                    const pushed = getComputedStyle(target).color;
                    sheets.pop();
                    const popped = getComputedStyle(target).color;
                    return [same, initial, sheets.length, pushed, popped].join('|');
                })()
                "#
            ),
            "true|rgb(255, 0, 0)|1|rgb(0, 0, 255)|rgb(255, 0, 0)"
        );
    });
}

#[test]
fn adopted_stylesheet_indices_are_live_and_cannot_have_holes() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        assert_eq!(
            page.eval(
                r#"
                (() => {
                    const host = document.body.appendChild(document.createElement('div'));
                    const shadow = host.attachShadow({ mode: 'open' });
                    const target = shadow.appendChild(document.createElement('p'));
                    const color = () => getComputedStyle(target).color;
                    function make(value) {
                        const sheet = new CSSStyleSheet();
                        sheet.replaceSync(`p { color: ${value} }`);
                        return sheet;
                    }
                    const red = make('red'), blue = make('blue');
                    shadow.adoptedStyleSheets = new Set([red, blue]);
                    const sheets = shadow.adoptedStyleSheets;
                    const result = [Array.isArray(sheets), sheets.push === Array.prototype.push,
                                    Object.keys(sheets), color()];
                    Array.prototype.reverse.call(sheets);
                    result.push(color(), sheets.splice(0, 1)[0] === blue);
                    sheets[0] = blue;
                    result.push(color(), Reflect.set(sheets, '2', red),
                                Reflect.set(sheets, 'length', 3),
                                Reflect.defineProperty(sheets, '1', { value: red }),
                                Reflect.deleteProperty(sheets, '0'),
                                Reflect.defineProperty(sheets, 'length', { writable: false }),
                                Reflect.preventExtensions(sheets), color());
                    sheets.length = 1;
                    result.push(color(), Reflect.deleteProperty(sheets, '0'), sheets.length,
                                sheets === shadow.adoptedStyleSheets);
                    return result.join('|');
                })()
                "#
            ),
            "true|true|0,1|rgb(0, 0, 255)|rgb(255, 0, 0)|true|rgb(0, 0, 255)|false|false|\
             true|false|false|false|rgb(255, 0, 0)|rgb(0, 0, 255)|true|0|true"
        );
    });
}

#[test]
fn adopted_stylesheet_conversion_precedes_document_validation() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        assert_eq!(
            page.eval(
                r#"
                (() => {
                    const error = fn => { try { fn() } catch (err) { return err.name } };
                    const first = new CSSStyleSheet(), second = new CSSStyleSheet();
                    const style = document.head.appendChild(document.createElement('style'));
                    const sheets = document.adoptedStyleSheets;
                    sheets.push(first);
                    let closed = false;
                    function* input() { try { yield second; yield 42 } finally { closed = true } }
                    const result = [error(() => document.adoptedStyleSheets = input()), closed,
                                    sheets[0] === first, error(() => sheets.length = -1),
                                    error(() => sheets[0] = style.sheet), sheets[0] === first,
                                    error(() => document.adoptedStyleSheets = [second, style.sheet]),
                                    sheets[0] === second, sheets.length];
                    document.adoptedStyleSheets = sheets;
                    sheets.extra = 'kept';
                    result.push(sheets[0] === second, sheets.extra, error(() => sheets.push({})));
                    return result.join('|');
                })()
                "#
            ),
            "TypeError|true|true|RangeError|NotAllowedError|true|NotAllowedError|true|1|true|kept|TypeError"
        );
    });
}

#[test]
fn adopted_stylesheet_assignment_does_not_expose_backing_array_to_prototype_setters() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        assert_eq!(
            page.eval(
                r#"
                (() => {
                    let backing = null;
                    Object.defineProperty(Array.prototype, '1', {
                        configurable: true,
                        set(value) { backing = this; },
                    });
                    try {
                        document.adoptedStyleSheets = [
                            new CSSStyleSheet(),
                            new CSSStyleSheet(),
                        ];
                        return backing === null;
                    } finally {
                        delete Array.prototype['1'];
                        document.adoptedStyleSheets = [];
                    }
                })()
                "#
            ),
            "true"
        );
    });
}

#[test]
fn shadow_adoption_distinguishes_templates_from_other_documents() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        assert_eq!(
            page.eval(
                r#"
                (() => {
                    const template = document.createElement('template');
                    const nested = template.content.appendChild(document.createElement('template'));
                    const ancestor = document.createElement('article');
                    const host = ancestor.appendChild(document.createElement('span'));
                    const shadow = host.attachShadow({ mode: 'closed' });
                    const child = shadow.appendChild(document.createElement('i'));
                    const sheet = new CSSStyleSheet();
                    shadow.adoptedStyleSheets = [sheet];
                    const list = shadow.adoptedStyleSheets;
                    nested.content.appendChild(ancestor);
                    const result = [template.content.ownerDocument !== document,
                        template.content.ownerDocument === nested.content.ownerDocument,
                        child.ownerDocument === template.content.ownerDocument, list[0] === sheet];
                    document.body.appendChild(ancestor);
                    document.adoptNode(ancestor);
                    result.push(list.length);
                    const frame = document.body.appendChild(document.createElement('iframe'));
                    frame.contentDocument.adoptNode(ancestor);
                    result.push(list === shadow.adoptedStyleSheets, list.length);
                    list.push(new frame.contentWindow.CSSStyleSheet());
                    const fragment = frame.contentDocument.createDocumentFragment();
                    fragment.appendChild(ancestor);
                    result.push(list.length);
                    document.body.appendChild(fragment);
                    result.push(list.length, child.ownerDocument === document);
                    return result.join('|');
                })()
                "#
            ),
            "true|true|true|true|1|true|0|1|0|true"
        );
    });
}

#[test]
fn constructed_sheet_freezes_its_base_at_construction() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        assert_eq!(
            page.eval(
                r#"
                (() => {
                    const base = document.head.appendChild(document.createElement('base'));
                    base.href = 'https://example.test/assets/';
                    const sheet = new CSSStyleSheet({baseURL: '../css/'});
                    base.href = 'https://example.test/other/';
                    document.adoptedStyleSheets = [sheet];
                    sheet.insertRule('body { background-image:url(icon.png) }');
                    const result = [getComputedStyle(document.body).backgroundImage, sheet.href === null];
                    sheet.replaceSync('body { background-image:url(next.png) }');
                    result.push(getComputedStyle(document.body).backgroundImage);
                    try { new CSSStyleSheet({baseURL: 'https://example.test:bad/'}) }
                    catch (err) { result.push(err.name) }
                    return result.join('|');
                })()
                "#
            ),
            r#"url("https://example.test/css/icon.png")|true|url("https://example.test/css/next.png")|NotAllowedError"#
        );
    });
}

#[test]
fn constructed_sheets_cannot_cross_document_adoption() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        assert_eq!(
            page.eval(
                r#"
                (() => {
                    const frame = document.createElement('iframe');
                    document.body.append(frame);
                    const sheet = new frame.contentWindow.CSSStyleSheet();
                    try {
                        document.adoptedStyleSheets = [sheet];
                        return 'no error';
                    } catch (error) {
                        return error.name;
                    }
                })()
                "#
            ),
            "NotAllowedError"
        );
    });
}

#[test]
fn constructed_imports_do_not_start_resource_loads() {
    on_page(|| {
        let mut page = Page::new(Options {
            loader: Some(Box::new(ScopeImportLoader)),
            ..Options::default()
        });
        page.document
            .navigate_initial(&mut page.runtime, "app://scope.test/index.html");
        for _ in 0..100 {
            page.document.pump_loads(&mut page.runtime);
            if !page.document.is_loading() {
                break;
            }
        }
        page.clock.set(15.);
        page.eval(
            r#"
            performance.clearResourceTimings();
            const sheet = new CSSStyleSheet();
            sheet.replaceSync('@import "/head.css";');
            sheet.replace('@import "/head.css";');
            document.adoptedStyleSheets = [sheet];
            const link = document.createElement('link');
            link.rel = 'stylesheet';
            link.href = '/head.css';
            link.onload = () => window.atLoad = performance.getEntriesByType('resource');
            document.head.appendChild(link);
            "#,
        );
        page.clock.set(21.);
        page.document.pump_loads(&mut page.runtime);
        assert_eq!(
            page.eval(
                r#"
                (() => {
                    const entries = performance.getEntriesByName(link.href);
                    const entry = entries[0];
                    const result = [entries.length, entry === atLoad[0], entry.initiatorType,
                        entry.startTime, entry.duration, performance.getEntriesByType('mark').length];
                    const frame = document.body.appendChild(document.createElement('iframe'));
                    result.push(frame.contentWindow.performance.getEntries().length);
                    performance.clearResourceTimings();
                    result.push(performance.getEntries().length);
                    return result.join('|');
                })()
                "#
            ),
            "1|true|link|15|6|0|0|0"
        );
    });
}

#[test]
fn imported_stylesheets_keep_implicit_and_explicit_scope_boundaries() {
    on_page(|| {
        let mut page = Page::new(Options {
            loader: Some(Box::new(ScopeImportLoader)),
            ..Options::default()
        });
        page.document
            .navigate_initial(&mut page.runtime, "app://scope.test/index.html");
        for _ in 0..100 {
            page.document.pump_loads(&mut page.runtime);
            if !page.document.is_loading() {
                break;
            }
        }
        assert_eq!(
            page.eval(
                r#"
                [
                    window.headSaw,
                    getComputedStyle(document.querySelector('#implicit .x')).getPropertyValue('--scoped').trim(),
                    getComputedStyle(document.querySelector('#outside')).getPropertyValue('--scoped').trim(),
                    document.querySelector('#head-sheet').sheet.cssRules[0].cssText
                ].join('|')
                "#
            ),
            "yes|yes||@import url(\"/head.css\") layer(theme) supports(display: grid) scope((html));"
        );
    });
}

#[test]
fn review_relative_has_and_selector_backtracking() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        assert_eq!(page.eval(r#"
            (() => {
                const root = document.createElement('section');
                root.innerHTML = '<div id=a><p><span></span></p></div><a></a><b><i></i></b>';
                const outside = document.createElement('p');
                outside.innerHTML = '<div id=b><span></span></div>';
                root.append(outside);
                const a = root.querySelector('#a'), b = root.querySelector('#b');
                const out = [a.matches('div:has(> p span)'), b.matches('div:has(> p span)'),
                    root.querySelector('a').matches('a:has(+ b i)'), b.matches(':has(p span)')];
                try { root.querySelector(':has(:has(i))'); out.push(false); }
                catch (e) { out.push(e.name === 'SyntaxError'); }
                out.push(root.querySelector(':has(:is(:has(i)))') === null);
                out.push(root.querySelector(':has(:where(:has(i), span))') === a);
                out.push(CSS.supports('selector(:has(:is(:has(i), span)))'));
                root.innerHTML = '<b>'.repeat(80);
                out.push(root.querySelectorAll('b')[79].matches('x ' + Array(40).fill('b').join(' ')));
                return out.join('|');
            })()
        "#), "true|false|true|false|true|true|true|false|false");
    });
}

#[test]
fn review_variables_cycles_fallback_and_expansion_limit() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        assert_eq!(page.eval(r#"
            (() => {
                const p = document.createElement('div');
                p.style.cssText = '--a: var(--b); --b: var(--a); color: var(--a, red); --ok: ; width: var(--missing, 3px)';
                document.body.appendChild(p);
                const out = [getComputedStyle(p).color, getComputedStyle(p).width];
                p.style.cssText = '--a: var(--a) var(--a); color: var(--a, blue)';
                out.push(getComputedStyle(p).color);
                p.style.cssText = '--a: var(--missing, var(--a)); color: var(--a, green)';
                out.push(getComputedStyle(p).color);
                p.style.cssText = '--a: var(--b, var(--c)); --b: var(--a); --c: var(--b, red); --safe: var(--c, orange); color: var(--c, purple); background-color: var(--safe)';
                out.push(getComputedStyle(p).color, getComputedStyle(p).backgroundColor);
                let at = p;
                p.style.cssText = '--v0: x';
                for (let n = 1; n <= 24; n++) {
                    const next = document.createElement('div');
                    next.style.cssText = '--v' + n + ': var(--v' + (n-1) + ') var(--v' + (n-1) + ')';
                    at.appendChild(next); at = next;
                }
                at.style.color = 'var(--v24, purple)';
                out.push(getComputedStyle(at).color);
                return out.join('|');
            })()
        "#), "rgb(255, 0, 0)|3px|rgb(0, 0, 255)|rgb(0, 128, 0)|rgb(128, 0, 128)|rgb(255, 165, 0)|rgb(128, 0, 128)");
    });
}

#[test]
fn a_computed_style_has_the_properties_the_engine_knows_and_no_others() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        assert_eq!(
            page.eval(
                r#"
            (() => {
                const div = document.createElement('div');
                div.style.color = 'red';
                document.body.appendChild(div);
                const cs = getComputedStyle(div);
                const names = ['color', 'grid-template-columns', 'gridTemplateColumns', 'cssFloat',
                    'getPropertyValue', 'length', 'cssText', 'toString', 'no-such-property',
                    'noSuchProperty', '--custom', ''];
                const out = names.map(name => (name in cs) ? 1 : 0).join('');
                return [out, 0 in cs, cs.length + 1 in cs, cs[0] === cs.item(0)].join('|');
            })()
        "#
            ),
            "111111110000|true|false|true"
        );
    });
}

#[test]
fn the_font_shorthand_opens_into_its_longhands_after_var() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval(
            r#"
            document.head.innerHTML = `<style>
              :root { --type: 500 13px/20px "Segoe UI", sans-serif; }
              .scale { font: var(--type); }
              .later { font: italic 12px/18px mono; font-size: 20px; }
              .earlier { font-weight: 300; font: 14px serif; }
            </style>`;
            document.body.innerHTML = `
              <div id="scale" class="scale"><span id="child">child</span></div>
              <div id="later" class="later">later</div>
              <div id="earlier" class="earlier">earlier</div>`;
        "#,
        );
        let style = |page: &mut Page, id: &str, property: &str| {
            page.eval(&format!(
                "getComputedStyle(document.getElementById('{id}')).getPropertyValue('{property}')"
            ))
        };
        assert_eq!(style(&mut page, "scale", "font-size"), "13px");
        assert_eq!(style(&mut page, "scale", "line-height"), "20px");
        assert_eq!(style(&mut page, "scale", "font-weight"), "500");
        assert_eq!(
            style(&mut page, "scale", "font-family"),
            "\"Segoe UI\", sans-serif"
        );
        // 简写设置的长属性正常继承，简写之后的长属性优先，之前的则重置。
        assert_eq!(style(&mut page, "child", "font-size"), "13px");
        assert_eq!(style(&mut page, "child", "font-weight"), "500");
        assert_eq!(style(&mut page, "later", "font-size"), "20px");
        assert_eq!(style(&mut page, "later", "font-style"), "italic");
        assert_eq!(style(&mut page, "earlier", "font-weight"), "400");
        assert_eq!(style(&mut page, "earlier", "font-size"), "14px");
        let snapshot = page.document.update().snapshot;
        assert_eq!(
            snapshot.style(page.find("#scale"), "font-size"),
            Some("13px")
        );
        assert_eq!(page.console(), "");
    });
}

#[test]
fn review_stylesheets_and_sibling_indices_remain_fresh() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        assert_eq!(
            page.eval(
                r#"
            (() => {
                for (let n = 0; n < 1000; n++) {
                    const style = document.createElement('style');
                    style.textContent = '#target { color: red }';
                    document.head.appendChild(style);
                }
                document.body.innerHTML = '<div id=target></div>';
                const target = document.getElementById('target');
                for (let n = 0; n < 20; n++) {
                    if (getComputedStyle(target).color !== 'rgb(255, 0, 0)') throw Error('stale style cache');
                }
                const last = document.head.lastChild;
                last.firstChild.data = '#target { color: blue }';
                const out = [getComputedStyle(target).color];
                document.head.prepend(last);
                out.push(getComputedStyle(target).color);
                target.innerHTML = '<i class=ok></i>'.repeat(4000);
                out.push(target.querySelectorAll('x ~ i').length);
                out.push(target.querySelectorAll(':nth-child(2n of .ok)').length);
                return out.join('|');
            })()
        "#
            ),
            "rgb(0, 0, 255)|rgb(255, 0, 0)|0|2000"
        );
    });
}

const PAGE: &str = r#"
document.head.innerHTML = `<style>
  :root { --accent: rgb(0, 128, 0); --pad: 6px; }
  .card { color: var(--accent); padding: var(--pad) calc(2 * var(--pad)); font-size: 14px; border: 1px solid var(--missing, blue); }
  .card .title { font-weight: bold; }
  .card > p:hover { color: rgb(255, 0, 0); }
  .loud { color: purple !important; }
  @media (max-width: 600px) { .card { font-size: 12px; } }
  #main.card { margin: 0 auto; }
</style>`;
document.body.innerHTML = `
  <section id="main" class="card">
    <h2 class="title">Title <span id="deep">deep</span></h2>
    <p id="para">text</p>
    <p id="inline" style="color: orange">inline</p>
    <p id="loud" class="loud" style="color: orange">loud</p>
  </section>`;
"#;

#[test]
fn rules_inline_styles_and_inheritance_cascade_into_computed_style() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval(PAGE);
        let snapshot = page.document.update().snapshot;
        let main = page.find("#main");
        let deep = page.find("#deep");
        let inline = page.find("#inline");
        let loud = page.find("#loud");
        // `var()`, with its fallback, and the shorthands opened up.
        assert_eq!(snapshot.style(main, "color"), Some("rgb(0, 128, 0)"));
        assert_eq!(snapshot.style(main, "padding-top"), Some("6px"));
        assert_eq!(snapshot.style(main, "padding-left"), Some("12px"));
        assert_eq!(
            snapshot.style(main, "border-top-color"),
            Some("rgb(0, 0, 255)")
        );
        assert_eq!(snapshot.style(main, "margin-left"), Some("auto"));
        // Inherited down two levels; a property that does not inherit is not.
        assert_eq!(snapshot.style(deep, "color"), Some("rgb(0, 128, 0)"));
        // A relative size computed to pixels before it is inherited: the heading's 1.5em of 14px.
        assert_eq!(snapshot.style(deep, "font-size"), Some("21px"));
        assert_eq!(snapshot.style(deep, "font-weight"), Some("700"));
        assert_eq!(snapshot.style(deep, "padding-top"), None);
        // The user agent's own sheet under the page's.
        assert_eq!(snapshot.style(main, "display"), Some("block"));
        assert_eq!(snapshot.style(deep, "display"), None);
        // The inline style over every rule; an important rule over the inline style.
        assert_eq!(snapshot.style(inline, "color"), Some("rgb(255, 165, 0)"));
        assert_eq!(snapshot.style(loud, "color"), Some("rgb(128, 0, 128)"));
        // getComputedStyle answers the same, with initial values for what nothing set.
        assert_eq!(
            page.eval("(() => { const s = getComputedStyle(document.getElementById('deep')); return [s.color, s.fontSize, s.display, s.getPropertyValue('--accent'), s.position].join('|') })()"),
            "rgb(0, 128, 0)|21px|inline|rgb(0, 128, 0)|static"
        );
        assert_eq!(page.console(), "");
    });
}

#[test]
fn hover_from_the_pointer_and_media_from_the_viewport_restyle() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval(PAGE);
        let para = page.find("#para");
        page.document
            .set_layout(&mut page.runtime, [(para, Rect::new(0., 100., 300., 20.))]);
        let update = page.document.update();
        assert!(update.changes.restyled_all);
        assert_eq!(update.snapshot.style(para, "color"), Some("rgb(0, 128, 0)"));
        assert!(page.document.hover_sensitive(para));
        // The pointer onto it: `:hover` applies, and only what changed is restyled.
        page.document.pointer_move(
            &mut page.runtime,
            &Pointer {
                x: 10.,
                y: 110.,
                ..Pointer::default()
            },
        );
        let update = page.document.update();
        assert_eq!(update.snapshot.style(para, "color"), Some("rgb(255, 0, 0)"));
        assert!(
            update.changes.restyled.contains(&para),
            "{:?}",
            update.changes
        );
        assert!(!update.changes.restyled_all);
        assert_eq!(
            page.eval("getComputedStyle(document.getElementById('para')).color"),
            "rgb(255, 0, 0)"
        );
        page.document.pointer_leave(&mut page.runtime);
        let update = page.document.update();
        assert_eq!(update.snapshot.style(para, "color"), Some("rgb(0, 128, 0)"));
        // A narrower viewport: the `@media` rule applies, and `matchMedia` hears it.
        page.eval("globalThis.heard = []; matchMedia('(max-width: 600px)').addEventListener('change', (e) => heard.push(e.matches))");
        let main = page.find("#main");
        page.document.set_viewport(&mut page.runtime, 500., 800.);
        let update = page.document.update();
        assert_eq!(update.snapshot.style(main, "font-size"), Some("12px"));
        assert_eq!(page.eval("heard.join(',') + ' ' + innerWidth"), "true 500");
        // Viewport units in a query are of this viewport.
        assert_eq!(
            page.eval(
                "['(width: 100vw)', '(width: 100vi)', '(max-width: 60vw)', '(height: 100vb)'] \
                 .map((q) => matchMedia(q).matches).join()"
            ),
            "true,true,false,true"
        );
        // A sheet added later restyles what it matches.
        page.eval("const s = document.createElement('style'); s.textContent = '#para { text-decoration: underline }'; document.head.append(s)");
        let update = page.document.update();
        assert_eq!(
            update.snapshot.style(para, "text-decoration"),
            Some("underline")
        );
        // And one the embedder adds, under the page's: what the page says too stays the page's.
        page.document.set_stylesheet(
            "theme",
            ":root { --accent: rgb(1, 2, 3) } #para { text-decoration: none; letter-spacing: 1px }",
        );
        let update = page.document.update();
        assert_eq!(update.snapshot.style(para, "color"), Some("rgb(0, 128, 0)"));
        assert_eq!(
            update.snapshot.style(para, "text-decoration"),
            Some("underline")
        );
        assert_eq!(update.snapshot.style(para, "letter-spacing"), Some("1px"));
        assert_eq!(page.console(), "");
    });
}

#[test]
fn a_change_dirties_only_its_partition_and_restyles_only_its_subtree() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval(PAGE);
        page.eval(
            "document.body.insertAdjacentHTML('beforeend', '<aside id=side><b>x</b></aside>')",
        );
        let main = page.find("#main");
        let side = page.find("#side");
        page.document.set_partition(main, true);
        page.document.set_partition(side, true);
        page.document.update();
        page.eval("document.getElementById('deep').textContent = 'changed'");
        let changes = page.document.update().changes;
        assert_eq!(changes.partitions, vec![main]);
        assert!(page.document.update().changes.is_empty());
        page.eval("document.querySelector('#side b').classList.add('on')");
        let changes = page.document.update().changes;
        assert_eq!(changes.partitions, vec![side]);
        assert!(!changes.restyled.contains(&main));
    });
}

/// The shape of what Tailwind v4 compiles to: a theme layer of variables, a base reset, and a
/// layer of utilities — `groups` of each of ten kinds, with `calc()` spacing, `oklch()`
/// colors, hover variants and a media query — so a page that uses a few of them in its markup
/// is cascaded against `10 * groups` rules.
fn tailwind_sheet(groups: usize) -> String {
    let mut css = String::from(
        "@layer theme, base, components, utilities;
         @layer theme { :root { --spacing: 0.25rem; --font-sans: ui-sans-serif, system-ui;
           --color-brand: oklch(63.7% 0.237 25.331); } }
         @layer base { *, ::before, ::after { box-sizing: border-box; border: 0 solid }
           h1, h2, h3 { font-size: inherit; font-weight: inherit } p, h1 { margin: 0 } }
         @layer utilities {\n",
    );
    for i in 0..groups {
        css.push_str(&format!(
            ".p-{i} {{ padding: calc(var(--spacing) * {i}) }}
             .m-{i} {{ margin: calc(var(--spacing) * {i}) }}
             .w-{i} {{ width: calc(var(--spacing) * {i}) }}
             .h-{i} {{ height: calc(var(--spacing) * {i}) }}
             .gap-{i} {{ gap: calc(var(--spacing) * {i}) }}
             .text-c{i} {{ color: oklch(63.7% 0.237 {}) }}
             .bg-c{i} {{ background-color: rgb({} 10 20 / 50%) }}
             .border-c{i} {{ border-color: var(--color-brand) }}
             .hover\\:bg-c{i}:hover {{ background-color: color-mix(in oklab, var(--color-brand) 50%, transparent) }}
             @media (min-width: 768px) {{ .md\\:p-{i} {{ padding: calc(var(--spacing) * {i} + 1px) }} }}\n",
            i % 360,
            i % 256,
        ));
    }
    css.push('}');
    css
}

/// `count` elements in sections, each with seven of the sheet's classes.
fn tailwind_markup(count: usize, groups: usize) -> String {
    let class = |n: usize| {
        let at = |k: usize| (n * 7 + k * 13) % groups;
        format!(
            "p-{} m-{} w-{} text-c{} bg-c{} hover:bg-c{} md:p-{}",
            at(1),
            at(2),
            at(3),
            at(4),
            at(5),
            at(6),
            at(7)
        )
    };
    let mut html = String::new();
    let mut made = 0;
    while made < count {
        html.push_str(&format!("<section class=\"{}\">", class(made)));
        made += 1;
        for _ in 0..33 {
            html.push_str(&format!(
                "<div class=\"{}\"><span class=\"{}\">t</span></div>",
                class(made),
                class(made + 1)
            ));
            made += 2;
        }
        html.push_str("</section>");
    }
    html
}

#[test]
#[ignore = "a benchmark: cargo test -p verve-dom --test css -- --ignored --nocapture"]
fn cascading_five_thousand_nodes_under_a_tailwind_sheet() {
    use std::time::Instant;
    use verve_dom::Environment;
    use verve_dom::css::{Computed, Origin, Sheet, Styler, USER_AGENT_SHEET};
    on_page(|| {
        let groups = 400;
        let mut page = Page::new(Options::default());
        let markup = serde_json::to_string(&tailwind_markup(5000, groups)).expect("a string");
        page.eval(&format!("document.body.innerHTML = {markup}"));
        let css = tailwind_sheet(groups);
        // What a drawer waits for: the first update of the page, and one after 500 elements
        // changed class.
        page.document.set_stylesheet("tailwind", &css);
        let started = Instant::now();
        page.document.update();
        let first = started.elapsed().as_secs_f64() * 1000.;
        page.eval("document.querySelectorAll('span').forEach((n, i) => { if (i < 500) n.classList.add('p-1'); })");
        let started = Instant::now();
        page.document.update();
        let restyle = started.elapsed().as_secs_f64() * 1000.;
        eprintln!("update: first {first:.0} ms, 500 elements restyled {restyle:.0} ms");
        let dom = page.document.dom();
        let nodes = dom.len();
        // The best of `runs`, in milliseconds.
        fn best(runs: usize, mut work: impl FnMut()) -> f64 {
            (0..runs)
                .map(|_| {
                    let start = Instant::now();
                    work();
                    start.elapsed().as_secs_f64() * 1000.
                })
                .fold(f64::INFINITY, f64::min)
        }
        let parse = best(3, || {
            Sheet::parse(&css);
        });
        let user_agent = Sheet::parse(USER_AGENT_SHEET);
        let author = Sheet::parse(&css);
        let env = Environment::default();
        let sheets = [
            (Origin::UserAgent, &user_agent, dom.document),
            (Origin::Author, &author, dom.document),
        ];
        let index = best(3, || {
            Styler::new(&sheets, &env);
        });
        let styler = Styler::new(&sheets, &env);
        let cascade = best(5, || {
            Computed::cascade(&dom, &styler);
        });
        eprintln!(
            "{nodes} nodes, {} rules: parse {parse:.0} ms, index {index:.0} ms, cascade {cascade:.0} ms",
            author.len()
        );
    });
}

// Observed in Electron 39.8.10 (Chromium 142): a CSS-wide keyword on `background` is the keyword
// on each longhand, and `background: var()` is read once the variable is.
#[test]
fn background_keywords_and_variables_reach_every_longhand() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        assert_eq!(
            page.eval(
                r#"
            (() => {
                document.head.innerHTML = '<style>'
                    + '.u{background-image:url(x.png);background-size:10px 5px;background-repeat:no-repeat}'
                    + '.i{background:initial} .k{background:unset}'
                    + '.p{background-image:url(y.png);background-size:7px 3px} .c{background:inherit}'
                    + '.v{--c:red;background:var(--c)}'
                    + '.w{--bg:url(x.png) no-repeat center / 10px 5px;background:var(--bg)}</style>';
                document.body.innerHTML = '<div class="u i" id="a"></div><div class="u k" id="k"></div>'
                    + '<div class="p"><div class="c" id="c"></div></div><div class="v" id="v"></div><div class="w" id="w"></div>';
                const names = ['background-image', 'background-size', 'background-position',
                    'background-repeat', 'background-origin', 'background-clip'];
                const look = (id) => {
                    const style = getComputedStyle(document.getElementById(id));
                    return names.map((name) => style.getPropertyValue(name));
                };
                const initial = 'none,auto,0% 0%,repeat,padding-box,border-box';
                const w = look('w');
                const c = look('c');
                return [
                    look('a').join() === initial, look('k').join() === initial,
                    c[0].includes('y.png') && c[1] === '7px 3px',
                    look('v').join() === initial,
                    getComputedStyle(document.getElementById('v')).backgroundColor === 'rgb(255, 0, 0)',
                    w[0].includes('x.png'), w[1] === '10px 5px', w[3] === 'no-repeat',
                ].join();
            })()
        "#
            ),
            "true,true,true,true,true,true,true,true"
        );
    });
}

#[test]
fn the_webkit_mask_names_are_the_standard_ones_and_mask_opens_into_longhands() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        assert_eq!(
            page.eval(
                r#"
            (() => {
                const p = document.createElement('div');
                document.body.appendChild(p);
                const get = (name) => getComputedStyle(p).getPropertyValue(name);
                p.style.cssText = '-webkit-mask-image: none; mask-image: url(x.svg); -webkit-mask-size: 30px; mask-repeat: no-repeat';
                const out = [get('mask-image') === get('-webkit-mask-image'), get('-webkit-mask-image').includes('x.svg'),
                    get('mask-size'), get('-webkit-mask-repeat'), get('mask-origin'), get('mask-composite'), get('mask-mode')];
                p.style.cssText = 'mask-image: url(x.svg); -webkit-mask-image: none';
                out.push(get('mask-image'));
                p.style.cssText = '-webkit-mask: url(y.svg) 5px 5px / 30px no-repeat, linear-gradient(red, blue) subtract';
                out.push(get('mask-position'), get('mask-size'), get('mask-repeat'), get('mask-composite'), get('-webkit-mask-composite'));
                return out.join('|');
            })()
        "#
            ),
            "true|true|30px|no-repeat|border-box|add|match-source|none|5px 5px, 0% 0%|30px, auto|no-repeat, repeat|add, subtract|add, subtract"
        );
    });
}

#[test]
fn empty_style_elements_do_not_force_full_restyle_and_later_rules_apply() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval(
            "document.head.innerHTML = '<style>.box { color: rgb(1, 2, 3); }</style>';\
             document.body.innerHTML = '<div id=\"b\" class=\"box\"></div>';",
        );
        assert!(page.document.update().changes.restyled_all);

        // Inserting an empty or comment-only `<style>` must not force a full restyle.
        page.eval(
            "const s = document.createElement('style'); s.id = 'dyn'; document.head.appendChild(s);\
             const c = document.createElement('style'); c.textContent = '/* only comment */'; document.head.appendChild(c);",
        );
        assert!(!page.document.update().changes.restyled_all);
        assert!(page.document.restyle_disagreements().is_empty());

        // Populating the previously empty `<style>` must apply its rules, and clearing restores them.
        page.eval("document.getElementById('dyn').textContent = '.box { color: rgb(9, 8, 7); }';");
        assert!(page.document.update().changes.restyled_all);
        assert_eq!(
            page.eval("getComputedStyle(document.getElementById('b')).color"),
            "rgb(9, 8, 7)"
        );
        page.eval("document.getElementById('dyn').textContent = '';");
        assert!(page.document.update().changes.restyled_all);
        assert_eq!(
            page.eval("getComputedStyle(document.getElementById('b')).color"),
            "rgb(1, 2, 3)"
        );
        assert!(page.document.restyle_disagreements().is_empty());
    });
}

#[test]
fn reduced_motion_matches_css_and_script_without_resize_or_duplicate_events() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval(
            r#"document.head.innerHTML = '<style>body { color: rgb(1, 2, 3) } @media (prefers-reduced-motion: reduce) { body { color: rgb(4, 5, 6) } }</style>';
               window.changes = [];
               window.motion = matchMedia('(prefers-reduced-motion)');
               motion.addEventListener('change', e => changes.push(e.matches));
               window.addEventListener('resize', () => changes.push('resize'));"#,
        );
        let report = "[motion.matches, matchMedia('(prefers-reduced-motion: no-preference)').matches, matchMedia('(prefers-reduced-motion: bogus)').matches, getComputedStyle(document.body).color, changes.join('/')].join('|')";
        assert_eq!(page.eval(report), "false|true|false|rgb(1, 2, 3)|");
        page.document.set_reduced_motion(&mut page.runtime, true);
        page.document.set_reduced_motion(&mut page.runtime, true);
        assert_eq!(page.eval(report), "true|false|false|rgb(4, 5, 6)|true");
        page.document.set_reduced_motion(&mut page.runtime, false);
        assert_eq!(
            page.eval(report),
            "false|true|false|rgb(1, 2, 3)|true/false"
        );
    });
}

#[test]
fn viewport_and_color_scheme_skip_full_restyle_when_unused_and_recompute_when_used() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval(
            "document.head.innerHTML = '<style>\
               .box { width: 100px; color: rgb(1, 2, 3); }\
               @media (max-width: 400px) { .box { color: rgb(4, 5, 6); } }\
             </style>';\
             document.body.innerHTML = '<div id=\"b\" class=\"box\"></div>';",
        );
        page.document.update();

        // Resizing without crossing the 400px `@media` threshold or resolving viewport units
        // must not force a full restyle.
        page.document.set_viewport(&mut page.runtime, 1000., 700.);
        assert!(!page.document.update().changes.restyled_all);

        // Switching color scheme when no `prefers-color-scheme` rule flips must skip full restyle.
        page.document.set_color_scheme(&mut page.runtime, true);
        assert!(!page.document.update().changes.restyled_all);

        // 只有 .box 的规则翻转，进入和退出断点都应准确重算它。
        let target = page.find("#b");
        page.document.set_viewport(&mut page.runtime, 350., 700.);
        let changes = page.document.update().changes;
        assert!(!changes.restyled_all);
        assert_eq!(changes.restyled, [target]);
        assert_eq!(
            page.eval("getComputedStyle(document.getElementById('b')).color"),
            "rgb(4, 5, 6)"
        );

        // A `calc()` using viewport units must trigger recomputation on subsequent viewport changes.
        page.eval("document.getElementById('b').style.width = 'calc(50vw + 10px)';");
        page.document.update();
        assert_eq!(
            page.eval("getComputedStyle(document.getElementById('b')).width"),
            "185px"
        );
        page.document.set_viewport(&mut page.runtime, 600., 700.);
        let changes = page.document.update().changes;
        assert!(!changes.restyled_all);
        assert_eq!(changes.restyled, [target]);
        assert_eq!(
            page.eval("getComputedStyle(document.getElementById('b')).color"),
            "rgb(1, 2, 3)"
        );
        assert_eq!(
            page.eval("getComputedStyle(document.getElementById('b')).width"),
            "310px"
        );
        assert!(page.document.restyle_disagreements().is_empty());
    });
}

#[test]
fn bucket_keys_hover_granularity_and_chains_match_oracle() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval(
            "document.head.innerHTML = '<style>\
               :root { --accent: rgb(10, 20, 30); }\
               [data-flag] { padding-left: 4px; }\
               [lang|=\"en\"] { padding-right: 6px; }\
               [data-mode=\"Dark\" i] { margin-top: 8px; }\
               .common { color: rgb(1, 1, 1); }\
               .common.rare { color: var(--accent); }\
               .plain, .btn:hover { background-color: rgb(2, 3, 4); }\
               .a .b .c > .d { margin-bottom: 12px; }\
               .lead + .mid ~ .tail { margin-left: 14px; }\
             </style>';\
             document.body.innerHTML = '<div id=\"p\" class=\"plain\"></div>\
               <button id=\"btn\" class=\"btn\"></button>\
               <div id=\"m\" class=\"common common rare\" data-flag lang=\"en-US\" data-mode=\"dark\"></div>\
               <div class=\"a\"><section><div class=\"b\"><article><div class=\"c\"><span id=\"d\" class=\"d\"></span></div></article></div></section></div>\
               <div class=\"lead\"></div><div class=\"mid\"></div><div id=\"t\" class=\"tail\"></div>';",
        );
        page.document.update();
        assert_eq!(
            page.eval(
                "(() => {\
                   const m = getComputedStyle(document.getElementById('m'));\
                   const d = getComputedStyle(document.getElementById('d'));\
                   const t = getComputedStyle(document.getElementById('t'));\
                   return [m.color, m.paddingLeft, m.paddingRight, m.marginTop, d.marginBottom, t.marginLeft].join('|');\
                 })()"
            ),
            "rgb(10, 20, 30)|4px|6px|8px|12px|14px"
        );
        // Selector-level pointer tracking: `.plain` in `.plain, .btn:hover` is not hover-sensitive.
        let dom = page.document.dom();
        let plain = dom.query(dom.body, "#p").expect("#p");
        let btn = dom.query(dom.body, "#btn").expect("#btn");
        drop(dom);
        assert!(!page.document.hover_sensitive(plain));
        assert!(page.document.hover_sensitive(btn));
        assert!(page.document.restyle_disagreements().is_empty());
    });
}

#[test]
fn headings_defaults_and_indeterminate_controls_match_their_pseudo_classes() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        assert_eq!(
            page.eval(
                r#"
                document.body.innerHTML =
                    '<h1></h1><h3></h3><h7></h7><form><input type=checkbox checked><input type=radio name=r>' +
                    '<input type=radio name=r><button type=button></button><button></button><input type=submit>' +
                    '<select><option>a<option selected>b</select></form><progress></progress><progress value=1></progress>' +
                    '<details open></details><details></details><p></p>';
                const which = (selector) => [...document.body.querySelectorAll(selector)]
                    .map((e) => e.localName + (e.type ? ':' + e.type : '')).join(' ');
                const box = document.createElement('input');
                box.type = 'checkbox';
                box.indeterminate = true;
                document.body.append(box);
                [which(':heading'), which(':heading(3, 4)'), which(':default'), which(':indeterminate'),
                 which(':open'), which(':local-link'), document.querySelectorAll(':heading(0)').length].join('|')
            "#
            ),
            "h1 h3|h3|input:checkbox button:submit option|input:radio input:radio progress input:checkbox|details||0"
        );
    });
}

#[test]
fn picture_source_srcset_update_syncs_img_and_skips_avif() {
    on_page(|| {
        let mut page = Page::new(Options {
            url: "https://example.com/".into(),
            ..Options::default()
        });
        page.eval(
            r#"
            document.body.innerHTML =
                '<picture><source id="s1" srcset=""><source id="s2" srcset=""><img id="pic" src="https://example.com/fallback.jpg"></picture>';
            "#,
        );
        let img = page.find("#pic");
        let snap = page.document.update().snapshot;
        assert_eq!(
            snap.image_sources.get(&img).map(|(u, _)| u.as_str()),
            Some("https://example.com/fallback.jpg")
        );
        // Lazy-loading sets `.avif` (even without `type="image/avif"`) and `.webp` on `<source>`.
        page.eval(
            r#"
            document.getElementById('s1').setAttribute('srcset', 'https://example.com/cover.jpg@672w_378h_1c.avif');
            document.getElementById('s2').setAttribute('srcset', 'https://example.com/cover.jpg@672w_378h_1c.webp');
            "#,
        );
        let snap = page.document.update().snapshot;
        assert_eq!(
            snap.image_sources.get(&img).map(|(u, _)| u.as_str()),
            Some("https://example.com/cover.jpg@672w_378h_1c.webp")
        );
    });
}

#[test]
fn in_place_targeted_style_edit_avoids_full_restyle_and_matches_oracle() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval(
            r#"
            document.head.innerHTML = '<style id="dyn">.player { width: 800px; height: 450px; } #badge { color: rgb(1, 2, 3); }</style>';
            document.body.innerHTML = '<div id="other">keep</div><div id="p" class="player"><span id="child">c</span></div><div id="badge">b</div>';
            "#,
        );
        assert!(page.document.update().changes.restyled_all);

        // Editing an existing `<style>` in place with bounded class/id selectors stays incremental.
        page.eval(
            r#"document.getElementById('dyn').textContent = '.player { width: 1280px; height: 720px; } #badge { color: rgb(9, 8, 7); }';"#,
        );
        let update = page.document.update();
        assert!(!update.changes.restyled_all, "expected targeted restyle");
        assert_eq!(
            page.eval("getComputedStyle(document.getElementById('p')).width + '|' + getComputedStyle(document.getElementById('badge')).color"),
            "1280px|rgb(9, 8, 7)"
        );
        assert!(page.document.restyle_disagreements().is_empty());
    });
}

#[test]
fn computed_style_fast_path_covers_relative_logical_box_and_min_size() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval(
            r#"
            document.head.innerHTML = `<style>
              html { font-size: 20px; }
              #box { font-size: 10px; margin: 0 2em 1rem 5px; line-height: 1.5; direction: rtl; min-width: auto; }
              #flex { display: flex; }
              #item { min-width: auto; }
            </style>`;
            document.body.innerHTML = '<div id="box"></div><div id="flex"><div id="item"></div></div>';
            "#,
        );
        page.document.update();
        assert_eq!(
            page.eval(
                r#"(() => {
                  const b = getComputedStyle(document.getElementById('box'));
                  const i = getComputedStyle(document.getElementById('item'));
                  return [b.margin, b.marginInlineStart, b.lineHeight, b.minWidth, i.minWidth].join('|');
                })()"#
            ),
            "0px 20px 20px 5px|20px|15px|0px|auto"
        );
    });
}

/// CSSOM 1 §6.6.1: a declaration block is indexed and iterated by the longhands it holds.
#[test]
fn a_declaration_block_lists_its_longhands() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval(
            "document.body.innerHTML = '<div id=b style=\"margin: 1px 2px; color: red\"></div>'; \
             window.style = document.getElementById('b').style;",
        );
        let names = "margin-top,margin-right,margin-bottom,margin-left,color";
        assert_eq!(page.eval("[...style].join()"), names);
        assert_eq!(
            page.eval("Array.from({ length: style.length }, (_, i) => style.item(i)).join()"),
            names
        );
    });
}

#[test]
fn font_inherit_on_form_controls_inherits_parent_longhands() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval(
            r#"
            document.head.innerHTML = `<style>
              #host {
                font-size: 24px;
                font-weight: 700;
                font-style: italic;
                font-family: Georgia;
              }
              button, input { font: inherit; }
            </style>`;
            document.body.innerHTML = '<div id="host"><button id="b">Go</button><input id="i"></div>';
            "#,
        );
        page.document.update();
        assert_eq!(
            page.eval(
                r#"(() => {
                  const b = getComputedStyle(document.getElementById('b'));
                  const i = getComputedStyle(document.getElementById('i'));
                  return [b.fontSize, b.fontWeight, b.fontStyle, b.fontFamily,
                          i.fontSize, i.fontWeight, i.fontStyle, i.fontFamily].join('|');
                })()"#
            ),
            "24px|700|italic|Georgia|24px|700|italic|Georgia"
        );
    });
}

#[test]
fn quirks_mode_reports_backcompat_and_applies_quirks_stylesheet() {
    on_page(|| {
        let mut quirky = Page::new(Options::default());
        quirky.document.load_html(
            &mut quirky.runtime,
            "https://example.test/quirky.html",
            r#"<style>body { font-size: 24px; font-weight: 700; }</style>
               <table id="t"><tr><td>x</td></tr></table>
               <input id="i"><form id="f"></form>"#,
        );
        quirky.document.update();
        assert_eq!(
            quirky.eval(
                r#"(() => {
                  const t = getComputedStyle(document.getElementById('t'));
                  const i = getComputedStyle(document.getElementById('i'));
                  return [document.compatMode, t.fontSize, t.fontWeight, i.boxSizing].join('|');
                })()"#
            ),
            "BackCompat|16px|400|border-box"
        );

        let mut standard = Page::new(Options::default());
        standard.document.load_html(
            &mut standard.runtime,
            "https://example.test/standard.html",
            r#"<!doctype html><style>body { font-size: 24px; font-weight: 700; }</style>
               <table id="t"><tr><td>x</td></tr></table>"#,
        );
        standard.document.update();
        assert_eq!(
            standard.eval(
                r#"(() => {
                  const t = getComputedStyle(document.getElementById('t'));
                  return [document.compatMode, t.fontSize, t.fontWeight].join('|');
                })()"#
            ),
            "CSS1Compat|24px|700"
        );
    });
}

#[test]
fn focus_visible_ua_outline_and_outline_auto_shorthand() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.document.load_html(
            &mut page.runtime,
            "https://example.test/focus.html",
            r#"<!doctype html><style>
                #a { outline: auto; }
                #b { outline: 2px auto rgb(255, 0, 0); }
                #c { outline: auto 1px; }
                #suppressed:focus-visible { outline: none; }
                #zero:focus-visible { outline: 0; }
               </style>
               <div id="a"></div>
               <div id="b"></div>
               <div id="c"></div>
               <input id="inp">
               <input id="suppressed">
               <input id="zero">"#,
        );
        page.document.update();
        assert_eq!(
            page.eval(
                r#"(() => {
                  const g = id => {
                    const s = getComputedStyle(document.getElementById(id));
                    return [s.outlineStyle, s.outlineWidth, s.outlineColor].join('/');
                  };
                  return [g('a'), g('b'), g('c')].join('|');
                })()"#
            ),
            "auto/medium/auto|auto/2px/rgb(255, 0, 0)|auto/1px/auto"
        );
        // Before focus, input has no outline.
        assert_eq!(
            page.eval("getComputedStyle(document.getElementById('inp')).outlineStyle"),
            "none"
        );
        // Focusing an <input> activates `:focus-visible`, applying the UA `outline: auto 1px`.
        let inp = page.find("#inp");
        page.document.focus(&mut page.runtime, Some(inp));
        page.document.update();
        assert_eq!(
            page.eval(
                r#"(() => {
                  const s = getComputedStyle(document.getElementById('inp'));
                  return [s.outlineStyle, s.outlineWidth, s.outlineColor].join('/');
                })()"#
            ),
            "auto/1px/auto"
        );
        // Author `outline: none` and `outline: 0` override the UA `:focus-visible` ring.
        let suppressed = page.find("#suppressed");
        page.document.focus(&mut page.runtime, Some(suppressed));
        page.document.update();
        assert_eq!(
            page.eval(
                r#"(() => {
                  const s = getComputedStyle(document.getElementById('suppressed'));
                  return [s.outlineStyle, s.outlineWidth].join('/');
                })()"#
            ),
            "none/0px"
        );
        let zero = page.find("#zero");
        page.document.focus(&mut page.runtime, Some(zero));
        page.document.update();
        assert_eq!(
            page.eval(
                r#"(() => {
                  const s = getComputedStyle(document.getElementById('zero'));
                  return [s.outlineStyle, s.outlineWidth].join('/');
                })()"#
            ),
            "none/0px"
        );
    });
}

#[test]
fn a_meta_color_scheme_themes_the_page_below_the_authors_rules() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.document.set_color_scheme(&mut page.runtime, true);
        let look = "(() => { const s = getComputedStyle(document.documentElement);
            return s.colorScheme + '|' + s.color; })()";
        let after = |page: &mut Page, change: &str| page.eval(&format!("{change}; {look}"));
        let (white, black) = ("rgb(255, 255, 255)", "rgb(0, 0, 0)");
        assert_eq!(after(&mut page, ""), format!("normal|{black}"));
        // The first one that says something valid counts.
        let add = "document.head.innerHTML = '<meta name=color-scheme content=\"only\">\
            <meta name=Color-Scheme content=\" light dark \"><meta name=color-scheme content=light>'";
        assert_eq!(after(&mut page, add), format!("light dark|{white}"));
        page.document.set_color_scheme(&mut page.runtime, false);
        assert_eq!(after(&mut page, ""), format!("light dark|{black}"));
        // A theme switch writes the attribute.
        let set = "document.querySelectorAll('meta')[1].content = 'dark'";
        assert_eq!(after(&mut page, set), format!("dark|{white}"));
        let rule = "document.head.insertAdjacentHTML('beforeend',
            '<style>:root { color-scheme: light }</style>')";
        assert_eq!(after(&mut page, rule), format!("light|{black}"));
        let drop = "document.querySelector('style').remove();
            document.querySelectorAll('meta').forEach(meta => meta.remove())";
        assert_eq!(after(&mut page, drop), format!("normal|{black}"));
    });
}
