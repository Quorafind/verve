//! `document.fonts`: the set a page adds faces to, and what it says of their loading.

use crate::common::{Page, on_page};
use verve_dom::{FontOutcome, Options, Request, Slant};

#[test]
fn font_language_tags_validate_before_trimming_padding() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        let result = page.eval(
            r#"
            const element = document.body;
            const key = 'font-language-override';
            element.style.setProperty(key, '" En "');
            const valid = element.style.getPropertyValue(key);
            const invalid = ['""', '"ENG  "', '"é"'];
            for (const value of invalid) element.style.setProperty(key, value);
            [valid, getComputedStyle(element).getPropertyValue(key),
                ...invalid.map(value => CSS.supports(key, value))].join('|')
            "#,
        );
        assert_eq!(result, r#"" En"|" En"|false|false|false"#);
    });
}

#[test]
fn line_height_math_inherits_a_factor_or_an_absolute_length() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        let result = page.eval(
            r#"
            const parent = document.createElement('div');
            const child = document.createElement('span');
            parent.append(child);
            document.body.append(parent);
            child.style.fontSize = '10px';
            ['calc(1 + 0.5)', 'calc(100% + 0.5em)', 'calc(1px - 50%)'].map(height => {
                parent.style.font = `20px/${height} serif`;
                return [parent, child].map(node => getComputedStyle(node).lineHeight).join(',');
            }).join('|')
            "#,
        );
        assert_eq!(result, "30px,15px|30px,30px|0px,0px");
    });
}

#[test]
fn font_shorthand_distinguishes_numeric_weights_from_sizes() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        assert_eq!(
            page.eval(
                r#"
                const element = document.createElement('div');
                document.body.append(element);
                const results = [];
                for (const value of [
                    'calc(200 + 300) oblique 45deg 24px Arial',
                    'oblique calc(900 + 300) 24px Arial',
                    'italic calc(900.7 - 200.1 * 2) calc(12px + 12px) Arial',
                    'bold calc(30% - 40px) / 120% serif',
                    '0.9 24px Arial',
                    'oblique 100deg 24px Arial'
                ]) {
                    element.style.font = '';
                    element.style.font = value;
                    const style = getComputedStyle(element);
                    results.push([style.fontStyle, style.fontWeight, style.fontSize].join(' '));
                }
                results.join('|')
                "#
            ),
            "oblique 45deg 500 24px|oblique 1000 24px|italic 500.5 24px|normal 700 0px|normal 400 16px|normal 400 16px"
        );
    });
}

#[test]
fn font_shorthand_keeps_typed_math_and_angle_boundaries() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        assert_eq!(
            page.eval(
                r#"
                const element = document.createElement('div');
                document.body.append(element);
                const results = [];
                for (const value of [
                    'calc(400.5 - 200.1 * 2) 24px Arial',
                    'oblique calc(900 + 300) 24px Arial',
                    'oblique 50 24px Arial',
                    'oblique 100deg 24px Arial',
                    'oblique -100deg 24px Arial',
                    'oblique 100grad 24px Arial',
                    '700 0px Arial',
                    '700 calc(12px + 12px) Arial'
                ]) {
                    element.style.font = '';
                    element.style.font = value;
                    const style = getComputedStyle(element);
                    results.push([CSS.supports('font', value), style.fontWeight,
                                  style.fontSize].join(' '));
                }
                results.join('|')
                "#
            ),
            "true 1 24px|true 1000 24px|true 50 24px|false 400 16px|false 400 16px|true 400 24px|true 700 0px|true 700 24px"
        );
    });
}

#[test]
fn faces_given_bytes_are_loaded_and_the_set_answers_for_them() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        assert_eq!(
            page.eval(
                r#"
                const face = new FontFace('Brand', new ArrayBuffer(8), { weight: '700' });
                const fonts = document.fonts;
                const before = [fonts.size, fonts.has(face), fonts.check('16px Brand')];
                fonts.add(face);
                [before.join(), face.status, face.weight, face.style, fonts.size, fonts.has(face),
                 fonts.check('bold 16px "Brand", serif'), fonts.status, [...fonts].length,
                 fonts.add(face) === fonts, fonts.size, fonts.delete(face), fonts.size].join(' ')
                "#
            ),
            "0,false,true loaded 700 normal 1 true true loaded 1 true 1 true 0"
        );
    });
}

#[test]
fn a_face_with_an_address_loads_until_the_host_says_so() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval(
            r#"window.seen = [];
               window.face = new FontFace('Remote', 'url(remote.woff2)');
               for (const kind of ['loading', 'loadingdone', 'loadingerror'])
                   document.fonts.addEventListener(kind, () => seen.push(kind));
               document.fonts.add(face);"#,
        );
        assert_eq!(
            page.eval(
                "[face.status, document.fonts.status, document.fonts.check('12px Remote')].join()"
            ),
            "unloaded,loaded,false"
        );
        page.eval(
            "window.loading = face.load(); document.fonts.ready.then(() => seen.push('ready'))",
        );
        assert_eq!(
            page.eval("[face.status, document.fonts.status].join()"),
            "loading,loading"
        );
        page.runtime.run_microtasks();
        assert_eq!(page.eval("seen.join()"), "loading");
        let asked = page.document.take_requests();
        let [Request::LoadFont { face, url }] = &asked[..] else {
            panic!("the host is asked for the font once: {asked:?}");
        };
        assert!(url.ends_with("remote.woff2"), "{url}");
        page.document
            .settle_font(&mut page.runtime, *face, FontOutcome::Loaded);
        assert_eq!(
            page.eval("[face.status, document.fonts.status, document.fonts.check('12px Remote'), seen.join()].join(' ')"),
            "loaded loaded true loading,loadingdone,ready"
        );
    });
}

#[test]
fn the_host_takes_the_bytes_of_a_face_and_says_whether_it_loaded() {
    on_page(|| {
        use std::cell::RefCell;
        use std::rc::Rc;
        let mut page = Page::new(Options::default());
        let taken = Rc::new(RefCell::new(Vec::new()));
        let record = Rc::clone(&taken);
        page.document.set_font_provider(Some(Box::new(move |font| {
            record.borrow_mut().push((
                font.family.clone(),
                font.face.weight,
                font.face.slant,
                font.face.stretch,
                font.bytes.len(),
            ));
            font.family != "Broken"
        })));
        page.eval(
            r#"window.good = new FontFace('"Brand"', new ArrayBuffer(8),
                   { weight: 'bold', style: 'italic' });
               window.bad = new FontFace('Broken', new ArrayBuffer(4));
               window.remote = new FontFace('Remote', 'url(remote.ttf)',
                   { weight: '500 300', style: 'oblique 30deg 20deg', stretch: 'condensed 125%' });
               window.states = [];
               bad.loaded.catch(() => states.push('bad failed'));
               remote.load().then(() => states.push('remote loaded'));"#,
        );
        page.runtime.run_microtasks();
        assert_eq!(
            page.eval("[good.status, bad.status, remote.status].join()"),
            "loaded,error,loading"
        );
        let asked = page.document.take_requests();
        let [Request::LoadFont { face, .. }] = &asked[..] else {
            panic!("one fetch: {asked:?}");
        };
        page.document
            .settle_font_bytes(&mut page.runtime, *face, vec![0; 12]);
        assert_eq!(page.eval("states.join()"), "bad failed,remote loaded");
        assert_eq!(
            *taken.borrow(),
            [
                ("Brand".to_owned(), [700.; 2], Slant::Italic, [100.; 2], 8),
                ("Broken".to_owned(), [400.; 2], Slant::Normal, [100.; 2], 4),
                // A range written backwards is the same range.
                (
                    "Remote".to_owned(),
                    [300., 500.],
                    Slant::Oblique(20., 30.),
                    [75., 125.],
                    12
                ),
            ]
        );
    });
}

#[test]
fn a_family_with_a_comma_or_an_escape_is_named_by_its_quotes() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        // A face that is still loading makes `check` false for the fonts that name it.
        assert_eq!(
            page.eval(
                r#"
                document.fonts.add(new FontFace('Noto, Sans', 'url(a.woff2)'));
                document.fonts.add(new FontFace('ABC', 'url(b.woff2)'));
                document.fonts.add(new FontFace('Back\\41', 'url(c.woff2)'));
                [document.fonts.check('12px "Noto, Sans"'), document.fonts.check('12px "\\41 BC"'),
                 document.fonts.check('12px "Noto"'),
                 // The face name is literal (`Back\41`); the name given to check is a CSS
                 // string: CSS `\41` is `A` (no such face), CSS `\\41` is a backslash and 41.
                 document.fonts.check('12px "Back\\41"'),
                 document.fonts.check('12px "Back\\\\41"')].join()
                "#
            ),
            "false,false,true,true,false"
        );
    });
}

#[test]
fn a_font_face_rule_puts_a_face_in_the_set_that_loads_for_the_text_it_covers() {
    on_page(|| {
        use std::cell::RefCell;
        use std::rc::Rc;
        let mut page = Page::new(Options::default());
        let taken = Rc::new(RefCell::new(Vec::new()));
        let record = Rc::clone(&taken);
        page.document.set_font_provider(Some(Box::new(move |font| {
            record
                .borrow_mut()
                .push((font.family.clone(), font.face.weight[0]));
            true
        })));
        page.eval(
            r#"const base = document.createElement('base');
               base.href = 'https://site.example/css/';
               document.head.append(base);
               window.style = document.createElement('style');
               style.textContent = `
                   @font-face { font-family: "Brand"; font-weight: 700;
                       src: local(Brand), url(brand.eot) format("embedded-opentype"),
                           url(brand.woff2) format("woff2"), url(brand.ttf) format("truetype"); }
                   @font-face { font-family: Brand; src: url(greek.ttf); unicode-range: U+370-3FF; }
                   @font-face { font-family: Nameless; }`;
               document.head.append(style);
               document.body.textContent = 'plain text';"#,
        );
        assert_eq!(
            page.eval(
                "[...document.fonts].map(f => [f.family, f.weight, f.unicodeRange, f.status]).join(' ')"
            ),
            "\"Brand\",700,U+0-10FFFF,loading Brand,normal,U+370-3FF,unloaded"
        );
        let asked = page.document.take_requests();
        let [Request::LoadFont { face, url }] = &asked[..] else {
            panic!("only the face the text uses is fetched, from a source it can read: {asked:?}");
        };
        assert_eq!(url, "https://site.example/css/brand.woff2");
        page.document
            .settle_font_bytes(&mut page.runtime, *face, vec![0; 12]);
        assert_eq!(*taken.borrow(), [("Brand".to_owned(), 700.)]);
        // Greek text reaches the face for its range.
        page.eval("document.body.textContent = 'αβγ'");
        assert_eq!(
            page.eval("[...document.fonts].map(f => f.status).join()"),
            "loaded,loading"
        );
        let asked = page.document.take_requests();
        assert!(
            matches!(&asked[..], [Request::LoadFont { url, .. }] if url.ends_with("/greek.ttf")),
            "{asked:?}"
        );
        // A rule's face stays while its rule does: a script neither deletes nor clears it.
        assert_eq!(
            page.eval(
                r#"const first = [...document.fonts][0];
                   document.fonts.clear();
                   const kept = [document.fonts.delete(first), document.fonts.size];
                   style.remove();
                   [...kept, document.fonts.size, document.fonts.has(first)].join()"#
            ),
            "false,2,0,false"
        );
    });
}

#[test]
fn a_page_that_shows_no_fonts_of_its_own_fetches_none() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval(
            r#"const style = document.createElement('style');
               style.textContent = '@font-face { font-family: Brand; src: url(https://site.example/a.ttf); }';
               document.head.append(style);
               document.body.textContent = 'text';"#,
        );
        assert_eq!(
            page.eval(
                "[document.fonts.size, [...document.fonts][0].status, document.fonts.status].join()"
            ),
            "1,unloaded,loaded"
        );
        assert!(page.document.take_requests().is_empty());
    });
}

#[test]
fn ready_waits_for_the_faces_a_sheet_started_before_any_script_asked() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.document.set_font_provider(Some(Box::new(|_| true)));
        page.eval(
            r#"const style = document.createElement('style');
               style.textContent = '@font-face { font-family: Brand; src: url(https://site.example/a.woff2); }';
               document.head.append(style);
               document.body.textContent = 'text';
               getComputedStyle(document.body).color;"#,
        );
        // The page's beat starts the face loading; no script has asked for the set yet.
        page.document.pump_loads(&mut page.runtime);
        let asked = page.document.take_requests();
        let [Request::LoadFont { face, .. }] = &asked[..] else {
            panic!("the face the text uses is fetched: {asked:?}");
        };
        assert_eq!(
            page.eval(
                r#"window.ready = document.fonts.ready;
                   window.done = false;
                   ready.then(set => { window.done = set === document.fonts; });
                   [document.fonts.status, [...document.fonts][0].status].join()"#
            ),
            "loading,loading"
        );
        page.settle();
        assert_eq!(page.eval("done"), "false", "ready waits for the face");
        page.document
            .settle_font_bytes(&mut page.runtime, *face, vec![0; 12]);
        page.settle();
        assert_eq!(
            page.eval("[done, document.fonts.ready === ready, document.fonts.status].join()"),
            "true,true,loaded"
        );
    });
}

#[test]
fn dynamic_faces_reuse_only_successful_sources_with_their_own_descriptors() {
    on_page(|| {
        use std::cell::RefCell;
        use std::rc::Rc;
        let mut page = Page::new(Options::default());
        let registered = Rc::new(RefCell::new(Vec::new()));
        let sink = Rc::clone(&registered);
        page.document.set_font_provider(Some(Box::new(move |font| {
            if font.family == "Dynamic" {
                sink.borrow_mut().push((font.face.weight, font.bytes[0]));
            }
            true
        })));
        page.eval(
            r#"const base = document.createElement('base');
               base.href = 'https://site.example/assets/';
               document.head.append(base);
               const sheet = document.createElement('style');
               sheet.textContent = `
                 @font-face {font-family:One;src:url(bad.ttf),url(one.ttf)}
                 @font-face {font-family:Two;src:url(two.ttf)}`;
               document.head.append(sheet);
               document.fonts.size"#,
        );
        let requests = page.document.take_requests();
        let [
            Request::LoadFont { face: first, .. },
            Request::LoadFont { face: second, .. },
        ] = &requests[..]
        else {
            panic!("{requests:?}");
        };
        page.document
            .settle_font_bytes(&mut page.runtime, *second, vec![2; 16]);
        page.document
            .settle_font(&mut page.runtime, *first, FontOutcome::Failed);
        let fallback = page.document.take_requests();
        assert!(
            matches!(&fallback[..], [Request::LoadFont { url, .. }] if url.ends_with("/one.ttf"))
        );
        page.document
            .settle_font_bytes(&mut page.runtime, *first, vec![1; 16]);
        assert_eq!(
            page.eval(
                r#"const dynamic = document.createElement('style');
                   dynamic.textContent = `
                     @font-face {font-family:Dynamic;src:url(./one.ttf);font-weight:400}
                     @font-face {font-family:Dynamic;src:url(two.ttf);font-weight:350 399}
                     @font-face {font-family:Missing;src:url(bad.ttf)}
                     @font-face {font-family:Other;src:url(/other/one.ttf)}`;
                   document.head.append(dynamic);
                   [...document.fonts].map(face => face.status).join()"#,
            ),
            "loaded,loaded,loaded,loaded,loading,loading"
        );
        assert_eq!(*registered.borrow(), [([400., 400.], 1), ([350., 399.], 2)]);
        let pending = page.document.take_requests();
        assert!(matches!(
            &pending[..],
            [Request::LoadFont { url: bad, .. }, Request::LoadFont { url: other, .. }]
                if bad.ends_with("/bad.ttf") && other.ends_with("/other/one.ttf")
        ));
    });
}

fn check_appended_font_layers(
    page: &mut Page,
    active: &std::cell::RefCell<Vec<u8>>,
    ahem_bytes: Vec<u8>,
    noto_bytes: Vec<u8>,
) {
    // Case 2: appended lower-priority @layer base sheet must not clobber @layer override.
    page.eval("s1.remove();");
    page.eval(
            r#"window.s2 = document.createElement('style');
               s2.textContent = `
                 @layer base, override;
                 @layer override {
                   @font-face { font-family: custom-font; src: url('https://site.example/Ahem2.ttf'); }
                 }
               `;
               document.head.append(s2);
               document.fonts.load('20px/1 custom-font');"#,
        );
    let reqs = page.document.take_requests();
    let [
        Request::LoadFont {
            face: override_face,
            ..
        },
    ] = &reqs[..]
    else {
        panic!("expected single override font request: {reqs:?}");
    };
    page.document
        .settle_font_bytes(&mut page.runtime, *override_face, ahem_bytes.clone());
    assert_eq!(*active.borrow(), ahem_bytes);

    page.eval(
            r#"window.s3 = document.createElement('style');
               s3.textContent = `
                 @layer base {
                   @font-face { font-family: custom-font; src: url('https://site.example/Noto2.ttf'); }
                 }
               `;
               document.head.append(s3);
               document.fonts.load('20px/1 custom-font');"#,
        );
    let reqs = page.document.take_requests();
    let [
        Request::LoadFont {
            face: base_face, ..
        },
    ] = &reqs[..]
    else {
        panic!("expected single base font request: {reqs:?}");
    };
    page.document
        .settle_font_bytes(&mut page.runtime, *base_face, noto_bytes);
    assert_eq!(
        *active.borrow(),
        ahem_bytes,
        "appended @layer base @font-face must not override @layer override"
    );
}

#[test]
fn layered_font_face_precedence_survives_out_of_order_loads_and_appended_sheets() {
    on_page(|| {
        use std::cell::RefCell;
        use std::rc::Rc;
        let mut page = Page::new(Options::default());
        let active = Rc::new(RefCell::new(Vec::<u8>::new()));
        let sink = Rc::clone(&active);
        page.document.set_font_provider(Some(Box::new(move |font| {
            if font.family.eq_ignore_ascii_case("custom-font") {
                *sink.borrow_mut() = font.bytes.to_vec();
            }
            true
        })));
        let ahem_bytes = vec![0xAA; 16];
        let noto_bytes = vec![0xBB; 24];

        // Case 1: unlayered overrides @layer even when the lower-precedence font finishes later.
        page.eval(
            r#"window.s1 = document.createElement('style');
               s1.textContent = `
                 @font-face { font-family: custom-font; src: url('https://site.example/Ahem.ttf'); }
                 @layer { @font-face { font-family: custom-font; src: url('https://site.example/Noto.ttf'); } }
               `;
               document.head.append(s1);
               document.fonts.load('20px/1 custom-font');"#,
        );
        let reqs = page.document.take_requests();
        let mut ahem_id = None;
        let mut noto_id = None;
        for req in &reqs {
            if let Request::LoadFont { face, url } = req {
                if url.ends_with("Ahem.ttf") {
                    ahem_id = Some(*face);
                } else if url.ends_with("Noto.ttf") {
                    noto_id = Some(*face);
                }
            }
        }
        // Deliver higher-precedence Ahem first, then late-arriving lower-precedence Noto.
        page.document
            .settle_font_bytes(&mut page.runtime, ahem_id.unwrap(), ahem_bytes.clone());
        page.document
            .settle_font_bytes(&mut page.runtime, noto_id.unwrap(), noto_bytes.clone());
        assert_eq!(
            *active.borrow(),
            ahem_bytes,
            "unlayered @font-face must stay active after late lower-layer load"
        );

        check_appended_font_layers(&mut page, &active, ahem_bytes, noto_bytes);
    });
}

#[test]
fn font_face_src_format_tech_filtering_and_range_descriptors() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval(
            r#"
            const st = document.createElement('style');
            st.textContent = `
              @font-face {
                font-family: "Filtered";
                src: url("bad.svg") format(svg),
                     url("bad-eot.eot") format("embedded-opentype"),
                     url("bad-tech.woff2") format(woff2) tech(incremental),
                     url("good.woff2") format("woff2") tech(variations, color-colrv1);
                font-weight: calc(200 + 100) 700;
                font-stretch: 75% 125%;
                font-style: oblique calc(10grad) 20deg;
              }
            `;
            document.head.append(st);
            "#,
        );
        let summary = page.eval(
            "const r = document.styleSheets[0].cssRules[0].style; \
             [r.getPropertyValue('src'), r.getPropertyValue('font-weight'), \
              r.getPropertyValue('font-stretch'), r.getPropertyValue('font-style')].join('|')",
        );
        assert_eq!(
            summary,
            "url(\"good.woff2\") format(\"woff2\") tech(variations, color-colrv1)|calc(300) 700|75% 125%|oblique calc(9deg) 20deg"
        );
    });
}
